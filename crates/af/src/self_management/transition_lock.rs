//! Machine-level coordination lock between Store admission/writers and self-management
//! transitions (`update`, `rollback`, `channel`, `install` first default, background
//! `auto_update = "always"`, `remove`, `prune`, `uninstall`, and Storage Budget version eviction).
//!
//! # Lock Ordering (Deadlock Freedom)
//!
//! Every process MUST follow this strict global acquisition order:
//! 1. `check.lock` (`$XDG_CACHE_HOME/af/self/latest.lock`) — non-blocking `try_lock` only.
//! 2. `transition.lock` (`$XDG_STATE_HOME/af/transition.lock`):
//!    - Guarded transitions and destructive release operations acquire `LockExclusiveNonblock`
//!      and hold it continuously from before authoritative active-work discovery through
//!      activation (`set_default_locked`) or release removal/teardown.
//!    - Store-mutating / work-admitting commands acquire blocking `LockShared`, verify under the
//!      lock that this binary is still authorized to admit work (failing closed if a transition
//!      switched the default away or uninstalled this release while waiting), and hold the shared
//!      lock across Store mutation / admission.
//! 3. `versions/.lock` (`$XDG_DATA_HOME/af/versions/.lock`, `install_lock`).
//! 4. Per-Store locks (`af-running.lock`, `project.lock`, `scenario-init.lock`, `runs/*.lock`,
//!    `runs.sqlite-afl-subrun`) — transition scans ONLY probe these non-blockingly and inspect
//!    SQLite strictly immutably (`?immutable=1`), so they never block on any per-Store lock.

use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg, OFlag};
use nix::sys::stat::Mode;

use super::{
    Paths, Receipt, TARGET, VERSION_ENV, default_version, onboard_af_from_argv, read_pinned,
    read_receipt, repo_from_argv, running_version, strip_sha256, version_binary,
};

/// Held machine-level transition coordination lock (`$XDG_STATE_HOME/af/transition.lock`).
pub(crate) struct TransitionGuard {
    _flock: Flock<File>,
}

/// Path to the machine-level transition coordination lock derived from `paths.state_file`
/// (`$XDG_STATE_HOME/af/transition.lock`), keeping test-isolated `Paths` strictly inside their
/// own sandbox directory.
pub(crate) fn lock_path(paths: &Paths) -> PathBuf {
    paths
        .state_file
        .parent()
        .map(|parent| parent.join("transition.lock"))
        .unwrap_or_else(|| PathBuf::from("transition.lock"))
}

fn ensure_private_lock_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    match std::fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!(
                "transition lock directory {} is a symlink or not a directory",
                parent.display()
            ));
        }
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect transition lock directory {}: {error}",
                parent.display()
            ));
        }
    }
    af_store::local_fs::create_private_dir_all(parent).map_err(|error| {
        format!(
            "cannot create transition lock directory {}: {error}",
            parent.display()
        )
    })
}

fn open_lock_file_nofollow(path: &Path) -> Result<File, String> {
    ensure_private_lock_parent(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(format!(
                "transition lock {} is a symlink or not a regular file",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect transition lock {}: {error}",
                path.display()
            ));
        }
    }
    let fd = nix::fcntl::open(
        path,
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|errno| {
        if errno == Errno::ELOOP {
            format!("transition lock {} is a symlink", path.display())
        } else {
            format!("cannot open transition lock {}: {errno}", path.display())
        }
    })?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot stat transition lock {}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "transition lock {} is not a regular file",
            path.display()
        ));
    }
    Ok(file)
}

fn flock_matches_live_path(file: &File, path: &Path) -> Result<bool, String> {
    let held = file
        .metadata()
        .map_err(|error| format!("cannot stat transition lock {}: {error}", path.display()))?;
    if held.nlink() == 0 {
        return Ok(false);
    }
    match std::fs::symlink_metadata(path) {
        Ok(named) if named.file_type().is_symlink() || !named.is_file() => Err(format!(
            "transition lock {} was replaced by a symlink or non-regular file",
            path.display()
        )),
        Ok(named) => Ok(named.dev() == held.dev() && named.ino() == held.ino()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect transition lock {}: {error}",
            path.display()
        )),
    }
}

/// Acquire the exclusive machine-level transition lock without blocking. Returns `Ok(None)` when
/// another Store-mutating command or version transition currently holds the lock, `Ok(Some(_))`
/// when acquired exclusively, or `Err(_)` on filesystem/symlink/permission failure.
pub(crate) fn try_lock_exclusive(paths: &Paths) -> Result<Option<TransitionGuard>, String> {
    let path = lock_path(paths);
    for _ in 0..16 {
        let file = open_lock_file_nofollow(&path)?;
        let flock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(flock) => flock,
            Err((_, errno)) if errno == Errno::EAGAIN || errno == Errno::EWOULDBLOCK => {
                return Ok(None);
            }
            Err((_, errno)) => {
                return Err(format!(
                    "cannot lock transition lock {}: {errno}",
                    path.display()
                ));
            }
        };
        if flock_matches_live_path(&flock, &path)? {
            return Ok(Some(TransitionGuard { _flock: flock }));
        }
    }
    Err(format!(
        "transition lock {} changed repeatedly while locking",
        path.display()
    ))
}

