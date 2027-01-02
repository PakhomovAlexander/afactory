//! Read-only detection of unfinished work across configured AF Stores before binary mutations.
//!
//! Upgrades, channel switches, rollbacks away from active state, removals, and `--purge`
//! uninstalls must never destroy pending workflows or imply unsupported Store compatibility
//! (ADR-0145). This module inspects configured Task, Review, Scenario, and AFL Stores strictly
//! read-only: it never creates files, never writes `-wal`/`-shm` sidecars when absent, never
//! appends a `store_writers` release marker, never replays events written only by another
//! release, and never migrates or deletes any Store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use af_contracts::task::{TaskPhaseV1, TaskWaitingReasonV1};
use af_store::EventStore;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::config;
use crate::storage::registry::{self, StoreKind};

use super::{Paths, VERSION, running_version};

/// What kind of unfinished or incompatible state was found in a configured Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActiveWorkKind {
    Task,
    AflRun,
    ScenarioRun,
    StoreLock,
    UnreadableStore,
}

impl ActiveWorkKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::AflRun => "AFL run",
            Self::ScenarioRun => "scenario run",
            Self::StoreLock => "store lock",
            Self::UnreadableStore => "incompatible/unreadable store",
        }
    }
}

/// One unfinished workflow item, held lock, or unreadable Store found during a pre-mutation scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ActiveWorkItem {
    pub(crate) kind: ActiveWorkKind,
    pub(crate) store: PathBuf,
    pub(crate) id: String,
    pub(crate) state: String,
    pub(crate) pending_approval: bool,
    pub(crate) writer_release: Option<String>,
}

/// Machine-readable summary of all unfinished work detected across configured Stores.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct ActiveWorkReport {
    pub(crate) items: Vec<ActiveWorkItem>,
}

impl ActiveWorkReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn pending_approvals(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.pending_approval)
            .count()
    }

    pub(crate) fn has_live_lock(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.kind == ActiveWorkKind::StoreLock)
    }

    /// Items that would be stranded or endangered when switching the default to `target`.
    ///
    /// Items explicitly owned by `target` itself do not block moving TO `target` (for example,
    /// `af self rollback` returning to the prior release that wrote those Stores).
    pub(crate) fn blocking_for_target(&self, target: &str) -> Vec<&ActiveWorkItem> {
        self.items
            .iter()
            .filter(|item| {
                item.kind == ActiveWorkKind::StoreLock
                    || item.writer_release.as_deref() != Some(target)
            })
            .collect()
    }

    /// Items owned specifically by `version` (for protecting `version` during `remove`/`prune`
    /// and for confirming rollback restores `version`'s Stores).
    pub(crate) fn owned_by(&self, version: &str) -> Vec<&ActiveWorkItem> {
        self.items
            .iter()
            .filter(|item| item.writer_release.as_deref() == Some(version))
            .collect()
    }
}

/// Structured representation of the three safe upgrade choices for diagnostics and callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SafeChoice {
    pub(crate) id: &'static str,
    pub(crate) summary: String,
    pub(crate) command: String,
}

/// Structured preflight report for an upgrade or binary-switch request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UpgradePreflight {
    pub(crate) current_version: String,
    pub(crate) target_version: String,
    pub(crate) same_version_continuation: bool,
    pub(crate) blocked: bool,
    pub(crate) active_work: ActiveWorkReport,
    pub(crate) safe_choices: Vec<SafeChoice>,
}

/// What binary-switch operation is requesting a pre-mutation safety check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransitionKind {
    Update,
    Channel,
    Rollback,
    FirstDefault,
}

impl TransitionKind {
    fn verb(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Channel => "channel switch",
            Self::Rollback => "rollback",
            Self::FirstDefault => "default activation",
        }
    }
}

/// Maximum number of active-work lines printed directly before summarizing the remainder.
const MAX_SHOWN_ITEMS: usize = 10;

/// Whether `target` (a semver version OR a `nightly-YYYY.MM.DD` tag) represents the same release
/// as `version` (semver, including `<core>-nightly.<YYYYMMDD>`).
pub(crate) fn same_release_target(target: &str, version: &str) -> bool {
    if target == version {
        return true;
    }
    if let Some(tag_date) = super::nightly_tag_date(target)
        && let Ok(parsed) = semver::Version::parse(version)
        && super::nightly_version_date(&parsed) == Some(tag_date)
    {
        return true;
    }
    false
}

/// Build the three canonical safe choices for transitioning away from `from` toward `target`.
pub(crate) fn safe_choices(from: &str, target: &str) -> Vec<SafeChoice> {
    if let Some(tag_date) = super::nightly_tag_date(target) {
        return vec![
            SafeChoice {
                id: "finish_on_old",
                summary: format!(
                    "Finish unfinished work on af {from} first, then rerun this command."
                ),
                command: format!("AF_VERSION={from} af task list"),
            },
            SafeChoice {
                id: "install_alongside",
                summary: format!(
                    "Retain af {from} and its Store(s) untouched; record the nightly channel \
                     without changing the default yet, or install a specific nightly version \
                     alongside (`af self install <core>-nightly.{tag_date:08}`)."
                ),
                command: "af self channel nightly --no-update".to_string(),
            },
            SafeChoice {
                id: "fresh_state",
                summary: format!(
                    "Start {target} with fresh state (`--state <new-dir>` or a separate \
                     XDG_STATE_HOME); no implicit Store migration is performed, and `af self rollback` \
                     returns to af {from}."
                ),
                command: "af task list --state <new-dir>".to_string(),
            },
        ];
    }
    vec![
        SafeChoice {
            id: "finish_on_old",
            summary: format!("Finish unfinished work on af {from} first, then rerun this command."),
            command: format!("AF_VERSION={from} af task list"),
        },
        SafeChoice {
            id: "install_alongside",
            summary: format!(
                "Retain af {from} and its Store(s) untouched while installing af {target} alongside \
                 (run new work with `AF_VERSION={target} af ...`)."
            ),
            command: format!("af self install {target}"),
        },
        SafeChoice {
            id: "fresh_state",
            summary: format!(
                "Start af {target} with fresh state (`--state <new-dir>` or a separate \
                 XDG_STATE_HOME); no implicit Store migration is performed, and `af self rollback` \
                 returns to af {from}."
            ),
            command: format!("AF_VERSION={target} af task list --state <new-dir>"),
        },
    ]
}

/// Evaluate structured upgrade preflight for switching from `current` to `target`.
///
/// Always runs authoritative Store discovery across all configured Stores — even when `target`
/// equals `current` and `running_version()` — so same-version updates never bypass unfinished
/// work, held locks, foreign-writer Stores, or corrupt state. Only `TransitionKind::Rollback`
/// allows returning to the sole durable owning release of unfinished work; every other
/// transition fails closed whenever any blocking Store condition exists.
pub(crate) fn evaluate_preflight(
    paths: &Paths,
    current: &str,
    target: &str,
    kind: TransitionKind,
) -> UpgradePreflight {
    let same_version = kind != TransitionKind::FirstDefault
        && same_release_target(target, current)
        && same_release_target(target, running_version());
    let report = scan_active_work(paths);
    let blocked = match kind {
        TransitionKind::Rollback => !report.blocking_for_target(target).is_empty(),
        TransitionKind::Update | TransitionKind::Channel | TransitionKind::FirstDefault => {
            !report.is_empty()
        }
    };
    UpgradePreflight {
        current_version: current.to_string(),
        target_version: target.to_string(),
        same_version_continuation: same_version && !blocked,
        blocked,
        active_work: report,
        safe_choices: if blocked {
            safe_choices(current, target)
        } else {
            Vec::new()
        },
    }
}

/// Scan all configured Stores strictly read-only for unfinished work, held/unreadable locks,
/// corrupt/incompatible Stores, and foreign-writer Stores whose finished state cannot be proven
/// without opening them under a newer runtime. Never silently skips any discovered Store.
pub(crate) fn scan_active_work(paths: &Paths) -> ActiveWorkReport {
    let Some((state_home, af_state)) = state_roots_from_paths(paths) else {
        return ActiveWorkReport::default();
    };
    let mut report = ActiveWorkReport::default();
    let now_ms = unix_now_ms();
    let stores = discover_stores(&state_home, &af_state, &mut report.items);

    for store_dir in &stores.task_stores {
        inspect_task_store(store_dir, now_ms, &mut report.items);
    }
    for project_dir in &stores.project_stores {
        inspect_project_store(project_dir, &mut report.items);
    }
    for (scenario_dir, is_default_scenarios) in &stores.scenario_stores {
        inspect_scenario_store(scenario_dir, *is_default_scenarios, &mut report.items);
    }
    for afl_dir in &stores.afl_dirs {
        inspect_afl_dir(afl_dir, &mut report.items);
    }

    report.items.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.store.cmp(&right.store))
            .then_with(|| left.id.cmp(&right.id))
    });
    report
}

/// Derive `(state_home, af_state)` strictly from `paths.state_file` so both production runs
/// (`$XDG_STATE_HOME/af/self.toml`) and isolated `Paths` fixtures stay strictly inside their own
/// state root and never inspect any ambient host home.
fn state_roots_from_paths(paths: &Paths) -> Option<(PathBuf, PathBuf)> {
    let af_state = paths.state_file.parent()?.to_path_buf();
    let state_home = if af_state.file_name().is_some_and(|name| name == "af") {
        af_state
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| af_state.clone())
    } else {
        af_state.clone()
    };
    Some((state_home, af_state))
}

fn build_path(components: &[std::path::Component<'_>]) -> PathBuf {
    let mut out = PathBuf::new();
    for component in components {
        out.push(component.as_os_str());
    }
    out
}

/// Normalize a Store path lexically (eliminating trailing slashes, redundant separators,
/// `.` segments such as `/path/store-link/.`, and verified `dir/..` segments) while strictly
/// forbidding symbolic links at the Store target or along any `..` traversal.
///
/// Returns the normalized path so callers inspect the exact verified target via `symlink_metadata`
/// without following symlinks. `NotFound` is permitted only for the final absent/uninitialized
/// Store target, never for a traversed `..` segment. OS-level ancestor symlinks outside `..`
/// traversal (such as macOS `/var -> /private/var` or `/tmp -> /private/tmp`) are preserved so
/// legitimate Stores under platform temp/data roots remain valid.
pub(crate) fn validate_store_path_no_symlink(path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;

    if path.as_os_str().is_empty() {
        return Err("Store path is empty".to_string());
    }
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                stack.push(component);
            }
            Component::CurDir => {
                // Skip redundant `.` segments (including trailing `/.` and interior `/./`) so
                // `/path/store-link/.` and `/path/store-link/./` normalize to `/path/store-link`
                // before `symlink_metadata` inspects the target.
            }
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    let before_pop = build_path(&stack);
                    match std::fs::symlink_metadata(&before_pop) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            return Err(format!(
                                "Store path {} traverses symlink {}",
                                path.display(),
                                before_pop.display()
                            ));
                        }
                        Ok(meta) if !meta.is_dir() => {
                            return Err(format!(
                                "Store path {} traverses non-directory {}",
                                path.display(),
                                before_pop.display()
                            ));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            return Err(format!(
                                "cannot inspect traversed directory {} in Store path {}: {error}",
                                before_pop.display(),
                                path.display()
                            ));
                        }
                    }
                    stack.pop();
                    if matches!(stack.last(), Some(Component::Normal(_))) {
                        let after_pop = build_path(&stack);
                        match std::fs::symlink_metadata(&after_pop) {
                            Ok(meta) if meta.file_type().is_symlink() => {
                                return Err(format!(
                                    "Store path {} traverses symlink {}",
                                    path.display(),
                                    after_pop.display()
                                ));
                            }
                            Ok(meta) if !meta.is_dir() => {
                                return Err(format!(
                                    "Store path {} traverses non-directory {}",
                                    path.display(),
                                    after_pop.display()
                                ));
                            }
                            Ok(_) => {}
                            Err(error) => {
                                return Err(format!(
                                    "cannot inspect traversed directory {} in Store path {}: {error}",
                                    after_pop.display(),
                                    path.display()
                                ));
                            }
                        }
                    }
                }
                Some(Component::RootDir) => {
                    // POSIX `/..` remains `/`.
                }
                None
                | Some(Component::ParentDir)
                | Some(Component::Prefix(_))
                | Some(Component::CurDir) => {
                    stack.push(Component::ParentDir);
                }
            },
        }
    }
    if stack.is_empty() {
        stack.push(Component::CurDir);
    }
    let normalized = build_path(&stack);
    match std::fs::symlink_metadata(&normalized) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("Store path {} is a symlink", path.display()))
        }
        Ok(meta) if !meta.is_dir() => {
            Err(format!("Store path {} is not a directory", path.display()))
        }
        Ok(_) => Ok(normalized),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(normalized),
        Err(error) => Err(format!(
            "cannot inspect Store path {}: {error}",
            path.display()
        )),
    }
}

/// Reject any Store path whose original (uncanonicalized) named target — after normalizing
/// trailing slashes, `.`, and `..` segments without following symlinks — is a symbolic link, a
/// non-directory (when present), or cannot be inspected via `symlink_metadata`. `NotFound` is
/// permitted for absent/uninitialized Stores.
#[cfg(test)]
pub(crate) fn reject_symlink_store_path(path: &Path) -> Result<(), String> {
    validate_store_path_no_symlink(path).map(|_| ())
}

/// Inspect a single Task/Review Store strictly read-only to decide whether falling back to a newer
/// binary under an uninstalled older project pin would touch incompatible or unfinished state.
///
/// Permits fallback ONLY when the Store does not yet exist, is a brand-new empty Store with a
/// validated current EventStore layout (no recorded writers and no WAL frames before or after
/// reading), or has a **sole** durable writer matching `running_version()` (and `VERSION`) with a
/// validated current layout, an empty WAL, and zero unfinished Tasks. Mixed-release writers,
/// non-empty or invalid WALs, symlinks, non-regular files, unrecognized/unrelated SQLite tables,
/// and inspection errors all fail closed.
pub(crate) fn inspect_store_for_pin(store_dir: &Path, pinned_version: &str) -> Option<String> {
    inspect_store_for_pin_with_after_read(store_dir, pinned_version, || {})
}

fn inspect_task_store_header_for_pin_with_after_read(
    store_dir: &Path,
    after_header_read: impl FnOnce(),
) -> Result<bool, String> {
    let normalized = validate_store_path_no_symlink(store_dir)?;
    match std::fs::symlink_metadata(&normalized) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "Store {} could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(format!(
                "Store {} is a symlink or not a directory",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    match scan_standard_locks_in(&normalized) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            return Err(format!(
                "Store {} has an active lock ({lock_name})",
                store_dir.display()
            ));
        }
        LockScan::Unreadable(reason) => {
            return Err(format!(
                "Store {} lock check failed ({reason})",
                store_dir.display()
            ));
        }
    }
    let events_db = normalized.join("events.sqlite");
    match std::fs::symlink_metadata(&events_db) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match inspect_wal(&events_db) {
                WalState::AbsentOrEmpty => Ok(false),
                WalState::NonEmpty => Err(format!(
                    "Store {} has uncheckpointed WAL frames without events.sqlite",
                    store_dir.display()
                )),
                WalState::Unreadable(error) => Err(format!(
                    "Store {} WAL sidecar could not be verified ({error})",
                    store_dir.display()
                )),
            };
        }
        Err(error) => {
            return Err(format!(
                "Store {} could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            return Err(format!(
                "Store {} has a symlink or non-regular events.sqlite",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    let header =
        read_task_store_header_with_after_read(&events_db, after_header_read).map_err(|error| {
            format!(
                "Store {} could not be read safely ({error})",
                store_dir.display()
            )
        })?;
    match header.wal_state {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            let writer_note = if header.writers.is_empty() {
                String::new()
            } else {
                let distinct: BTreeSet<&str> = header.writers.iter().map(String::as_str).collect();
                let list = distinct
                    .into_iter()
                    .map(|w| format!("af {w}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" (was written by {list})")
            };
            return Err(format!(
                "Store {} has uncheckpointed WAL frames (events.sqlite-wal){writer_note}",
                store_dir.display()
            ));
        }
        WalState::Unreadable(error) => {
            return Err(format!(
                "Store {} WAL sidecar could not be verified ({error})",
                store_dir.display()
            ));
        }
    }
    if !header.has_events && header.writers.is_empty() {
        if let Err(layout_error) = header.current_layout {
            return Err(format!(
                "Store {} does not have a valid current Task Store layout ({layout_error})",
                store_dir.display()
            ));
        }
        return Ok(false);
    }
    let running = running_version();
    match sole_durable_writer(&header.writers, false) {
        Some(writer) if writer == running && writer == VERSION => {
            if let Err(layout_error) = header.current_layout {
                return Err(format!(
                    "Store {} does not have a valid current Task Store layout ({layout_error})",
                    store_dir.display()
                ));
            }
            Ok(true)
        }
        Some(writer) => Err(format!(
            "Store {} was written by af {writer} (this is af {running})",
            store_dir.display()
        )),
        None if header.writers.is_empty() => Err(format!(
            "Store {} was written by an older af release (no version marker; this is af {running})",
            store_dir.display()
        )),
        None => {
            let distinct: BTreeSet<&str> = header.writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "Store {} was written by multiple releases ({list}; unproven mixed-release ownership; this is af {running})",
                store_dir.display()
            ))
        }
    }
}

fn inspect_store_for_pin_with_after_read(
    store_dir: &Path,
    _pinned_version: &str,
    after_header_read: impl FnOnce(),
) -> Option<String> {
    let has_current_events =
        match inspect_task_store_header_for_pin_with_after_read(store_dir, after_header_read) {
            Ok(has_current_events) => has_current_events,
            Err(reason) => return Some(reason),
        };
    if !has_current_events {
        return None;
    }
    // Solely written by this release with a validated layout and empty WAL: check for unfinished Tasks.
    let mut items = Vec::new();
    inspect_task_store(store_dir, unix_now_ms(), &mut items);
    items.first().map(|item| {
        format!(
            "Store {} has unfinished {} `{}` ({})",
            store_dir.display(),
            item.kind.label(),
            item.id,
            item.state
        )
    })
}

/// Inspect every Task Store and Project Store scanned by `af storage` / `af storage prune`
/// (`stores.toml`, `$XDG_STATE_HOME/af/project/*`, and default Task/Review roots) strictly
/// immutably before allowing pinned-version fallback.
pub(crate) fn inspect_storage_stores_for_pin(pinned_version: &str) -> Option<String> {
    let state_home = match config::state_home() {
        Ok(dir) => dir,
        Err(error) => {
            return Some(format!(
                "could not safely determine XDG state directory ({error})"
            ));
        }
    };
    let af_state = state_home.join("af");
    let mut failures = Vec::new();
    let discovered = discover_stores(&state_home, &af_state, &mut failures);
    if let Some(failure) = failures
        .iter()
        .find(|item| !matches!(item.id.as_str(), "scenarios" | "runs" | "afl"))
    {
        return Some(format!(
            "Store discovery failed for {} ({})",
            failure.store.display(),
            failure.state
        ));
    }
    for project_dir in &discovered.project_stores {
        if let Some(reason) = inspect_project_store_header(project_dir, pinned_version) {
            return Some(reason);
        }
    }
    for task_dir in &discovered.task_stores {
        if let Err(reason) = inspect_task_store_header_for_pin_with_after_read(task_dir, || {}) {
            return Some(reason);
        }
    }
    None
}

/// Inspect a Project Store's lock, WAL, layout, and writer header strictly immutably before
/// reading its Workspace index during pinned-version fallback checks. Returns `Some(reason)` when
/// the Project Store is locked, unreadable, uncheckpointed, has an invalid layout or WAL sidecar,
/// has mixed-release writers, or is not solely owned by `running_version()`.
pub(crate) fn inspect_project_store_header(
    project_dir: &Path,
    _pinned_version: &str,
) -> Option<String> {
    inspect_project_store_header_with_after_read(project_dir, || {})
}

fn inspect_project_store_header_with_after_read(
    project_dir: &Path,
    after_header_read: impl FnOnce(),
) -> Option<String> {
    let normalized = match validate_store_path_no_symlink(project_dir) {
        Ok(normalized) => normalized,
        Err(reason) => return Some(format!("Project {reason}")),
    };
    match std::fs::symlink_metadata(&normalized) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "Project Store {} could not be inspected ({error})",
                project_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Some(format!(
                "Project Store {} is a symlink or not a directory",
                project_dir.display()
            ));
        }
        Ok(_) => {}
    }
    match scan_standard_locks_in(&normalized) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            return Some(format!(
                "Project Store {} has an active lock ({lock_name})",
                project_dir.display()
            ));
        }
        LockScan::Unreadable(reason) => {
            return Some(format!(
                "Project Store {} lock check failed ({reason})",
                project_dir.display()
            ));
        }
    }
    let events_db = normalized.join("events.sqlite");
    let meta = match std::fs::symlink_metadata(&events_db) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(format!(
                "Project Store {} is missing events.sqlite",
                project_dir.display()
            ));
        }
        Err(error) => {
            return Some(format!(
                "Project Store {} could not be inspected ({error})",
                project_dir.display()
            ));
        }
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Some(format!(
            "Project Store {} has non-regular events.sqlite",
            project_dir.display()
        ));
    }
    let header = match read_task_store_header_with_after_read(&events_db, after_header_read) {
        Ok(header) => header,
        Err(error) => {
            return Some(format!(
                "Project Store {} could not be read safely ({error})",
                project_dir.display()
            ));
        }
    };
    match header.wal_state {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            return Some(format!(
                "Project Store {} has uncheckpointed WAL frames (events.sqlite-wal)",
                project_dir.display()
            ));
        }
        WalState::Unreadable(error) => {
            return Some(format!(
                "Project Store {} WAL sidecar could not be verified ({error})",
                project_dir.display()
            ));
        }
    }
    if let Err(layout_error) = header.current_layout {
        return Some(format!(
            "Project Store {} does not have a valid current Store layout ({layout_error})",
            project_dir.display()
        ));
    }
    if !header.has_events && header.writers.is_empty() {
        return None;
    }
    let running = running_version();
    match sole_durable_writer(&header.writers, false) {
        Some(writer) if writer == running && writer == VERSION => None,
        Some(writer) => Some(format!(
            "Project Store {} was written by af {writer} (this is af {running})",
            project_dir.display()
        )),
        None if header.writers.is_empty() => Some(format!(
            "Project Store {} was written by an older af release (no version marker; this is af {running})",
            project_dir.display()
        )),
        None => {
            let distinct: BTreeSet<&str> = header.writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!(
                "Project Store {} was written by multiple releases ({list}; unproven mixed-release ownership; this is af {running})",
                project_dir.display()
            ))
        }
    }
}

