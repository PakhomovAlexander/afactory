//! Read-only detection of unfinished work across configured AF Stores before binary mutations.
//!
//! Upgrades, channel switches, rollbacks away from active state, removals, and `--purge`
//! uninstalls must never destroy pending workflows or imply unsupported Store compatibility
//! (ADR-0145). This module inspects configured Task, Review, Scenario, and AFL Stores strictly
//! read-only: it never creates files, never writes `-wal`/`-shm` sidecars when absent, never
//! appends a `store_writers` release marker, never replays events written only by another
//! release, and never migrates or deletes any Store.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, IsTerminal};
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
pub(crate) fn evaluate_preflight(
    paths: &Paths,
    current: &str,
    target: &str,
    kind: TransitionKind,
) -> UpgradePreflight {
    let same_version =
        same_release_target(target, current) && same_release_target(target, running_version());
    if same_version {
        return UpgradePreflight {
            current_version: current.to_string(),
            target_version: target.to_string(),
            same_version_continuation: true,
            blocked: false,
            active_work: ActiveWorkReport::default(),
            safe_choices: Vec::new(),
        };
    }
    let mut outgoing = BTreeSet::new();
    outgoing.insert(current.to_string());
    outgoing.insert(running_version().to_string());
    if let Some(default) = super::default_version(paths) {
        outgoing.insert(default);
    }
    if kind == TransitionKind::Rollback {
        outgoing.remove(target);
    }
    let report = scan_active_work_with_outgoing(paths, &outgoing, false);
    let blocked = !report.blocking_for_target(target).is_empty();
    UpgradePreflight {
        current_version: current.to_string(),
        target_version: target.to_string(),
        same_version_continuation: false,
        blocked,
        active_work: report,
        safe_choices: if blocked {
            safe_choices(current, target)
        } else {
            Vec::new()
        },
    }
}

/// Scan all configured Stores strictly read-only for unfinished work.
///
/// When `include_all_foreign` is `true` (used by `af self status` and `af self uninstall --purge`),
/// Stores written by other releases are also reported when they are non-empty or unreadable; when
/// `false`, foreign Stores without live locks or uncheckpointed WAL frames are reported only if
/// their writer release is in `outgoing_versions`.
pub(crate) fn scan_active_work(paths: &Paths, include_all_foreign: bool) -> ActiveWorkReport {
    let mut outgoing = BTreeSet::new();
    outgoing.insert(running_version().to_string());
    outgoing.insert(VERSION.to_string());
    if let Some(default) = super::default_version(paths) {
        outgoing.insert(default);
    }
    scan_active_work_with_outgoing(paths, &outgoing, include_all_foreign)
}

/// Active-work protection summary for release removal and pruning.
///
/// Whenever unfinished work, live locks, unreadable Stores, or Store discovery failures exist
/// without durable writer provenance (`writer_release: None`), `has_unknown_owner` is `true` so
/// `remove` and `prune` conservatively protect every installed release rather than guessing which
/// binary can resume that work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ActiveReleaseProtection {
    pub(crate) writers: BTreeSet<String>,
    pub(crate) has_unknown_owner: bool,
}