/// Acquire the exclusive machine-level transition lock for a guarded `af self` transition or
/// destructive release operation, returning an actionable refusal if another `af` command or
/// version transition is running now.
pub(crate) fn acquire_exclusive(
    paths: &Paths,
    operation: &str,
    target: Option<&str>,
) -> Result<TransitionGuard, String> {
    if let Some(guard) = try_lock_exclusive(paths)? {
        return Ok(guard);
    }
    let target_hint = target.map_or_else(
        || "wait for active af command(s) to finish before retrying".to_string(),
        |target| {
            format!(
                "wait for active af command(s) to finish before switching to af {target}, or install alongside without changing the default (`af self install {target}`)"
            )
        },
    );
    Err(format!(
        "cannot complete `af self {operation}`: another af command or version transition is actively running now (machine transition lock {} is held); nothing was changed — fix: {target_hint}",
        lock_path(paths).display()
    ))
}

/// Acquire the shared machine-level transition lock without blocking (used by Storage Budget
/// non-version sweeps so they never race an active transition or uninstall).
pub(crate) fn try_lock_shared(paths: &Paths) -> Result<Option<TransitionGuard>, String> {
    let path = lock_path(paths);
    for _ in 0..16 {
        let file = open_lock_file_nofollow(&path)?;
        let flock = match Flock::lock(file, FlockArg::LockSharedNonblock) {
            Ok(flock) => flock,
            Err((_, errno)) if errno == Errno::EAGAIN || errno == Errno::EWOULDBLOCK => {
                return Ok(None);
            }
            Err((_, errno)) => {
                return Err(format!(
                    "cannot lock transition lock {}: {errno}",
                    path.display()
                ));
            }
        };
        if flock_matches_live_path(&flock, &path)? {
            return Ok(Some(TransitionGuard { _flock: flock }));
        }
    }
    Err(format!(
        "transition lock {} changed repeatedly while locking",
        path.display()
    ))
}

/// Whether `argv` / environment explicitly authorizes `running` regardless of the machine's
/// current default symlink: explicit `AF_VERSION=<running>`, `af onboard --af <running>`, or a
/// verified `.af/af.lock` in `repo_from_argv(argv)` pinning `running` (matching `receipt.sha256`
/// whenever the lock records a digest for `TARGET`).
///
/// Crucially, the mere presence of `AF_DISPATCHED_FROM` is NEVER treated as authorization: the
/// interactive browser (`tui/mod.rs`) sets `AF_DISPATCHED_FROM` on every child hand-off solely to
/// suppress re-dispatch, even when the user never selected an explicit version, so a superseded
/// browser's child MUST still validate `default_version(paths) == Some(running)` under the lock.
fn explicitly_authorized_for_version(
    argv: &[String],
    running: &str,
    receipt: Option<&Receipt>,
) -> bool {
    if std::env::var(VERSION_ENV)
        .ok()
        .map(|value| value.trim().trim_start_matches('v').to_string())
        .is_some_and(|version| version == running)
    {
        return true;
    }
    if onboard_af_from_argv(argv).is_some_and(|version| version == running) {
        return true;
    }
    read_pinned(&repo_from_argv(argv))
        .ok()
        .flatten()
        .is_some_and(|pinned| {
            if pinned.pin.version != running {
                return false;
            }
            match (pinned.pin.digest_for(TARGET), receipt) {
                (Some(expected), Some(receipt)) => receipt.sha256 == strip_sha256(expected),
                (Some(_), None) => false,
                (None, _) => true,
            }
        })
}

/// Acquire the shared machine-level transition lock before admitting or mutating Store work.
///
/// Blocks only while an exclusive `af self` transition / destructive release operation is in its
/// critical section, then verifies under the shared lock that this process's release was neither
/// removed nor superseded as the default while waiting. Fails closed on any lock error, symlink,
/// removal, or superseded default.
pub(crate) fn acquire_shared_admission(argv: &[String]) -> Result<TransitionGuard, String> {
    let paths = super::paths()?;
    acquire_shared_admission_with_paths(&paths, argv)
}

/// Convenience wrapper for Store-mutating subpaths (such as AFL `State::locate_writable`) that
/// acquire the shared machine transition lock after validating CLI/authority inputs.
pub(crate) fn acquire_shared_admission_current() -> Result<TransitionGuard, String> {
    let argv: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    acquire_shared_admission(&argv)
}

