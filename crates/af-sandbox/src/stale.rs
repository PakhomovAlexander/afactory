//! Stale sandbox removal: the one place that knows how a sandbox directory and a check runtime
//! directory are named, and the sweep that removes the directories a dead process left behind.
//!
//! Every temporary sandbox and temporary template lives in a directory under the process's
//! temporary root named `af-sandbox-<pid>-<random>`, and every check's runtime directory (its
//! `HOME`, `TMPDIR`, `AF_CHECK_SCRATCH` and `XDG_CACHE_HOME`) in one named `af-check-<pid>-<random>`.
//! The Surveyor's Tree Digest spills its sorted manifest runs into one named
//! `af-tree-digest-<pid>-<random>` (`af_source_git::digest::SPILL_PREFIX`), which the sweep
//! treats the same way (ADR-0159 clause 9). The handle that owns the directory removes
//! it on drop, so a process that ends normally leaves nothing. A process that is killed, or
//! that aborts, never runs its drops: its trees stay in the temporary root forever, and a tree
//! that a Gate built into carries a whole `target/` directory. The pid in the name is what lets
//! a later process tell such a leftover from a sandbox another live process is using right now.
//!
//! The sweep is conservative. It touches only directories with this exact name shape; it keeps a
//! directory whenever a process with that pid exists (a recycled pid keeps a leftover until the
//! next sweep, which is the harmless direction); it keeps a directory the kernel preserved on
//! purpose, marked by [`PRESERVED`] beside the tree, because a container may still hold that
//! tree as a writable bind; and it removes a tree only through directory descriptors opened
//! without following links, so a child that outlived its killed `af` parent cannot redirect the
//! walk by swapping a directory for a symlink while it runs. The temporary root is the one
//! `std::env::temp_dir()` names for this process, so a sweep under a redirected `TMPDIR` sees
//! exactly the sandboxes created under that `TMPDIR`; a process whose operator moved its
//! sandboxes ([`set_sandbox_root`], `[storage] sandbox_root`) makes them there, and its sweep
//! looks there and in the temporary root. A check that outlived its killed parent
//! loses its tree here; it was orphaned already, and `af-process` ends a supervised group
//! with its leader on every path short of `SIGKILL`.

use std::path::{Path, PathBuf};
use std::time::Instant;

/// Where this process makes sandboxes and check runtime directories, once its operator chose a
/// root other than the temporary directory.
static SANDBOX_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Make every sandbox and check runtime directory of this process below `root`, an existing
/// directory, instead of the temporary directory: the volume the free-disk floor measures is
/// then the one they fill. The first root set holds for the rest of the process; a later one is
/// returned as the error.
pub fn set_sandbox_root(root: PathBuf) -> Result<(), PathBuf> {
    SANDBOX_ROOT.set(root)
}

/// The directory this process makes sandboxes and check runtime directories in: the root
/// [`set_sandbox_root`] chose, or the temporary directory.
pub fn sandbox_root() -> PathBuf {
    SANDBOX_ROOT
        .get()
        .cloned()
        .unwrap_or_else(std::env::temp_dir)
}

const PREFIX: &str = "af-sandbox-";
/// The name prefix of a check's runtime directory (see [`crate::CheckRuntime`]).
pub(crate) const CHECK_PREFIX: &str = "af-check-";

/// Standalone integration-test homes share check-runtime recovery. Their lease survives
/// the test parent through inherited descriptors and independently opened client leases.
#[doc(hidden)]
pub const TEST_HOME_TAG: &str = "test-home-";
#[doc(hidden)]
pub const TEST_HOME_LEASE: &str = ".test-home-lease";
#[cfg(unix)]
const TEST_HOME_REMOVAL_PREFIX: &str = ".af-test-home-removal-";

/// The name prefix of the directory a Tree Digest spills its manifest runs into.
const TREE_DIGEST_PREFIX: &str = af_source_git::digest::SPILL_PREFIX;

/// The name of an origin reader's private runtime below the per-account root.
const OBSERVATION_PREFIX: &str = "af-observation-";

/// The directory prefixes the crash sweep looks for directly below the temporary root.
const SWEPT: [&str; 3] = [PREFIX, CHECK_PREFIX, TREE_DIGEST_PREFIX];

/// The marker a provider writes beside a sandbox tree (never inside it, where a container bind
/// could see it) when it releases the handle without removing the directory on purpose. A
/// marked directory is an operator's to recover; no sweep touches it.
pub(crate) const PRESERVED: &str = "preserved";

/// Directories deeper than this are not walked; a sandbox tree is nowhere near it, and a bound
/// keeps a hostile tree from exhausting the stack.
pub(crate) const MAX_DEPTH: u32 = 128;