/// Protection summary across all configured Stores for `af self remove` and `af self prune`.
pub(crate) fn active_release_protection(paths: &Paths) -> ActiveReleaseProtection {
    let mut protection = ActiveReleaseProtection::default();
    for item in scan_active_work(paths, true).items {
        match item.writer_release {
            Some(writer) => {
                protection.writers.insert(writer);
            }
            None => {
                protection.has_unknown_owner = true;
            }
        }
    }
    protection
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

/// Scan configured Stores under `paths`' state root (and `stores.toml` / Project `workspaces.toml`)
/// strictly read-only. Never mutates or creates any file or database.
fn scan_active_work_with_outgoing(
    paths: &Paths,
    outgoing_versions: &BTreeSet<String>,
    include_all_foreign: bool,
) -> ActiveWorkReport {
    let Some((state_home, af_state)) = state_roots_from_paths(paths) else {
        return ActiveWorkReport::default();
    };
    let mut report = ActiveWorkReport::default();
    let now_ms = unix_now_ms();
    let stores = discover_stores(&state_home, &af_state, &mut report.items);

    for store_dir in &stores.task_stores {
        inspect_task_store(
            store_dir,
            outgoing_versions,
            include_all_foreign,
            now_ms,
            &mut report.items,
        );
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

/// Inspect a single Task/Review Store strictly read-only to decide whether falling back to a newer
/// binary under an uninstalled older project pin would touch incompatible or unfinished state.
///
/// Permits fallback ONLY when the Store does not yet exist, is a brand-new empty Store without
/// recorded writers or WAL frames, or has a **sole** durable writer matching `running_version()`
/// (and `VERSION`) with an empty WAL and zero unfinished Tasks. Mixed-release writers, non-empty
/// WALs, symlinks, non-regular files, and inspection errors all fail closed.
pub(crate) fn inspect_store_for_pin(store_dir: &Path, pinned_version: &str) -> Option<String> {
    match std::fs::symlink_metadata(store_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "Store {} could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Some(format!(
                "Store {} is a symlink or not a directory",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    if let Some(lock_name) = held_lock_in(store_dir) {
        return Some(format!(
            "Store {} has an active lock ({lock_name})",
            store_dir.display()
        ));
    }
    let events_db = store_dir.join("events.sqlite");
    match std::fs::symlink_metadata(&events_db) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if has_non_empty_wal(&events_db) {
                return Some(format!(
                    "Store {} has uncheckpointed WAL frames without events.sqlite",
                    store_dir.display()
                ));
            }
            return None;
        }
        Err(error) => {
            return Some(format!(
                "Store {} could not be inspected ({error})",
                store_dir.display()
            ));
        }
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            return Some(format!(
                "Store {} has a symlink or non-regular events.sqlite",
                store_dir.display()
            ));
        }
        Ok(_) => {}
    }
    let (writers, has_events, wal_non_empty) = match read_task_store_header(&events_db) {
        Ok(header) => header,
        Err(error) => {
            return Some(format!(
                "Store {} could not be read safely ({error})",
                store_dir.display()
            ));
        }
    };
    if wal_non_empty {
        let writer_note = if writers.is_empty() {
            String::new()
        } else {
            let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" (was written by {list})")
        };
        return Some(format!(
            "Store {} has uncheckpointed WAL frames (events.sqlite-wal){writer_note}",
            store_dir.display()
        ));
    }
    if !has_events && writers.is_empty() {
        return None;
    }
    let running = running_version();
    match sole_durable_writer(&writers, wal_non_empty) {
        Some(writer) if writer == running && writer == VERSION => {}
        Some(writer) => {
            return Some(format!(
                "Store {} was written by af {writer} (this is af {running})",
                store_dir.display()
            ));
        }
        None if writers.is_empty() => {
            return Some(format!(
                "Store {} was written by an older af release (no version marker; this is af {running})",
                store_dir.display()
            ));
        }
        None => {
            let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
            let list = distinct
                .into_iter()
                .map(|w| format!("af {w}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Some(format!(
                "Store {} was written by multiple releases ({list}; unproven mixed-release ownership; this is af {running})",
                store_dir.display()
            ));
        }
    }
    // Solely written by this release with an empty WAL: check whether it holds unfinished Tasks.
    let mut items = Vec::new();
    let outgoing = BTreeSet::from([VERSION.to_string(), pinned_version.to_string()]);
    inspect_task_store(store_dir, &outgoing, true, unix_now_ms(), &mut items);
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

/// Inspect a Project Store's lock, WAL, and writer header strictly immutably before reading its
/// Workspace index during pinned-version fallback checks. Returns `Some(reason)` when the Project
/// Store is locked, unreadable, uncheckpointed, has mixed-release writers, or is not solely owned
/// by `running_version()`.
pub(crate) fn inspect_project_store_header(
    project_dir: &Path,
    _pinned_version: &str,
) -> Option<String> {
    match std::fs::symlink_metadata(project_dir) {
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
    if let Some(lock_name) = held_lock_in(project_dir) {
        return Some(format!(
            "Project Store {} has an active lock ({lock_name})",
            project_dir.display()
        ));
    }
    let events_db = project_dir.join("events.sqlite");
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
    let (writers, has_events, wal_non_empty) = match read_task_store_header(&events_db) {
        Ok(header) => header,
        Err(error) => {
            return Some(format!(
                "Project Store {} could not be read safely ({error})",
                project_dir.display()
            ));
        }
    };
    if wal_non_empty {
        return Some(format!(
            "Project Store {} has uncheckpointed WAL frames (events.sqlite-wal)",
            project_dir.display()
        ));
    }
    if !has_events && writers.is_empty() {
        return None;
    }
    let running = running_version();
    match sole_durable_writer(&writers, wal_non_empty) {
        Some(writer) if writer == running && writer == VERSION => None,
        Some(writer) => Some(format!(
            "Project Store {} was written by af {writer} (this is af {running})",
            project_dir.display()
        )),
        None if writers.is_empty() => Some(format!(
            "Project Store {} was written by an older af release (no version marker; this is af {running})",
            project_dir.display()
        )),
        None => {
            let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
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

/// Guard a default-version transition BEFORE downloading, installing, or mutating symlinks/config.
///
/// Returns `Ok(true)` when the user interactively confirmed proceeding with active work preserved,
/// `Ok(false)` when no active work blocked the transition, and `Err(...)` when refused or
/// cancelled (with zero mutation).
pub(crate) fn guard_transition(
    paths: &Paths,
    current: &str,
    target: &str,
    kind: TransitionKind,
) -> Result<bool, String> {
    let preflight = evaluate_preflight(paths, current, target, kind);
    if !preflight.blocked {
        return Ok(false);
    }
    let blocking = preflight.active_work.blocking_for_target(target);
    let summary = format_refusal(current, target, kind, &blocking);
    if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        eprintln!("{summary}");
        eprint!(
            "af self: keep af {current} and its Store(s) untouched and switch the default to af {target} anyway? \
             (no implicit migration; old Stores stay for af {current} only) [y/N] "
        );
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let mut answer = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|error| format!("reading confirmation: {error}"))?;
        if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(true);
        }
        return Err(format!(
            "{} cancelled — nothing was changed; af {current} remains the default and all Stores are untouched",
            kind.verb()
        ));
    }
    Err(format!(
        "{summary}\nnothing was changed; af {current} remains the default and all Stores are untouched"
    ))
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
        "fix: finish or cancel unfinished work first, or run `af self uninstall` without --purge to remove binaries while preserving all Stores and state"
            .to_string(),
    );
    lines.join("\n")
}

/// Format the preservation notice printed by `af self uninstall` (without `--purge`) when Stores
/// holding unfinished work are left intact on disk.
pub(crate) fn format_uninstall_preserved_notice(report: &ActiveWorkReport) -> String {
    let writers: BTreeSet<&str> = report
        .items
        .iter()
        .filter_map(|item| item.writer_release.as_deref())
        .collect();
    let restore = if writers.is_empty() {
        format!("af self install {}", running_version())
    } else {
        writers
            .into_iter()
            .map(|release| format!("af self install {release}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "preserved {} unfinished item(s) in existing Store(s) untouched; reinstall the original release ({restore}) to continue them",
        report.items.len()
    )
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
                        task_stores.insert(config::canonical_root(&entry.path));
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
                    StoreKind::Project => {
                        project_stores.insert(config::canonical_root(&entry.path));
                    }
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
                    task_stores.insert(config::canonical_root(&workspace_state));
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
                    // An empty `$XDG_STATE_HOME/af/scenarios` directory with no `runs/` and no
                    // `events.sqlite` has never been initialized; if `events.sqlite` exists
                    // without `runs/`, treat it as an incomplete Scenario Store.
                    match std::fs::symlink_metadata(default_scenarios.join("events.sqlite")) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        _ => failures.push(ActiveWorkItem {
                            kind: ActiveWorkKind::UnreadableStore,
                            store: default_scenarios,
                            id: "runs".to_string(),
                            state: "incomplete Scenario Store: runs directory is missing"
                                .to_string(),
                            pending_approval: false,
                            writer_release: None,
                        }),
                    }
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
        scenario_stores,
        afl_dirs,
    }
}

fn child_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_dir() && !kind.is_symlink() {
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

pub(crate) fn has_non_empty_wal(path: &Path) -> bool {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    std::fs::symlink_metadata(&wal)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink() && meta.len() > 0)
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

/// First held `*.lock` file directly inside `dir`, probed without creating any file.
fn held_lock_in(dir: &Path) -> Option<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "lock")
            && is_regular_file(&path)
            && crate::storage::lock_held(&path)
        {
            return Some(entry.file_name().to_string_lossy().into_owned());
        }
    }
    None
}