/// Strip Linux's `/proc/self/exe` `" (deleted)"` suffix when the running binary was unlinked.
fn strip_deleted_suffix(path: &Path) -> (PathBuf, bool) {
    use std::os::unix::ffi::OsStrExt as _;

    const DELETED: &[u8] = b" (deleted)";
    let bytes = path.as_os_str().as_bytes();
    if let Some(stripped) = bytes.strip_suffix(DELETED) {
        (PathBuf::from(std::ffi::OsStr::from_bytes(stripped)), true)
    } else {
        (path.to_path_buf(), false)
    }
}

/// Normalize `path` via its longest surviving ancestor (resolving OS symlinks such as macOS
/// `/var -> /private/var` even after `af self uninstall` deleted `versions/` and the binary).
fn canonical_managed_path(path: &Path) -> PathBuf {
    let (stripped, _) = strip_deleted_suffix(path);
    crate::config::canonical_root(&stripped)
}

/// Determine whether the running process belongs to `af self`'s managed installation layout purely
/// from executable / `argv[0]` path identity — NEVER from whether `receipt.toml` still exists on
/// disk — so an `af self uninstall` or `remove` racing ahead of lock acquisition cannot downgrade
/// a managed binary to "unmanaged".
fn exe_in_managed_layout(paths: &Paths, argv: &[String], exe: &Path) -> bool {
    let canon_versions = crate::config::canonical_root(&paths.versions);
    let canon_bin = crate::config::canonical_root(&paths.bin);
    let canon_exe = canonical_managed_path(exe);
    if canon_exe.starts_with(&canon_versions) || canon_exe == canon_bin {
        return true;
    }
    if let Some(arg0) = argv.first()
        && arg0.contains('/')
    {
        let canon_arg0 = canonical_managed_path(Path::new(arg0));
        if canon_arg0.starts_with(&canon_versions) || canon_arg0 == canon_bin {
            return true;
        }
    }
    false
}

/// Read the install receipt for `exe` (called strictly under the held shared transition lock, or
/// only to detect an already-completed purge without recreating state).
fn receipt_for_exe(paths: &Paths, exe: &Path) -> Option<Receipt> {
    let canon_versions = crate::config::canonical_root(&paths.versions);
    let canon_exe = canonical_managed_path(exe);
    let relative = canon_exe.strip_prefix(&canon_versions).ok()?;
    let version = relative.components().next()?.as_os_str().to_str()?;
    read_receipt(paths, version)
}