/// A fresh, private directory for one sandbox or template, named so a later sweep can
/// attribute it to this process.
pub(crate) fn tempdir() -> std::io::Result<tempfile::TempDir> {
    private_tempdir(&format!("{PREFIX}{}-", std::process::id()))
}

/// A fresh, private directory for one Worker Attempt or admission probe that needs a working
/// directory of its own: named like a sandbox, so the crash sweep attributes it to this process
/// and a harness that keys its history by working directory can be told it was af's.
pub fn attempt_directory() -> std::io::Result<tempfile::TempDir> {
    tempdir()
}

/// A fresh, private check runtime directory named `af-check-<pid>-<random>`.
pub(crate) fn check_tempdir() -> std::io::Result<tempfile::TempDir> {
    private_tempdir(&format!("{CHECK_PREFIX}{}-", std::process::id()))
}

fn private_tempdir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    private_tempdir_in(prefix, &sandbox_root())
}

/// The account's observation runtime root on the same volume as its other runtimes.
#[cfg(unix)]
pub fn observation_root(temporary: &Path) -> PathBuf {
    temporary.join(format!("af-observations-{}", nix::unistd::geteuid()))
}

/// A private runtime for the origin reader, with the same crash ownership as a check runtime.
pub fn observation_directory(root: &Path) -> std::io::Result<tempfile::TempDir> {
    private_tempdir_in(
        &format!("{OBSERVATION_PREFIX}{}-", std::process::id()),
        root,
    )
}

/// Sweep only abandoned observation runtimes, without inspecting Task or sandbox state.
#[cfg(unix)]
pub fn sweep_stale_observations_in(root: &Path) -> SweepReport {
    use std::os::unix::fs::MetadataExt;

    let mut report = SweepReport::default();
    if !std::fs::symlink_metadata(root).is_ok_and(|metadata| {
        metadata.is_dir()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0
    }) {
        return report;
    }
    let (removed, left) = crate::finish_abandoned_claims(root);
    report.removed += removed.len();
    report.failed += left.len();
    sweep_owned(root, &[OBSERVATION_PREFIX], None, &mut report);
    report
}

fn private_tempdir_in(prefix: &str, root: &Path) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(root)
}

/// Whether `name` is the name af gives a sandbox or a check runtime directory: either prefix,
/// a decimal pid and a non-empty random part.
pub fn is_af_directory_name(name: &str) -> bool {
    owner_pid(name).is_some()
}

/// Write the [`PRESERVED`] marker into a sandbox's own directory (the parent of its tree).
pub(crate) fn mark_preserved(sandbox_dir: &Path) -> std::io::Result<()> {
    std::fs::write(
        sandbox_dir.join(PRESERVED),
        b"container cleanup was not confirmed\n",
    )
}

/// The owning pid encoded in a sandbox directory name, or `None` for any other entry.
fn owner_pid(name: &str) -> Option<u32> {
    owner_pid_of(name, &[PREFIX, CHECK_PREFIX])
}

/// The owning pid encoded in a name that starts with one of `prefixes`: the prefix, a decimal
/// pid, `-` and a non-empty random part.
fn owner_pid_of(name: &str, prefixes: &[&str]) -> Option<u32> {
    let rest = prefixes
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))?;
    let (pid, random) = rest.split_once('-')?;
    if pid.is_empty() || random.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

#[cfg(unix)]
pub(crate) fn process_exists(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let Ok(pid) = i32::try_from(pid) else {
        return true;
    };
    // Signal 0 performs the permission and existence checks without delivering anything.
    // `EPERM` means the process exists under another user: keep its directory.
    !matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH))
}

#[cfg(not(unix))]
pub(crate) fn process_exists(_pid: u32) -> bool {
    true
}

/// What one sweep did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Directories removed because no process with their pid exists.
    pub removed: usize,
    /// Directories whose removal failed part-way; the next sweep retries them.
    pub failed: usize,
    /// Directories kept because their process is still running.
    pub live: usize,
    /// Directories kept because the kernel preserved them on purpose.
    pub preserved: usize,
}

/// Remove every sandbox, check runtime and Tree Digest spill directory under this process's
/// temporary root whose owning process no longer exists. Best-effort and silent: an unreadable
/// root or a failed removal is counted, never raised, because nothing a review does depends on
/// this housekeeping.
pub fn sweep_stale_sandboxes() -> SweepReport {
    let temporary = std::env::temp_dir();
    let root = sandbox_root();
    let mut report = sweep_stale_sandboxes_in(&root);
    // What a dead process made before its operator moved the sandboxes is still in the
    // temporary root.
    if root != temporary {
        let more = sweep_stale_sandboxes_in(&temporary);
        report.removed += more.removed;
        report.failed += more.failed;
        report.live += more.live;
        report.preserved += more.preserved;
    }
    report
}