/// First held AFL lock file directly inside `dir` (`runs.sqlite-afl-subrun`, any `*-afl-subrun`,
/// or `*.lock`), probed strictly read-only without creating any file.
fn held_afl_lock_in(dir: &Path) -> Option<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_afl_lock = name.ends_with("-afl-subrun")
            || path
                .extension()
                .is_some_and(|extension| extension == "lock");
        if is_afl_lock && is_regular_file(&path) && crate::storage::lock_held(&path) {
            return Some(name);
        }
    }
    None
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

// ------------------------------------------------------------------------------------------
// Task / Review Store inspection (strictly read-only; never replays foreign-release schemas)

fn read_task_store_header(events_db: &Path) -> Result<(Vec<String>, bool, bool), String> {
    let wal_non_empty = has_non_empty_wal(events_db);
    let conn = open_sqlite_immutable(events_db)?;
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
            .prepare("SELECT af_version FROM store_writers ORDER BY rowid ASC")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        for row in rows {
            writers.push(row.map_err(|error| error.to_string())?);
        }
    }
    let has_events_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'events')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let has_events = if has_events_table {
        conn.query_row("SELECT EXISTS(SELECT 1 FROM events)", [], |row| {
            row.get::<_, bool>(0)
        })
        .map_err(|error| error.to_string())?
    } else {
        false
    };
    Ok((writers, has_events, wal_non_empty))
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