/// Inspect a single Scenario Store strictly immutably for pinned-version fallback checks,
/// returning `Ok(None)` when the Store does not yet exist, `Ok(Some(world))` when it exists and
/// passes full canonical `af_scenario::store::World` validation with zero active runs, zero
/// held/unreadable locks, and an empty WAL, or `Err(reason)` when any check fails closed.
pub(crate) fn inspect_scenario_store_for_pin_world(
    store_dir: &Path,
    is_default_scenarios: bool,
) -> Result<Option<af_scenario::store::World>, String> {
    let normalized =
        validate_store_path_no_symlink(store_dir).map_err(|reason| format!("Scenario {reason}"))?;
    match std::fs::symlink_metadata(&normalized) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Scenario Store {} could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(format!(
                "Scenario Store {} is a symlink or not a directory",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    match scan_standard_locks_in(&normalized) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            return Err(format!(
                "Scenario Store {} has an active lock ({lock_name})",
                store_dir.display()
            ));
        }
        LockScan::Unreadable(reason) => {
            return Err(format!(
                "Scenario Store {} lock check failed ({reason})",
                store_dir.display()
            ));
        }
    }
    let runs_path = normalized.join("runs");
    match std::fs::symlink_metadata(&runs_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut items = Vec::new();
            inspect_uninitialized_scenario_dir(&normalized, &mut items);
            if let Some(item) = items.first() {
                return Err(format!(
                    "Scenario Store {} has {} `{}` ({})",
                    store_dir.display(),
                    item.kind.label(),
                    item.id,
                    item.state
                ));
            }
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "Scenario Store {} runs directory could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(format!(
                "Scenario Store {} runs path is a symlink or not a directory",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    let mut items = Vec::new();
    let world =
        inspect_scenario_store_returning_world(&normalized, is_default_scenarios, &mut items);
    if let Some(item) = items.first() {
        return Err(format!(
            "Scenario Store {} has {} `{}` ({})",
            store_dir.display(),
            item.kind.label(),
            item.id,
            item.state
        ));
    }
    Ok(world)
}

/// Inspect a single AFL state directory strictly immutably for pinned-version fallback checks.
pub(crate) fn inspect_afl_store_for_pin(afl_dir: &Path) -> Option<String> {
    let normalized = match validate_store_path_no_symlink(afl_dir) {
        Ok(normalized) => normalized,
        Err(reason) => return Some(format!("AFL {reason}")),
    };
    match std::fs::symlink_metadata(&normalized) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "AFL Store {} could not be inspected ({error})",
                afl_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Some(format!(
                "AFL Store {} is a symlink or not a directory",
                afl_dir.display()
            ));
        }
        Ok(_) => {}
    }
    let mut items = Vec::new();
    inspect_afl_dir(&normalized, &mut items);
    items.first().map(|item| {
        format!(
            "AFL Store {} has {} `{}` ({})",
            afl_dir.display(),
            item.kind.label(),
            item.id,
            item.state
        )
    })
}

/// Guard a default-version transition BEFORE downloading, installing, or mutating symlinks/config.
///
/// Always fails closed whenever blocking preflight conditions exist (unfinished work, held or
/// unreadable/symlinked locks, uncheckpointed WALs, corrupt Stores/journals, unreadable
/// registries/workspace indexes, or unproven Store ownership), regardless of whether stdin/stderr
/// are attached to an interactive terminal.
pub(crate) fn guard_transition(
    paths: &Paths,
    current: &str,
    target: &str,
    kind: TransitionKind,
) -> Result<(), String> {
    let preflight = evaluate_preflight(paths, current, target, kind);
    if !preflight.blocked {
        return Ok(());
    }
    let blocking: Vec<&ActiveWorkItem> = match kind {
        TransitionKind::Rollback => preflight.active_work.blocking_for_target(target),
        TransitionKind::Update | TransitionKind::Channel | TransitionKind::FirstDefault => {
            preflight.active_work.items.iter().collect()
        }
    };
    let summary = format_refusal(current, target, kind, &blocking);
    let tail = if kind == TransitionKind::FirstDefault {
        "nothing was changed; no default was activated and all Stores are untouched".to_string()
    } else {
        format!(
            "nothing was changed; af {current} remains the default and all Stores are untouched"
        )
    };
    Err(format!("{summary}\n{tail}"))
}

/// Format the refusal diagnostic listing active/unfinished items and all three safe choices.
pub(crate) fn format_refusal(
    from: &str,
    target: &str,
    kind: TransitionKind,
    items: &[&ActiveWorkItem],
) -> String {
    let pending = items.iter().filter(|item| item.pending_approval).count();
    let pending_note = if pending > 0 {
        format!(", {pending} pending approval(s)")
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "refusing {} from af {from} to af {target}: {} unfinished item(s) detected{pending_note}:",
        kind.verb(),
        items.len()
    )];
    for item in items.iter().take(MAX_SHOWN_ITEMS) {
        let writer = item
            .writer_release
            .as_deref()
            .map(|release| format!(" [writer: af {release}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  - {} `{}` ({}) in {}{writer}",
            item.kind.label(),
            item.id,
            item.state,
            item.store.display()
        ));
    }
    if items.len() > MAX_SHOWN_ITEMS {
        lines.push(format!(
            "  - ... and {} more unfinished item(s)",
            items.len() - MAX_SHOWN_ITEMS
        ));
    }
    lines.push(format!(
        "No implicit Store migration is performed, existing Stores are never deleted, and af {target} must not open Stores written by af {from}."
    ));
    lines.push("Safe choices:".to_string());
    for (index, choice) in safe_choices(from, target).iter().enumerate() {
        lines.push(format!(
            "  {}. {} ({})",
            index + 1,
            choice.summary,
            choice.command
        ));
    }
    lines.join("\n")
}

/// Format the refusal for `af self uninstall --purge` when unfinished work exists.
pub(crate) fn format_purge_refusal(report: &ActiveWorkReport) -> String {
    let pending = report.pending_approvals();
    let pending_note = if pending > 0 {
        format!(", {pending} pending approval(s)")
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "purge refused: {} unfinished item(s) exist in configured Stores{pending_note}; nothing was removed:",
        report.items.len()
    )];
    for item in report.items.iter().take(MAX_SHOWN_ITEMS) {
        lines.push(format!(
            "  - {} `{}` ({}) in {}",
            item.kind.label(),
            item.id,
            item.state,
            item.store.display()
        ));
    }
    if report.items.len() > MAX_SHOWN_ITEMS {
        lines.push(format!(
            "  - ... and {} more unfinished item(s)",
            report.items.len() - MAX_SHOWN_ITEMS
        ));
    }
    lines.push(
        "fix: finish or cancel unfinished work and resolve any unreadable or corrupt Stores first, then rerun `af self uninstall --purge` (or `af self uninstall` once idle to remove binaries while keeping config, state, and cache)"
            .to_string(),
    );
    lines.join("\n")
}

/// Format the refusal for `af self remove` and `af self prune` whenever any unfinished work,
/// pending state, active lock, foreign-writer state, or unreadable/corrupt Store exists.
pub(crate) fn format_release_removal_refusal(action: &str, report: &ActiveWorkReport) -> String {
    let pending = report.pending_approvals();
    let pending_note = if pending > 0 {
        format!(", {pending} pending approval(s)")
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "refusing to {action}: {} unfinished or blocking item(s) exist in configured Store(s){pending_note}; nothing was removed:",
        report.items.len()
    )];
    for item in report.items.iter().take(MAX_SHOWN_ITEMS) {
        let writer = item
            .writer_release
            .as_deref()
            .map(|release| format!(" [writer: af {release}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  - {} `{}` ({}) in {}{writer}",
            item.kind.label(),
            item.id,
            item.state,
            item.store.display()
        ));
    }
    if report.items.len() > MAX_SHOWN_ITEMS {
        lines.push(format!(
            "  - ... and {} more item(s)",
            report.items.len() - MAX_SHOWN_ITEMS
        ));
    }
    lines.push(
        "fix: inspect `af self status`, finish or cancel unfinished work, and resolve any foreign-writer or unreadable/corrupt Store(s) before removing or pruning installed releases"
            .to_string(),
    );
    lines.join("\n")
}

/// Format the refusal for `af self uninstall` (without `--purge`) when unfinished work, pending
/// state, foreign-writer Stores, or unreadable/corrupt Stores exist in configured Stores: removing
/// the `versions` directory would remove the runtime required to resume or resolve that state.
pub(crate) fn format_uninstall_refusal(report: &ActiveWorkReport) -> String {
    let pending = report.pending_approvals();
    let pending_note = if pending > 0 {
        format!(", {pending} pending approval(s)")
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "uninstall refused: {} unfinished or blocking item(s) exist in configured Stores{pending_note}; removing installed versions would remove the runtime needed to resume or resolve them; nothing was removed:",
        report.items.len()
    )];
    for item in report.items.iter().take(MAX_SHOWN_ITEMS) {
        let writer = item
            .writer_release
            .as_deref()
            .map(|release| format!(" [writer: af {release}]"))
            .unwrap_or_default();
        lines.push(format!(
            "  - {} `{}` ({}) in {}{writer}",
            item.kind.label(),
            item.id,
            item.state,
            item.store.display()
        ));
    }
    if report.items.len() > MAX_SHOWN_ITEMS {
        lines.push(format!(
            "  - ... and {} more item(s)",
            report.items.len() - MAX_SHOWN_ITEMS
        ));
    }
    lines.push(
        "fix: finish or cancel unfinished work and resolve any unreadable or corrupt Stores first, then run `af self uninstall` again"
            .to_string(),
    );
    lines.join("\n")
}

/// Format the concise `active work:` row printed by `af self status` when unfinished work exists.
pub(crate) fn format_status_line(report: &ActiveWorkReport) -> String {
    let mut tasks = 0usize;
    let mut afl_runs = 0usize;
    let mut scenario_runs = 0usize;
    let mut other = 0usize;
    for item in &report.items {
        match item.kind {
            ActiveWorkKind::Task => tasks += 1,
            ActiveWorkKind::AflRun => afl_runs += 1,
            ActiveWorkKind::ScenarioRun => scenario_runs += 1,
            ActiveWorkKind::StoreLock | ActiveWorkKind::UnreadableStore => other += 1,
        }
    }
    let mut parts = Vec::new();
    if tasks > 0 {
        parts.push(format!("{tasks} task(s)"));
    }
    if afl_runs > 0 {
        parts.push(format!("{afl_runs} AFL run(s)"));
    }
    if scenario_runs > 0 {
        parts.push(format!("{scenario_runs} scenario run(s)"));
    }
    if other > 0 {
        parts.push(format!("{other} locked/unreadable store(s)"));
    }
    let pending = report.pending_approvals();
    let pending_part = if pending > 0 {
        format!("; {pending} pending approval(s)")
    } else {
        String::new()
    };
    format!(
        "{} unfinished item(s) ({}{pending_part}) — finish on af {} or install a newer release alongside with `af self install <version>`",
        report.items.len(),
        parts.join(", "),
        running_version()
    )
}

// ------------------------------------------------------------------------------------------
// Store discovery (read-only, never following symlinks)

struct DiscoveredStores {
    task_stores: BTreeSet<PathBuf>,
    project_stores: BTreeSet<PathBuf>,
    /// Scenario Store root -> `true` when this is the dedicated default Scenario Store
    /// (`$XDG_STATE_HOME/af/scenarios`), `false` when discovered as a Store with a `runs/` dir.
    scenario_stores: BTreeMap<PathBuf, bool>,
    afl_dirs: BTreeSet<PathBuf>,
}

fn discover_stores(
    state_home: &Path,
    af_state: &Path,
    failures: &mut Vec<ActiveWorkItem>,
) -> DiscoveredStores {
    let mut task_stores = BTreeSet::new();
    let mut scenario_stores: BTreeMap<PathBuf, bool> = BTreeMap::new();
    let mut afl_dirs = BTreeSet::new();

    for root in [
        af_state.join("task/local"),
        af_state.join("review/campaigns"),
        af_state.join("review/local"),
    ] {
        match child_dirs(&root) {
            Ok(dirs) => {
                for dir in dirs {
                    task_stores.insert(config::canonical_root(&dir));
                }
            }
            Err(error) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: root,
                id: "store-discovery".to_string(),
                state: format!("cannot scan Store directory: {error}"),
                pending_approval: false,
                writer_release: None,
            }),
        }
    }

    // Project Stores may index Workspace Task Stores outside default roots via `workspaces.toml`.
    let project_root = af_state.join("project");
    let mut project_stores: BTreeSet<PathBuf> = match child_dirs(&project_root) {
        Ok(dirs) => dirs
            .into_iter()
            .map(|dir| config::canonical_root(&dir))
            .collect(),
        Err(error) => {
            failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_root,
                id: "store-discovery".to_string(),
                state: format!("cannot scan Project Store directory: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            BTreeSet::new()
        }
    };

    let stores_toml = af_state.join("stores.toml");
    let stores_toml_result = match std::fs::symlink_metadata(&stores_toml) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symlink {}", stores_toml.display()))
        }
        Ok(_) => registry::read(&stores_toml),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("{}: {error}", stores_toml.display())),
    };
    match stores_toml_result {
        Ok(registered) => {
            for entry in registered {
                match entry.kind {
                    StoreKind::Task | StoreKind::Review => {
                        match validate_store_path_no_symlink(&entry.path) {
                            Ok(normalized) => {
                                task_stores.insert(config::canonical_root(&normalized));
                            }
                            Err(reason) => failures.push(ActiveWorkItem {
                                kind: ActiveWorkKind::UnreadableStore,
                                store: entry.path,
                                id: "stores.toml".to_string(),
                                state: format!("registered {reason}"),
                                pending_approval: false,
                                writer_release: None,
                            }),
                        }
                    }
                    StoreKind::ReviewRoot => match child_dirs(&entry.path) {
                        Ok(dirs) => {
                            for dir in dirs {
                                task_stores.insert(config::canonical_root(&dir));
                            }
                        }
                        Err(error) => failures.push(ActiveWorkItem {
                            kind: ActiveWorkKind::UnreadableStore,
                            store: entry.path,
                            id: "store-discovery".to_string(),
                            state: format!("cannot scan registered review root: {error}"),
                            pending_approval: false,
                            writer_release: None,
                        }),
                    },
                    StoreKind::Project => match validate_store_path_no_symlink(&entry.path) {
                        Ok(normalized) => {
                            project_stores.insert(config::canonical_root(&normalized));
                        }
                        Err(reason) => failures.push(ActiveWorkItem {
                            kind: ActiveWorkKind::UnreadableStore,
                            store: entry.path,
                            id: "stores.toml".to_string(),
                            state: format!("registered Project {reason}"),
                            pending_approval: false,
                            writer_release: None,
                        }),
                    },
                }
            }
        }
        Err(error) => failures.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: stores_toml,
            id: "stores.toml".to_string(),
            state: format!("cannot discover registered Stores: {error}"),
            pending_approval: false,
            writer_release: None,
        }),
    }

    for project_dir in &project_stores {
        match workspace_states_of(project_dir) {
            Ok(states) => {
                for workspace_state in states {
                    match validate_store_path_no_symlink(&workspace_state) {
                        Ok(normalized) => {
                            task_stores.insert(config::canonical_root(&normalized));
                        }
                        Err(reason) => failures.push(ActiveWorkItem {
                            kind: ActiveWorkKind::UnreadableStore,
                            store: workspace_state,
                            id: "workspaces.toml".to_string(),
                            state: format!("Workspace Task {reason}"),
                            pending_approval: false,
                            writer_release: None,
                        }),
                    }
                }
            }
            Err(error) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.join("workspaces.toml"),
                id: "workspaces.toml".to_string(),
                state: format!("cannot discover Project Workspace Stores: {error}"),
                pending_approval: false,
                writer_release: None,
            }),
        }
    }

    // Default Scenario Store + any registered Store holding a `runs/` directory.
    // Fail closed on symlinks, non-directories, or metadata errors rather than skipping them.
    let default_scenarios_raw = af_state.join("scenarios");
    match std::fs::symlink_metadata(&default_scenarios_raw) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => failures.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: default_scenarios_raw,
            id: "scenarios".to_string(),
            state: format!("cannot inspect default Scenario Store: {error}"),
            pending_approval: false,
            writer_release: None,
        }),
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: default_scenarios_raw,
                id: "scenarios".to_string(),
                state: "corrupt Scenario Store: default Scenario Store path is a symlink or not a directory".to_string(),
                pending_approval: false,
                writer_release: None,
            });
        }
        Ok(_) => {
            let default_scenarios = config::canonical_root(&default_scenarios_raw);
            let runs_path = default_scenarios.join("runs");
            match std::fs::symlink_metadata(&runs_path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    scenario_stores.insert(default_scenarios, true);
                }
                Ok(_) => failures.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: runs_path,
                    id: "runs".to_string(),
                    state: "corrupt Scenario Store: runs directory is a symlink or not a directory"
                        .to_string(),
                    pending_approval: false,
                    writer_release: None,
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Only a genuinely empty `$XDG_STATE_HOME/af/scenarios` directory with no
                    // locks, no `events.sqlite`, no orphan `events.sqlite-wal`, and zero entries
                    // has never been initialized; any lock, orphan WAL, or residual entry fails
                    // closed so transitions and `uninstall --purge` refuse to destroy it.
                    inspect_uninitialized_scenario_dir(&default_scenarios, failures);
                }
                Err(error) => failures.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: runs_path,
                    id: "runs".to_string(),
                    state: format!("cannot inspect Scenario runtime directory: {error}"),
                    pending_approval: false,
                    writer_release: None,
                }),
            }
        }
    }
    for candidate in &task_stores {
        let runs_path = candidate.join("runs");
        match std::fs::symlink_metadata(&runs_path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                scenario_stores.entry(candidate.clone()).or_insert(false);
            }
            Ok(_) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: runs_path,
                id: "runs".to_string(),
                state: "corrupt Store: runs path is a symlink or not a directory".to_string(),
                pending_approval: false,
                writer_release: None,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: runs_path,
                id: "runs".to_string(),
                state: format!("cannot inspect Store runs directory: {error}"),
                pending_approval: false,
                writer_release: None,
            }),
        }
    }

    // Default AFL state dir (`$XDG_STATE_HOME/afl`) and secondary `$XDG_STATE_HOME/af/afl`
    // (inspected even before `runs.sqlite` exists so live `runs.sqlite-afl-subrun` / `*.lock`
    // locks are always detected).
    for candidate in [state_home.join("afl"), af_state.join("afl")] {
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                afl_dirs.insert(config::canonical_root(&candidate));
            }
            Ok(_) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: candidate,
                id: "afl".to_string(),
                state: "corrupt AFL state directory: path is a symlink or not a directory"
                    .to_string(),
                pending_approval: false,
                writer_release: None,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => failures.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: candidate,
                id: "afl".to_string(),
                state: format!("cannot inspect AFL state directory: {error}"),
                pending_approval: false,
                writer_release: None,
            }),
        }
    }

    DiscoveredStores {
        task_stores,
        project_stores,
        scenario_stores,
        afl_dirs,
    }
}

fn child_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let normalized = validate_store_path_no_symlink(root)?;
    match std::fs::symlink_metadata(&normalized) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!(
                "refusing symlink or non-directory {}",
                root.display()
            ));
        }
        Ok(_) => {}
    }
    let entries = match std::fs::read_dir(&normalized) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_symlink() {
            return Err(format!(
                "refusing symlink Store entry {}",
                entry.path().display()
            ));
        }
        if kind.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

/// Read and strictly validate a Project Store's `workspaces.toml` read-only (bounded 1 MiB,
/// refusing symlinks) to find Workspace Task Store paths.
///
/// Enforces `af_project`'s canonical `workspaces.toml` contract (`version = 1`,
/// `deny_unknown_fields`, absolute paths on every field) AND requires an explicit `workspaces`
/// array so a truncated `version = 1` file never silently clears discovered Workspace Stores.
/// Returns `Ok(Vec::new())` only when `workspaces.toml` is absent; any symlink, read, parse,
/// version, missing-field, or relative-path failure is surfaced so callers fail closed.
fn workspace_states_of(project_dir: &Path) -> Result<Vec<PathBuf>, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WorkspacesFile {
        version: u32,
        workspaces: Vec<af_project::WorkspacePaths>,
    }
    const EXPECTED_VERSION: u32 = 1;
    let path = project_dir.join("workspaces.toml");
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("refusing symlink {}", path.display()));
        }
        Ok(_) => {}
    }
    let text = config::read_authority(&path)?;
    let parsed: WorkspacesFile = toml::from_str(&text).map_err(|error| error.to_string())?;
    if parsed.version != EXPECTED_VERSION {
        return Err(format!(
            "version {} is not {EXPECTED_VERSION}",
            parsed.version
        ));
    }
    for entry in &parsed.workspaces {
        let relative = [Some(&entry.path), Some(&entry.state)]
            .into_iter()
            .chain([entry.bindings.as_ref(), entry.tasks.as_ref()])
            .flatten()
            .any(|p| !p.is_absolute());
        if relative {
            return Err(format!("Workspace {} names a relative path", entry.id));
        }
    }
    Ok(parsed
        .workspaces
        .into_iter()
        .map(|entry| entry.state)
        .collect())
}

// ------------------------------------------------------------------------------------------
// Strictly read-only SQLite helpers

/// Open an existing SQLite database strictly immutably (`?immutable=1`), guaranteeing zero
/// filesystem writes, zero OS locks, and zero `-wal`/`-shm` sidecar creation even when a
/// non-empty `-wal` file exists or the Store directory is read-only (`0500`).
fn open_sqlite_immutable(path: &Path) -> Result<Connection, String> {
    if !is_regular_file(path) {
        return Err(format!("{} is not a regular file", path.display()));
    }
    // Resolve ancestor symlinks (such as macOS `/var` -> `/private/var`) without following the
    // final component itself, which `is_regular_file` already verified is not a symlink.
    let resolved = match (
        path.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        path.file_name(),
    ) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    };
    let uri = immutable_uri(&resolved);
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|error| error.to_string())?;
    conn.pragma_update(None, "query_only", true)
        .map_err(|error| error.to_string())?;
    Ok(conn)
}

/// Fallible observation of `<db>-wal` without following symlinks.
///
/// Only `ErrorKind::NotFound` or a verified regular file of length 0 counts as `AbsentOrEmpty`.
/// Any symlink, non-regular file (directory, FIFO, socket, etc.), or metadata error returns
/// `Unreadable` so every inspection path fails closed with unknown ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalState {
    AbsentOrEmpty,
    NonEmpty,
    Unreadable(String),
}

pub(crate) fn inspect_wal(path: &Path) -> WalState {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal_path = PathBuf::from(wal);
    match std::fs::symlink_metadata(&wal_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => WalState::AbsentOrEmpty,
        Err(error) => WalState::Unreadable(format!(
            "cannot inspect WAL sidecar {}: {error}",
            wal_path.display()
        )),
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            WalState::Unreadable(format!(
                "WAL sidecar {} is a symlink or not a regular file",
                wal_path.display()
            ))
        }
        Ok(meta) if meta.len() == 0 => WalState::AbsentOrEmpty,
        Ok(_) => WalState::NonEmpty,
    }
}