/// [`sweep_stale_sandboxes`] against an explicit root, for tests and for operators pointing at
/// another process's `TMPDIR`.
pub fn sweep_stale_sandboxes_in(root: &Path) -> SweepReport {
    let mut report = SweepReport::default();
    // A runtime or sandbox removal a dead process left claimed is finished first (ADR-0144).
    #[cfg(unix)]
    {
        let (removed, left) = crate::finish_abandoned_claims(root);
        report.removed += removed.len();
        report.failed += left.len();
    }
    sweep_owned(root, &SWEPT, None, &mut report);
    #[cfg(unix)]
    {
        let observations = sweep_stale_observations_in(&observation_root(root));
        report.removed += observations.removed;
        report.failed += observations.failed;
        report.live += observations.live;
        report.preserved += observations.preserved;
    }
    report
}

/// Remove the Tree Digest spill directories (`af-tree-digest-<pid>-<random>`) under this
/// process's temporary root whose owning process no longer exists, under the rules of
/// [`sweep_stale_sandboxes`] and touching nothing else, so a refresh killed after a spill leaves
/// its runs only until the next refresh or the next sweep of review or Task work.
pub fn sweep_stale_tree_digests() -> SweepReport {
    sweep_stale_tree_digests_in(&std::env::temp_dir())
}

/// [`sweep_stale_tree_digests`] against an explicit root.
pub fn sweep_stale_tree_digests_in(root: &Path) -> SweepReport {
    let mut report = SweepReport::default();
    sweep_owned(root, &[TREE_DIGEST_PREFIX], None, &mut report);
    report
}

/// [`sweep_stale_tree_digests_in`] bounded by `deadline`: what every refresh of the Surveyor
/// runs first, before it decides whether to reuse a Survey. One listing of `root`, and no
/// removal begun once `deadline` passed, so the sweep outlasts it by at most the one removal
/// then running; a dead spill it did not reach is left, uncounted, for the next sweep.
pub fn sweep_stale_tree_digests_before(root: &Path, deadline: Instant) -> SweepReport {
    let mut report = SweepReport::default();
    sweep_owned(root, &[TREE_DIGEST_PREFIX], Some(deadline), &mut report);
    report
}

/// Remove every directory under `root` named with one of `prefixes`, a pid and a random part,
/// whose owning process no longer exists and that is not preserved, counting into `report`,
/// and none once `deadline` passed.
fn sweep_owned(
    root: &Path,
    prefixes: &[&str],
    deadline: Option<Instant>,
    report: &mut SweepReport,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let own_pid = std::process::id();
    for entry in entries.flatten() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return;
        }
        #[cfg(unix)]
        if prefixes.contains(&CHECK_PREFIX) && is_test_home_removal(&entry.file_name()) {
            record_removal(finish_test_home_removal(root, &entry.file_name()), report);
            continue;
        }
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| owner_pid_of(name, prefixes))
        else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let observation = entry
            .file_name()
            .to_string_lossy()
            .starts_with(OBSERVATION_PREFIX);
        #[cfg(unix)]
        if observation {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != nix::unistd::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
                continue;
            }
        }
        if pid == own_pid || process_exists(pid) {
            report.live += 1;
            continue;
        }
        if path.join(PRESERVED).exists() {
            report.preserved += 1;
            continue;
        }
        #[cfg(unix)]
        let test_home_lease = if is_test_home(&entry.file_name()) {
            match test_home_removal_lease(root, &entry.file_name(), &metadata) {
                Ok(Some(lease)) => Some(lease),
                // A published test home always has a marker. Leave ordinary homes alone.
                Ok(None) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report.live += 1;
                    continue;
                }
                Err(_) => {
                    report.failed += 1;
                    continue;
                }
            }
        } else {
            None
        };
        if !observation && crate::container::recover_worker_storage(&path).is_err() {
            // Keep the intent; an unconfirmed cleanup is preserved for the operator.
            report.failed += 1;
            continue;
        }
        #[cfg(unix)]
        if let Some(_lease) = test_home_lease {
            record_removal(
                remove_test_home(root, &entry.file_name(), &metadata),
                report,
            );
            continue;
        }
        if remove_listed(root, &entry.file_name(), &metadata) {
            report.removed += 1;
        } else {
            report.failed += 1;
        }
    }
}