fn inspect_task_store(
    store_dir: &Path,
    outgoing_versions: &BTreeSet<String>,
    include_all_foreign: bool,
    now_ms: u64,
    out: &mut Vec<ActiveWorkItem>,
) {
    let events_db = store_dir.join("events.sqlite");
    let header = match std::fs::symlink_metadata(&events_db) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            Some(read_task_store_header(&events_db))
        }
        Ok(_) => Some(Err(
            "events.sqlite is a symlink or not a regular file".to_string()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if has_non_empty_wal(&events_db) {
                Some(Err(
                    "dangling uncheckpointed WAL frames (events.sqlite-wal) without events.sqlite"
                        .to_string(),
                ))
            } else {
                None
            }
        }
        Err(error) => Some(Err(format!("cannot inspect events.sqlite: {error}"))),
    };

    if let Some(lock_name) = held_lock_in(store_dir) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::StoreLock,
            store: store_dir.to_path_buf(),
            id: lock_name,
            state: "live Store lock held by a running process".to_string(),
            pending_approval: false,
            writer_release: None,
        });
    }

    let Some(header) = header else {
        return;
    };
    let (writers, has_events, wal_non_empty) = match header {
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
    if !has_events && !wal_non_empty {
        return;
    }

    // Never drop `?immutable=1` when `-wal` is non-empty; report the uncheckpointed WAL directly
    // from immutable metadata inspection with zero `-shm` sidecar creation and conservative
    // unknown ownership (`writer_release: None`), because the WAL may have been written by a
    // release not yet checkpointed into `store_writers`.
    if wal_non_empty {
        let distinct: BTreeSet<&str> = writers.iter().map(String::as_str).collect();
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

    let unique_writer = sole_durable_writer(&writers, false);
    let written_by_this = writers.iter().any(|writer| writer == VERSION);
    // Never open an old-version Store with a newer binary for event replay (ADR-0145).
    if !writers.is_empty() && !written_by_this {
        if let Some(writer) = unique_writer {
            if include_all_foreign || outgoing_versions.contains(&writer) {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: store_dir.to_path_buf(),
                    id: "foreign-store".to_string(),
                    state: format!(
                        "Store written by af {writer} (not opened by af {VERSION}; finish under af {writer} or retain untouched)"
                    ),
                    pending_approval: false,
                    writer_release: Some(writer),
                });
            }
        } else {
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
                    "Store written by multiple releases ({list}; not opened by af {VERSION}; owner of unfinished work is unproven)"
                ),
                pending_approval: false,
                writer_release: None,
            });
        }
        return;
    }

    // Open unconditionally via `EventStore::open_immutable` (`?immutable=1` only — never falls
    // back to a `-shm`-creating WAL reader even if a writer appends to `-wal` concurrently).
    let store = match EventStore::open_immutable(&events_db) {
        Ok(store) => store,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("Store cannot be read by af {VERSION}: {error}"),
                pending_approval: false,
                writer_release: unique_writer,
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
                writer_release: unique_writer,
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
    // Fail closed if a concurrent writer produced WAL frames while our immutable read ran.
    if has_non_empty_wal(&events_db) {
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
// AFL (`af lang`) Store inspection (strictly immutable; probes live execution locks)

const AFL_TERMINAL_FRAME: &str = "fk1:$cli_terminal";
const AFL_LOCAL_SUBRUN_AUTHORITY: &str = "afl.local.subrun";

fn inspect_afl_dir(afl_dir: &Path, out: &mut Vec<ActiveWorkItem>) {
    if let Some(lock_name) = held_afl_lock_in(afl_dir) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::StoreLock,
            store: afl_dir.to_path_buf(),
            id: lock_name,
            state: "live AFL execution lock held by a running process".to_string(),
            pending_approval: false,
            writer_release: None,
        });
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if has_non_empty_wal(&db_path) {
                out.push(ActiveWorkItem {
                    kind: ActiveWorkKind::UnreadableStore,
                    store: db_path,
                    id: "uncheckpointed-wal".to_string(),
                    state: "AFL Store has uncheckpointed WAL frames (runs.sqlite-wal) without runs.sqlite".to_string(),
                    pending_approval: false,
                    writer_release: None,
                });
            }
        }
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