fn combine_wal_states(before: WalState, after: WalState) -> WalState {
    match (before, after) {
        (WalState::Unreadable(err), _) | (_, WalState::Unreadable(err)) => {
            WalState::Unreadable(err)
        }
        (WalState::NonEmpty, _) | (_, WalState::NonEmpty) => WalState::NonEmpty,
        (WalState::AbsentOrEmpty, WalState::AbsentOrEmpty) => WalState::AbsentOrEmpty,
    }
}

fn immutable_uri(path: &Path) -> String {
    use std::fmt::Write as _;

    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(char::from(*byte));
            }
            other => {
                write!(&mut uri, "%{other:02X}").expect("writing to String cannot fail");
            }
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Result of probing a single advisory lock file without creating files or following symlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LockProbe {
    Free,
    Held,
    Unreadable(String),
}

/// Fallible probe of one lock file: only an absent file (`ENOENT`) or a regular file opened
/// without following symlinks whose non-blocking exclusive `flock` succeeds counts as `Free`.
/// Permission errors (`chmod 000`), symlinks, non-regular files, and unexpected `flock` errors
/// fail closed as `Unreadable`.
fn probe_lock_file(path: &Path) -> LockProbe {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockProbe::Free,
        Err(error) => {
            return LockProbe::Unreadable(format!(
                "cannot inspect lock file {}: {error}",
                path.display()
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return LockProbe::Unreadable(format!(
                "lock path {} is a symlink or not a regular file",
                path.display()
            ));
        }
        Ok(_) => {}
    }
    let fd = match nix::fcntl::open(
        path,
        nix::fcntl::OFlag::O_RDONLY | nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(nix::errno::Errno::ENOENT) => return LockProbe::Free,
        Err(errno) => {
            return LockProbe::Unreadable(format!(
                "cannot open lock file {} for probing ({errno})",
                path.display()
            ));
        }
    };
    let file = std::fs::File::from(fd);
    match nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock) {
        Ok(_guard) => LockProbe::Free,
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => LockProbe::Held,
        Err((_, errno)) => {
            LockProbe::Unreadable(format!("cannot probe flock on {}: {errno}", path.display()))
        }
    }
}

/// Result of scanning a Store directory for advisory lock files.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LockScan {
    None,
    Held(String),
    Unreadable(String),
}

fn scan_locks_in(dir: &Path, is_lock_name: impl Fn(&str, &Path) -> bool) -> LockScan {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return LockScan::None,
        Err(error) => {
            return LockScan::Unreadable(format!(
                "cannot read directory {} for lock files: {error}",
                dir.display()
            ));
        }
    };
    let mut unreadable: Option<String> = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                unreadable.get_or_insert_with(|| {
                    format!(
                        "cannot read directory entry in {} while checking locks: {error}",
                        dir.display()
                    )
                });
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_lock_name(&name, &path) {
            continue;
        }
        match probe_lock_file(&path) {
            LockProbe::Free => {}
            LockProbe::Held => return LockScan::Held(name),
            LockProbe::Unreadable(reason) => {
                unreadable.get_or_insert(reason);
            }
        }
    }
    match unreadable {
        Some(reason) => LockScan::Unreadable(reason),
        None => LockScan::None,
    }
}

fn is_standard_lock(_name: &str, path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "lock")
}

/// Scan `*.lock` files directly inside `dir`, failing closed on directory/entry/probe errors.
fn scan_standard_locks_in(dir: &Path) -> LockScan {
    scan_locks_in(dir, is_standard_lock)
}

/// Scan AFL lock files directly inside `dir` (`runs.sqlite-afl-subrun`, any `*-afl-subrun`, or
/// `*.lock`), failing closed on directory/entry/probe errors.
fn scan_afl_locks_in(dir: &Path) -> LockScan {
    scan_locks_in(dir, |name, path| {
        name.ends_with("-afl-subrun") || is_standard_lock(name, path)
    })
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ------------------------------------------------------------------------------------------
// Task / Review Store inspection (strictly read-only; never replays foreign-release schemas)

/// Canonical SQLite user tables belonging to the current `af-store` `EventStore` layout.
const KNOWN_EVENT_STORE_TABLES: &[&str] = &[
    "events",
    "attempt_wall",
    "attempt_wall_end",
    "store_writers",
    "wake_route_traversal_v1",
    "wake_traversal_v1",
    "wake_incarnation_v1",
    "wake_subscriptions_v1",
    "wake_outbox_v1",
    "wake_routes_v1",
    "wake_delivery_v1",
    "wake_closed_v1",
    "wake_session_fences_v1",
    "wake_session_stores_v1",
];

/// SQLite reserves every table name beginning with `sqlite_` (ASCII case-insensitive) for
/// internal tables (`sqlite_sequence`, `sqlite_stat1`, ...). Filter in Rust rather than SQL
/// `LIKE 'sqlite_%'`, where `_` is a single-character wildcard that would skip user tables such
/// as `sqliteXnotes`.
fn is_sqlite_internal_table(name: &str) -> bool {
    name.len() >= "sqlite_".len() && name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_")
}

struct TaskStoreHeader {
    writers: Vec<String>,
    has_events: bool,
    wal_state: WalState,
    current_layout: Result<(), String>,
}

/// Strictly immutable Task/Project Store header inspection with pre-read AND post-read WAL
/// verification and canonical layout validation.
///
/// Never treats a missing `events` table, missing `store_writers` table, or unrelated tables as a
/// validly empty Store, and never returns before rechecking `-wal` after querying SQLite.
fn read_task_store_header_with_after_read(
    events_db: &Path,
    after_read: impl FnOnce(),
) -> Result<TaskStoreHeader, String> {
    let pre_wal = inspect_wal(events_db);
    if let WalState::Unreadable(error) = pre_wal {
        return Err(error);
    }
    let conn = open_sqlite_immutable(events_db)?;
    let has_events_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'events')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_events_table {
        return Err(
            "corrupt or unrecognized events.sqlite: missing required `events` table".to_string(),
        );
    }
    let has_events: bool = conn
        .query_row("SELECT EXISTS(SELECT 1 FROM events)", [], |row| {
            row.get::<_, bool>(0)
        })
        .map_err(|error| error.to_string())?;

    let has_writers_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'store_writers')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let mut writers = Vec::new();
    if has_writers_table {
        let mut stmt = conn
            .prepare("SELECT af_version, record FROM store_writers ORDER BY rowid ASC")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                let version: String = row.get(0)?;
                let _record: String = row.get(1)?;
                Ok(version)
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let version = row.map_err(|error| error.to_string())?;
            if !af_contracts::store_writer::is_release(&version) {
                return Err(format!(
                    "corrupt store_writers entry: invalid release `{version}`"
                ));
            }
            writers.push(version);
        }
    }

    let unexpected_tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type IN ('table', 'view') ORDER BY name ASC",
            )
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        let mut extra = Vec::new();
        for row in rows {
            let name = row.map_err(|error| error.to_string())?;
            if !is_sqlite_internal_table(&name)
                && !KNOWN_EVENT_STORE_TABLES.contains(&name.as_str())
            {
                extra.push(name);
            }
        }
        extra
    };
    drop(conn);

    let current_layout = if !has_writers_table {
        Err("missing `store_writers` table".to_string())
    } else if !unexpected_tables.is_empty() {
        Err(format!(
            "unexpected table(s) in events.sqlite: {}",
            unexpected_tables.join(", ")
        ))
    } else {
        EventStore::open_immutable(events_db)
            .map(|_| ())
            .map_err(|error| error.to_string())
    };

    after_read();
    let post_wal = inspect_wal(events_db);
    let wal_state = combine_wal_states(pre_wal, post_wal);
    if let WalState::Unreadable(error) = wal_state {
        return Err(error);
    }

    Ok(TaskStoreHeader {
        writers,
        has_events,
        wal_state,
        current_layout,
    })
}

/// Return the unique durable owner of a Store only when checkpointed (no non-empty WAL) and
/// exactly one distinct release has ever written to it.
///
/// `store_writers` records each release once on its first append, not per-Task ownership. When
/// multiple distinct releases have written to the Store or an uncheckpointed WAL exists, per-item
/// ownership is unproven (`None`), so removal, pruning, and rollback conservatively protect all
/// installed releases.
fn sole_durable_writer(writers: &[String], wal_non_empty: bool) -> Option<String> {
    if wal_non_empty {
        return None;
    }
    let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
    if distinct.len() == 1 {
        distinct.into_iter().next().map(str::to_string)
    } else {
        None
    }
}

fn inspect_task_store(store_dir: &Path, now_ms: u64, out: &mut Vec<ActiveWorkItem>) {
    inspect_task_store_with_after_read(store_dir, now_ms, out, || {});
}

fn inspect_task_store_with_after_read(
    store_dir: &Path,
    now_ms: u64,
    out: &mut Vec<ActiveWorkItem>,
    after_header_read: impl FnOnce(),
) {
    let events_db = store_dir.join("events.sqlite");
    let header = match std::fs::symlink_metadata(&events_db) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Some(
            read_task_store_header_with_after_read(&events_db, after_header_read),
        ),
        Ok(_) => Some(Err(
            "events.sqlite is a symlink or not a regular file".to_string()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match inspect_wal(&events_db)
        {
            WalState::AbsentOrEmpty => None,
            WalState::NonEmpty => Some(Err(
                "dangling uncheckpointed WAL frames (events.sqlite-wal) without events.sqlite"
                    .to_string(),
            )),
            WalState::Unreadable(error) => Some(Err(error)),
        },
        Err(error) => Some(Err(format!("cannot inspect events.sqlite: {error}"))),
    };

    match scan_standard_locks_in(store_dir) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::StoreLock,
                store: store_dir.to_path_buf(),
                id: lock_name,
                state: "live Store lock held by a running process".to_string(),
                pending_approval: false,
                writer_release: None,
            });
        }
        LockScan::Unreadable(reason) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "store-lock".to_string(),
                state: format!("unreadable Store lock: {reason}"),
                pending_approval: false,
                writer_release: None,
            });
        }
    }

    let Some(header) = header else {
        return;
    };
    let header = match header {
        Ok(header) => header,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Store: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };

    // Never drop `?immutable=1` when `-wal` is non-empty (observed either before or after the
    // immutable header read); report the uncheckpointed WAL directly with zero `-shm` sidecar
    // creation and conservative unknown ownership (`writer_release: None`), because the WAL may
    // have been written by a release not yet checkpointed into `store_writers`.
    match header.wal_state {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            let distinct: BTreeSet<&str> = header.writers.iter().map(String::as_str).collect();
            let writer_note = if distinct.is_empty() {
                String::new()
            } else {
                let list = distinct
                    .into_iter()
                    .map(|w| format!("af {w}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" (checkpointed writer(s): {list})")
            };
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: format!(
                    "Store has uncheckpointed WAL frames (events.sqlite-wal){writer_note}; finish or checkpoint active work before changing versions"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Store WAL: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    if !header.has_events && header.writers.is_empty() {
        // An existing `events.sqlite` counts as empty ONLY when its canonical EventStore layout
        // (including `store_writers` and zero unexpected tables) validates cleanly and the
        // post-read WAL check above saw no WAL frames.
        if let Err(layout_error) = header.current_layout {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("invalid Task Store layout: {layout_error}"),
                pending_approval: false,
                writer_release: None,
            });
        }
        return;
    }

    let writers = header.writers;
    let unique_writer = sole_durable_writer(&writers, false);
    // Never open a foreign-writer or mixed-release Store for event replay (ADR-0145): require
    // SOLE current-release ownership (`VERSION`) before replaying. A sole foreign writer is
    // reported with its proven owner (so only `af self rollback` to that owner may proceed);
    // unversioned older Stores and mixed `[VERSION, foreign]` Stores fail closed with unknown
    // ownership (`writer_release: None`) so even rollback cannot bypass them.
    match unique_writer.as_deref() {
        Some(writer) if writer == VERSION => {}
        Some(writer) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "foreign-store".to_string(),
                state: format!(
                    "Store written by af {writer} (not opened by af {VERSION}; finish under af {writer} or retain untouched)"
                ),
                pending_approval: false,
                writer_release: Some(writer.to_string()),
            });
            return;
        }
        None if writers.is_empty() => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "foreign-store".to_string(),
                state: format!(
                    "Store written by an older af release (no version marker; not opened by af {VERSION})"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        None => {
            let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "foreign-store".to_string(),
                state: format!(
                    "Store written by multiple releases ({list}; not opened by af {VERSION}; unproven mixed-release ownership)"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    // Open unconditionally via `EventStore::open_immutable` (`?immutable=1` only — never falls
    // back to a `-shm`-creating WAL reader even if a writer appends to `-wal` concurrently).
    if let Err(layout_error) = header.current_layout {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "events.sqlite".to_string(),
            state: format!("Store cannot be read by af {VERSION}: {layout_error}"),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }
    let store = match EventStore::open_immutable(&events_db) {
        Ok(store) => store,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("Store cannot be read by af {VERSION}: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    match store.unknown_event_type() {
        Ok(Some(kind)) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "foreign-store".to_string(),
                state: format!(
                    "Store contains event type `{kind}` from another release (no implicit migration)"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        Ok(None) => {}
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("Store cannot be inspected by af {VERSION}: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    let cas_dir = store_dir.join("cas");
    let cas = match crate::providers::open_existing_task_cas(&cas_dir) {
        Ok(cas) => cas,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "cas".to_string(),
                state: format!("Store CAS cannot be opened read-only: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let tasks = match store.map_tasks(&cas, |task| {
        let lease_held = task.lease_held_at(now_ms);
        (task.task_id, task.phase, lease_held)
    }) {
        Ok(tasks) => tasks,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "tasks".to_string(),
                state: format!("Store replay refused by af {VERSION}: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    // Fail closed if a concurrent writer produced WAL frames or an invalid WAL sidecar appeared
    // while our immutable read ran.
    match inspect_wal(&events_db) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "Store gained uncheckpointed WAL frames (events.sqlite-wal) during inspection; finish or checkpoint active work before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Store WAL during inspection: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }
    let writer_label = unique_writer;
    for (task_id, phase, lease_held) in tasks {
        match phase {
            TaskPhaseV1::Submitted {} => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::Task,
                store: store_dir.to_path_buf(),
                id: task_id,
                state: "submitted".to_string(),
                pending_approval: false,
                writer_release: writer_label.clone(),
            }),
            TaskPhaseV1::Ready {} => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::Task,
                store: store_dir.to_path_buf(),
                id: task_id,
                state: "ready".to_string(),
                pending_approval: false,
                writer_release: writer_label.clone(),
            }),
            TaskPhaseV1::Running {} => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::Task,
                store: store_dir.to_path_buf(),
                id: task_id,
                state: "running".to_string(),
                pending_approval: false,
                writer_release: writer_label.clone(),
            }),
            TaskPhaseV1::Waiting { reason } => {
                let (state, pending_approval) = match reason {
                    TaskWaitingReasonV1::NeedsPlanReview => ("waiting (plan approval)", true),
                    TaskWaitingReasonV1::NeedsHuman => ("waiting (human approval)", true),
                    TaskWaitingReasonV1::NeedsInput => ("waiting (input)", false),
                    TaskWaitingReasonV1::NeedsResources => ("waiting (resources)", false),
                };
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::Task,
                    store: store_dir.to_path_buf(),
                    id: task_id,
                    state: state.to_string(),
                    pending_approval,
                    writer_release: writer_label.clone(),
                });
            }
            TaskPhaseV1::Finished { .. } if lease_held => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::Task,
                store: store_dir.to_path_buf(),
                id: task_id,
                state: "finishing (live writer lease)".to_string(),
                pending_approval: false,
                writer_release: writer_label.clone(),
            }),
            TaskPhaseV1::Finished { .. } => {}
        }
    }
}

// ------------------------------------------------------------------------------------------
// Project Store inspection (strictly immutable; probes locks, WAL, layout, log, pending dirs)

/// Inspect a Project Store's pending-operation directory (`removals/` or `pending-surveys/`)
/// strictly read-only without following symlinks. Absent or empty directories produce no items;
/// symlinks, non-directories, read errors, or any unfinished record emit blocking items.
fn inspect_project_pending_dir(
    project_dir: &Path,
    subdir_name: &str,
    item_id: &str,
    label: &str,
    writer_release: Option<String>,
    out: &mut Vec<ActiveWorkItem>,
) {
    let dir = project_dir.join(subdir_name);
    match std::fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: item_id.to_string(),
                state: format!("cannot inspect Project Store {subdir_name}/: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: item_id.to_string(),
                state: format!(
                    "corrupt Project Store: {subdir_name} is a symlink or not a directory"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        Ok(_) => {}
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: item_id.to_string(),
                state: format!("cannot read Project Store {subdir_name}/: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let mut pending_count = 0usize;
    for entry in entries {
        match entry {
            Ok(_) => pending_count += 1,
            Err(error) => {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: project_dir.to_path_buf(),
                    id: item_id.to_string(),
                    state: format!("cannot read Project Store {subdir_name}/ entry: {error}"),
                    pending_approval: false,
                    writer_release: None,
                });
                return;
            }
        }
    }
    if pending_count > 0 {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: project_dir.to_path_buf(),
            id: item_id.to_string(),
            state: format!("unfinished {label} ({pending_count} entry(s) in {subdir_name}/)"),
            pending_approval: false,
            writer_release,
        });
    }
}

/// Inspect a discovered Project Store strictly read-only/immutably across its lock files
/// (`project.lock` / `*.lock`), SQLite header & WAL (`events.sqlite` / `events.sqlite-wal`),
/// canonical EventStore + `af_project::Log` replay, and pending-operation directories
/// (`removals/`, `pending-surveys/`).
fn inspect_project_store(project_dir: &Path, out: &mut Vec<ActiveWorkItem>) {
    match std::fs::symlink_metadata(project_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "project-store".to_string(),
                state: format!("cannot inspect Project Store directory: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "project-store".to_string(),
                state: "corrupt Project Store: path is a symlink or not a directory".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        Ok(_) => {}
    }

    match scan_standard_locks_in(project_dir) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::StoreLock,
                store: project_dir.to_path_buf(),
                id: lock_name,
                state: "live Project Store lock held by a running process".to_string(),
                pending_approval: false,
                writer_release: None,
            });
        }
        LockScan::Unreadable(reason) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "project-lock".to_string(),
                state: format!("unreadable Project Store lock: {reason}"),
                pending_approval: false,
                writer_release: None,
            });
        }
    }

    let events_db = project_dir.join("events.sqlite");
    let header = match std::fs::symlink_metadata(&events_db) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            read_task_store_header_with_after_read(&events_db, || {})
        }
        Ok(_) => Err("events.sqlite is a symlink or not a regular file".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match inspect_wal(&events_db)
        {
            WalState::AbsentOrEmpty => {
                Err("incomplete Project Store: missing events.sqlite".into())
            }
            WalState::NonEmpty => Err(
                "dangling uncheckpointed WAL frames (events.sqlite-wal) without events.sqlite"
                    .to_string(),
            ),
            WalState::Unreadable(error) => Err(error),
        },
        Err(error) => Err(format!(
            "cannot inspect Project Store events.sqlite: {error}"
        )),
    };

    let header = match header {
        Ok(header) => header,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Project Store: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };

    match header.wal_state {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            let distinct: BTreeSet<&str> = header.writers.iter().map(String::as_str).collect();
            let writer_note = if distinct.is_empty() {
                String::new()
            } else {
                let list = distinct
                    .into_iter()
                    .map(|w| format!("af {w}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" (checkpointed writer(s): {list})")
            };
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: format!(
                    "Project Store has uncheckpointed WAL frames (events.sqlite-wal){writer_note}; finish or checkpoint active work before changing versions"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Project Store WAL: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    if !header.has_events && header.writers.is_empty() {
        if let Err(layout_error) = header.current_layout {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("invalid Project Store layout: {layout_error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        inspect_project_pending_dir(
            project_dir,
            "removals",
            "pending-removal",
            "Project Workspace removal",
            None,
            out,
        );
        inspect_project_pending_dir(
            project_dir,
            af_project::survey::pending::DIRECTORY,
            "pending-survey",
            "Project Survey publication",
            None,
            out,
        );
        return;
    }

    let writers = header.writers;
    let unique_writer = sole_durable_writer(&writers, false);
    // Require SOLE current-release ownership (`VERSION`) before replaying a Project Store:
    // sole foreign writers report their proven owner; unversioned and mixed `[VERSION, foreign]`
    // Project Stores fail closed before replay with unknown ownership (`writer_release: None`).
    match unique_writer.as_deref() {
        Some(writer) if writer == VERSION => {}
        Some(writer) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "foreign-project-store".to_string(),
                state: format!(
                    "Project Store written by af {writer} (not opened by af {VERSION}; finish under af {writer} or retain untouched)"
                ),
                pending_approval: false,
                writer_release: Some(writer.to_string()),
            });
            inspect_project_pending_dir(
                project_dir,
                "removals",
                "pending-removal",
                "Project Workspace removal",
                Some(writer.to_string()),
                out,
            );
            inspect_project_pending_dir(
                project_dir,
                af_project::survey::pending::DIRECTORY,
                "pending-survey",
                "Project Survey publication",
                Some(writer.to_string()),
                out,
            );
            return;
        }
        None if writers.is_empty() => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "foreign-project-store".to_string(),
                state: format!(
                    "Project Store written by an older af release (no version marker; not opened by af {VERSION})"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        None => {
            let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "foreign-project-store".to_string(),
                state: format!(
                    "Project Store written by multiple releases ({list}; not opened by af {VERSION}; unproven mixed-release ownership)"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    if let Err(layout_error) = header.current_layout {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: project_dir.to_path_buf(),
            id: "events.sqlite".to_string(),
            state: format!("invalid Project Store layout: {layout_error}"),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }

    // Validate canonical EventStore & Project log strictly immutably (`?immutable=1` only —
    // never creating `-shm`), then verify `-wal` remained absent/empty after the read.
    let store = match EventStore::open_immutable(&events_db) {
        Ok(store) => store,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("corrupt Project Store: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let run_ids: Vec<String> = match open_sqlite_immutable(&events_db).and_then(|conn| {
        let mut stmt = conn
            .prepare("SELECT DISTINCT run_id FROM events ORDER BY run_id ASC")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|error| error.to_string())?);
        }
        Ok(ids)
    }) {
        Ok(ids) => ids,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("corrupt Project Store events index: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    for run_id in &run_ids {
        match store.replay(run_id) {
            Ok(events) => {
                if run_id == "project"
                    && let Err(error) = af_project::Log::fold(&events)
                {
                    out.push(ActiveWorkItem {
                        kind: ActiveWorkKind::UnreadableStore,
                        store: project_dir.to_path_buf(),
                        id: "events.sqlite".to_string(),
                        state: format!("corrupt Project Store log: {error}"),
                        pending_approval: false,
                        writer_release: None,
                    });
                    return;
                }
            }
            Err(error) => {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: project_dir.to_path_buf(),
                    id: "events.sqlite".to_string(),
                    state: format!("corrupt Project Store stream `{run_id}`: {error}"),
                    pending_approval: false,
                    writer_release: None,
                });
                return;
            }
        }
    }
    drop(store);

    match inspect_wal(&events_db) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "Project Store gained uncheckpointed WAL frames (events.sqlite-wal) during inspection; finish or checkpoint active work before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: project_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Project Store WAL during inspection: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }

    inspect_project_pending_dir(
        project_dir,
        "removals",
        "pending-removal",
        "Project Workspace removal",
        unique_writer.clone(),
        out,
    );
    inspect_project_pending_dir(
        project_dir,
        af_project::survey::pending::DIRECTORY,
        "pending-survey",
        "Project Survey publication",
        unique_writer,
        out,
    );
}

// ------------------------------------------------------------------------------------------
// AFL (`af lang`) Store inspection (strictly immutable; probes live execution locks)

const AFL_TERMINAL_FRAME: &str = "fk1:$cli_terminal";
const AFL_LOCAL_SUBRUN_AUTHORITY: &str = "afl.local.subrun";

fn inspect_afl_dir(afl_dir: &Path, out: &mut Vec<ActiveWorkItem>) {
    match scan_afl_locks_in(afl_dir) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::StoreLock,
                store: afl_dir.to_path_buf(),
                id: lock_name,
                state: "live AFL execution lock held by a running process".to_string(),
                pending_approval: false,
                writer_release: None,
            });
        }
        LockScan::Unreadable(reason) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: afl_dir.to_path_buf(),
                id: "afl-lock".to_string(),
                state: format!("unreadable AFL Store lock: {reason}"),
                pending_approval: false,
                writer_release: None,
            });
        }
    }
    let db_path = afl_dir.join("runs.sqlite");
    match std::fs::symlink_metadata(&db_path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            inspect_afl_store(&db_path, out);
        }
        Ok(_) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path,
            id: "afl-store".to_string(),
            state: "corrupt AFL Store: runs.sqlite is a symlink or not a regular file".to_string(),
            pending_approval: false,
            writer_release: None,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match inspect_wal(&db_path) {
            WalState::AbsentOrEmpty => {}
            WalState::NonEmpty => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path,
                id: "uncheckpointed-wal".to_string(),
                state:
                    "AFL Store has uncheckpointed WAL frames (runs.sqlite-wal) without runs.sqlite"
                        .to_string(),
                pending_approval: false,
                writer_release: None,
            }),
            WalState::Unreadable(error) => out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path,
                id: "afl-store".to_string(),
                state: format!("unreadable AFL Store WAL: {error}"),
                pending_approval: false,
                writer_release: None,
            }),
        },
        Err(error) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path,
            id: "afl-store".to_string(),
            state: format!("cannot inspect AFL Store runs.sqlite: {error}"),
            pending_approval: false,
            writer_release: None,
        }),
    }
}