#[cfg(unix)]
fn is_test_home_removal(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(TEST_HOME_REMOVAL_PREFIX))
        .is_some_and(|home| is_test_home(home.as_ref()))
}

#[cfg(unix)]
fn test_home_removal_name(home: &std::ffi::OsStr) -> String {
    format!("{TEST_HOME_REMOVAL_PREFIX}{}", home.to_string_lossy())
}

#[cfg(unix)]
fn record_removal(result: std::io::Result<bool>, report: &mut SweepReport) {
    use std::io::ErrorKind;

    match result {
        Ok(true) => report.removed += 1,
        Ok(false) => {}
        Err(error) if error.kind() == ErrorKind::WouldBlock => report.live += 1,
        Err(_) => report.failed += 1,
    }
}

#[cfg(unix)]
fn remove_test_home(
    root: &Path,
    name: &std::ffi::OsStr,
    listed: &std::fs::Metadata,
) -> std::io::Result<bool> {
    use nix::sys::stat::{FchmodatFlags, Mode, fchmodat};
    use rustix::fs::{RenameFlags, renameat_with};
    use std::fs::{File, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // Publish a separately locked removal directory before renaming HOME. The original
    // lease still excludes clients that saw its marker. Later clients can find this
    // directory even after the original marker is unlinked from the nested claim.
    let parent = crate::open_anchor(root)?;
    let staging = private_tempdir_in(&format!("{CHECK_PREFIX}{}-", std::process::id()), root)?;
    let staged_name = staging.path().file_name().unwrap();
    fchmodat(
        &parent,
        staged_name,
        Mode::S_IRWXU,
        FchmodatFlags::NoFollowSymlink,
    )?;
    let directory = crate::open_beneath(&parent, Path::new(staged_name))?;
    File::create_new(staging.path().join(TEST_HOME_LEASE))?
        .set_permissions(Permissions::from_mode(0o400))?;
    let identity = crate::Identity::of_descriptor(&directory)?;
    let lease = open_test_home_lease(&directory)?;
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let removal = test_home_removal_name(name);
    renameat_with(
        &parent,
        staged_name,
        &parent,
        removal.as_str(),
        RenameFlags::NOREPLACE,
    )?;
    let _ = staging.keep();

    let home_identity = crate::Identity {
        device: listed.dev(),
        inode: listed.ino(),
        born: None,
    };
    crate::removal::remove_tree_into(&parent, &directory, name, home_identity)?;
    crate::remove_tree_at(&parent, removal.as_ref(), Some(identity))?;
    Ok(true)
}

#[cfg(unix)]
fn finish_test_home_removal(root: &Path, name: &std::ffi::OsStr) -> std::io::Result<bool> {
    use std::io::ErrorKind;

    let parent = crate::open_anchor(root)?;
    let directory = match crate::open_beneath(&parent, Path::new(name)) {
        Ok(directory) => directory,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let lease = match open_test_home_lease(&directory) {
        Ok(lease) => lease,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let identity = crate::Identity::of_descriptor(&directory)?;
    let path = root.join(name);
    let (_, left) = crate::removal::finish_abandoned_claims_at(&path, &directory);
    if !left.is_empty() {
        return Err(std::io::Error::other(left.join("\n")));
    }
    // A partial claim owned by a process that is still alive stays protected. The marker
    // can be retired only when the directory holds nothing else.
    for entry in std::fs::read_dir(&path)? {
        if entry?.file_name() != TEST_HOME_LEASE {
            return Ok(false);
        }
    }
    crate::remove_tree_at(&parent, name, Some(identity))?;
    Ok(true)
}

#[cfg(unix)]
fn is_test_home(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .filter(|name| owner_pid_of(name, &[CHECK_PREFIX]).is_some())
        .and_then(|name| name.strip_prefix(CHECK_PREFIX)?.split_once('-'))
        .and_then(|(_, suffix)| suffix.strip_prefix(TEST_HOME_TAG))
        .is_some_and(|random| !random.is_empty())
}

/// Hold the lease of a marked standalone integration-test home, including through a HOME alias.
#[cfg(unix)]
#[doc(hidden)]
pub fn hold_test_home(home: &Path) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    if !home.is_absolute() {
        return Ok(None);
    }
    // Probe through HOME as supplied. Without evidence of a marker, ordinary startup
    // must work even when HOME cannot be read or has a test-home-shaped name.
    let marker_path = home.join(TEST_HOME_LEASE);
    let Ok(observed_marker) = crate::Identity::of(&marker_path) else {
        return if test_home_removal_exists(home) {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "test home cleanup is in progress",
            ))
        } else {
            Ok(None)
        };
    };
    let resolved = home.canonicalize()?;
    let Some(name) = resolved.file_name().filter(|name| is_test_home(name)) else {
        return if crate::Identity::of(&marker_path)? == observed_marker {
            Ok(None)
        } else {
            Err(std::io::Error::other(
                "test home changed during lease acquisition",
            ))
        };
    };
    let parent = crate::open_anchor(resolved.parent().unwrap())?;
    let directory = crate::open_beneath(&parent, Path::new(name))?;
    let lease = open_test_home_lease(&directory)?;
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockShared)?;
    // A sweep can finish between open and flock. Recheck the original spelling as well
    // so an alias must still reach the held directory and the marker we observed.
    let current = crate::open_anchor(home)?;
    if crate::Identity::of_descriptor(&directory)? != crate::Identity::of_descriptor(&current)?
        || crate::Identity::of_descriptor(&lease)? != observed_marker
        || crate::Identity::of(&marker_path)? != observed_marker
    {
        return Err(std::io::Error::other(
            "test home changed during lease acquisition",
        ));
    }
    // This read-only descriptor also protects exec of a pinned release and children
    // using the fixture. The lock lasts until the last descriptor is closed.
    fcntl(&lease, FcntlArg::F_SETFD(FdFlag::empty()))?;
    Ok(Some(lease))
}