/// Read unique durable `store_writers` provenance from an AFL SQLite database when present.
///
/// `afl/store@38` does not currently carry a `store_writers` table; when absent or when more than
/// one distinct release has written to the Store, returns `None` (unknown writer ownership) rather
/// than guessing from activation history, file mtimes, or format string alone.
fn durable_afl_writer(conn: &Connection) -> Result<Option<String>, rusqlite::Error> {
    let has_writers_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'store_writers')",
        [],
        |row| row.get(0),
    )?;
    if !has_writers_table {
        return Ok(None);
    }
    let mut stmt = conn.prepare("SELECT af_version FROM store_writers ORDER BY rowid ASC")?;
    let writers: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(sole_durable_writer(&writers, false))
}

fn inspect_afl_store(db_path: &Path, out: &mut Vec<ActiveWorkItem>) {
    let wal_non_empty = has_non_empty_wal(db_path);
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
    let durable_writer = match durable_afl_writer(&conn) {
        Ok(writer) => writer,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-store".to_string(),
                state: format!("unreadable AFL Store provenance: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    // An uncheckpointed WAL invalidates single-writer provenance because WAL frames may come from
    // another release not yet checkpointed into `store_writers`.
    let effective_writer = if wal_non_empty { None } else { durable_writer };
    if format.as_deref() != Some(afl_engine::storage::STORE_ID) {
        // Always emit non-matching AFL Stores with durable provenance (or `None` when unproven):
        // format alone never identifies the exact rollback target, so rollback is allowed only
        // when `effective_writer` durably matches the rollback target (`blocking_for_target`).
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
            writer_release: effective_writer,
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
            writer_release: effective_writer.clone(),
        });
    }
    if has_non_empty_wal(db_path) {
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
    out.extend(pending_items);
}

// ------------------------------------------------------------------------------------------
// Scenario Store inspection (strictly immutable; mirrors `af-scenario`'s journal validation)

const SCENARIO_STORE_SCHEMA: &str = "af/scenario-store@18";

/// Strictly immutable read and canonical validation (`journal` table, row 1 presence, byte limit,
/// SHA-256 digest, canonical `af_scenario::store::World` deserialization, and full
/// `World::validate(&AfHost)` invariants) of a Scenario Store journal, without creating
/// `-wal`/`-shm` sidecars or modifying any files.
fn read_verified_scenario_world(db: &Path) -> Result<af_scenario::store::World, String> {
    let conn = open_sqlite_immutable(db)?;
    let has_journal_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'journal')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("unreadable Scenario Store schema: {error}"))?;
    if !has_journal_table {
        return Err("corrupt Scenario Store: missing `journal` table".to_string());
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
    Ok(world)
}