fn inspect_afl_store(db_path: &Path, out: &mut Vec<ActiveWorkItem>) {
    let pre_wal = inspect_wal(db_path);
    if let WalState::Unreadable(error) = pre_wal {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path.to_path_buf(),
            id: "afl-store".to_string(),
            state: format!("unreadable AFL Store WAL: {error}"),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }
    let conn = match open_sqlite_immutable(db_path) {
        Ok(conn) => conn,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-store".to_string(),
                state: format!("unreadable AFL Store: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let format: Option<String> = match conn
        .query_row("SELECT format FROM store_identity LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()
    {
        Ok(format) => format,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-store".to_string(),
                state: format!("unreadable AFL Store identity: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    // Neither `afl/store@38` nor foreign AFL formats have an admitted release-provenance contract:
    // NEVER infer or trust `store_writers` from an unverified AFL format, so `writer_release` is
    // always `None` (conservatively protecting all installed releases and requiring confirmation).
    let identity_wal = combine_wal_states(pre_wal, inspect_wal(db_path));
    if let WalState::Unreadable(error) = identity_wal {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path.to_path_buf(),
            id: "afl-store".to_string(),
            state: format!("unreadable AFL Store WAL: {error}"),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }
    let wal_non_empty = identity_wal == WalState::NonEmpty;
    if format.as_deref() != Some(afl_engine::storage::STORE_ID) {
        let found = format.as_deref().unwrap_or("unknown");
        let wal_note = if wal_non_empty {
            " (uncheckpointed WAL present)"
        } else {
            ""
        };
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path.to_path_buf(),
            id: "afl-store".to_string(),
            state: format!(
                "AFL Store format `{found}` differs from this release (`{}`; no implicit migration){wal_note}",
                afl_engine::storage::STORE_ID
            ),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }

    if wal_non_empty {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path.to_path_buf(),
            id: "uncheckpointed-wal".to_string(),
            state: "AFL Store has uncheckpointed WAL frames (runs.sqlite-wal); finish or checkpoint active runs before changing versions".to_string(),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }

    let runs: Vec<String> = match conn
        .prepare("SELECT run_id FROM runs ORDER BY run_id ASC")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        }) {
        Ok(rows) => rows,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-runs".to_string(),
                state: format!("cannot inspect AFL runs: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };

    let mut pending_items = Vec::new();
    for run_id in runs {
        let query_failed = |out: &mut Vec<ActiveWorkItem>, what: &str, error: rusqlite::Error| {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-runs".to_string(),
                state: format!("cannot inspect AFL {what}: {error}"),
                pending_approval: false,
                writer_release: None,
            });
        };
        let has_terminal: bool = match conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2)",
            rusqlite::params![&run_id, AFL_TERMINAL_FRAME],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "checkpoints", error);
                return;
            }
        };
        let settled_subrun: bool = match conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM effects WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'completed')",
            rusqlite::params![AFL_LOCAL_SUBRUN_AUTHORITY, &run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "subrun effects", error);
                return;
            }
        };
        let denied_structural: bool = match conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM decisions WHERE run_id = ?1 AND op_id = ?2 AND revoked = 2)",
            rusqlite::params![&run_id, afl_engine::approval::STRUCTURAL_DECISION_OP],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "structural decisions", error);
                return;
            }
        };
        let pending_decisions: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM decisions d
             WHERE d.run_id = ?1 AND d.revoked = 0
               AND NOT EXISTS (
                 SELECT 1 FROM decision_uses u
                 WHERE u.run_id = d.run_id
                   AND u.frame_key = d.frame_key
                   AND u.step_id = d.step_id
                   AND u.nonce = d.nonce
               )",
            rusqlite::params![&run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "pending decisions", error);
                return;
            }
        };
        let ambiguous_effects: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM effects WHERE run_id = ?1 AND state = 'ambiguous'",
            rusqlite::params![&run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "ambiguous effects", error);
                return;
            }
        };
        let reserved_effects: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM effects WHERE run_id = ?1 AND state = 'reserved'",
            rusqlite::params![&run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "reserved effects", error);
                return;
            }
        };
        let active_waits: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM suspend_waits WHERE run_id = ?1 AND phase IN ('initiating', 'suspended')",
            rusqlite::params![&run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "suspend waits", error);
                return;
            }
        };
        let active_migrations: i64 = match conn.query_row(
            "SELECT COUNT(*) FROM migrations WHERE source_run_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
            rusqlite::params![&run_id],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(error) => {
                query_failed(out, "migrations", error);
                return;
            }
        };

        let terminal = has_terminal || settled_subrun || denied_structural;
        if terminal
            && pending_decisions == 0
            && ambiguous_effects == 0
            && active_waits == 0
            && active_migrations == 0
        {
            continue;
        }
        let state = if pending_decisions > 0 {
            format!("waiting for decision approval ({pending_decisions} pending)")
        } else if ambiguous_effects > 0 {
            format!("in-flight ({ambiguous_effects} ambiguous effect(s))")
        } else if active_migrations > 0 {
            "in-flight (active migration)".to_string()
        } else if active_waits > 0 {
            "suspended wait".to_string()
        } else if reserved_effects > 0 {
            format!("in-flight ({reserved_effects} reserved effect(s))")
        } else {
            "in-flight".to_string()
        };
        pending_items.push(ActiveWorkItem {
            kind: ActiveWorkKind::AflRun,
            store: db_path.to_path_buf(),
            id: run_id,
            state,
            pending_approval: pending_decisions > 0,
            writer_release: None,
        });
    }
    match inspect_wal(db_path) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "AFL Store gained uncheckpointed WAL frames (runs.sqlite-wal) during inspection; finish or checkpoint active runs before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-store".to_string(),
                state: format!("unreadable AFL Store WAL during inspection: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    }
    out.extend(pending_items);
}

// ------------------------------------------------------------------------------------------
// Scenario Store inspection (strictly immutable; mirrors `af-scenario`'s journal validation)

const SCENARIO_STORE_SCHEMA: &str = "af/scenario-store@18";

/// Strictly immutable read and canonical validation of a Scenario Store SQLite database
/// (matching `crates/af-scenario/src/store.rs`):
/// - exact required tables (`journal`, `result_views`, `scheduler`), zero views, zero triggers,
///   zero explicit user indexes, and zero unexpected user tables (ignoring only SQLite's own
///   `sqlite_*` internal objects)
/// - exact required normal columns (`hidden == 0`, rejecting virtual/stored generated or hidden
///   columns) on all three tables via `PRAGMA table_xinfo(...)`
/// - `journal` row count == 1 (`id = 1`), byte bound, SHA-256 digest, canonical
///   `af_scenario::store::World` deserialization, `World::validate(&AfHost)`, AND exact canonical
///   byte spelling (`serde_json::to_string(&world) == document`)
/// - readable `scheduler` table (at most 1 row, `id = 1`, `stop` in `0..=1`)
/// - exact 1:1 parity between stored `result_views` rows and
///   `af_scenario::store::Store::expected_result_views(&world)` (validating count, keys, byte
///   bounds, SHA-256 digests, and exact canonical `Recorded` JSON bytes — rejecting missing,
///   extra, duplicate, or stale/inconsistent views)
///
/// Never creates `-wal`/`-shm` sidecars or modifies any file.
fn read_verified_scenario_world(db: &Path) -> Result<af_scenario::store::World, String> {
    let conn = open_sqlite_immutable(db)?;

    // 1. Validate exact user table set (`journal`, `result_views`, `scheduler`) and reject views,
    //    triggers, explicit user indexes, or unexpected user tables.
    let mut table_stmt = conn
        .prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY type ASC, name ASC")
        .map_err(|error| format!("unreadable Scenario Store schema: {error}"))?;
    let schema_rows = table_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|error| format!("unreadable Scenario Store schema: {error}"))?;
    let mut user_tables = BTreeSet::new();
    for entry in schema_rows {
        let (kind, name, sql) =
            entry.map_err(|error| format!("unreadable Scenario Store schema: {error}"))?;
        match kind.as_str() {
            "table" => {
                if is_sqlite_internal_table(&name) {
                    continue;
                }
                user_tables.insert(name);
            }
            "index" => {
                // Only SQLite's implicit autoindex (`sql IS NULL`, `sqlite_autoindex_*`) is created
                // for `PRIMARY KEY(kind, label)` on `result_views`.
                if sql.is_some() || !is_sqlite_internal_table(&name) {
                    return Err(format!("corrupt Scenario Store: unexpected index `{name}`"));
                }
            }
            "view" => {
                return Err(format!("corrupt Scenario Store: unexpected view `{name}`"));
            }
            "trigger" => {
                return Err(format!(
                    "corrupt Scenario Store: unexpected trigger `{name}`"
                ));
            }
            other => {
                return Err(format!(
                    "corrupt Scenario Store: unexpected schema object `{other}` `{name}`"
                ));
            }
        }
    }
    const REQUIRED_TABLES: [&str; 3] = ["journal", "result_views", "scheduler"];
    for required in REQUIRED_TABLES {
        if !user_tables.contains(required) {
            return Err(format!(
                "corrupt Scenario Store: missing required `{required}` table"
            ));
        }
    }
    let unexpected: Vec<&str> = user_tables
        .iter()
        .map(String::as_str)
        .filter(|name| !REQUIRED_TABLES.contains(name))
        .collect();
    if !unexpected.is_empty() {
        return Err(format!(
            "corrupt Scenario Store: unexpected table(s) ({})",
            unexpected.join(", ")
        ));
    }

    // 2. Validate exact normal columns on all three required tables via `PRAGMA table_xinfo` so
    //    generated (`VIRTUAL`/`STORED`, hidden = 2|3) and hidden (hidden = 1) columns cannot hide.
    let table_columns = |table: &str| -> Result<Vec<String>, String> {
        let pragma = format!("PRAGMA table_xinfo('{table}')");
        let mut stmt = conn
            .prepare(&pragma)
            .map_err(|error| format!("unreadable Scenario Store `{table}` columns: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(6)?))
            })
            .map_err(|error| format!("unreadable Scenario Store `{table}` columns: {error}"))?;
        let mut cols = Vec::new();
        for col in rows {
            let (name, hidden) = col
                .map_err(|error| format!("unreadable Scenario Store `{table}` columns: {error}"))?;
            if hidden != 0 {
                return Err(format!(
                    "corrupt Scenario Store: `{table}` contains generated or hidden column `{name}`"
                ));
            }
            cols.push(name);
        }
        Ok(cols)
    };
    for (table, expected_cols) in [
        ("journal", &["id", "document", "digest"][..]),
        ("result_views", &["kind", "label", "document", "digest"][..]),
        (
            "scheduler",
            &["id", "started", "heartbeat", "stop", "error"][..],
        ),
    ] {
        let actual = table_columns(table)?;
        let expected: Vec<String> = expected_cols.iter().map(|c| (*c).to_string()).collect();
        if actual != expected {
            return Err(format!(
                "corrupt Scenario Store: `{table}` columns mismatch (found [{}], expected [{}])",
                actual.join(", "),
                expected.join(", ")
            ));
        }
    }

    // 3. Validate `journal` row count == 1, digest, canonical `World`, and exact canonical JSON
    //    spelling matching `af_scenario::store::Store`.
    let journal_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM journal", [], |row| row.get(0))
        .map_err(|error| format!("unreadable Scenario journal: {error}"))?;
    if journal_count == 0 {
        return Err("corrupt Scenario Store: missing journal record (id = 1)".to_string());
    }
    if journal_count != 1 {
        return Err(format!(
            "corrupt Scenario journal: expected 1 record, found {journal_count}"
        ));
    }
    let (document, expected_digest): (String, String) = conn
        .query_row(
            "SELECT document, digest FROM journal WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("unreadable Scenario journal: {error}"))?
        .ok_or_else(|| "corrupt Scenario Store: missing journal record (id = 1)".to_string())?;
    if (document.len() as u64) > af_scenario::contract::MAX_BYTES
        || af_scenario::contract::digest(document.as_bytes()) != expected_digest
    {
        return Err("corrupt Scenario journal: checksum or size mismatch".to_string());
    }
    let world: af_scenario::store::World = serde_json::from_str(&document)
        .map_err(|error| format!("corrupt Scenario state: {error}"))?;
    world
        .validate(&crate::scenario::host::AfHost)
        .map_err(|error| format!("invalid Scenario state: {error}"))?;
    let canonical = serde_json::to_string(&world)
        .map_err(|error| format!("cannot canonicalize Scenario state: {error}"))?;
    if document != canonical {
        return Err("corrupt Scenario journal: non-canonical document encoding".to_string());
    }

    // 4. Validate `scheduler` table readability and row constraints.
    let mut sched_stmt = conn
        .prepare("SELECT id, started, heartbeat, stop, error FROM scheduler")
        .map_err(|error| format!("unreadable Scenario scheduler table: {error}"))?;
    let sched_rows = sched_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| format!("unreadable Scenario scheduler table: {error}"))?;
    let mut sched_count = 0usize;
    for row in sched_rows {
        let (id, _started, _heartbeat, stop, _error) =
            row.map_err(|error| format!("corrupt Scenario scheduler row: {error}"))?;
        sched_count += 1;
        if sched_count > 1 || id != 1 || !(0..=1).contains(&stop) {
            return Err("corrupt Scenario scheduler row".to_string());
        }
    }

    // 5. Validate COMPLETE `result_views` table 1:1 against the producer's transactional
    //    derivation (`af_scenario::store::Store::expected_result_views(&world)`): every expected
    //    run/ant view must be present with exact canonical bytes and matching SHA-256 digest, and
    //    zero missing, extra, duplicate, or stale views are permitted.
    let expected_views = af_scenario::store::Store::expected_result_views(&world);
    let mut views_stmt = conn
        .prepare("SELECT kind, label, document, digest FROM result_views")
        .map_err(|error| format!("unreadable Scenario result_views table: {error}"))?;
    let view_rows = views_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|error| format!("unreadable Scenario result_views table: {error}"))?;
    let mut actual_views: BTreeMap<(String, String), (String, String)> = BTreeMap::new();
    for row in view_rows {
        let (kind, label, view_doc, view_digest) =
            row.map_err(|error| format!("corrupt Scenario result_views row: {error}"))?;
        if (view_doc.len() as u64) > af_scenario::contract::MAX_BYTES
            || af_scenario::contract::digest(view_doc.as_bytes()) != view_digest
        {
            return Err(format!(
                "corrupt Scenario result_views: checksum or size mismatch for `{kind}/{label}`"
            ));
        }
        let recorded: af_scenario::presentation::Recorded = serde_json::from_str(&view_doc)
            .map_err(|error| format!("corrupt Scenario result_views `{kind}/{label}`: {error}"))?;
        let canonical_view = serde_json::to_string(&recorded).map_err(|error| {
            format!("cannot canonicalize Scenario result_views `{kind}/{label}`: {error}")
        })?;
        if view_doc != canonical_view {
            return Err(format!(
                "corrupt Scenario result_views: non-canonical encoding for `{kind}/{label}`"
            ));
        }
        let key = (kind, label);
        if !expected_views.contains_key(&key) {
            return Err(format!(
                "corrupt Scenario result_views: unexpected `{}/{}` view",
                key.0, key.1
            ));
        }
        if actual_views
            .insert(key.clone(), (view_doc, view_digest))
            .is_some()
        {
            return Err(format!(
                "corrupt Scenario result_views: duplicate `{}/{}` view",
                key.0, key.1
            ));
        }
    }
    for (key, expected_view) in &expected_views {
        let expected_doc = serde_json::to_string(expected_view).map_err(|error| {
            format!(
                "cannot canonicalize expected Scenario result_views `{}/{}`: {error}",
                key.0, key.1
            )
        })?;
        let expected_digest = af_scenario::contract::digest(expected_doc.as_bytes());
        match actual_views.get(key) {
            None => {
                return Err(format!(
                    "corrupt Scenario result_views: missing derived `{}/{}` view",
                    key.0, key.1
                ));
            }
            Some((actual_doc, actual_digest))
                if actual_doc != &expected_doc || actual_digest != &expected_digest =>
            {
                return Err(format!(
                    "corrupt Scenario result_views: stale or inconsistent `{}/{}` view",
                    key.0, key.1
                ));
            }
            Some(_) => {}
        }
    }

    Ok(world)
}

/// Inspect an existing Scenario Store directory that lacks a `runs/` subdirectory.
///
/// Only a genuinely empty directory (zero entries, no locks, no `events.sqlite`, no orphan
/// `events.sqlite-wal` or unreadable sidecars) counts as never-initialized. Any held/unreadable
/// lock, orphan WAL, `events.sqlite`, or unexpected entry fails closed with `writer_release: None`
/// so transitions and `af self uninstall --purge` never delete unverified state.
fn inspect_uninitialized_scenario_dir(dir: &Path, out: &mut Vec<ActiveWorkItem>) {
    let before = out.len();
    match scan_standard_locks_in(dir) {
        LockScan::None => {}
        LockScan::Held(lock_name) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::StoreLock,
            store: dir.to_path_buf(),
            id: lock_name,
            state: "live Scenario Store lock held by a running process".to_string(),
            pending_approval: false,
            writer_release: None,
        }),
        LockScan::Unreadable(reason) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: dir.to_path_buf(),
            id: "scenario-lock".to_string(),
            state: format!("unreadable Scenario Store lock: {reason}"),
            pending_approval: false,
            writer_release: None,
        }),
    }

    let events_db = dir.join("events.sqlite");
    match std::fs::symlink_metadata(&events_db) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: dir.to_path_buf(),
            id: "events.sqlite".to_string(),
            state: format!("cannot inspect Scenario Store events.sqlite: {error}"),
            pending_approval: false,
            writer_release: None,
        }),
        Ok(_) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: dir.to_path_buf(),
            id: "runs".to_string(),
            state: "incomplete Scenario Store: runs directory is missing".to_string(),
            pending_approval: false,
            writer_release: None,
        }),
    }

    match inspect_wal(&events_db) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: dir.to_path_buf(),
            id: "uncheckpointed-wal".to_string(),
            state: "dangling uncheckpointed WAL frames (events.sqlite-wal) in Scenario Store without runs/ or events.sqlite".to_string(),
            pending_approval: false,
            writer_release: None,
        }),
        WalState::Unreadable(error) => out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: dir.to_path_buf(),
            id: "events.sqlite".to_string(),
            state: format!("unreadable Scenario Store WAL: {error}"),
            pending_approval: false,
            writer_release: None,
        }),
    }

    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if let Some(first) = entries.next() {
                if out.len() == before {
                    let detail = match first {
                        Ok(entry) => format!(
                            "incomplete Scenario Store: directory is non-empty (contains `{}`) without runs/",
                            entry.file_name().to_string_lossy()
                        ),
                        Err(error) => {
                            format!("cannot inspect Scenario Store directory entry: {error}")
                        }
                    };
                    out.push(ActiveWorkItem {
                        kind: ActiveWorkKind::UnreadableStore,
                        store: dir.to_path_buf(),
                        id: "scenarios".to_string(),
                        state: detail,
                        pending_approval: false,
                        writer_release: None,
                    });
                }
            }
        }
        Err(error) => {
            if out.len() == before {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: dir.to_path_buf(),
                    id: "scenarios".to_string(),
                    state: format!("cannot scan Scenario Store directory: {error}"),
                    pending_approval: false,
                    writer_release: None,
                });
            }
        }
    }
}

fn inspect_scenario_store(
    store_dir: &Path,
    is_default_scenarios: bool,
    out: &mut Vec<ActiveWorkItem>,
) {
    let _ = inspect_scenario_store_returning_world(store_dir, is_default_scenarios, out);
}