#[cfg(unix)]
fn test_home_removal_exists(home: &Path) -> bool {
    // A dangling HOME alias cannot be canonicalized. Follow its final links explicitly;
    // path lookup still resolves links in the ancestor components.
    const MAX_SYMLINKS: usize = 40;
    let mut path: PathBuf = home.components().collect();
    for followed in 0..=MAX_SYMLINKS {
        if let Ok(target) = std::fs::read_link(&path) {
            // Inspect the endpoint after Linux's last permitted hop, but never follow a 41st.
            if followed == MAX_SYMLINKS {
                return false;
            }
            path = path.with_file_name(target).components().collect();
            continue;
        }
        return path
            .file_name()
            .filter(|name| is_test_home(name))
            .is_some_and(|name| {
                let sibling = test_home_removal_name(name);
                crate::open_anchor(path.parent().unwrap())
                    .and_then(|parent| crate::open_beneath(parent, Path::new(&sibling)))
                    .and_then(|directory| open_test_home_lease(&directory))
                    .is_ok()
            });
    }
    false
}

#[cfg(unix)]
fn open_test_home_lease(directory: &std::os::fd::OwnedFd) -> std::io::Result<std::os::fd::OwnedFd> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, SFlag, fstat};

    let uid = nix::unistd::geteuid().as_raw();
    let home = fstat(directory)?;
    if home.st_uid != uid || home.st_mode & 0o077 != 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    let lease = openat(
        directory,
        TEST_HOME_LEASE,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::empty(),
    )?;
    let marker = fstat(&lease)?;
    if SFlag::from_bits_truncate(marker.st_mode) != SFlag::S_IFREG
        || marker.st_uid != uid
        || marker.st_mode & 0o777 != 0o400
        || marker.st_nlink != 1
        || marker.st_size != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid test home lease marker",
        ));
    }
    Ok(lease)
}