fn inspect_scenario_store(
    store_dir: &Path,
    is_default_scenarios: bool,
    out: &mut Vec<ActiveWorkItem>,
) {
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
            return;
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
            return;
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
                return;
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("scenario-") && name.ends_with(".lock") {
            has_scenario_lock = true;
        }
        if path
            .extension()
            .is_some_and(|extension| extension == "lock")
            && is_regular_file(&path)
            && crate::storage::lock_held(&path)
        {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::StoreLock,
                store: store_dir.to_path_buf(),
                id: format!("runs/{name}"),
                state: "live Scenario lock held by a running process".to_string(),
                pending_approval: false,
                writer_release: None,
            });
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
            return;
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
            return;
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
                return;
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
                return;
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
            return;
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
            return;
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
            return;
        }
    }

    if has_non_empty_wal(&db) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "uncheckpointed-wal".to_string(),
            state: "Scenario Store has uncheckpointed WAL frames (scenarios.sqlite-wal); finish or checkpoint active runs before changing versions".to_string(),
            pending_approval: false,
            writer_release: None,
        });
        return;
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
        return;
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
            return;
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
            return;
        }
    }

    // Mirror `af_scenario::store::Store::open_inner`: an existing Scenario Store also requires
    // its companion regular `events.sqlite` file.
    match std::fs::symlink_metadata(store_dir.join("events.sqlite")) {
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
            return;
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
            return;
        }
    };
    if has_non_empty_wal(&db) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "uncheckpointed-wal".to_string(),
            state: "Scenario Store gained uncheckpointed WAL frames (scenarios.sqlite-wal) during inspection; finish or checkpoint active runs before changing versions".to_string(),
            pending_approval: false,
            writer_release: None,
        });
        return;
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

        let outgoing = BTreeSet::from(["0.15.0".to_string()]);
        let mut items = Vec::new();
        inspect_task_store(&store_dir, &outgoing, false, unix_now_ms(), &mut items);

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
            "CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
        )
        .unwrap();
        let doc = serde_json::to_string(&world).unwrap();
        let expected = af_scenario::contract::digest(doc.as_bytes());
        conn.execute(
            "INSERT INTO journal VALUES (1, ?1, ?2)",
            rusqlite::params![doc, expected],
        )
        .unwrap();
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

        let outgoing = BTreeSet::from(["0.15.0".to_string()]);
        let mut items = Vec::new();
        inspect_task_store(&task_dir, &outgoing, true, unix_now_ms(), &mut items);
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
                "CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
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
        assert!(sc_items[0].state.contains("unreadable Scenario journal"));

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
        let report = scan_active_work(&paths, true);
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
        let protection = active_release_protection(&paths);
        assert!(
            protection.has_unknown_owner,
            "unknown-ownership blockers must protect all installed releases: {protection:?}"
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

        let outgoing = BTreeSet::from(["0.16.0".to_string()]);
        let mut items = Vec::new();
        inspect_task_store(&store_dir, &outgoing, false, unix_now_ms(), &mut items);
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
}