fn inspect_scenario_store_returning_world(
    store_dir: &Path,
    is_default_scenarios: bool,
    out: &mut Vec<ActiveWorkItem>,
) -> Option<af_scenario::store::World> {
    match scan_standard_locks_in(store_dir) {
        LockScan::None => {}
        LockScan::Held(lock_name) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::StoreLock,
                store: store_dir.to_path_buf(),
                id: lock_name,
                state: "live Scenario Store lock held by a running process".to_string(),
                pending_approval: false,
                writer_release: None,
            });
        }
        LockScan::Unreadable(reason) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenario-lock".to_string(),
                state: format!("unreadable Scenario Store lock: {reason}"),
                pending_approval: false,
                writer_release: None,
            });
        }
    }
    let runs_dir = store_dir.join("runs");
    let entries = match std::fs::read_dir(&runs_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if is_default_scenarios {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "runs".to_string(),
                    state: "incomplete Scenario Store: runs directory is missing".to_string(),
                    pending_approval: false,
                    writer_release: None,
                });
            }
            return None;
        }
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "runs".to_string(),
                state: format!("cannot inspect Scenario runs directory: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    };
    let mut has_scenario_lock = false;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "runs".to_string(),
                    state: format!("cannot inspect Scenario runs entry: {error}"),
                    pending_approval: false,
                    writer_release: None,
                });
                return None;
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("scenario-") && name.ends_with(".lock") {
            has_scenario_lock = true;
        }
        if is_standard_lock(&name, &path) {
            match probe_lock_file(&path) {
                LockProbe::Free => {}
                LockProbe::Held => out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::StoreLock,
                    store: store_dir.to_path_buf(),
                    id: format!("runs/{name}"),
                    state: "live Scenario lock held by a running process".to_string(),
                    pending_approval: false,
                    writer_release: None,
                }),
                LockProbe::Unreadable(reason) => out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: format!("runs/{name}"),
                    state: format!("unreadable Scenario lock: {reason}"),
                    pending_approval: false,
                    writer_release: None,
                }),
            }
        }
    }

    let marker_path = runs_dir.join("scenario-owner");
    let marker_exists = match std::fs::symlink_metadata(&marker_path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => true,
        Ok(_) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenario-owner".to_string(),
                state:
                    "corrupt Scenario Store: runs/scenario-owner is a symlink or not a regular file"
                        .to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenario-owner".to_string(),
                state: format!("cannot inspect runs/scenario-owner: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    };

    let mut sidecar_exists = false;
    for sidecar in ["scenarios.sqlite-wal", "scenarios.sqlite-shm"] {
        match std::fs::symlink_metadata(runs_dir.join(sidecar)) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                sidecar_exists = true;
            }
            Ok(_) => {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "scenarios.sqlite".to_string(),
                    state: format!(
                        "corrupt Scenario Store: runs/{sidecar} is a symlink or not a regular file"
                    ),
                    pending_approval: false,
                    writer_release: None,
                });
                return None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "scenarios.sqlite".to_string(),
                    state: format!("cannot inspect runs/{sidecar}: {error}"),
                    pending_approval: false,
                    writer_release: None,
                });
                return None;
            }
        }
    }

    let db = runs_dir.join("scenarios.sqlite");
    match std::fs::symlink_metadata(&db) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: "corrupt Scenario Store: runs/scenarios.sqlite is a symlink or not a regular file".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Distinguish a never-initialized Task Store `runs/` dir (holding only Task run
            // records) from a default or partially initialized Scenario Store missing its journal.
            if is_default_scenarios || marker_exists || sidecar_exists || has_scenario_lock {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "scenarios.sqlite".to_string(),
                    state: "incomplete Scenario Store: runs/scenarios.sqlite is missing"
                        .to_string(),
                    pending_approval: false,
                    writer_release: None,
                });
            }
            return None;
        }
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("cannot inspect runs/scenarios.sqlite: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }

    match inspect_wal(&db) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "Scenario Store has uncheckpointed WAL frames (scenarios.sqlite-wal); finish or checkpoint active runs before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("unreadable Scenario Store WAL: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }

    // Never trust `writer_version` or run fields from a missing-marker or foreign-marker
    // Scenario Store: only a Store whose owner marker matches the current contract AND whose
    // journal passes full canonical `af_scenario::store::World` validation has proven ownership.
    if !marker_exists {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "scenarios.sqlite".to_string(),
            state: "corrupt or foreign Scenario Store: runs/scenario-owner is missing (unproven ownership)".to_string(),
            pending_approval: false,
            writer_release: None,
        });
        return None;
    }
    let expected_marker = format!("{SCENARIO_STORE_SCHEMA}\n");
    match af_scenario::store::read(&marker_path, 128) {
        Ok(bytes) if bytes == expected_marker.as_bytes() => {}
        Ok(bytes) => {
            let found = String::from_utf8_lossy(&bytes);
            let found = found.trim();
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!(
                    "Scenario Store owner marker `{found}` differs from `{SCENARIO_STORE_SCHEMA}` (unproven ownership; no implicit migration)"
                ),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("unreadable Scenario owner marker: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }

    // Mirror `af_scenario::store::Store::open_inner`: an existing Scenario Store also requires
    // its companion regular `events.sqlite` file, and its companion WAL sidecar must not hold
    // uncheckpointed or unreadable frames.
    let companion_events = store_dir.join("events.sqlite");
    match std::fs::symlink_metadata(&companion_events) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        _ => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: "incomplete Scenario Store: events.sqlite is missing or not a regular file"
                    .to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }
    match inspect_wal(&companion_events) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "Scenario Store has uncheckpointed companion WAL frames (events.sqlite-wal); finish or checkpoint active work before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("unreadable Scenario Store companion WAL: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }

    let world = match read_verified_scenario_world(&db) {
        Ok(world) => world,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: error,
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    };
    match inspect_wal(&db) {
        WalState::AbsentOrEmpty => {}
        WalState::NonEmpty => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: "Scenario Store gained uncheckpointed WAL frames (scenarios.sqlite-wal) during inspection; finish or checkpoint active runs before changing versions".to_string(),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
        WalState::Unreadable(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("unreadable Scenario Store WAL during inspection: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return None;
        }
    }

    for (run_id, run) in &world.runs {
        if !run.status.active() {
            continue;
        }
        let (state, pending_approval) = match &run.waiting {
            Some(af_scenario::state::Waiting::Decision { .. }) => {
                ("waiting (decision approval)".to_string(), true)
            }
            Some(af_scenario::state::Waiting::Condition { .. }) => {
                ("waiting (condition)".to_string(), false)
            }
            Some(af_scenario::state::Waiting::Reconcile { .. }) => {
                ("waiting (reconcile)".to_string(), false)
            }
            Some(af_scenario::state::Waiting::Task { .. }) => ("waiting (task)".to_string(), false),
            None => match run.status {
                af_scenario::state::Status::Ready => ("ready".to_string(), false),
                af_scenario::state::Status::Running => ("running".to_string(), false),
                af_scenario::state::Status::Waiting => ("waiting".to_string(), false),
                af_scenario::state::Status::Succeeded
                | af_scenario::state::Status::Failed
                | af_scenario::state::Status::Cancelled => continue,
            },
        };
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::ScenarioRun,
            store: store_dir.to_path_buf(),
            id: run_id.clone(),
            state,
            pending_approval,
            writer_release: Some(world.writer_version.clone()),
        });
    }
    Some(world)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha256(path: &Path) -> String {
        let bytes = std::fs::read(path).unwrap();
        af_contracts::hex::encode(&Sha256::digest(bytes))
    }

    fn make_foreign_task_store(dir: &Path, writer: Option<&str>) {
        std::fs::create_dir_all(dir.join("cas/objects")).unwrap();
        let db = dir.join("events.sqlite");
        drop(EventStore::open(&db).unwrap());
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("DELETE FROM store_writers;").unwrap();
        conn.execute(
            "INSERT INTO events (envelope, run_id, sequence, event_id, type, occurred_at, artifact_refs, payload)
             VALUES ('review.kernel/RunEvent@7', 'task:old-1', 0, 'evt00000000000000000000001', 'TaskTransition@9', '2026-01-01T00:00:00Z', '[]', '{}')",
            [],
        )
        .unwrap();
        if let Some(release) = writer {
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [release],
            )
            .unwrap();
        }
        // Checkpoint and leave a clean database with no WAL sidecar.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);
        let _ = std::fs::remove_file(dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(dir.join("events.sqlite-shm"));
    }

    #[test]
    fn inspecting_a_foreign_store_leaves_its_bytes_and_sidecars_untouched() {
        let root = tempfile::tempdir().unwrap();
        let store_dir = root.path().join("foreign");
        make_foreign_task_store(&store_dir, Some("0.15.0"));
        let db = store_dir.join("events.sqlite");
        let before = sha256(&db);

        let mut items = Vec::new();
        inspect_task_store(&store_dir, unix_now_ms(), &mut items);

        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::UnreadableStore, "{items:?}");
        assert_eq!(
            items[0].writer_release.as_deref(),
            Some("0.15.0"),
            "{items:?}"
        );
        assert_eq!(sha256(&db), before, "foreign Store bytes changed");
        assert!(!store_dir.join("events.sqlite-wal").exists());
        assert!(!store_dir.join("events.sqlite-shm").exists());

        // Pin conflict helper also flags the foreign Store without modifying it.
        let pin_reason = inspect_store_for_pin(&store_dir, "0.15.0");
        assert!(
            pin_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("was written by af 0.15.0")),
            "{pin_reason:?}"
        );
        assert_eq!(sha256(&db), before);
        assert!(!store_dir.join("events.sqlite-wal").exists());
        assert!(!store_dir.join("events.sqlite-shm").exists());
    }

    fn test_paths(root: &Path) -> Paths {
        Paths {
            versions: root.join("data/af/versions"),
            bin: root.join("bin/af"),
            state_file: root.join("state/af/self.toml"),
            cache_file: root.join("cache/af/update-check.toml"),
        }
    }

    #[test]
    fn afl_store_inspection_distinguishes_in_flight_pending_approval_terminal_and_foreign() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("runs.sqlite");
        {
            let mut store = afl_engine::storage::Store::create(&db_path).unwrap();
            let header = afl_engine::storage::RunHeader {
                pin_digest: "sha256:abc".into(),
                bytes: b"{}".to_vec(),
            };
            // Run 1: in-flight with pending decision approval.
            store.record_run("run-pending", &header).unwrap();

            // Run 2: completed (terminal checkpoint).
            store.record_run("run-done", &header).unwrap();
            store
                .record_checkpoint(
                    "run-done",
                    &afl_engine::storage::FrameKey::new(AFL_TERMINAL_FRAME).unwrap(),
                    b"{\"schema\":\"afl/cli-terminal@1\"}",
                )
                .unwrap();
        }
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO decisions
                 (run_id, frame_key, step_id, nonce, expires_at_ms, choice, op_id, args_jcs, preimage, revoked, denial_receipt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL)",
                rusqlite::params![
                    "run-pending",
                    "fk1:approve",
                    "approve",
                    "n-1",
                    i64::MAX,
                    "approve",
                    afl_engine::approval::STRUCTURAL_DECISION_OP,
                    b"{}".as_slice(),
                    b"preimage".as_slice(),
                ],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(root.path().join("runs.sqlite-wal"));
        let _ = std::fs::remove_file(root.path().join("runs.sqlite-shm"));
        let before = sha256(&db_path);

        let mut items = Vec::new();
        inspect_afl_store(&db_path, &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::AflRun, "{items:?}");
        assert_eq!(items[0].id, "run-pending");
        assert!(items[0].pending_approval);
        assert!(items[0].state.contains("waiting for decision approval"));
        assert_eq!(
            items[0].writer_release, None,
            "afl/store@38 has no durable writer column and must not guess ownership"
        );
        assert_eq!(sha256(&db_path), before, "AFL Store bytes changed");
        assert!(!root.path().join("runs.sqlite-wal").exists());
        assert!(!root.path().join("runs.sqlite-shm").exists());

        // Incompatible older AFL Store format without durable writer provenance fails closed
        // across ALL transitions (including rollback) without modifying bytes.
        let old_db = root.path().join("old-runs.sqlite");
        {
            let conn = Connection::open(&old_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE store_identity (format TEXT PRIMARY KEY, revision INTEGER NOT NULL);
                 INSERT INTO store_identity VALUES ('afl/store@24', 0);",
            )
            .unwrap();
        }
        let old_before = sha256(&old_db);
        let mut old_items = Vec::new();
        inspect_afl_store(&old_db, &mut old_items);
        assert_eq!(old_items.len(), 1, "{old_items:?}");
        assert_eq!(old_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(old_items[0].writer_release, None);
        assert!(old_items[0].state.contains("afl/store@24"));
        assert_eq!(sha256(&old_db), old_before);
    }

    /// Build a 100% canonical `af/scenario-store@18` Store (matching `af_scenario::store::Store`
    /// with `events.sqlite`, `cas/`, `runs/scenario-owner`, and `runs/scenarios.sqlite` passing
    /// `World::validate(&AfHost)`) containing the requested waiting decision runs and terminal
    /// succeeded runs.
    fn make_canonical_scenario_store(
        store_dir: &Path,
        waiting_ids: &[&str],
        succeeded_ids: &[&str],
    ) -> PathBuf {
        let host = crate::scenario::host::AfHost;
        let key = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let pk_str = key.pk.to_box().unwrap().into_string();
        let policy: af_scenario::contract::Policy = serde_json::from_value(serde_json::json!({
            "schema": "af/scenario-policy@8",
            "adapters": {},
            "task_plans": [],
            "task_templates": [],
            "file_roots": [],
            "decision_keys": { "owner": pk_str }
        }))
        .unwrap();
        let bundle: af_scenario::contract::Bundle = serde_json::from_value(serde_json::json!({
            "schema": "af/scenario-bundle@12",
            "root": "main",
            "definitions": {
                "main": {
                    "schema": "af/scenario@12",
                    "inputs": {},
                    "outputs": { "ok": "boolean" },
                    "steps": [{
                        "id": "approve-pr",
                        "operation": { "kind": "decision", "owner": "owner" },
                        "inputs": {
                            "subject": { "source": "literal", "value": { "type": "text", "value": "issue-1" } },
                            "revision": { "source": "literal", "value": { "type": "text", "value": "head-1" } }
                        },
                        "outputs": { "result": "decision" },
                        "when": null,
                        "max_attempts": 1,
                        "timeout_ms": 120000,
                        "on_timeout": "fail"
                    }],
                    "result": {
                        "ok": { "source": "literal", "value": { "type": "boolean", "value": true } }
                    },
                    "completion": [
                        { "source": "literal", "value": { "type": "boolean", "value": true } }
                    ],
                    "authority": {
                        "task_plans": [],
                        "task_templates": [],
                        "grants": [],
                        "decision_owners": ["owner"]
                    },
                    "limits": {
                        "max_tokens": 2000,
                        "max_wall_ms": 604800000,
                        "max_dispatches": 64
                    }
                }
            }
        }))
        .unwrap();
        let pin = af_scenario::contract::Pin::new(&host, bundle, policy).unwrap();
        let limits = pin.bundle.definitions[&pin.bundle.root].limits.clone();
        let now = 1_767_000_000_000_u64;

        let mut world = af_scenario::store::World {
            schema: SCENARIO_STORE_SCHEMA.into(),
            writer_version: VERSION.into(),
            runs: BTreeMap::new(),
            drivers: BTreeMap::new(),
            run_capacity: BTreeMap::new(),
            ants: BTreeMap::new(),
            roadmaps: BTreeMap::new(),
        };

        for id in waiting_ids {
            let mut run = af_scenario::state::Run::new(
                &host,
                (*id).to_string(),
                pin.clone(),
                BTreeMap::new(),
                limits.clone(),
                now,
                None,
            )
            .unwrap();
            let _ = run.prepare(&host, now).unwrap();
            assert_eq!(run.status, af_scenario::state::Status::Waiting);
            world.admit_run(run).unwrap();
        }
        for id in succeeded_ids {
            let mut run = af_scenario::state::Run::new(
                &host,
                (*id).to_string(),
                pin.clone(),
                BTreeMap::new(),
                limits.clone(),
                now,
                None,
            )
            .unwrap();
            let _ = run.prepare(&host, now).unwrap();
            let Some(af_scenario::state::Waiting::Decision { request, .. }) = run.waiting.clone()
            else {
                panic!("expected waiting decision");
            };
            let mut approved = request;
            approved.approve = true;
            let sig = minisign::sign(
                Some(&key.pk),
                &key.sk,
                approved.signing_bytes().unwrap().as_slice(),
                None,
                None,
            )
            .unwrap()
            .into_string();
            let receipt = af_scenario::contract::DecisionReceipt {
                schema: "af/scenario-signed-decision@1".into(),
                request: approved,
                signature: sig,
            };
            run.apply_decision(receipt, now + 1).unwrap();
            for tick in 2..8 {
                if !run.status.active() {
                    break;
                }
                let _ = run.prepare(&host, now + tick).unwrap();
            }
            assert_eq!(run.status, af_scenario::state::Status::Succeeded);
            world.admit_run(run).unwrap();
        }
        af_scenario::retention::allocate_new(&mut world, &BTreeSet::new()).unwrap();
        world.validate(&host).unwrap();

        let runs_dir = store_dir.join("runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        af_store::Cas::open(store_dir.join("cas")).unwrap();
        EventStore::open(store_dir.join("events.sqlite")).unwrap();
        std::fs::write(
            runs_dir.join("scenario-owner"),
            format!("{SCENARIO_STORE_SCHEMA}\n"),
        )
        .unwrap();
        let db = runs_dir.join("scenarios.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE result_views (kind TEXT NOT NULL, label TEXT NOT NULL, document TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(kind,label)); \
             CREATE TABLE scheduler (id INTEGER PRIMARY KEY CHECK(id=1), started INTEGER NOT NULL, heartbeat INTEGER NOT NULL, stop INTEGER NOT NULL, error TEXT); \
             CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
        )
        .unwrap();
        let doc = serde_json::to_string(&world).unwrap();
        let expected = af_scenario::contract::digest(doc.as_bytes());
        conn.execute(
            "INSERT INTO journal VALUES (1, ?1, ?2)",
            rusqlite::params![doc, expected],
        )
        .unwrap();
        for ((kind, label), view) in af_scenario::store::Store::expected_result_views(&world) {
            let view_doc = serde_json::to_string(&view).unwrap();
            let view_digest = af_scenario::contract::digest(view_doc.as_bytes());
            conn.execute(
                "INSERT INTO result_views VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![kind, label, view_doc, view_digest],
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn scenario_store_inspection_flags_waiting_decisions_and_ignores_terminal_runs() {
        let root = tempfile::tempdir().unwrap();
        let store_dir = root.path().join("scenarios");
        let db = make_canonical_scenario_store(&store_dir, &["sc-waiting"], &["sc-done"]);
        let before = sha256(&db);
        let mut items = Vec::new();
        inspect_scenario_store(&store_dir, true, &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::ScenarioRun, "{items:?}");
        assert_eq!(items[0].id, "sc-waiting");
        assert!(items[0].pending_approval);
        assert_eq!(items[0].state, "waiting (decision approval)");
        assert_eq!(items[0].writer_release.as_deref(), Some(VERSION));
        assert_eq!(sha256(&db), before);
    }

    #[test]
    fn wal_present_foreign_stores_never_create_shm_even_on_read_only_dirs() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());

        // 1. WAL-present, SHM-absent foreign Task Store (0.15.0) inside a read-only (0500) dir.
        let task_dir = root.path().join("foreign-task-wal");
        make_foreign_task_store(&task_dir, Some("0.15.0"));
        {
            // Write a non-empty WAL frame without checkpointing, then remove -shm.
            let conn = Connection::open(task_dir.join("events.sqlite")).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 INSERT INTO events (envelope, run_id, sequence, event_id, type, occurred_at, artifact_refs, payload)
                 VALUES ('review.kernel/RunEvent@7', 'task:old-2', 0, 'evt00000000000000000000002', 'TaskTransition@9', '2026-01-01T00:00:01Z', '[]', '{}');",
            )
            .unwrap();
        }
        // Keep events.sqlite-wal non-empty, remove -shm.
        let wal = task_dir.join("events.sqlite-wal");
        let shm = task_dir.join("events.sqlite-shm");
        if !wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0 {
            std::fs::write(&wal, vec![0x37u8; 4096]).unwrap();
        }
        let _ = std::fs::remove_file(&shm);
        assert!(wal.exists() && std::fs::metadata(&wal).unwrap().len() > 0);
        assert!(!shm.exists());

        let db_before = sha256(&task_dir.join("events.sqlite"));
        let wal_before = sha256(&wal);
        std::fs::set_permissions(&task_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut items = Vec::new();
        inspect_task_store(&task_dir, unix_now_ms(), &mut items);
        let pin_reason = inspect_store_for_pin(&task_dir, "0.15.0");

        std::fs::set_permissions(&task_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].id, "uncheckpointed-wal");
        assert_eq!(
            items[0].writer_release, None,
            "non-empty WAL leaves true writer unproven so all releases stay protected"
        );
        assert!(
            items[0].state.contains("af 0.15.0"),
            "immutable header provenance must still survive 0500 read: {:?}",
            items[0]
        );
        assert!(
            pin_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("was written by af 0.15.0")),
            "{pin_reason:?}"
        );
        assert!(!shm.exists(), "events.sqlite-shm must NEVER be created");
        assert_eq!(sha256(&task_dir.join("events.sqlite")), db_before);
        assert_eq!(sha256(&wal), wal_before);

        // 2. WAL-present, SHM-absent foreign AFL Store (afl/store@24).
        let afl_dir = root.path().join("foreign-afl-wal");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let afl_db = afl_dir.join("runs.sqlite");
        {
            let conn = Connection::open(&afl_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE store_identity (format TEXT PRIMARY KEY, revision INTEGER NOT NULL);
                 INSERT INTO store_identity VALUES ('afl/store@24', 0);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let afl_wal = afl_dir.join("runs.sqlite-wal");
        let afl_shm = afl_dir.join("runs.sqlite-shm");
        std::fs::write(&afl_wal, vec![0x37u8; 4096]).unwrap();
        let _ = std::fs::remove_file(&afl_shm);
        let afl_before = sha256(&afl_db);
        let afl_wal_before = sha256(&afl_wal);

        let mut afl_items = Vec::new();
        inspect_afl_store(&afl_db, &mut afl_items);
        assert_eq!(afl_items.len(), 1, "{afl_items:?}");
        assert_eq!(afl_items[0].writer_release, None);
        assert!(afl_items[0].state.contains("afl/store@24"));
        assert!(afl_items[0].state.contains("uncheckpointed WAL"));
        assert!(!afl_shm.exists(), "runs.sqlite-shm must NEVER be created");
        assert_eq!(sha256(&afl_db), afl_before);
        assert_eq!(sha256(&afl_wal), afl_wal_before);
        let _ = paths;
    }

    #[test]
    fn corrupt_scenario_journal_and_discovery_failures_fail_closed_with_unknown_ownership() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        std::fs::create_dir_all(paths.state_file.parent().unwrap()).unwrap();

        let write_raw_scenario = |dir: &Path, marker: Option<&str>, doc: Option<(&str, &str)>| {
            let runs = dir.join("runs");
            std::fs::create_dir_all(&runs).unwrap();
            EventStore::open(dir.join("events.sqlite")).unwrap();
            if let Some(m) = marker {
                std::fs::write(runs.join("scenario-owner"), m).unwrap();
            }
            let conn = Connection::open(runs.join("scenarios.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE result_views (kind TEXT NOT NULL, label TEXT NOT NULL, document TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(kind,label)); \
                 CREATE TABLE scheduler (id INTEGER PRIMARY KEY CHECK(id=1), started INTEGER NOT NULL, heartbeat INTEGER NOT NULL, stop INTEGER NOT NULL, error TEXT); \
                 CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
            )
            .unwrap();
            if let Some((body, digest)) = doc {
                conn.execute(
                    "INSERT INTO journal VALUES (1, ?1, ?2)",
                    rusqlite::params![body, digest],
                )
                .unwrap();
            }
        };

        // 1a. Missing row 1 in Scenario `journal` table MUST fail closed (never empty).
        let missing_row_dir = root.path().join("sc-missing-row");
        write_raw_scenario(
            &missing_row_dir,
            Some(&format!("{SCENARIO_STORE_SCHEMA}\n")),
            None,
        );
        let mut missing_items = Vec::new();
        inspect_scenario_store(&missing_row_dir, true, &mut missing_items);
        assert_eq!(missing_items.len(), 1, "{missing_items:?}");
        assert_eq!(missing_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(missing_items[0].writer_release, None);
        assert!(missing_items[0].state.contains("missing journal record"));

        // 1b. Tampered Scenario document (altered to `succeeded` with stale digest) MUST fail closed.
        let tampered_dir = root.path().join("sc-tampered");
        let stale_digest = af_scenario::contract::digest(b"original-running-world");
        let altered = serde_json::json!({
            "schema": SCENARIO_STORE_SCHEMA,
            "writer_version": VERSION,
            "runs": { "sc-1": { "status": "succeeded" } }
        })
        .to_string();
        write_raw_scenario(
            &tampered_dir,
            Some(&format!("{SCENARIO_STORE_SCHEMA}\n")),
            Some((&altered, &stale_digest)),
        );
        let mut tampered_items = Vec::new();
        inspect_scenario_store(&tampered_dir, true, &mut tampered_items);
        assert_eq!(tampered_items.len(), 1, "{tampered_items:?}");
        assert_eq!(tampered_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(tampered_items[0].writer_release, None);
        assert!(
            tampered_items[0]
                .state
                .contains("checksum or size mismatch")
        );

        // 1c. Checksum-valid shallow `{"status": "succeeded"}` run (non-canonical af/scenario@12
        //     Run) MUST fail closed instead of being classified as safely terminal!
        let shallow_dir = root.path().join("sc-shallow-terminal");
        let shallow_doc = serde_json::json!({
            "schema": SCENARIO_STORE_SCHEMA,
            "writer_version": VERSION,
            "runs": { "sc-shallow": { "status": "succeeded" } },
            "drivers": {},
            "run_capacity": {},
            "ants": {},
            "roadmaps": {}
        })
        .to_string();
        let shallow_digest = af_scenario::contract::digest(shallow_doc.as_bytes());
        write_raw_scenario(
            &shallow_dir,
            Some(&format!("{SCENARIO_STORE_SCHEMA}\n")),
            Some((&shallow_doc, &shallow_digest)),
        );
        let mut shallow_items = Vec::new();
        inspect_scenario_store(&shallow_dir, true, &mut shallow_items);
        assert_eq!(shallow_items.len(), 1, "{shallow_items:?}");
        assert_eq!(shallow_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(shallow_items[0].writer_release, None);

        // 1d. Unrecognized run status (`paused`), BOTH for current `VERSION` AND for a foreign
        //     `writer_version` (`0.15.0`), MUST fail closed with `writer_release: None`.
        for (name, writer) in [
            ("sc-bad-status-cur", VERSION),
            ("sc-bad-status-foreign", "0.15.0"),
        ] {
            let dir = root.path().join(name);
            let doc = serde_json::json!({
                "schema": SCENARIO_STORE_SCHEMA,
                "writer_version": writer,
                "runs": { "sc-weird": { "status": "paused" } },
                "drivers": {},
                "run_capacity": {},
                "ants": {},
                "roadmaps": {}
            })
            .to_string();
            let digest = af_scenario::contract::digest(doc.as_bytes());
            write_raw_scenario(
                &dir,
                Some(&format!("{SCENARIO_STORE_SCHEMA}\n")),
                Some((&doc, &digest)),
            );
            let mut items = Vec::new();
            inspect_scenario_store(&dir, true, &mut items);
            assert_eq!(items.len(), 1, "{name}: {items:?}");
            assert_eq!(items[0].kind, ActiveWorkKind::UnreadableStore);
            assert_eq!(items[0].writer_release, None);
        }

        // 1e. Missing/foreign `scenario-owner` with `{"writer_version": "0.16.0"}` MUST NEVER
        //     trust `writer_version` as proven ownership (`writer_release` MUST stay `None`!).
        for (name, marker, body) in [
            (
                "sc-missing-marker-claims-owner",
                None,
                serde_json::json!({ "writer_version": "0.16.0" }).to_string(),
            ),
            (
                "sc-old-marker-claims-owner",
                Some("af/scenario-store@15\n"),
                serde_json::json!({
                    "schema": "af/scenario-store@15",
                    "writer_version": "0.16.0",
                    "runs": { "sc-old": { "status": "waiting" } }
                })
                .to_string(),
            ),
        ] {
            let dir = root.path().join(name);
            let digest = af_scenario::contract::digest(body.as_bytes());
            write_raw_scenario(&dir, marker, Some((&body, &digest)));
            let mut items = Vec::new();
            inspect_scenario_store(&dir, true, &mut items);
            assert_eq!(items.len(), 1, "{name}: {items:?}");
            assert_eq!(items[0].kind, ActiveWorkKind::UnreadableStore);
            assert_eq!(
                items[0].writer_release, None,
                "{name} must never treat unvalidated foreign writer_version as proven ownership"
            );
        }

        // 1f. Missing/symlink/non-regular `runs/scenarios.sqlite` MUST fail closed, while a
        //     normal Task Store `runs/` dir (no Scenario artifacts) produces zero false blockers.
        let task_runs_only = root.path().join("normal-task-runs-only");
        std::fs::create_dir_all(task_runs_only.join("runs")).unwrap();
        std::fs::write(task_runs_only.join("runs/t1-1.json"), "{}").unwrap();
        let mut normal_items = Vec::new();
        inspect_scenario_store(&task_runs_only, false, &mut normal_items);
        assert!(
            normal_items.is_empty(),
            "normal Task Store runs/ must not false-positive as a broken Scenario Store: {normal_items:?}"
        );

        let partial_dir = root.path().join("sc-partial-missing-db");
        std::fs::create_dir_all(partial_dir.join("runs")).unwrap();
        std::fs::write(
            partial_dir.join("runs/scenario-owner"),
            format!("{SCENARIO_STORE_SCHEMA}\n"),
        )
        .unwrap();
        let mut partial_items = Vec::new();
        inspect_scenario_store(&partial_dir, false, &mut partial_items);
        assert_eq!(partial_items.len(), 1, "{partial_items:?}");
        assert_eq!(partial_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(partial_items[0].writer_release, None);
        assert!(partial_items[0].state.contains("is missing"));

        let dir_as_db = root.path().join("sc-dir-as-db");
        std::fs::create_dir_all(dir_as_db.join("runs/scenarios.sqlite")).unwrap();
        let mut dir_db_items = Vec::new();
        inspect_scenario_store(&dir_as_db, false, &mut dir_db_items);
        assert_eq!(dir_db_items.len(), 1, "{dir_db_items:?}");
        assert_eq!(dir_db_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(dir_db_items[0].writer_release, None);
        assert!(
            dir_db_items[0]
                .state
                .contains("symlink or not a regular file")
        );

        let symlink_dir = root.path().join("sc-symlink-db");
        std::fs::create_dir_all(symlink_dir.join("runs")).unwrap();
        let target_file = root.path().join("dummy-target.sqlite");
        std::fs::write(&target_file, b"").unwrap();
        std::os::unix::fs::symlink(&target_file, symlink_dir.join("runs/scenarios.sqlite"))
            .unwrap();
        let mut symlink_items = Vec::new();
        inspect_scenario_store(&symlink_dir, false, &mut symlink_items);
        assert_eq!(symlink_items.len(), 1, "{symlink_items:?}");
        assert_eq!(symlink_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(symlink_items[0].writer_release, None);
        assert!(
            symlink_items[0]
                .state
                .contains("symlink or not a regular file")
        );

        // 1g. Corrupt Scenario DB under default state root blocks full scan too.
        let scenario_dir = root.path().join("state/af/scenarios");
        let runs_dir = scenario_dir.join("runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        EventStore::open(scenario_dir.join("events.sqlite")).unwrap();
        std::fs::write(
            runs_dir.join("scenario-owner"),
            format!("{SCENARIO_STORE_SCHEMA}\n"),
        )
        .unwrap();
        let sc_db = runs_dir.join("scenarios.sqlite");
        {
            let conn = Connection::open(&sc_db).unwrap();
            conn.execute_batch("CREATE TABLE journal (id INTEGER PRIMARY KEY, broken TEXT);")
                .unwrap();
        }
        let mut sc_items = Vec::new();
        inspect_scenario_store(&scenario_dir, true, &mut sc_items);
        assert_eq!(sc_items.len(), 1, "{sc_items:?}");
        assert_eq!(sc_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(sc_items[0].writer_release, None);
        assert!(
            sc_items[0].state.contains("corrupt Scenario Store")
                || sc_items[0].state.contains("unreadable Scenario journal"),
            "{sc_items:?}"
        );

        // 2. Strict `workspaces.toml` validation: `version = 2`, truncated `version = 1` (missing
        //    `workspaces` key), unknown fields, and relative paths MUST all fail closed.
        let af_state = paths.state_file.parent().unwrap();
        for (name, content) in [
            ("p-v2", "version = 2\nworkspaces = []\n"),
            ("p-v2-only", "version = 2\n"),
            ("p-truncated", "version = 1\n"),
            ("p-extra", "version = 1\nworkspaces = []\nextra = true\n"),
            (
                "p-relative",
                "version = 1\n[[workspaces]]\nid = \"w-1\"\nlabel = \"a\"\npath = \"rel/a\"\nstate = \"/abs/state\"\n",
            ),
        ] {
            let dir = af_state.join("project").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("workspaces.toml"), content).unwrap();
            assert!(
                workspace_states_of(&dir).is_err(),
                "{name} must be rejected: {content:?}"
            );
        }
        // Valid empty `workspaces.toml` with explicit `workspaces = []` succeeds cleanly.
        let ok_proj = af_state.join("project/p-ok");
        std::fs::create_dir_all(&ok_proj).unwrap();
        std::fs::write(
            ok_proj.join("workspaces.toml"),
            "version = 1\nworkspaces = []\n",
        )
        .unwrap();
        assert!(workspace_states_of(&ok_proj).unwrap().is_empty());

        std::fs::write(af_state.join("stores.toml"), "not valid toml = [[[").unwrap();
        let report = scan_active_work(&paths);
        assert!(
            report.items.iter().any(|item| item.id == "stores.toml"),
            "{report:?}"
        );
        assert!(
            report.items.iter().any(|item| item.id == "workspaces.toml"),
            "{report:?}"
        );
        assert!(
            report
                .items
                .iter()
                .any(|item| item.id == "scenarios.sqlite"),
            "{report:?}"
        );
        assert!(
            report
                .items
                .iter()
                .any(|item| item.writer_release.is_none()),
            "unknown-ownership blockers must remain unresolved: {report:?}"
        );
    }

    #[test]
    fn pinned_fallback_rejects_mixed_release_task_and_project_stores() {
        let root = tempfile::tempdir().unwrap();

        // Mixed-release Task Store (written by both 0.8.1 and VERSION) MUST refuse pinned fallback
        // even when no active Tasks would appear during replay.
        let mixed_task = root.path().join("mixed-task");
        make_foreign_task_store(&mixed_task, Some("0.8.1"));
        {
            let conn = Connection::open(mixed_task.join("events.sqlite")).unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(mixed_task.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(mixed_task.join("events.sqlite-shm"));
        let task_reason = inspect_store_for_pin(&mixed_task, "0.8.1");
        assert!(
            task_reason
                .as_deref()
                .is_some_and(|r| r.contains("multiple releases") && r.contains("0.8.1")),
            "mixed-release Task Store must fail closed: {task_reason:?}"
        );

        // Mixed-release Project Store MUST refuse pinned fallback before replaying workspaces.
        let mixed_project = root.path().join("mixed-project");
        make_foreign_task_store(&mixed_project, Some("0.8.1"));
        {
            let conn = Connection::open(mixed_project.join("events.sqlite")).unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(mixed_project.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(mixed_project.join("events.sqlite-shm"));
        let project_reason = inspect_project_store_header(&mixed_project, "0.8.1");
        assert!(
            project_reason
                .as_deref()
                .is_some_and(|r| r.contains("multiple releases") && r.contains("0.8.1")),
            "mixed-release Project Store must fail closed: {project_reason:?}"
        );

        // Positive control: sole-VERSION checkpointed Project Store passes header check.
        let sole_project = root.path().join("sole-project");
        make_foreign_task_store(&sole_project, Some(VERSION));
        assert_eq!(inspect_project_store_header(&sole_project, "0.8.1"), None);
    }

    #[test]
    fn multi_writer_task_store_reports_unknown_ownership() {
        let root = tempfile::tempdir().unwrap();
        let store_dir = root.path().join("multi-writer");
        make_foreign_task_store(&store_dir, Some("0.14.0"));
        {
            let conn = Connection::open(store_dir.join("events.sqlite")).unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                ["0.15.0"],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(store_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(store_dir.join("events.sqlite-shm"));

        let mut items = Vec::new();
        inspect_task_store(&store_dir, unix_now_ms(), &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(
            items[0].writer_release, None,
            "multi-writer Store must not assign ownership to only the last recorded writer"
        );
        assert!(
            items[0].state.contains("af 0.14.0") && items[0].state.contains("af 0.15.0"),
            "{items:?}"
        );
    }

    #[test]
    fn inspect_afl_dir_detects_live_subrun_and_dot_lock_files() {
        let root = tempfile::tempdir().unwrap();
        let afl_dir = root.path().join("state/afl");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let subrun_lock = afl_dir.join("runs.sqlite-afl-subrun");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&subrun_lock)
            .unwrap();
        let guard = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
            .expect("acquire subrun lock");

        let mut items = Vec::new();
        inspect_afl_dir(&afl_dir, &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::StoreLock);
        assert_eq!(items[0].id, "runs.sqlite-afl-subrun");
        assert_eq!(items[0].writer_release, None);

        drop(guard);
        let mut after = Vec::new();
        inspect_afl_dir(&afl_dir, &mut after);
        assert!(after.is_empty(), "{after:?}");
    }

    #[test]
    fn nightly_target_matching_and_safe_choices_never_emit_invalid_install_commands() {
        assert!(same_release_target(
            "nightly-2026.12.29",
            "0.16.0-nightly.20261229"
        ));
        assert!(!same_release_target(
            "nightly-2026.12.29",
            "0.16.0-nightly.20261228"
        ));
        assert!(!same_release_target("nightly-2026.12.29", "0.16.0"));

        let choices = safe_choices("0.16.0", "nightly-2026.12.29");
        assert_eq!(choices.len(), 3);
        let rendered = format_refusal("0.16.0", "nightly-2026.12.29", TransitionKind::Channel, &[]);
        assert!(
            !rendered.contains("af self install nightly-"),
            "must never suggest invalid `af self install nightly-...`: {rendered}"
        );
        assert!(
            !rendered.contains("AF_VERSION=nightly-"),
            "must never suggest invalid `AF_VERSION=nightly-...`: {rendered}"
        );
        assert!(
            rendered.contains("af self channel nightly --no-update"),
            "{rendered}"
        );
    }

    #[test]
    fn blocking_for_target_allows_rolling_back_to_the_owning_release() {
        let report = ActiveWorkReport {
            items: vec![
                ActiveWorkItem {
                    kind: ActiveWorkKind::Task,
                    store: PathBuf::from("/state/old"),
                    id: "t-old".into(),
                    state: "waiting (plan approval)".into(),
                    pending_approval: true,
                    writer_release: Some("0.16.0".into()),
                },
                ActiveWorkItem {
                    kind: ActiveWorkKind::AflRun,
                    store: PathBuf::from("/state/afl/runs.sqlite"),
                    id: "run-new".into(),
                    state: "in-flight".into(),
                    pending_approval: false,
                    writer_release: Some("0.17.0".into()),
                },
            ],
        };
        // Updating to 0.18.0 is blocked by both.
        assert_eq!(report.blocking_for_target("0.18.0").len(), 2);
        // Rolling back to 0.16.0 is NOT blocked by 0.16.0's own work, only by 0.17.0's work.
        let rollback_blockers = report.blocking_for_target("0.16.0");
        assert_eq!(rollback_blockers.len(), 1);
        assert_eq!(rollback_blockers[0].id, "run-new");

        // Refusal formatting lists all three safe choices and structured JSON serializes cleanly.
        let refusal = format_refusal(
            "0.16.0",
            "0.17.0",
            TransitionKind::Update,
            &rollback_blockers,
        );
        assert!(refusal.contains("No implicit Store migration"));
        assert!(refusal.contains("Safe choices:"));
        assert!(refusal.contains("1. Finish unfinished work on af 0.16.0"));
        assert!(refusal.contains("2. Retain af 0.16.0 and its Store(s) untouched"));
        assert!(refusal.contains("af self install 0.17.0"));
        assert!(refusal.contains("3. Start af 0.17.0 with fresh state"));
        assert!(refusal.contains("af self rollback"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["items"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn foreign_afl_format_with_store_writers_still_reports_unknown_owner() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let afl_dir = root.path().join("state/afl");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let db_path = afl_dir.join("runs.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE store_identity (format TEXT PRIMARY KEY, revision INTEGER NOT NULL);
                 INSERT INTO store_identity VALUES ('afl/store@24', 0);
                 CREATE TABLE store_writers (af_version TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);
                 INSERT INTO store_writers VALUES ('0.16.0', '{}');",
            )
            .unwrap();
        }
        let before = sha256(&db_path);
        let mut items = Vec::new();
        inspect_afl_store(&db_path, &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(
            items[0].writer_release, None,
            "foreign AFL formats have no admitted provenance contract and must stay unknown-owner"
        );
        assert!(items[0].state.contains("afl/store@24"));
        assert_eq!(sha256(&db_path), before);

        let report = ActiveWorkReport { items };
        assert_eq!(
            report.blocking_for_target("0.16.0").len(),
            1,
            "rollback to the claimed release must still be blocked"
        );
        assert!(
            !scan_active_work(&paths).is_empty(),
            "remove/prune must conservatively refuse while foreign AFL Store exists"
        );
    }

    #[test]
    fn symlinked_and_non_regular_wal_sidecars_fail_closed_across_all_store_types() {
        let root = tempfile::tempdir().unwrap();
        let fake_wal_target = root.path().join("real-non-empty.wal");
        std::fs::write(&fake_wal_target, vec![0x55u8; 4096]).unwrap();

        // 1. Task Store with symlinked events.sqlite-wal pointing to a non-empty WAL file.
        let task_dir = root.path().join("task-symlink-wal");
        std::fs::create_dir_all(task_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(task_dir.join("events.sqlite")).unwrap());
        let _ = std::fs::remove_file(task_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(task_dir.join("events.sqlite-shm"));
        std::os::unix::fs::symlink(&fake_wal_target, task_dir.join("events.sqlite-wal")).unwrap();

        let mut task_items = Vec::new();
        inspect_task_store(&task_dir, unix_now_ms(), &mut task_items);
        assert_eq!(task_items.len(), 1, "{task_items:?}");
        assert_eq!(task_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(task_items[0].writer_release, None);
        assert!(
            task_items[0]
                .state
                .contains("symlink or not a regular file")
        );

        let pin_reason = inspect_store_for_pin(&task_dir, "0.8.1");
        assert!(
            pin_reason
                .as_deref()
                .is_some_and(|r| r.contains("symlink or not a regular file")),
            "{pin_reason:?}"
        );
        let project_reason = inspect_project_store_header(&task_dir, "0.8.1");
        assert!(
            project_reason
                .as_deref()
                .is_some_and(|r| r.contains("symlink or not a regular file")),
            "{project_reason:?}"
        );

        // 2. Non-regular (directory) events.sqlite-wal also fails closed.
        let dir_wal_task = root.path().join("task-dir-wal");
        std::fs::create_dir_all(dir_wal_task.join("cas/objects")).unwrap();
        drop(EventStore::open(dir_wal_task.join("events.sqlite")).unwrap());
        let _ = std::fs::remove_file(dir_wal_task.join("events.sqlite-wal"));
        std::fs::create_dir_all(dir_wal_task.join("events.sqlite-wal")).unwrap();
        assert!(matches!(
            inspect_wal(&dir_wal_task.join("events.sqlite")),
            WalState::Unreadable(_)
        ));
        assert!(inspect_store_for_pin(&dir_wal_task, "0.8.1").is_some());

        // 3. AFL Store with symlinked runs.sqlite-wal pointing to a non-empty WAL file.
        let afl_dir = root.path().join("afl-symlink-wal");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let afl_db = afl_dir.join("runs.sqlite");
        drop(afl_engine::storage::Store::create(&afl_db).unwrap());
        let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-wal"));
        let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-shm"));
        std::os::unix::fs::symlink(&fake_wal_target, afl_dir.join("runs.sqlite-wal")).unwrap();

        let mut afl_items = Vec::new();
        inspect_afl_store(&afl_db, &mut afl_items);
        assert_eq!(afl_items.len(), 1, "{afl_items:?}");
        assert_eq!(afl_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(afl_items[0].writer_release, None);
        assert!(afl_items[0].state.contains("symlink or not a regular file"));

        // 4. `af_project::resolve_workspace_state_immutable` rejects symlinked Project WAL.
        let state_home = root.path().join("xdg-state");
        let project_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let proj_dir = af_project::store_directory(&state_home, project_id);
        std::fs::create_dir_all(&proj_dir).unwrap();
        drop(EventStore::open(proj_dir.join("events.sqlite")).unwrap());
        let _ = std::fs::remove_file(proj_dir.join("events.sqlite-wal"));
        std::os::unix::fs::symlink(&fake_wal_target, proj_dir.join("events.sqlite-wal")).unwrap();
        let err = af_project::resolve_workspace_state_immutable(&state_home, project_id, "main")
            .unwrap_err();
        assert!(
            err.contains("symlink or not a regular file"),
            "resolve_workspace_state_immutable must fail closed on symlinked WAL: {err}"
        );
    }

    #[test]
    fn post_read_wal_appearance_blocks_empty_foreign_and_pin_fallback_returns() {
        let root = tempfile::tempdir().unwrap();

        // 1. Empty valid Task Store: WAL appears AFTER immutable SQLite header read.
        let empty_dir = root.path().join("empty-race");
        std::fs::create_dir_all(empty_dir.join("cas/objects")).unwrap();
        let empty_db = empty_dir.join("events.sqlite");
        drop(EventStore::open(&empty_db).unwrap());
        let _ = std::fs::remove_file(empty_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(empty_dir.join("events.sqlite-shm"));

        let mut empty_items = Vec::new();
        let empty_wal = empty_dir.join("events.sqlite-wal");
        inspect_task_store_with_after_read(&empty_dir, unix_now_ms(), &mut empty_items, || {
            std::fs::write(&empty_wal, vec![0x42u8; 4096]).unwrap();
        });
        assert_eq!(empty_items.len(), 1, "{empty_items:?}");
        assert_eq!(empty_items[0].id, "uncheckpointed-wal");
        assert_eq!(empty_items[0].writer_release, None);
        let _ = std::fs::remove_file(&empty_wal);

        // Pinned fallback on the same empty Store also catches post-read WAL appearance.
        let pin_reason = inspect_store_for_pin_with_after_read(&empty_dir, "0.8.1", || {
            std::fs::write(&empty_wal, vec![0x42u8; 4096]).unwrap();
        });
        assert!(
            pin_reason
                .as_deref()
                .is_some_and(|r| r.contains("uncheckpointed WAL frames")),
            "{pin_reason:?}"
        );
        let _ = std::fs::remove_file(&empty_wal);

        // 2. Foreign 0.15.0 Store: WAL appears AFTER immutable header read -> MUST NOT return
        //    early with stale `writer_release = Some("0.15.0")` or silent skip on rollback!
        let foreign_dir = root.path().join("foreign-race");
        make_foreign_task_store(&foreign_dir, Some("0.15.0"));
        let foreign_wal = foreign_dir.join("events.sqlite-wal");
        let mut foreign_items = Vec::new();
        inspect_task_store_with_after_read(&foreign_dir, unix_now_ms(), &mut foreign_items, || {
            std::fs::write(&foreign_wal, vec![0x42u8; 4096]).unwrap();
        });
        assert_eq!(foreign_items.len(), 1, "{foreign_items:?}");
        assert_eq!(foreign_items[0].id, "uncheckpointed-wal");
        assert_eq!(
            foreign_items[0].writer_release, None,
            "post-read WAL must clear writer ownership instead of trusting stale foreign header"
        );
        let _ = std::fs::remove_file(&foreign_wal);

        // 3. Project Store header: symlinked WAL appears AFTER header read -> fails closed.
        let target = root.path().join("wal-target");
        std::fs::write(&target, vec![0x42u8; 4096]).unwrap();
        let proj_reason = inspect_project_store_header_with_after_read(&empty_dir, || {
            std::os::unix::fs::symlink(&target, &empty_wal).unwrap();
        });
        assert!(
            proj_reason
                .as_deref()
                .is_some_and(|r| r.contains("symlink or not a regular file")),
            "{proj_reason:?}"
        );
    }

    #[test]
    fn existing_events_sqlite_with_unrelated_tables_fails_closed() {
        let root = tempfile::tempdir().unwrap();

        // 1. Existing events.sqlite containing unrelated tables (no `events`, no `store_writers`).
        let unrelated_dir = root.path().join("unrelated-db");
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        {
            let conn = Connection::open(unrelated_dir.join("events.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 INSERT INTO notes VALUES (1, 'not an af store');",
            )
            .unwrap();
        }
        let mut items = Vec::new();
        inspect_task_store(&unrelated_dir, unix_now_ms(), &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(items[0].writer_release, None);
        assert!(items[0].state.contains("missing required `events` table"));
        let pin_reason = inspect_store_for_pin(&unrelated_dir, "0.8.1");
        assert!(
            pin_reason
                .as_deref()
                .is_some_and(|r| r.contains("missing required `events` table")),
            "{pin_reason:?}"
        );

        // 2. Existing events.sqlite with valid EventStore layout PLUS an unexpected extra table.
        let extra_dir = root.path().join("extra-table-db");
        std::fs::create_dir_all(extra_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(extra_dir.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(extra_dir.join("events.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE rogue (id INTEGER PRIMARY KEY);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let _ = std::fs::remove_file(extra_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(extra_dir.join("events.sqlite-shm"));
        let mut extra_items = Vec::new();
        inspect_task_store(&extra_dir, unix_now_ms(), &mut extra_items);
        assert_eq!(extra_items.len(), 1, "{extra_items:?}");
        assert_eq!(extra_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(extra_items[0].writer_release, None);
        assert!(extra_items[0].state.contains("unexpected table(s)"));
        assert!(
            inspect_store_for_pin(&extra_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("unexpected table(s)"))
        );

        // 3. Existing events.sqlite with `events` table (empty) but missing `store_writers`.
        let no_writers_dir = root.path().join("no-writers-db");
        std::fs::create_dir_all(no_writers_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(no_writers_dir.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(no_writers_dir.join("events.sqlite")).unwrap();
            conn.execute_batch("DROP TABLE store_writers; PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(no_writers_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(no_writers_dir.join("events.sqlite-shm"));
        let mut nw_items = Vec::new();
        inspect_task_store(&no_writers_dir, unix_now_ms(), &mut nw_items);
        assert_eq!(nw_items.len(), 1, "{nw_items:?}");
        assert_eq!(nw_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(nw_items[0].writer_release, None);
        assert!(nw_items[0].state.contains("missing `store_writers` table"));
        assert!(
            inspect_store_for_pin(&no_writers_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("missing `store_writers` table"))
        );

        // 4. SQLite wildcard regression: a legal user table named `sqliteXnotes` (where SQL
        //    `LIKE 'sqlite_%'` treats `_` as a wildcard!) MUST be rejected fail-closed, while
        //    genuine SQLite internal tables such as `sqlite_stat1` (created by `ANALYZE`) remain
        //    accepted on an otherwise valid empty Store!
        let wildcard_dir = root.path().join("sqlite-wildcard-table-db");
        std::fs::create_dir_all(wildcard_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(wildcard_dir.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(wildcard_dir.join("events.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE sqliteXnotes (id INTEGER PRIMARY KEY, body TEXT);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let _ = std::fs::remove_file(wildcard_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(wildcard_dir.join("events.sqlite-shm"));
        let mut wc_items = Vec::new();
        inspect_task_store(&wildcard_dir, unix_now_ms(), &mut wc_items);
        assert_eq!(wc_items.len(), 1, "{wc_items:?}");
        assert_eq!(wc_items[0].kind, ActiveWorkKind::UnreadableStore);
        assert_eq!(wc_items[0].writer_release, None);
        assert!(wc_items[0].state.contains("sqliteXnotes"), "{wc_items:?}");
        assert!(
            inspect_store_for_pin(&wildcard_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("sqliteXnotes"))
        );

        // Positive control: genuine SQLite internal `sqlite_stat1` (created by `ANALYZE`) is
        // still permitted on a valid empty Store.
        let stat_dir = root.path().join("sqlite-stat1-db");
        std::fs::create_dir_all(stat_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(stat_dir.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(stat_dir.join("events.sqlite")).unwrap();
            conn.execute_batch("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(stat_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(stat_dir.join("events.sqlite-shm"));
        let mut stat_items = Vec::new();
        inspect_task_store(&stat_dir, unix_now_ms(), &mut stat_items);
        assert!(
            stat_items.is_empty(),
            "genuine SQLite internal sqlite_stat1 must still be allowed: {stat_items:?}"
        );
        assert_eq!(inspect_store_for_pin(&stat_dir, "0.8.1"), None);
    }

    #[test]
    fn unreadable_locks_and_lock_directories_fail_closed_across_all_store_types() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let non_root = !nix::unistd::geteuid().is_root();

        // 1. Task Store: symlink lock, directory lock, chmod 000 lock, and chmod 000 Store dir.
        let task_dir = root.path().join("task-store");
        std::fs::create_dir_all(&task_dir).unwrap();
        drop(EventStore::open(task_dir.join("events.sqlite")).unwrap());
        let dummy = root.path().join("dummy-lock-target");
        std::fs::write(&dummy, b"").unwrap();

        let task_sym_lock = task_dir.join("af-running.lock");
        std::os::unix::fs::symlink(&dummy, &task_sym_lock).unwrap();
        let mut items = Vec::new();
        inspect_task_store(&task_dir, unix_now_ms(), &mut items);
        assert!(
            items
                .iter()
                .any(|i| i.kind == ActiveWorkKind::UnreadableStore
                    && i.writer_release.is_none()
                    && i.state.contains("symlink or not a regular file")),
            "{items:?}"
        );
        assert!(
            inspect_store_for_pin(&task_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("lock check failed")),
            "{:?}",
            inspect_store_for_pin(&task_dir, "0.8.1")
        );
        std::fs::remove_file(&task_sym_lock).unwrap();

        let task_dir_lock = task_dir.join("dir.lock");
        std::fs::create_dir(&task_dir_lock).unwrap();
        assert!(
            inspect_store_for_pin(&task_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("symlink or not a regular file"))
        );
        std::fs::remove_dir(&task_dir_lock).unwrap();

        if non_root {
            let task_unreadable_lock = task_dir.join("af-running.lock");
            std::fs::write(&task_unreadable_lock, b"").unwrap();
            std::fs::set_permissions(
                &task_unreadable_lock,
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
            let mut items = Vec::new();
            inspect_task_store(&task_dir, unix_now_ms(), &mut items);
            let pin_err = inspect_store_for_pin(&task_dir, "0.8.1");
            std::fs::set_permissions(
                &task_unreadable_lock,
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            std::fs::remove_file(&task_unreadable_lock).unwrap();
            assert!(
                items
                    .iter()
                    .any(|i| i.kind == ActiveWorkKind::UnreadableStore
                        && i.writer_release.is_none()
                        && i.state.contains("cannot open lock file")),
                "{items:?}"
            );
            assert!(
                pin_err
                    .as_deref()
                    .is_some_and(|r| r.contains("lock check failed")),
                "{pin_err:?}"
            );

            // Unreadable Task Store parent dir (`read_dir` EACCES).
            std::fs::set_permissions(&task_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let mut dir_items = Vec::new();
            inspect_task_store(&task_dir, unix_now_ms(), &mut dir_items);
            let dir_pin_err = inspect_store_for_pin(&task_dir, "0.8.1");
            std::fs::set_permissions(&task_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                dir_items.iter().any(
                    |i| i.kind == ActiveWorkKind::UnreadableStore && i.writer_release.is_none()
                ),
                "{dir_items:?}"
            );
            assert!(
                dir_pin_err
                    .as_deref()
                    .is_some_and(|r| r.contains("lock check failed")),
                "{dir_pin_err:?}"
            );
        }

        // 2. Project Store: chmod 000 `project.lock` and symlinked `project.lock`.
        let project_dir = root.path().join("project-store");
        std::fs::create_dir_all(&project_dir).unwrap();
        drop(EventStore::open(project_dir.join("events.sqlite")).unwrap());
        let proj_lock = project_dir.join("project.lock");
        std::os::unix::fs::symlink(&dummy, &proj_lock).unwrap();
        assert!(
            inspect_project_store_header(&project_dir, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("lock check failed"))
        );
        std::fs::remove_file(&proj_lock).unwrap();
        if non_root {
            std::fs::write(&proj_lock, b"").unwrap();
            std::fs::set_permissions(&proj_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
            let err = inspect_project_store_header(&project_dir, "0.8.1");
            std::fs::set_permissions(&proj_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&proj_lock).unwrap();
            assert!(
                err.as_deref().is_some_and(
                    |r| r.contains("lock check failed") && r.contains("cannot open lock file")
                ),
                "{err:?}"
            );
        }

        // 3. Scenario Store: unreadable `scenario-init.lock` (in Store root) and `runs/scheduler.lock`.
        let sc_dir = root.path().join("scenario-store");
        std::fs::create_dir_all(sc_dir.join("runs")).unwrap();
        drop(EventStore::open(sc_dir.join("events.sqlite")).unwrap());
        std::fs::write(
            sc_dir.join("runs/scenario-owner"),
            format!("{SCENARIO_STORE_SCHEMA}\n"),
        )
        .unwrap();
        let init_lock = sc_dir.join("scenario-init.lock");
        std::os::unix::fs::symlink(&dummy, &init_lock).unwrap();
        assert!(
            inspect_scenario_store_for_pin_world(&sc_dir, true)
                .is_err_and(|e| e.contains("lock check failed"))
        );
        std::fs::remove_file(&init_lock).unwrap();
        if non_root {
            std::fs::write(&init_lock, b"").unwrap();
            std::fs::set_permissions(&init_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
            let res = inspect_scenario_store_for_pin_world(&sc_dir, true);
            std::fs::set_permissions(&init_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&init_lock).unwrap();
            assert!(res.is_err_and(
                |e| e.contains("lock check failed") && e.contains("cannot open lock file")
            ));

            let sched_lock = sc_dir.join("runs/scheduler.lock");
            std::fs::write(&sched_lock, b"").unwrap();
            std::fs::set_permissions(&sched_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
            let mut sc_items = Vec::new();
            inspect_scenario_store(&sc_dir, true, &mut sc_items);
            std::fs::set_permissions(&sched_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&sched_lock).unwrap();
            assert!(
                sc_items
                    .iter()
                    .any(|i| i.kind == ActiveWorkKind::UnreadableStore
                        && i.id == "runs/scheduler.lock"
                        && i.writer_release.is_none()
                        && i.state.contains("cannot open lock file")),
                "{sc_items:?}"
            );
        }

        // 4. AFL Store: unreadable `runs.sqlite-afl-subrun`, `launch.lock`, and unreadable AFL dir.
        let afl_dir = root.path().join("afl-store");
        std::fs::create_dir_all(&afl_dir).unwrap();
        let subrun_lock = afl_dir.join("runs.sqlite-afl-subrun");
        std::os::unix::fs::symlink(&dummy, &subrun_lock).unwrap();
        assert!(
            inspect_afl_store_for_pin(&afl_dir)
                .as_deref()
                .is_some_and(|r| r.contains("unreadable AFL Store lock"))
        );
        std::fs::remove_file(&subrun_lock).unwrap();
        if non_root {
            std::fs::write(&subrun_lock, b"").unwrap();
            std::fs::set_permissions(&subrun_lock, std::fs::Permissions::from_mode(0o000)).unwrap();
            let mut afl_items = Vec::new();
            inspect_afl_dir(&afl_dir, &mut afl_items);
            let afl_pin_err = inspect_afl_store_for_pin(&afl_dir);
            std::fs::set_permissions(&subrun_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&subrun_lock).unwrap();
            assert!(
                afl_items
                    .iter()
                    .any(|i| i.kind == ActiveWorkKind::UnreadableStore
                        && i.writer_release.is_none()
                        && i.state.contains("cannot open lock file")),
                "{afl_items:?}"
            );
            assert!(
                afl_pin_err
                    .as_deref()
                    .is_some_and(|r| r.contains("unreadable AFL Store lock")),
                "{afl_pin_err:?}"
            );

            std::fs::set_permissions(&afl_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let mut afl_dir_items = Vec::new();
            inspect_afl_dir(&afl_dir, &mut afl_dir_items);
            std::fs::set_permissions(&afl_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                afl_dir_items
                    .iter()
                    .any(|i| i.kind == ActiveWorkKind::UnreadableStore
                        && i.writer_release.is_none()
                        && i.state.contains("cannot read directory")),
                "{afl_dir_items:?}"
            );
        }
    }

    #[test]
    fn project_store_inspection_catches_locks_wal_corrupt_db_and_pending_ops_without_shm() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let non_root = !nix::unistd::geteuid().is_root();
        let af_state = root.path().join("state/af");
        let paths = Paths {
            versions: root.path().join("data/af/versions"),
            bin: root.path().join("bin/af"),
            state_file: af_state.join("self.toml"),
            cache_file: af_state.join("self-check.toml"),
        };
        let project_dir = af_state
            .join("project/0000000000000000000000000000000000000000000000000000000000000001");
        std::fs::create_dir_all(&project_dir).unwrap();
        let events_db = project_dir.join("events.sqlite");
        drop(EventStore::open(&events_db).unwrap());
        {
            let conn = Connection::open(&events_db).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
        let clean_sha = sha256(&events_db);

        // Clean idle Project Store with no workspaces produces zero blocking items.
        assert!(scan_active_work(&paths).is_empty());
        assert_eq!(
            guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update),
            Ok(())
        );
        assert!(!project_dir.join("events.sqlite-shm").exists());

        // (a) Held `project.lock` blocks transitions, status, and purge/release protection.
        let lock_path = project_dir.join("project.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let lock_guard =
            nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock)
                .unwrap();
        let held_report = scan_active_work(&paths);
        assert!(
            held_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::StoreLock
                    && item.id == "project.lock"
                    && item.writer_release.is_none()),
            "{held_report:?}"
        );
        let guard_err =
            guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).unwrap_err();
        assert!(
            guard_err.contains("project.lock") && guard_err.contains("nothing was changed"),
            "{guard_err}"
        );
        assert!(
            !scan_active_work(&paths).is_empty(),
            "held project.lock must block release removals"
        );
        drop(lock_guard);
        std::fs::remove_file(&lock_path).unwrap();

        // (b) Symlinked and chmod 000 `project.lock` fail closed.
        let dummy = root.path().join("dummy-target");
        std::fs::write(&dummy, b"").unwrap();
        std::os::unix::fs::symlink(&dummy, &lock_path).unwrap();
        let sym_report = scan_active_work(&paths);
        assert!(
            sym_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "project-lock"
                    && item.writer_release.is_none()),
            "{sym_report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        std::fs::remove_file(&lock_path).unwrap();

        if non_root {
            std::fs::write(&lock_path, b"").unwrap();
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable_report = scan_active_work(&paths);
            let unreadable_err =
                guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).unwrap_err();
            std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&lock_path).unwrap();
            assert!(
                unreadable_report
                    .items
                    .iter()
                    .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                        && item.id == "project-lock"
                        && item.writer_release.is_none()),
                "{unreadable_report:?}"
            );
            assert!(
                unreadable_err.contains("unreadable Project Store lock"),
                "{unreadable_err}"
            );
        }

        // (c) Non-empty `events.sqlite-wal` (SHM-absent) blocks WITHOUT creating `-shm` even on 0500 dir.
        let wal_path = project_dir.join("events.sqlite-wal");
        std::fs::write(&wal_path, b"non-empty-project-wal-frames").unwrap();
        if non_root {
            std::fs::set_permissions(&project_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        let wal_report = scan_active_work(&paths);
        let wal_err =
            guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).unwrap_err();
        if non_root {
            std::fs::set_permissions(&project_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(
            !project_dir.join("events.sqlite-shm").exists(),
            "immutable Project Store scan must never create events.sqlite-shm"
        );
        assert_eq!(sha256(&events_db), clean_sha);
        assert!(
            wal_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "uncheckpointed-wal"
                    && item.writer_release.is_none()),
            "{wal_report:?}"
        );
        assert!(wal_err.contains("uncheckpointed WAL frames"), "{wal_err}");
        std::fs::remove_file(&wal_path).unwrap();

        // (d) Unfinished `removals/` and `pending-surveys/` entries block transitions.
        let removals_dir = project_dir.join("removals");
        std::fs::create_dir_all(&removals_dir).unwrap();
        std::fs::write(removals_dir.join("ws-1.toml"), "version = 2\n").unwrap();
        let rem_report = scan_active_work(&paths);
        assert!(
            rem_report
                .items
                .iter()
                .any(|item| item.id == "pending-removal"
                    && item.state.contains("Project Workspace removal")),
            "{rem_report:?}"
        );
        std::fs::remove_dir_all(&removals_dir).unwrap();

        let pending_surveys = project_dir.join(af_project::survey::pending::DIRECTORY);
        std::fs::create_dir_all(&pending_surveys).unwrap();
        std::fs::write(pending_surveys.join("abc.json"), "{}").unwrap();
        let surv_report = scan_active_work(&paths);
        assert!(
            surv_report
                .items
                .iter()
                .any(|item| item.id == "pending-survey"
                    && item.state.contains("Project Survey publication")),
            "{surv_report:?}"
        );
        std::fs::remove_dir_all(&pending_surveys).unwrap();

        // (e) Corrupt Project SQLite payload failing `af_project::Log::fold` and corrupt SQLite bytes.
        {
            let conn = Connection::open(&events_db).unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (envelope, run_id, sequence, event_id, type, occurred_at, artifact_refs, payload) \
                 VALUES ('review.kernel/RunEvent@7', 'project', 1, 'evt-corrupt-1', 'ProjectRegistered@1', '2026-12-30T00:00:00Z', '[]', '{\"broken\":true}')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(project_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(project_dir.join("events.sqlite-shm"));
        let bad_log_report = scan_active_work(&paths);
        assert!(
            bad_log_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "events.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("corrupt Project Store")),
            "{bad_log_report:?}"
        );

        std::fs::write(&events_db, b"not-a-sqlite-database").unwrap();
        let corrupt_db_report = scan_active_work(&paths);
        assert_eq!(
            corrupt_db_report
                .items
                .iter()
                .filter(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "events.sqlite"
                    && item.writer_release.is_none())
                .count(),
            1,
            "{corrupt_db_report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
    }

    #[test]
    fn workspaces_toml_symlink_store_and_trailing_slash_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // Real idle/empty directory target + symlink pointing to it.
        let idle_target = root.path().join("idle-target-store");
        std::fs::create_dir_all(&idle_target).unwrap();
        let symlink_store = root.path().join("ws-symlink-store");
        std::os::unix::fs::symlink(&idle_target, &symlink_store).unwrap();
        let trailing_slash = PathBuf::from(format!("{}/", symlink_store.display()));

        // Direct path helper rejects symlink with and without trailing slash, broken symlink,
        // and non-directory regular file, while accepting absent paths and real directories.
        assert!(reject_symlink_store_path(&symlink_store).is_err());
        assert!(reject_symlink_store_path(&trailing_slash).is_err());
        let broken_link = root.path().join("broken-link");
        std::os::unix::fs::symlink(root.path().join("does-not-exist"), &broken_link).unwrap();
        assert!(reject_symlink_store_path(&broken_link).is_err());
        let regular_file = root.path().join("not-a-dir");
        std::fs::write(&regular_file, b"").unwrap();
        assert!(reject_symlink_store_path(&regular_file).is_err());
        assert!(reject_symlink_store_path(&idle_target).is_ok());
        assert!(reject_symlink_store_path(&root.path().join("fresh-store")).is_ok());

        // Pin guard refuses symlinked Store path (both bare and trailing-slash spelling).
        assert!(
            inspect_store_for_pin(&symlink_store, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("symlink"))
        );
        assert!(
            inspect_store_for_pin(&trailing_slash, "0.8.1")
                .as_deref()
                .is_some_and(|r| r.contains("symlink"))
        );

        // Project `workspaces.toml` naming the symlinked Task Store directory MUST fail closed
        // before canonicalization rather than silently inspecting `idle_target`.
        let proj_dir = af_state.join("project/p-ws-symlink");
        std::fs::create_dir_all(proj_dir.join("cas/objects")).unwrap();
        drop(EventStore::open(proj_dir.join("events.sqlite")).unwrap());
        let _ = std::fs::remove_file(proj_dir.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(proj_dir.join("events.sqlite-shm"));
        let checkout = root.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(
            proj_dir.join("workspaces.toml"),
            format!(
                "version = 1\n\
                 [[workspaces]]\n\
                 id = \"w-1\"\n\
                 label = \"main\"\n\
                 path = \"{}\"\n\
                 state = \"{}\"\n",
                checkout.display(),
                symlink_store.display(),
            ),
        )
        .unwrap();

        let report = scan_active_work(&paths);
        assert!(
            report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "workspaces.toml"
                    && item.writer_release.is_none()
                    && item.state.contains("symlink")),
            "{report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(!scan_active_work(&paths).is_empty());
    }

    #[test]
    fn scenario_store_requires_result_views_scheduler_and_canonical_journal_spelling() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let scenario_dir = paths.state_file.parent().unwrap().join("scenarios");

        // Start from a 100% canonical idle Scenario Store -> passes cleanly.
        let db = make_canonical_scenario_store(&scenario_dir, &[], &[]);
        assert!(scan_active_work(&paths).is_empty());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_ok());
        assert_eq!(
            guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update),
            Ok(())
        );

        // (a) Missing `result_views` table fails closed.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("DROP TABLE result_views;").unwrap();
        }
        let no_views = scan_active_work(&paths);
        assert!(
            no_views
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("missing required `result_views` table")),
            "{no_views:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_err());

        // Restore `result_views` and drop `scheduler` -> also fails closed.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE result_views (kind TEXT NOT NULL, label TEXT NOT NULL, document TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(kind,label)); \
                 DROP TABLE scheduler;",
            )
            .unwrap();
        }
        let no_sched = scan_active_work(&paths);
        assert!(
            no_sched
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("missing required `scheduler` table")),
            "{no_sched:?}"
        );

        // Restore `scheduler`, then insert an unexpected extra user table -> fails closed.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE scheduler (id INTEGER PRIMARY KEY CHECK(id=1), started INTEGER NOT NULL, heartbeat INTEGER NOT NULL, stop INTEGER NOT NULL, error TEXT); \
                 CREATE TABLE rogue_table (id INTEGER);",
            )
            .unwrap();
        }
        let extra_tbl = scan_active_work(&paths);
        assert!(
            extra_tbl
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("unexpected table(s)")),
            "{extra_tbl:?}"
        );
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("DROP TABLE rogue_table;").unwrap();
        }

        // (b) Pretty-printed idle `World` with matching updated SHA-256 digest fails closed.
        let world = af_scenario::store::World {
            schema: SCENARIO_STORE_SCHEMA.into(),
            writer_version: VERSION.into(),
            runs: BTreeMap::new(),
            drivers: BTreeMap::new(),
            run_capacity: BTreeMap::new(),
            ants: BTreeMap::new(),
            roadmaps: BTreeMap::new(),
        };
        let pretty = serde_json::to_string_pretty(&world).unwrap();
        let canonical = serde_json::to_string(&world).unwrap();
        assert_ne!(pretty, canonical);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE journal SET document = ?1, digest = ?2 WHERE id = 1",
                rusqlite::params![pretty, af_scenario::contract::digest(pretty.as_bytes())],
            )
            .unwrap();
        }
        let non_canonical = scan_active_work(&paths);
        assert!(
            non_canonical
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("non-canonical document encoding")),
            "{non_canonical:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_err());

        // Restore canonical encoding -> passes cleanly again.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE journal SET document = ?1, digest = ?2 WHERE id = 1",
                rusqlite::params![
                    canonical,
                    af_scenario::contract::digest(canonical.as_bytes())
                ],
            )
            .unwrap();
        }
        assert!(scan_active_work(&paths).is_empty());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_ok());
    }

    #[test]
    fn transition_preflight_blocks_on_foreign_task_and_project_stores_from_other_releases() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // 1. Task Store solely written by another installed release `0.8.1` (neither current nor
        //    target) with empty WAL MUST block `Update` (`VERSION -> 9.9.9`), while `Rollback`
        //    TO `0.8.1` remains permitted.
        let foreign_task = af_state.join("task/local/foreign-other-rel");
        make_foreign_task_store(&foreign_task, Some("0.8.1"));
        let preflight_update = evaluate_preflight(&paths, VERSION, "9.9.9", TransitionKind::Update);
        assert!(preflight_update.blocked, "{preflight_update:?}");
        assert!(
            preflight_update
                .active_work
                .items
                .iter()
                .any(|item| item.id == "foreign-store"
                    && item.writer_release.as_deref() == Some("0.8.1")),
            "{preflight_update:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(
            !evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::Rollback).blocked,
            "rolling back TO the sole owning release 0.8.1 must remain permitted"
        );
        std::fs::remove_dir_all(&foreign_task).unwrap();

        // 2. Project Store solely written by another installed release `0.8.1` with empty WAL
        //    MUST also block `Update` (`VERSION -> 9.9.9`), while `Rollback` TO `0.8.1` remains
        //    permitted.
        let foreign_proj = af_state.join("project/p-foreign-081");
        make_foreign_task_store(&foreign_proj, Some("0.8.1"));
        let preflight_proj = evaluate_preflight(&paths, VERSION, "9.9.9", TransitionKind::Update);
        assert!(preflight_proj.blocked, "{preflight_proj:?}");
        assert!(
            preflight_proj
                .active_work
                .items
                .iter()
                .any(|item| item.id == "foreign-project-store"
                    && item.writer_release.as_deref() == Some("0.8.1")),
            "{preflight_proj:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(!evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::Rollback).blocked);
    }

    #[test]
    fn scenario_missing_stale_result_views_and_generated_columns_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let scenario_dir = paths.state_file.parent().unwrap().join("scenarios");

        // Build a canonical idle Scenario Store retaining one completed run (`sc-done`).
        let db = make_canonical_scenario_store(&scenario_dir, &[], &["sc-done"]);
        assert!(
            scan_active_work(&paths).is_empty(),
            "canonical idle Scenario Store with exact derived result_views must pass"
        );
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_ok());

        // Capture the original valid `result_views` row for restoration.
        let (orig_doc, orig_digest): (String, String) = {
            let conn = Connection::open(&db).unwrap();
            conn.query_row(
                "SELECT document, digest FROM result_views WHERE kind = 'run' AND label = 'sc-done'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };

        // 1. Delete the retained run's `result_views` row -> MUST fail closed!
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "DELETE FROM result_views WHERE kind = 'run' AND label = 'sc-done'",
                [],
            )
            .unwrap();
        }
        let missing_view = scan_active_work(&paths);
        assert!(
            missing_view
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item.state.contains("missing derived `run/sc-done` view")),
            "{missing_view:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_err());

        // 2. Replace with a canonical, validly-digested STALE `Recorded` view (wrong status /
        //    output) -> MUST fail closed!
        let mut stale: af_scenario::presentation::Recorded =
            serde_json::from_str(&orig_doc).unwrap();
        stale.status = "failed".to_string();
        stale.error = Some("stale-output".to_string());
        let stale_doc = serde_json::to_string(&stale).unwrap();
        let stale_digest = af_scenario::contract::digest(stale_doc.as_bytes());
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO result_views VALUES ('run', 'sc-done', ?1, ?2)",
                rusqlite::params![stale_doc, stale_digest],
            )
            .unwrap();
        }
        let stale_view = scan_active_work(&paths);
        assert!(
            stale_view
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item
                        .state
                        .contains("stale or inconsistent `run/sc-done` view")),
            "{stale_view:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(inspect_scenario_store_for_pin_world(&scenario_dir, true).is_err());

        // Restore exact derived view -> passes cleanly again.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE result_views SET document = ?1, digest = ?2 WHERE kind = 'run' AND label = 'sc-done'",
                rusqlite::params![orig_doc, orig_digest],
            )
            .unwrap();
        }
        assert!(scan_active_work(&paths).is_empty());

        // 3. Add a VIRTUAL generated column (omitted by `PRAGMA table_info`, exposed by
        //    `PRAGMA table_xinfo` with `hidden = 2`) to `journal` -> MUST fail closed!
        let backup = std::fs::read(&db).unwrap();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "ALTER TABLE journal ADD COLUMN sneak_len INTEGER GENERATED ALWAYS AS (length(document)) VIRTUAL;",
            )
            .unwrap();
        }
        let virtual_col = scan_active_work(&paths);
        assert!(
            virtual_col
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item
                        .state
                        .contains("generated or hidden column `sneak_len`")),
            "{virtual_col:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());

        // 4. Add a STORED generated column (`hidden = 3`) to `scheduler` -> MUST fail closed!
        std::fs::write(&db, &backup).unwrap();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "ALTER TABLE scheduler ADD COLUMN sneak_stored INTEGER GENERATED ALWAYS AS (id + 1) STORED;",
            )
            .unwrap();
        }
        let stored_col = scan_active_work(&paths);
        assert!(
            stored_col
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios.sqlite"
                    && item.writer_release.is_none()
                    && item
                        .state
                        .contains("generated or hidden column `sneak_stored`")),
            "{stored_col:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
    }

    #[test]
    fn first_default_install_matching_running_version_still_scans_and_blocks_on_stores() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // Clean state allows FirstDefault for `VERSION`.
        assert!(
            !evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::FirstDefault).blocked
        );

        // Foreign-writer Store blocks FirstDefault even when target == running_version().
        let foreign_task = af_state.join("task/local/foreign-first-default");
        make_foreign_task_store(&foreign_task, Some("0.8.1"));
        let pre = evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::FirstDefault);
        assert!(pre.blocked, "{pre:?}");
        assert!(!pre.same_version_continuation);
        let err =
            guard_transition(&paths, VERSION, VERSION, TransitionKind::FirstDefault).unwrap_err();
        assert!(
            err.contains("af 0.8.1") && err.contains("no default was activated"),
            "{err}"
        );
        std::fs::remove_dir_all(&foreign_task).unwrap();

        // Corrupt/unreadable Store also blocks FirstDefault for `VERSION`.
        let corrupt = af_state.join("task/local/corrupt-first-default");
        std::fs::create_dir_all(&corrupt).unwrap();
        std::fs::write(corrupt.join("events.sqlite"), b"not-sqlite").unwrap();
        assert!(guard_transition(&paths, VERSION, VERSION, TransitionKind::FirstDefault).is_err());
    }

    #[test]
    fn same_version_update_still_scans_and_blocks_on_unfinished_or_corrupt_stores() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // Idle state allows same-version Update and marks `same_version_continuation = true`.
        let idle = evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::Update);
        assert!(!idle.blocked, "{idle:?}");
        assert!(idle.same_version_continuation, "{idle:?}");
        assert!(guard_transition(&paths, VERSION, VERSION, TransitionKind::Update).is_ok());

        // Corrupt Store blocks `af self update --version <running-version>`.
        let corrupt = af_state.join("task/local/corrupt-same-version");
        std::fs::create_dir_all(&corrupt).unwrap();
        std::fs::write(corrupt.join("events.sqlite"), b"corrupt-bytes").unwrap();
        let corrupt_pre = evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::Update);
        assert!(corrupt_pre.blocked, "{corrupt_pre:?}");
        assert!(!corrupt_pre.same_version_continuation, "{corrupt_pre:?}");
        assert!(
            guard_transition(&paths, VERSION, VERSION, TransitionKind::Update).is_err(),
            "same-version update must refuse on corrupt Store"
        );
        std::fs::remove_dir_all(&corrupt).unwrap();

        // Foreign-writer Store also blocks same-version Update & Channel switch.
        let foreign = af_state.join("task/local/foreign-same-version");
        make_foreign_task_store(&foreign, Some("0.8.1"));
        assert!(evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::Update).blocked);
        assert!(evaluate_preflight(&paths, VERSION, VERSION, TransitionKind::Channel).blocked);
        assert!(guard_transition(&paths, VERSION, VERSION, TransitionKind::Update).is_err());
        assert!(guard_transition(&paths, VERSION, VERSION, TransitionKind::Channel).is_err());
    }

    #[test]
    fn target_owned_exemption_applies_only_to_rollback_never_update_or_channel() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // A Task Store written solely by `0.8.1` (foreign release).
        let foreign = af_state.join("task/local/owned-by-081");
        make_foreign_task_store(&foreign, Some("0.8.1"));

        // Rollback TO sole owner `0.8.1` is permitted.
        let rollback = evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::Rollback);
        assert!(!rollback.blocked, "{rollback:?}");
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::Rollback).is_ok());

        // Update or Channel switch targeting `0.8.1` MUST still refuse fail-closed!
        let update_to_owner = evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::Update);
        assert!(update_to_owner.blocked, "{update_to_owner:?}");
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::Update).is_err());

        let channel_to_owner =
            evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::Channel);
        assert!(channel_to_owner.blocked, "{channel_to_owner:?}");
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::Channel).is_err());

        let first_to_owner =
            evaluate_preflight(&paths, VERSION, "0.8.1", TransitionKind::FirstDefault);
        assert!(first_to_owner.blocked, "{first_to_owner:?}");
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::FirstDefault).is_err());
    }

    #[test]
    fn dot_and_parent_dir_components_cannot_bypass_symlinked_store_checks() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        let real_store = root.path().join("real-store");
        let real_sub = real_store.join("sub");
        let other_dir = root.path().join("other-dir");
        std::fs::create_dir_all(&real_sub).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let store_link = root.path().join("store-link");
        std::os::unix::fs::symlink(&real_store, &store_link).unwrap();
        let sub_link = real_store.join("sub-link");
        std::os::unix::fs::symlink(&other_dir, &sub_link).unwrap();

        // Every dot / trailing-slash / parent-traversal spelling pointing through a symlink
        // MUST fail closed!
        let dot_link = PathBuf::from(format!("{}/.", store_link.display()));
        let double_dot_slash = PathBuf::from(format!("{}/./.", store_link.display()));
        let slash_dot_slash = PathBuf::from(format!("{}///./", store_link.display()));
        let sub_parent = PathBuf::from(format!("{}/sub/..", store_link.display()));
        let sub_parent_dot = PathBuf::from(format!("{}/sub/../.", store_link.display()));
        let sub_parent_other = PathBuf::from(format!("{}/sub/../other-dir", store_link.display()));
        let link_parent = PathBuf::from(format!("{}/..", store_link.display()));
        let real_sub_link_parent = PathBuf::from(format!("{}/sub-link/..", real_store.display()));
        let missing_sub_parent = PathBuf::from(format!("{}/missing-sub/..", real_store.display()));

        for bad in [
            &dot_link,
            &double_dot_slash,
            &slash_dot_slash,
            &sub_parent,
            &sub_parent_dot,
            &sub_parent_other,
            &link_parent,
            &real_sub_link_parent,
            &missing_sub_parent,
        ] {
            assert!(
                reject_symlink_store_path(bad).is_err(),
                "expected rejection for {}",
                bad.display()
            );
            assert!(
                inspect_store_for_pin(bad, "0.8.1").is_some(),
                "pin guard must refuse {}",
                bad.display()
            );
        }

        // Legitimate real directories (including macOS `/var/folders/...`) with `/.` or
        // `sub/..` where no symlink is traversed remain valid.
        let real_dot = PathBuf::from(format!("{}/.", real_store.display()));
        let real_sub_parent = PathBuf::from(format!("{}/sub/..", real_store.display()));
        assert!(reject_symlink_store_path(&real_store).is_ok());
        assert!(reject_symlink_store_path(&real_dot).is_ok());
        assert!(reject_symlink_store_path(&real_sub_parent).is_ok());

        // Discovery through `workspaces.toml` and `stores.toml` MUST reject `/path/store-link/.`,
        // `/path/store-link/./`, and `/path/store-link/sub/..`.
        let proj_dir = af_state.join("project/abcdef0123456789");
        std::fs::create_dir_all(&proj_dir).unwrap();
        drop(EventStore::open(proj_dir.join("events.sqlite")).unwrap());
        for bad_state in [&dot_link, &double_dot_slash, &sub_parent] {
            let ws_toml = format!(
                "version = 1\n\n[[workspaces]]\nid = \"ws-1\"\nlabel = \"main\"\npath = \"{}\"\nstate = \"{}\"\n",
                root.path().join("worktree").display(),
                bad_state.display()
            );
            std::fs::write(proj_dir.join("workspaces.toml"), ws_toml).unwrap();
            let report = scan_active_work(&paths);
            assert!(
                report
                    .items
                    .iter()
                    .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                        && item.id == "workspaces.toml"
                        && item.writer_release.is_none()),
                "workspaces.toml entry {} must fail closed: {report:?}",
                bad_state.display()
            );
            assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        }
        std::fs::remove_dir_all(&proj_dir).unwrap();

        // Registered `stores.toml` Task entry and ReviewRoot entry with `/.` and `/sub/..`.
        for (kind_name, bad_path) in [
            ("task", &dot_link),
            ("task", &sub_parent),
            ("review_root", &dot_link),
        ] {
            let stores_toml = format!(
                "version = 2\n\n[[store]]\npath = \"{}\"\nkind = \"{kind_name}\"\nfirst_use_unix_ms = 1\nlast_use_unix_ms = 1\n",
                bad_path.display()
            );
            std::fs::write(af_state.join("stores.toml"), stores_toml).unwrap();
            let report = scan_active_work(&paths);
            assert!(
                !report.is_empty() && report.items.iter().all(|i| i.writer_release.is_none()),
                "stores.toml {kind_name} entry {} must fail closed: {report:?}",
                bad_path.display()
            );
        }
    }

    #[test]
    fn mixed_writer_task_and_project_stores_with_current_release_fail_closed_before_replay() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();

        // 1. Checkpointed Task Store with valid current EventStore layout, ZERO unfinished Tasks,
        //    and BOTH `VERSION` and foreign `0.8.1` in `store_writers` MUST fail closed BEFORE
        //    replay with `writer_release: None` (blocking even rollback to either release!).
        let mixed_task = af_state.join("task/local/mixed-current-and-foreign");
        std::fs::create_dir_all(mixed_task.join("cas/objects")).unwrap();
        drop(EventStore::open(mixed_task.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(mixed_task.join("events.sqlite")).unwrap();
            conn.execute_batch("DELETE FROM store_writers;").unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(mixed_task.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(mixed_task.join("events.sqlite-shm"));

        let task_report = scan_active_work(&paths);
        assert!(
            task_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "foreign-store"
                    && item.writer_release.is_none()
                    && item.state.contains("multiple releases")
                    && item.state.contains("0.8.1")),
            "mixed [VERSION, 0.8.1] Task Store must fail closed before replay: {task_report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::Rollback).is_err());
        assert!(guard_transition(&paths, "9.9.9", VERSION, TransitionKind::Rollback).is_err());
        std::fs::remove_dir_all(&mixed_task).unwrap();

        // 2. Checkpointed Project Store with valid empty Project log and BOTH `VERSION` and
        //    foreign `0.8.1` in `store_writers` MUST also fail closed before replay!
        let mixed_project = af_state.join("project/fedcba9876543210");
        std::fs::create_dir_all(mixed_project.join("cas/objects")).unwrap();
        drop(EventStore::open(mixed_project.join("events.sqlite")).unwrap());
        {
            let conn = Connection::open(mixed_project.join("events.sqlite")).unwrap();
            conn.execute_batch("DELETE FROM store_writers;").unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES (?1, '{}')",
                [VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO store_writers (af_version, record) VALUES ('0.8.1', '{}')",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let _ = std::fs::remove_file(mixed_project.join("events.sqlite-wal"));
        let _ = std::fs::remove_file(mixed_project.join("events.sqlite-shm"));

        let proj_report = scan_active_work(&paths);
        assert!(
            proj_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "foreign-project-store"
                    && item.writer_release.is_none()
                    && item.state.contains("multiple releases")
                    && item.state.contains("0.8.1")),
            "mixed [VERSION, 0.8.1] Project Store must fail closed before replay: {proj_report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(guard_transition(&paths, VERSION, "0.8.1", TransitionKind::Rollback).is_err());
        assert!(guard_transition(&paths, "9.9.9", VERSION, TransitionKind::Rollback).is_err());
    }

    #[test]
    fn unregistered_default_scenario_dir_with_orphan_wal_or_residual_entries_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let af_state = paths.state_file.parent().unwrap();
        let scenarios_dir = af_state.join("scenarios");
        std::fs::create_dir_all(&scenarios_dir).unwrap();

        // Truly empty `scenarios/` directory with zero entries is still treated as uninitialized.
        assert!(scan_active_work(&paths).is_empty());
        assert!(
            inspect_scenario_store_for_pin_world(&scenarios_dir, true)
                .unwrap()
                .is_none()
        );

        // (a) Non-empty orphan `events.sqlite-wal` (with NO `runs/` and NO `events.sqlite`) MUST
        //     fail closed across discovery, transitions, and pin-guard!
        let orphan_wal = scenarios_dir.join("events.sqlite-wal");
        std::fs::write(&orphan_wal, vec![0x37u8; 4096]).unwrap();
        let wal_report = scan_active_work(&paths);
        assert!(
            wal_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "uncheckpointed-wal"
                    && item.writer_release.is_none()),
            "orphan events.sqlite-wal in default Scenario dir must fail closed: {wal_report:?}"
        );
        assert!(guard_transition(&paths, VERSION, "9.9.9", TransitionKind::Update).is_err());
        assert!(inspect_scenario_store_for_pin_world(&scenarios_dir, true).is_err());
        std::fs::remove_file(&orphan_wal).unwrap();

        // (b) Symlinked `events.sqlite-wal` in `scenarios/` without `runs/` MUST fail closed!
        let target_wal = root.path().join("external.wal");
        std::fs::write(&target_wal, vec![0x11u8; 128]).unwrap();
        std::os::unix::fs::symlink(&target_wal, &orphan_wal).unwrap();
        let sym_report = scan_active_work(&paths);
        assert!(!sym_report.is_empty(), "{sym_report:?}");
        assert!(inspect_scenario_store_for_pin_world(&scenarios_dir, true).is_err());
        std::fs::remove_file(&orphan_wal).unwrap();

        // (c) Residual unexpected file (e.g. `events.sqlite-shm`) in `scenarios/` without `runs/`
        //     MUST fail closed rather than looking uninitialized!
        let orphan_shm = scenarios_dir.join("events.sqlite-shm");
        std::fs::write(&orphan_shm, vec![0x22u8; 64]).unwrap();
        let residual_report = scan_active_work(&paths);
        assert!(
            residual_report
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "scenarios"
                    && item.writer_release.is_none()),
            "residual file in default Scenario dir must fail closed: {residual_report:?}"
        );
        assert!(inspect_scenario_store_for_pin_world(&scenarios_dir, true).is_err());
        std::fs::remove_file(&orphan_shm).unwrap();

        // (d) Valid Scenario Store with `runs/` + companion `events.sqlite` AND a non-empty
        //     companion `events.sqlite-wal` MUST also fail closed!
        make_canonical_scenario_store(&scenarios_dir, &[], &[]);
        assert!(scan_active_work(&paths).is_empty());
        std::fs::write(&orphan_wal, vec![0x99u8; 4096]).unwrap();
        let companion_wal = scan_active_work(&paths);
        assert!(
            companion_wal
                .items
                .iter()
                .any(|item| item.kind == ActiveWorkKind::UnreadableStore
                    && item.id == "uncheckpointed-wal"
                    && item.writer_release.is_none()),
            "companion events.sqlite-wal on Scenario Store must fail closed: {companion_wal:?}"
        );
    }
}