#[cfg(unix)]
fn test_home_removal_lease(
    root: &Path,
    name: &std::ffi::OsStr,
    listed: &std::fs::Metadata,
) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    use nix::errno::Errno;
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use std::os::unix::fs::MetadataExt;

    let directory = crate::open_beneath(crate::open_anchor(root)?, Path::new(name))?;
    let identity = crate::Identity::of_descriptor(&directory)?;
    if identity.device != listed.dev() || identity.inode != listed.ino() {
        return Err(std::io::Error::other("test home changed before removal"));
    }
    match fstatat(&directory, TEST_HOME_LEASE, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(_) => {}
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let lease = open_test_home_lease(&directory)?;
    rustix::fs::flock(&lease, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    Ok(Some(lease))
}

/// Remove the directory a sweep listed, only while its name still holds that directory: the
/// identity the listing measured binds the claimed removal (ADR-0144).
#[cfg(unix)]
fn remove_listed(root: &Path, name: &std::ffi::OsStr, listed: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let identity = crate::Identity {
        device: listed.dev(),
        inode: listed.ino(),
        born: None,
    };
    crate::open_anchor(root)
        .and_then(|anchor| crate::remove_tree_at(&anchor, name, Some(identity)))
        .is_ok()
}

#[cfg(not(unix))]
fn remove_listed(root: &Path, name: &std::ffi::OsStr, _listed: &std::fs::Metadata) -> bool {
    remove_tree_nofollow(root, name)
}

/// Remove `<parent>/<name>` and everything below it without following a single link: every
/// directory is opened relative to its parent's descriptor with `O_NOFOLLOW`, made writable
/// through that descriptor (a read-only sandbox left its directories at 0o555), and emptied
/// with `unlinkat`. A name that turns into a symlink between the listing and the open is
/// unlinked as the link it now is. Returns whether the whole tree is gone.
#[cfg(unix)]
pub fn remove_tree_nofollow(parent: &Path, name: &std::ffi::OsStr) -> bool {
    use nix::dir::Dir;
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    use nix::unistd::{UnlinkatFlags, unlinkat};

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
    let Ok(parent) = Dir::open(parent, flags, Mode::empty()) else {
        return false;
    };
    let Ok(mut root) = Dir::openat(&parent, name, flags, Mode::empty()) else {
        return false;
    };
    if remove_children_nofollow(&mut root, 0).is_err() {
        return false;
    }
    drop(root);
    unlinkat(&parent, name, UnlinkatFlags::RemoveDir).is_ok()
}

#[cfg(unix)]
pub(crate) fn remove_children_nofollow(
    directory: &mut nix::dir::Dir,
    depth: u32,
) -> nix::Result<()> {
    use nix::dir::{Dir, Type};
    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use nix::sys::stat::{Mode, fchmod};
    use nix::unistd::{UnlinkatFlags, unlinkat};
    use std::ffi::CString;

    if depth > MAX_DEPTH {
        return Err(Errno::ELOOP);
    }
    // Owner read, write and search on the descriptor itself: unlinking an entry needs write on
    // its directory, and nothing a path lookup could be redirected to is touched.
    fchmod(&*directory, Mode::S_IRWXU)?;
    // List first, unlink after: a directory stream read while its entries vanish is undefined.
    let mut entries = Vec::new();
    for entry in directory.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        entries.push((CString::from(name), entry.file_type()));
    }
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
    for (name, kind) in entries {
        let name = name.as_c_str();
        if kind.is_some_and(|kind| kind != Type::Directory) {
            unlinkat(&*directory, name, UnlinkatFlags::NoRemoveDir)?;
            continue;
        }
        // A directory, or a filesystem that does not say: open it without following. `ENOTDIR`
        // and `ELOOP` mean the entry is not a directory after all (a symlink put in its place
        // included), so it is unlinked as what it is.
        match Dir::openat(&*directory, name, flags, Mode::empty()) {
            Ok(mut child) => {
                remove_children_nofollow(&mut child, depth + 1)?;
                drop(child);
                unlinkat(&*directory, name, UnlinkatFlags::RemoveDir)?;
            }
            Err(Errno::ENOTDIR | Errno::ELOOP) => {
                unlinkat(&*directory, name, UnlinkatFlags::NoRemoveDir)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn remove_tree_nofollow(parent: &Path, name: &std::ffi::OsStr) -> bool {
    std::fs::remove_dir_all(parent.join(name)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn test_home_lease_coordinates_startup_and_removal() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("af-check-2000000000-test-home-lease");
        let marker = home.join(TEST_HOME_LEASE);
        let ordinary = scratch
            .path()
            .join("af-check-2000000000-test-home-customer");
        std::fs::create_dir(&ordinary).unwrap();
        std::fs::set_permissions(&ordinary, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(hold_test_home(&ordinary).unwrap().is_none());
        assert_eq!(std::fs::read_dir(&ordinary).unwrap().count(), 0);
        assert_eq!(
            ordinary.metadata().unwrap().permissions().mode() & 0o777,
            0o555
        );

        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(hold_test_home(&home).unwrap().is_none());
        let incomplete = scratch.path().join("af-check-2000000000-pending");
        std::fs::create_dir(&incomplete).unwrap();
        std::fs::set_permissions(&incomplete, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(incomplete.join(TEST_HOME_LEASE), []).unwrap();
        symlink(&ordinary, &marker).unwrap();
        assert!(hold_test_home(&home).is_err());
        let report = sweep_stale_sandboxes_in(scratch.path());
        assert_eq!((report.removed, report.failed), (1, 1));
        assert!(!incomplete.exists());
        assert!(ordinary.is_dir());
        std::fs::remove_file(&marker).unwrap();
        std::fs::write(&marker, []).unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o400)).unwrap();

        let listed = home.metadata().unwrap();
        let alias = scratch.path().join("alias");
        symlink(&home, &alias).unwrap();
        let exclusive = test_home_removal_lease(scratch.path(), home.file_name().unwrap(), &listed)
            .unwrap()
            .unwrap();
        assert_eq!(
            hold_test_home(&alias).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(exclusive);
        let first = hold_test_home(&home).unwrap().unwrap();
        let second = hold_test_home(&alias).unwrap().unwrap();
        drop(first);
        let report = sweep_stale_sandboxes_in(scratch.path());
        assert_eq!((report.live, report.removed, report.failed), (1, 0, 0));
        drop(second);
        assert_eq!(sweep_stale_sandboxes_in(scratch.path()).removed, 1);
        assert!(hold_test_home(&home).unwrap().is_none());
        assert!(std::fs::symlink_metadata(&alias).unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&ordinary).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_test_home_removal_keeps_clients_out_until_the_sweep_finishes_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let scratch = tempfile::tempdir().unwrap();
        let home = scratch
            .path()
            .join("af-check-2000000000-test-home-abandoned");
        let alias = scratch.path().join("alias");
        symlink(&home, &alias).unwrap();
        let removal = scratch
            .path()
            .join(test_home_removal_name(home.file_name().unwrap()));
        std::fs::create_dir(&removal).unwrap();
        std::fs::set_permissions(&removal, std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = removal.join(TEST_HOME_LEASE);
        std::fs::write(&marker, []).unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("leftover"), b"partial removal").unwrap();
        let claim = removal.join(crate::removal::claim_name(
            2_000_000_000,
            crate::Identity::of(&home).unwrap(),
        ));
        std::fs::rename(&home, &claim).unwrap();

        assert!(hold_test_home(&home).is_err());
        assert!(hold_test_home(&alias).is_err());
        let report = sweep_stale_sandboxes_in(scratch.path());
        assert_eq!((report.removed, report.failed), (1, 0));
        assert!(!removal.exists());
        assert!(hold_test_home(&home).unwrap().is_none());
        assert!(hold_test_home(&alias).unwrap().is_none());
    }

    #[test]
    fn a_sandbox_directory_names_its_owner() {
        assert_eq!(owner_pid("af-sandbox-4242-Ab3xYz"), Some(4242));
        assert_eq!(owner_pid("af-sandbox-4242-"), None);
        assert_eq!(owner_pid("af-sandbox--Ab3xYz"), None);
        assert_eq!(owner_pid("af-sandbox-42x-Ab3xYz"), None);
        assert_eq!(owner_pid(".tmpAb3xYz"), None);
        assert_eq!(owner_pid("af-sandbox-99999999999-Ab3xYz"), None);
        assert_eq!(owner_pid("af-check-4242-Ab3xYz"), Some(4242));
        assert_eq!(owner_pid("af-check--Ab3xYz"), None);
        assert!(is_af_directory_name("af-check-17-x"));
        assert!(!is_af_directory_name("af-checks-17-x"));
    }

    #[test]
    fn a_fresh_check_runtime_is_attributed_to_this_process() {
        let dir = check_tempdir().unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(CHECK_PREFIX), "{name}");
        assert_eq!(owner_pid(name), Some(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn the_sweep_removes_a_dead_check_runtime_and_keeps_a_live_one() {
        let root = tempfile::tempdir().unwrap();
        let dead = root.path().join("af-check-2000000000-dead03");
        std::fs::create_dir_all(dead.join("home").join(".cache")).unwrap();
        std::fs::write(dead.join("scratch-file"), b"x").unwrap();
        let live = root
            .path()
            .join(format!("af-check-{}-live02", std::process::id()));
        std::fs::create_dir_all(live.join("tmp")).unwrap();

        let report = sweep_stale_sandboxes_in(root.path());

        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.live, 1, "{report:?}");
        assert!(!dead.exists());
        assert!(live.join("tmp").exists());
    }

    #[test]
    fn a_fresh_tempdir_is_attributed_to_this_process() {
        let dir = tempdir().unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(owner_pid(name), Some(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn the_sweep_removes_dead_owners_and_keeps_live_ones_and_strangers() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        // A pid no process has: above every platform's `pid_max`, still inside `pid_t`.
        let dead = root.path().join("af-sandbox-2000000000-dead01");
        std::fs::create_dir_all(dead.join("tree").join("src")).unwrap();
        std::fs::write(dead.join("tree").join("src").join("lib.rs"), b"fn x() {}").unwrap();
        std::fs::set_permissions(dead.join("tree"), std::fs::Permissions::from_mode(0o555))
            .unwrap();
        let live = root
            .path()
            .join(format!("af-sandbox-{}-live01", std::process::id()));
        std::fs::create_dir_all(live.join("tree")).unwrap();
        let stranger = root.path().join(".tmpStranger");
        std::fs::create_dir_all(stranger.join("tree")).unwrap();
        let file = root.path().join("af-sandbox-2000000000-notadir");
        std::fs::write(&file, b"").unwrap();

        let report = sweep_stale_sandboxes_in(root.path());

        assert_eq!(
            report,
            SweepReport {
                removed: 1,
                failed: 0,
                live: 1,
                preserved: 0,
            }
        );
        assert!(!dead.exists());
        assert!(live.exists());
        assert!(stranger.exists());
        assert!(file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_preserved_sandbox_of_a_dead_owner_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let kept = root.path().join("af-sandbox-2000000000-kept01");
        std::fs::create_dir_all(kept.join("tree")).unwrap();
        mark_preserved(&kept).unwrap();

        let report = sweep_stale_sandboxes_in(root.path());

        assert_eq!(
            report,
            SweepReport {
                removed: 0,
                failed: 0,
                live: 0,
                preserved: 1,
            }
        );
        assert!(kept.join("tree").exists());
        assert!(kept.join(PRESERVED).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_sweep_never_follows_a_link_out_of_a_dead_sandbox() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(outside.join("keep")).unwrap();
        std::fs::write(outside.join("keep").join("data"), b"precious").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();

        let dead = root.path().join("af-sandbox-2000000000-dead02");
        std::fs::create_dir_all(dead.join("tree")).unwrap();
        // A directory entry that is a link: the swap a surviving child could make mid-walk.
        symlink(&outside, dead.join("tree").join("escape")).unwrap();
        symlink(
            outside.join("keep").join("data"),
            dead.join("tree").join("file"),
        )
        .unwrap();

        let report = sweep_stale_sandboxes_in(root.path());

        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!dead.exists());
        assert!(outside.join("keep").join("data").exists());
        assert_eq!(
            std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555,
            "the link target's mode is untouched"
        );
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_tree_digests_spill_is_swept_and_a_live_or_preserved_one_is_kept() {
        let root = tempfile::tempdir().unwrap();
        // The runs a refresh killed after its spill left, and those of a refresh still running.
        let dead = root.path().join("af-tree-digest-2000000000-dead04");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("run-0"), b"runs").unwrap();
        let live = root
            .path()
            .join(format!("af-tree-digest-{}-live03", std::process::id()));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("run-0"), b"runs").unwrap();
        let kept = root.path().join("af-tree-digest-2000000000-kept02");
        std::fs::create_dir_all(&kept).unwrap();
        mark_preserved(&kept).unwrap();
        let sandbox = root.path().join("af-sandbox-2000000000-other1");
        std::fs::create_dir_all(&sandbox).unwrap();
        assert!(
            !is_af_directory_name("af-tree-digest-17-x"),
            "a spill is no Attempt's directory"
        );

        // The Surveyor's own sweep takes the dead spill alone.
        let report = sweep_stale_tree_digests_in(root.path());
        assert_eq!(
            report,
            SweepReport {
                removed: 1,
                failed: 0,
                live: 1,
                preserved: 1,
            }
        );
        assert!(!dead.exists());
        assert!(live.join("run-0").exists());
        assert!(kept.exists());
        assert!(sandbox.exists(), "a sandbox is not the Surveyor's to sweep");

        // The crash sweep of review and Task work takes a dead spill like a dead sandbox.
        std::fs::create_dir_all(&dead).unwrap();
        let report = sweep_stale_sandboxes_in(root.path());
        assert_eq!(report.removed, 2, "{report:?}");
        assert_eq!(report.live, 1, "{report:?}");
        assert!(!dead.exists() && !sandbox.exists());
        assert!(live.join("run-0").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_bounded_spill_sweep_removes_nothing_past_its_deadline() {
        let root = tempfile::tempdir().unwrap();
        let dead = root.path().join("af-tree-digest-2000000000-dead05");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join("run-0"), b"runs").unwrap();
        let live = root
            .path()
            .join(format!("af-tree-digest-{}-live05", std::process::id()));
        std::fs::create_dir_all(&live).unwrap();

        let passed = Instant::now();
        assert_eq!(
            sweep_stale_tree_digests_before(root.path(), passed),
            SweepReport::default()
        );
        assert!(dead.exists(), "a passed deadline begins no removal");

        let ahead = Instant::now() + std::time::Duration::from_secs(60);
        assert_eq!(
            sweep_stale_tree_digests_before(root.path(), ahead),
            SweepReport {
                removed: 1,
                failed: 0,
                live: 1,
                preserved: 0,
            }
        );
        assert!(!dead.exists());
        assert!(live.exists());
    }

    #[test]
    fn an_unreadable_root_sweeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("absent");
        assert_eq!(sweep_stale_sandboxes_in(&missing), SweepReport::default());
    }
}