/// Whether `exe` still exists on disk as a regular file and was not unlinked (`" (deleted)"`).
fn binary_present_at(exe: &Path) -> bool {
    let (_, was_deleted) = strip_deleted_suffix(exe);
    if was_deleted {
        return false;
    }
    std::fs::symlink_metadata(exe)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

pub(crate) fn acquire_shared_admission_with_paths(
    paths: &Paths,
    argv: &[String],
) -> Result<TransitionGuard, String> {
    let exe = std::env::current_exe().map_err(|error| {
        format!("cannot determine running executable for Store admission: {error}")
    })?;
    acquire_shared_admission_for_exe(paths, argv, &exe)
}

/// Non-blocking shared machine-level transition admission for Storage Budget Store sweeps so
/// collection, gate cleanup, Survey collection, and registry updates never race an active
/// version transition or run on a superseded/uninstalled managed binary.
pub(crate) fn try_acquire_shared_admission_with_paths(
    paths: &Paths,
    argv: &[String],
) -> Result<Option<TransitionGuard>, String> {
    let exe = std::env::current_exe().map_err(|error| {
        format!("cannot determine running executable for Store admission: {error}")
    })?;
    try_acquire_shared_admission_for_exe(paths, argv, &exe)
}

/// Non-blocking exclusive machine-level transition admission for Storage Budget `Kind::Version`
/// eviction (taken strictly before `versions/.lock`), also verifying managed binary authorization
/// under the held lock so a superseded or uninstalled managed binary cannot evict versions.
pub(crate) fn try_acquire_exclusive_for_storage(
    paths: &Paths,
    argv: &[String],
) -> Result<Option<TransitionGuard>, String> {
    let exe = std::env::current_exe().map_err(|error| {
        format!("cannot determine running executable for version eviction: {error}")
    })?;
    try_acquire_exclusive_for_storage_exe(paths, argv, &exe)
}

fn verify_managed_authorization(
    paths: &Paths,
    argv: &[String],
    exe: &Path,
    exe_managed: bool,
    simulated_managed: bool,
) -> Result<(), String> {
    let running = running_version();
    let receipt = receipt_for_exe(paths, exe);
    let is_managed = exe_managed || simulated_managed || receipt.is_some();
    if !is_managed {
        return Ok(());
    }
    if exe_managed {
        let valid_receipt = receipt
            .as_ref()
            .is_some_and(|r| r.version == running && r.target == TARGET);
        if !valid_receipt || !binary_present_at(exe) {
            return Err(format!(
                "af {running} was uninstalled or removed while this command was starting; refusing to start or mutate Store work"
            ));
        }
    }
    if !explicitly_authorized_for_version(argv, running, receipt.as_ref()) {
        match default_version(paths) {
            Some(current_default) if current_default == running => {
                let resolved_default = std::fs::canonicalize(&paths.bin).ok();
                let expected_binary = std::fs::canonicalize(version_binary(paths, running)).ok();
                if resolved_default.is_none() || resolved_default != expected_binary {
                    return Err(format!(
                        "the default symlink {} does not point to the installed af {running} binary; refusing to start or mutate Store work — repair the default symlink or pass `{VERSION_ENV}={running}` explicitly",
                        paths.bin.display(),
                    ));
                }
            }
            Some(current_default) => {
                return Err(format!(
                    "the default af release changed to af {current_default} while this af {running} command was starting; refusing to start or mutate Store work on the superseded binary — rerun the command to use af {current_default}, or pass `{VERSION_ENV}={running}` explicitly"
                ));
            }
            None => {
                return Err(format!(
                    "no valid default af release is active for this managed af {running} binary (default symlink {} is missing, dangling, unreadable, or points outside {}); refusing to start or mutate Store work — repair the default symlink or pass `{VERSION_ENV}={running}` explicitly",
                    paths.bin.display(),
                    paths.versions.display(),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn acquire_shared_admission_for_exe(
    paths: &Paths,
    argv: &[String],
    exe: &Path,
) -> Result<TransitionGuard, String> {
    let path = lock_path(paths);
    let running = running_version();
    let exe_managed = exe_in_managed_layout(paths, argv, exe);
    let simulated_managed =
        cfg!(debug_assertions) && std::env::var_os("AF_TEST_RUNNING_VERSION").is_some();

    // If a managed binary starts AFTER `af self uninstall --purge` already removed both the
    // installation (`versions/` + receipt) and `$XDG_STATE_HOME/af/transition.lock`, refuse
    // immediately without recreating `$XDG_STATE_HOME/af/`.
    if exe_managed
        && matches!(
            std::fs::symlink_metadata(&path),
            Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
        )
        && receipt_for_exe(paths, exe).is_none()
    {
        return Err(format!(
            "af {running} was uninstalled before this command started; refusing to start or mutate Store work"
        ));
    }

    let mut acquired: Option<Flock<File>> = None;
    for _ in 0..16 {
        let file = open_lock_file_nofollow(&path)?;
        let flock = Flock::lock(file, FlockArg::LockShared).map_err(|(_, errno)| {
            format!("cannot lock transition lock {}: {errno}", path.display())
        })?;
        let held = flock
            .metadata()
            .map_err(|error| format!("cannot stat transition lock {}: {error}", path.display()))?;
        if held.nlink() == 0 {
            // An `af self uninstall --purge` unlinked `$XDG_STATE_HOME/af` while we waited.
            // Refuse without recreating `$XDG_STATE_HOME/af/transition.lock` if this managed
            // binary's installation was removed.
            if exe_managed && (receipt_for_exe(paths, exe).is_none() || !binary_present_at(exe)) {
                return Err(format!(
                    "af {running} was uninstalled while this command was starting; refusing to start or mutate Store work"
                ));
            }
            drop(flock);
            continue;
        }
        if flock_matches_live_path(&flock, &path)? {
            acquired = Some(flock);
            break;
        }
        drop(flock);
    }
    let Some(flock) = acquired else {
        return Err(format!(
            "transition lock {} changed repeatedly while waiting for Store admission",
            path.display()
        ));
    };

    // Perform ALL receipt, binary-presence, and default-version verification strictly INSIDE the
    // held shared transition lock so concurrent transitions/removals/uninstalls are serialized.
    verify_managed_authorization(paths, argv, exe, exe_managed, simulated_managed)?;

    Ok(TransitionGuard { _flock: flock })
}

fn try_acquire_shared_admission_for_exe(
    paths: &Paths,
    argv: &[String],
    exe: &Path,
) -> Result<Option<TransitionGuard>, String> {
    let path = lock_path(paths);
    let running = running_version();
    let exe_managed = exe_in_managed_layout(paths, argv, exe);
    let simulated_managed =
        cfg!(debug_assertions) && std::env::var_os("AF_TEST_RUNNING_VERSION").is_some();

    if exe_managed
        && matches!(
            std::fs::symlink_metadata(&path),
            Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
        )
        && receipt_for_exe(paths, exe).is_none()
    {
        return Err(format!(
            "af {running} was uninstalled before this sweep started; refusing to mutate Store work"
        ));
    }

    let Some(guard) = try_lock_shared(paths)? else {
        return Ok(None);
    };
    verify_managed_authorization(paths, argv, exe, exe_managed, simulated_managed)?;
    Ok(Some(guard))
}

fn try_acquire_exclusive_for_storage_exe(
    paths: &Paths,
    argv: &[String],
    exe: &Path,
) -> Result<Option<TransitionGuard>, String> {
    let path = lock_path(paths);
    let running = running_version();
    let exe_managed = exe_in_managed_layout(paths, argv, exe);
    let simulated_managed =
        cfg!(debug_assertions) && std::env::var_os("AF_TEST_RUNNING_VERSION").is_some();

    if exe_managed
        && matches!(
            std::fs::symlink_metadata(&path),
            Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
        )
        && receipt_for_exe(paths, exe).is_none()
    {
        return Err(format!(
            "af {running} was uninstalled before this sweep started; refusing to evict versions"
        ));
    }

    let Some(guard) = try_lock_exclusive(paths)? else {
        return Ok(None);
    };
    verify_managed_authorization(paths, argv, exe, exe_managed, simulated_managed)?;
    Ok(Some(guard))
}

/// Exhaustive classification of every `cli::Command` variant that can create, lock, adopt,
/// lazily register, or mutate any Task, Review, Project, Scenario, or AFL Store.
pub(crate) fn command_mutates_store(command: &crate::cli::Command) -> bool {
    use crate::cli::{Command as C, ReviewCommand, SelfCommand, TaskCommand};
    use crate::scenario::{AntCommand, RoadmapCommand, ScenarioCommand, SchedulerCommand};

    match command {
        C::Task { command } => match command {
            TaskCommand::Start { .. }
            | TaskCommand::Plan { .. }
            | TaskCommand::Run { .. }
            | TaskCommand::Wake { .. }
            | TaskCommand::Refresh { .. }
            | TaskCommand::Approve { .. }
            | TaskCommand::Reject { .. }
            | TaskCommand::Cancel { .. }
            | TaskCommand::Deliver { .. }
            | TaskCommand::Gc { .. }
            | TaskCommand::ObserveAdoption { .. } => true,
            TaskCommand::Eligibility(_)
            | TaskCommand::DecisionPayload { .. }
            | TaskCommand::Output { .. }
            | TaskCommand::Explain { .. }
            | TaskCommand::Export { .. }
            | TaskCommand::List { .. }
            | TaskCommand::Show { .. }
            | TaskCommand::Report { .. }
            | TaskCommand::Wait { .. }
            | TaskCommand::Status { .. }
            | TaskCommand::Findings { .. }
            | TaskCommand::Materialize { .. }
            | TaskCommand::Diff { .. }
            | TaskCommand::Events { .. } => false,
        },
        C::Review(review) => match &review.command {
            ReviewCommand::Run(_)
            | ReviewCommand::Plan(_)
            | ReviewCommand::Resume { .. }
            | ReviewCommand::Continue { .. }
            | ReviewCommand::Decide { .. } => true,
            ReviewCommand::Inspect { .. }
            | ReviewCommand::Show { .. }
            | ReviewCommand::Ledger { .. }
            | ReviewCommand::Report { .. }
            | ReviewCommand::Export { .. }
            | ReviewCommand::DecisionContext { .. } => false,
        },
        // `af project`, `af backlog`, and `af report` adopt/open Project Stores (`project.lock`).
        C::Project { .. } | C::Backlog { .. } | C::Report { .. } => true,
        C::Scenario { command } => match command {
            ScenarioCommand::Validate { .. } => false,
            ScenarioCommand::Roadmap { command } => {
                !matches!(command, RoadmapCommand::Validate { .. })
            }
            ScenarioCommand::Start { .. }
            | ScenarioCommand::Resume { .. }
            | ScenarioCommand::Drive { .. }
            | ScenarioCommand::Cancel { .. }
            | ScenarioCommand::Decide { .. }
            | ScenarioCommand::Prepare { .. }
            | ScenarioCommand::TemplatePin { .. }
            | ScenarioCommand::EvidenceSource { .. }
            | ScenarioCommand::ImplementationProof { .. }
            | ScenarioCommand::PerformanceProof { .. }
            | ScenarioCommand::CandidateSource { .. }
            | ScenarioCommand::ExperimentSource { .. }
            | ScenarioCommand::Output { .. }
            | ScenarioCommand::Show { .. }
            | ScenarioCommand::List { .. }
            | ScenarioCommand::DriverStatus { .. }
            | ScenarioCommand::DecisionPayload { .. } => true,
        },
        C::Ant { command } => match command {
            AntCommand::Validate { .. } => false,
            AntCommand::Backlog { command, .. } => {
                !matches!(command, crate::scenario::backlog::Command::Validate { .. })
            }
            AntCommand::Add { .. }
            | AntCommand::Enable { .. }
            | AntCommand::Pause { .. }
            | AntCommand::Disable { .. }
            | AntCommand::CancelActive { .. }
            | AntCommand::Tick { .. }
            | AntCommand::Scheduler {
                command:
                    SchedulerCommand::Run { .. }
                    | SchedulerCommand::Stop { .. }
                    | SchedulerCommand::Status { .. },
            }
            | AntCommand::Output { .. }
            | AntCommand::Show { .. }
            | AntCommand::List { .. } => true,
        },
        C::Onboard(args) => args.apply,
        C::Fleet(_) => true,
        C::Provider { command } => matches!(command, crate::cli::ProviderCommand::Doctor(_)),
        // `af lang` acquires the shared transition lock inside `lang::lifecycle` and
        // `lang::run_report` strictly AFTER CLI/authority validation and BEFORE opening or
        // creating any AFL Store so rejected inputs never create `$XDG_STATE_HOME/af`.
        C::Lang { .. } => false,
        C::SelfCmd { command } => matches!(command, SelfCommand::Optimize { .. }),
        // `af storage` coordinates per-entry inside `storage.rs` (exclusive for `Kind::Version`,
        // shared for Store sweeps) to avoid self-contention during version eviction.
        C::Storage { .. }
        | C::Auth(_)
        | C::Worker(_)
        | C::Infra(_)
        | C::Cluster(_)
        | C::Catalog { .. }
        | C::Telemetry { .. }
        | C::Config { .. }
        | C::Completions { .. }
        | C::Doctor(_)
        | C::Setup { .. }
        | C::Help { .. }
        | C::Schema { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_management::{
        Receipt, TARGET, VERSION, default_version, prune_versions, remove_version, set_default,
        version_binary, version_dir,
    };

    fn test_paths(root: &Path) -> Paths {
        Paths {
            versions: root.join("data/af/versions"),
            bin: root.join("bin/af"),
            state_file: root.join("state/af/self.toml"),
            cache_file: root.join("cache/af/self/latest.toml"),
        }
    }

    fn install_dummy(paths: &Paths, version: &str) {
        let dir = version_dir(paths, version);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = version_binary(paths, version);
        std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
        let receipt = Receipt {
            version: version.to_string(),
            target: TARGET.to_string(),
            source: "test".to_string(),
            asset: format!("af-{version}.tar.gz"),
            sha256: "0".repeat(64),
            verified_by: "sha256sums".to_string(),
            installed_at: "2026-12-29T00:00:00Z".to_string(),
            tag: None,
            channel: None,
            commit: None,
        };
        std::fs::write(
            dir.join("receipt.toml"),
            toml::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn shared_transition_lock_blocks_exclusive_transitions_remove_and_prune() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        install_dummy(&paths, "0.9.0");
        install_dummy(&paths, "0.9.1");
        set_default(&paths, "0.9.0").unwrap();

        let shared = try_lock_shared(&paths).unwrap().unwrap();
        assert!(try_lock_exclusive(&paths).unwrap().is_none());

        let update_err = acquire_exclusive(&paths, "update", Some("0.9.2"))
            .err()
            .expect("exclusive lock must refuse while shared admission is held");
        assert!(
            update_err.contains("machine transition lock")
                && update_err.contains("af self install 0.9.2"),
            "{update_err}"
        );

        let rm_err = remove_version(&paths, "0.9.1").unwrap_err();
        assert!(rm_err.contains("machine transition lock"), "{rm_err}");
        assert!(version_binary(&paths, "0.9.1").is_file());

        let prune_err = prune_versions(&paths, 0).unwrap_err();
        assert!(prune_err.contains("machine transition lock"), "{prune_err}");
        assert!(version_binary(&paths, "0.9.1").is_file());

        drop(shared);
        assert!(try_lock_exclusive(&paths).unwrap().is_some());
        remove_version(&paths, "0.9.1").unwrap();
        assert!(!version_dir(&paths, "0.9.1").exists());
    }

    #[test]
    fn exclusive_transition_blocks_delayed_admission_and_symlinked_lock_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        install_dummy(&paths, VERSION);
        install_dummy(&paths, "9.9.9");
        set_default(&paths, VERSION).unwrap();

        // Hold exclusive transition lock, start a Store-admission thread that blocks on shared
        // lock, switch default to `9.9.9` while holding the lock, then release.
        let exclusive = acquire_exclusive(&paths, "update", Some("9.9.9")).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread_root = root.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            let thread_paths = test_paths(&thread_root);
            started_tx.send(()).unwrap();
            let argv = vec!["af".to_string(), "task".to_string(), "start".to_string()];
            let guard = acquire_shared_admission_with_paths(&thread_paths, &argv);
            done_tx.send(guard.is_ok()).unwrap();
            guard.map(|_| ())
        });
        started_rx.recv().unwrap();
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(80))
                .is_err(),
            "admission must block while exclusive transition lock is held"
        );
        // Simulate activation inside exclusive lock.
        set_default(&paths, "9.9.9").unwrap();
        assert_eq!(default_version(&paths).as_deref(), Some("9.9.9"));
        drop(exclusive);

        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok(),
            "admission thread should unblock once exclusive transition lock drops"
        );
        assert!(handle.join().unwrap().is_ok());

        // Symlinked `transition.lock` fails closed on both exclusive and shared paths.
        let lock = lock_path(&paths);
        let target = root.path().join("decoy-lock");
        std::fs::write(&target, b"").unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        assert!(
            acquire_exclusive(&paths, "update", Some("9.9.9"))
                .err()
                .is_some_and(|error| error.contains("symlink"))
        );
        assert!(
            acquire_shared_admission_with_paths(&paths, &["af".into()])
                .err()
                .is_some_and(|error| error.contains("symlink"))
        );
    }

    #[test]
    fn managed_binary_refuses_admission_when_receipt_or_versions_removed_before_lock() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        install_dummy(&paths, VERSION);
        set_default(&paths, VERSION).unwrap();
        let managed_exe = version_binary(&paths, VERSION);
        let unpinned_repo = root.path().join("unpinned-repo");
        std::fs::create_dir_all(&unpinned_repo).unwrap();
        let argv = vec![
            "af".to_string(),
            "task".to_string(),
            "start".to_string(),
            "--repo".to_string(),
            unpinned_repo.display().to_string(),
        ];

        // Positive control: intact receipt + binary + matching default succeeds.
        assert!(acquire_shared_admission_for_exe(&paths, &argv, &managed_exe).is_ok());

        // Case 1: Receipt removed BEFORE lock acquisition (binary & transition.lock still exist)
        // MUST NOT treat the managed binary as unmanaged -> fails closed!
        let receipt_path = version_dir(&paths, VERSION).join("receipt.toml");
        let saved_receipt = std::fs::read(&receipt_path).unwrap();
        std::fs::remove_file(&receipt_path).unwrap();
        let missing_receipt_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("managed binary without receipt must fail closed");
        assert!(
            missing_receipt_err.contains("uninstalled or removed"),
            "{missing_receipt_err}"
        );
        std::fs::write(&receipt_path, &saved_receipt).unwrap();

        // Case 2: Linux `/proc/self/exe` `" (deleted)"` suffix fails closed even if receipt exists.
        let deleted_exe = PathBuf::from(format!("{} (deleted)", managed_exe.display()));
        let deleted_err = acquire_shared_admission_for_exe(&paths, &argv, &deleted_exe)
            .err()
            .expect("unlinked managed binary must fail closed");
        assert!(
            deleted_err.contains("uninstalled or removed"),
            "{deleted_err}"
        );

        // Case 3: Entire `versions/` AND `$XDG_STATE_HOME/af` removed by `uninstall --purge`
        // BEFORE lock acquisition -> refuses fail-closed AND does NOT recreate `state/af`!
        std::fs::remove_dir_all(&paths.versions).unwrap();
        std::fs::remove_dir_all(paths.state_file.parent().unwrap()).unwrap();
        let purged_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("purged managed binary must fail closed");
        assert!(purged_err.contains("uninstalled"), "{purged_err}");
        assert!(
            !paths.state_file.parent().unwrap().exists(),
            "refused purged binary must not recreate state/af"
        );
    }

    #[test]
    fn managed_binary_requires_valid_matching_default_symlink_across_all_admission_paths() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        install_dummy(&paths, VERSION);
        install_dummy(&paths, "9.9.9");
        let managed_exe = version_binary(&paths, VERSION);
        let unpinned_repo = root.path().join("unpinned-repo");
        std::fs::create_dir_all(&unpinned_repo).unwrap();
        let argv = vec![
            "af".to_string(),
            "task".to_string(),
            "start".to_string(),
            "--repo".to_string(),
            unpinned_repo.display().to_string(),
        ];

        // 1. Missing default symlink (`paths.bin` absent) MUST fail closed!
        let missing_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("missing bin/af must fail closed");
        assert!(missing_err.contains("no valid default"), "{missing_err}");
        assert!(
            try_acquire_shared_admission_for_exe(&paths, &argv, &managed_exe).is_err(),
            "non-blocking sweep admission must also reject missing default"
        );
        assert!(
            try_acquire_exclusive_for_storage_exe(&paths, &argv, &managed_exe).is_err(),
            "storage version eviction admission must also reject missing default"
        );

        // 2. Dangling default symlink MUST fail closed!
        std::fs::create_dir_all(paths.bin.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path().join("nonexistent/af"), &paths.bin).unwrap();
        let dangling_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("dangling bin/af must fail closed");
        assert!(dangling_err.contains("no valid default"), "{dangling_err}");

        // 3. Default symlink pointing outside `paths.versions` MUST fail closed!
        let outside = root.path().join("outside-af");
        std::fs::write(&outside, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::remove_file(&paths.bin).unwrap();
        std::os::unix::fs::symlink(&outside, &paths.bin).unwrap();
        let external_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("external bin/af target must fail closed");
        assert!(external_err.contains("no valid default"), "{external_err}");

        // 4. Non-symlink regular file at `paths.bin` MUST fail closed!
        std::fs::remove_file(&paths.bin).unwrap();
        std::fs::write(&paths.bin, b"#!/bin/sh\nexit 0\n").unwrap();
        let regular_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("non-symlink bin/af must fail closed");
        assert!(regular_err.contains("no valid default"), "{regular_err}");

        // 5. Default symlink pointing to a non-binary file (`receipt.toml`) inside
        //    `versions/<running>/` MUST fail closed!
        std::fs::remove_file(&paths.bin).unwrap();
        std::os::unix::fs::symlink(
            version_dir(&paths, VERSION).join("receipt.toml"),
            &paths.bin,
        )
        .unwrap();
        let wrong_file_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("default symlink to receipt.toml must fail closed");
        assert!(
            wrong_file_err.contains("does not point to the installed"),
            "{wrong_file_err}"
        );

        // 6. Default symlink pointing to a different version (`9.9.9`) MUST fail closed!
        set_default(&paths, "9.9.9").unwrap();
        let other_err = acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
            .err()
            .expect("superseded default must fail closed");
        assert!(other_err.contains("changed to af 9.9.9"), "{other_err}");

        // 7. Explicit authorization (`af onboard --af <running>`) succeeds even while default
        //    points elsewhere (so installing alongside / onboarding works), while intact receipt
        //    is still required.
        let onboard_argv = vec![
            "af".to_string(),
            "onboard".to_string(),
            "--af".to_string(),
            VERSION.to_string(),
        ];
        assert!(acquire_shared_admission_for_exe(&paths, &onboard_argv, &managed_exe).is_ok());

        // 8. Positive control: valid default symlink pointing to `versions/<VERSION>/af` passes!
        set_default(&paths, VERSION).unwrap();
        assert!(acquire_shared_admission_for_exe(&paths, &argv, &managed_exe).is_ok());
        assert!(
            try_acquire_shared_admission_for_exe(&paths, &argv, &managed_exe)
                .unwrap()
                .is_some()
        );
        assert!(
            try_acquire_exclusive_for_storage_exe(&paths, &argv, &managed_exe)
                .unwrap()
                .is_some()
        );

        // 9. Pinned `.af/af.lock` authorizes `VERSION` across a switched default ONLY when its
        //    recorded digest (if any) matches `receipt.sha256`!
        set_default(&paths, "9.9.9").unwrap();
        let pinned_repo = root.path().join("pinned-repo");
        std::fs::create_dir_all(pinned_repo.join(".git")).unwrap();
        std::fs::write(pinned_repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(pinned_repo.join(".af")).unwrap();
        let pinned_argv = vec![
            "af".to_string(),
            "task".to_string(),
            "start".to_string(),
            "--repo".to_string(),
            pinned_repo.display().to_string(),
        ];
        // Mismatched digest in `.af/af.lock` MUST NOT bypass default check.
        std::fs::write(
            pinned_repo.join(".af/af.lock"),
            format!(
                "version = 1\n\n[af]\nversion = \"{VERSION}\"\n\n[af.digests]\n\"{TARGET}\" = \"sha256:{}\"\n",
                "f".repeat(64)
            ),
        )
        .unwrap();
        assert!(
            acquire_shared_admission_for_exe(&paths, &pinned_argv, &managed_exe).is_err(),
            "mismatched pin digest must not authorize superseded binary"
        );
        // Matching digest (`"0".repeat(64)` from `install_dummy`) authorizes pinned dispatch.
        std::fs::write(
            pinned_repo.join(".af/af.lock"),
            format!(
                "version = 1\n\n[af]\nversion = \"{VERSION}\"\n\n[af.digests]\n\"{TARGET}\" = \"sha256:{}\"\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        assert!(
            acquire_shared_admission_for_exe(&paths, &pinned_argv, &managed_exe).is_ok(),
            "matching pin digest should authorize pinned binary even when default is 9.9.9"
        );
    }
}
