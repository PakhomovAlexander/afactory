//! Read-only detection of unfinished work across configured AF Stores before binary mutations.
//!
//! Upgrades, channel switches, rollbacks away from active state, removals, and `--purge`
//! uninstalls must never destroy pending workflows or imply unsupported Store compatibility
//! (ADR-0145). This module inspects configured Task, Review, Scenario, and AFL Stores strictly
//! read-only: it never creates files, never writes `-wal`/`-shm` sidecars when absent, never
//! appends a `store_writers` release marker, never replays events written only by another
//! release, and never migrates or deletes any Store.

use std::collections::BTreeSet;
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
    #[serde(skip_serializing_if = "Option::is_none")]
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

/// Build the three canonical safe choices for transitioning away from `from` toward `target`.
pub(crate) fn safe_choices(from: &str, target: &str) -> Vec<SafeChoice> {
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
    let same_version = target == current && target == running_version();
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

/// Every release version that currently owns unfinished work in any configured Store.
pub(crate) fn active_writer_versions(paths: &Paths) -> BTreeSet<String> {
    scan_active_work(paths, true)
        .items
        .into_iter()
        .filter_map(|item| item.writer_release)
        .collect()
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
    let stores = discover_stores(&state_home, &af_state);

    for store_dir in &stores.task_stores {
        inspect_task_store(
            store_dir,
            outgoing_versions,
            include_all_foreign,
            now_ms,
            &mut report.items,
        );
    }
    for scenario_dir in &stores.scenario_stores {
        inspect_scenario_store(
            scenario_dir,
            outgoing_versions,
            include_all_foreign,
            &mut report.items,
        );
    }
    for afl_db in &stores.afl_stores {
        inspect_afl_store(afl_db, &mut report.items);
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
pub(crate) fn inspect_store_for_pin(store_dir: &Path, pinned_version: &str) -> Option<String> {
    if !store_dir.exists() {
        return None;
    }
    if let Some(lock_name) = held_lock_in(store_dir) {
        return Some(format!(
            "Store {} has an active lock ({lock_name})",
            store_dir.display()
        ));
    }
    let events_db = store_dir.join("events.sqlite");
    let meta = std::fs::symlink_metadata(&events_db).ok()?;
    if !meta.is_file() {
        return None;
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
    if !has_events && !wal_non_empty {
        return None;
    }
    let written_by_this = writers.iter().any(|writer| writer == VERSION);
    if !writers.is_empty() && !written_by_this {
        let writer = writers.last().map(String::as_str).unwrap_or(pinned_version);
        return Some(format!(
            "Store {} was written by af {writer} (this is af {VERSION})",
            store_dir.display()
        ));
    }
    if writers.is_empty() && has_events {
        return Some(format!(
            "Store {} was written by an older af release (no version marker; this is af {VERSION})",
            store_dir.display()
        ));
    }
    // Written by this release: check whether it holds active/unfinished Tasks.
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
    scenario_stores: BTreeSet<PathBuf>,
    afl_stores: BTreeSet<PathBuf>,
}

fn discover_stores(state_home: &Path, af_state: &Path) -> DiscoveredStores {
    let mut task_stores = BTreeSet::new();
    let mut scenario_stores = BTreeSet::new();
    let mut afl_stores = BTreeSet::new();

    for root in [
        af_state.join("task/local"),
        af_state.join("review/campaigns"),
        af_state.join("review/local"),
    ] {
        for dir in child_dirs(&root) {
            task_stores.insert(config::canonical_root(&dir));
        }
    }

    // Project Stores may index Workspace Task Stores outside default roots via `workspaces.toml`.
    let mut project_stores: BTreeSet<PathBuf> = child_dirs(&af_state.join("project"))
        .into_iter()
        .map(|dir| config::canonical_root(&dir))
        .collect();

    if let Ok(registered) = registry::read(&af_state.join("stores.toml")) {
        for entry in registered {
            match entry.kind {
                StoreKind::Task | StoreKind::Review => {
                    task_stores.insert(config::canonical_root(&entry.path));
                }
                StoreKind::ReviewRoot => {
                    for dir in child_dirs(&entry.path) {
                        task_stores.insert(config::canonical_root(&dir));
                    }
                }
                StoreKind::Project => {
                    project_stores.insert(config::canonical_root(&entry.path));
                }
            }
        }
    }

    for project_dir in &project_stores {
        for workspace_state in workspace_states_of(project_dir) {
            task_stores.insert(config::canonical_root(&workspace_state));
        }
    }

    // Default Scenario Store + any registered Store holding `runs/scenarios.sqlite`.
    let default_scenarios = config::canonical_root(&af_state.join("scenarios"));
    if is_regular_file(&default_scenarios.join("runs/scenarios.sqlite")) {
        scenario_stores.insert(default_scenarios);
    }
    for candidate in &task_stores {
        if is_regular_file(&candidate.join("runs/scenarios.sqlite")) {
            scenario_stores.insert(candidate.clone());
        }
    }

    // Default AFL Store (`$XDG_STATE_HOME/afl/runs.sqlite`) and secondary `$XDG_STATE_HOME/af/afl/runs.sqlite`.
    for candidate in [
        state_home.join("afl/runs.sqlite"),
        af_state.join("afl/runs.sqlite"),
    ] {
        if is_regular_file(&candidate) {
            afl_stores.insert(config::canonical_root(&candidate));
        }
    }

    DiscoveredStores {
        task_stores,
        scenario_stores,
        afl_stores,
    }
}

fn child_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
        })
        .map(|entry| entry.path())
        .collect()
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

/// Read a Project Store's `workspaces.toml` read-only (bounded 1 MiB, refusing symlinks) to find
/// Workspace Task Store paths.
fn workspace_states_of(project_dir: &Path) -> Vec<PathBuf> {
    #[derive(serde::Deserialize)]
    struct WorkspacesFile {
        #[serde(default)]
        workspaces: Vec<WorkspaceEntry>,
    }
    #[derive(serde::Deserialize)]
    struct WorkspaceEntry {
        state: PathBuf,
    }
    let path = project_dir.join("workspaces.toml");
    let Ok(text) = config::read_authority(&path) else {
        return Vec::new();
    };
    let Ok(parsed) = toml::from_str::<WorkspacesFile>(&text) else {
        return Vec::new();
    };
    parsed
        .workspaces
        .into_iter()
        .map(|entry| entry.state)
        .collect()
}

// ------------------------------------------------------------------------------------------
// Strictly read-only SQLite helpers

/// Open an existing SQLite database strictly read-only without creating `-wal` or `-shm` files.
///
/// Mirrors `EventStore::open_unchanged`: when no non-empty `-wal` file is present, uses
/// `?immutable=1` so SQLite takes no locks and performs zero filesystem writes; otherwise opens
/// `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NOFOLLOW` with `PRAGMA query_only = ON`.
fn open_sqlite_unchanged(path: &Path) -> Result<Connection, String> {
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
    let wal_non_empty = has_non_empty_wal(&resolved);
    let conn = if wal_non_empty {
        Connection::open_with_flags(
            &resolved,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?
    } else {
        let uri = immutable_uri(&resolved);
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| error.to_string())?
    };
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|error| error.to_string())?;
    conn.pragma_update(None, "query_only", true)
        .map_err(|error| error.to_string())?;
    Ok(conn)
}

fn has_non_empty_wal(path: &Path) -> bool {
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
    let conn = open_sqlite_unchanged(events_db)?;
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

fn inspect_task_store(
    store_dir: &Path,
    outgoing_versions: &BTreeSet<String>,
    include_all_foreign: bool,
    now_ms: u64,
    out: &mut Vec<ActiveWorkItem>,
) {
    let events_db = store_dir.join("events.sqlite");
    let header = if is_regular_file(&events_db) {
        Some(read_task_store_header(&events_db))
    } else {
        None
    };
    let latest_writer = header
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .and_then(|(writers, _, _)| writers.last().cloned());

    if let Some(lock_name) = held_lock_in(store_dir) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::StoreLock,
            store: store_dir.to_path_buf(),
            id: lock_name,
            state: "live Store lock held by a running process".to_string(),
            pending_approval: false,
            writer_release: latest_writer.clone(),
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

    let written_by_this = writers.iter().any(|writer| writer == VERSION);
    // Never open an old-version Store with a newer binary for event replay (ADR-0145).
    if !writers.is_empty() && !written_by_this {
        let writer = writers.last().cloned().unwrap_or_default();
        if wal_non_empty {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "uncheckpointed-wal".to_string(),
                state: format!(
                    "uncheckpointed Store written by af {writer}; finish under af {writer} (no implicit migration)"
                ),
                pending_approval: false,
                writer_release: Some(writer),
            });
        } else if include_all_foreign || outgoing_versions.contains(&writer) {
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
        return;
    }

    // Unmarked legacy Store: check for unknown event types before attempting any Task projection.
    let store = match EventStore::open_unchanged(&events_db) {
        Ok(store) => store,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "events.sqlite".to_string(),
                state: format!("Store cannot be read by af {VERSION}: {error}"),
                pending_approval: false,
                writer_release: latest_writer,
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
                writer_release: latest_writer,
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
                writer_release: latest_writer,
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
                writer_release: latest_writer,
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
                writer_release: latest_writer,
            });
            return;
        }
    };
    let writer_label = latest_writer.or_else(|| Some(running_version().to_string()));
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
// AFL (`af lang`) Store inspection (strictly read-only)

const AFL_TERMINAL_FRAME: &str = "fk1:$cli_terminal";
const AFL_LOCAL_SUBRUN_AUTHORITY: &str = "afl.local.subrun";

fn inspect_afl_store(db_path: &Path, out: &mut Vec<ActiveWorkItem>) {
    let conn = match open_sqlite_unchanged(db_path) {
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
    let format: Option<String> = conn
        .query_row("SELECT format FROM store_identity LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()
        .ok()
        .flatten();
    if format.as_deref() != Some(afl_engine::storage::STORE_ID) {
        let found = format.as_deref().unwrap_or("unknown");
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: db_path.to_path_buf(),
            id: "afl-store".to_string(),
            state: format!(
                "AFL Store format `{found}` differs from this release (`{}`; no implicit migration)",
                afl_engine::storage::STORE_ID
            ),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }

    let run_ids: Vec<String> = match conn
        .prepare("SELECT run_id FROM runs ORDER BY run_id ASC")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        }) {
        Ok(ids) => ids,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: db_path.to_path_buf(),
                id: "afl-runs".to_string(),
                state: format!("cannot inspect AFL runs: {error}"),
                pending_approval: false,
                writer_release: Some(running_version().to_string()),
            });
            return;
        }
    };

    for run_id in run_ids {
        let has_terminal: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2)",
                rusqlite::params![&run_id, AFL_TERMINAL_FRAME],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let settled_subrun: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM effects WHERE authority_id = ?1 AND effect_id = ?2 AND state = 'completed')",
                rusqlite::params![AFL_LOCAL_SUBRUN_AUTHORITY, &run_id],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let denied_structural: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM decisions WHERE run_id = ?1 AND op_id = ?2 AND revoked = 2)",
                rusqlite::params![&run_id, afl_engine::approval::STRUCTURAL_DECISION_OP],
                |row| row.get(0),
            )
            .unwrap_or(false);
        let pending_decisions: i64 = conn
            .query_row(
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
            )
            .unwrap_or(0);
        let ambiguous_effects: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM effects WHERE run_id = ?1 AND state = 'ambiguous'",
                rusqlite::params![&run_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let reserved_effects: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM effects WHERE run_id = ?1 AND state = 'reserved'",
                rusqlite::params![&run_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let active_waits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM suspend_waits WHERE run_id = ?1 AND phase IN ('initiating', 'suspended')",
                rusqlite::params![&run_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let active_migrations: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM migrations WHERE source_run_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
                rusqlite::params![&run_id],
                |row| row.get(0),
            )
            .unwrap_or(0);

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
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::AflRun,
            store: db_path.to_path_buf(),
            id: run_id,
            state,
            pending_approval: pending_decisions > 0,
            writer_release: Some(running_version().to_string()),
        });
    }
}

// ------------------------------------------------------------------------------------------
// Scenario Store inspection (strictly read-only)

const SCENARIO_STORE_SCHEMA: &str = "af/scenario-store@18";

fn inspect_scenario_store(
    store_dir: &Path,
    outgoing_versions: &BTreeSet<String>,
    include_all_foreign: bool,
    out: &mut Vec<ActiveWorkItem>,
) {
    let runs_dir = store_dir.join("runs");
    if let Some(lock_name) = held_lock_in(&runs_dir) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::StoreLock,
            store: store_dir.to_path_buf(),
            id: format!("runs/{lock_name}"),
            state: "live Scenario lock held by a running process".to_string(),
            pending_approval: false,
            writer_release: None,
        });
    }
    let db = runs_dir.join("scenarios.sqlite");
    if !is_regular_file(&db) {
        return;
    }
    let marker_path = runs_dir.join("scenario-owner");
    let expected_marker = format!("{SCENARIO_STORE_SCHEMA}\n");
    let marker = std::fs::read_to_string(&marker_path).ok();
    if marker.as_deref() != Some(expected_marker.as_str()) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "scenarios.sqlite".to_string(),
            state: "Scenario Store written by another release (no implicit migration)".to_string(),
            pending_approval: false,
            writer_release: None,
        });
        return;
    }
    let conn = match open_sqlite_unchanged(&db) {
        Ok(conn) => conn,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("unreadable Scenario Store: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let document: Option<String> = conn
        .query_row("SELECT document FROM journal WHERE id = 1", [], |row| {
            row.get(0)
        })
        .optional()
        .ok()
        .flatten();
    let Some(document) = document else {
        return;
    };
    let parsed: serde_json::Value = match serde_json::from_str(&document) {
        Ok(value) => value,
        Err(error) => {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!("corrupt Scenario journal: {error}"),
                pending_approval: false,
                writer_release: None,
            });
            return;
        }
    };
    let schema = parsed.get("schema").and_then(serde_json::Value::as_str);
    let writer_version = parsed
        .get("writer_version")
        .and_then(serde_json::Value::as_str);
    if schema != Some(SCENARIO_STORE_SCHEMA) {
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::UnreadableStore,
            store: store_dir.to_path_buf(),
            id: "scenarios.sqlite".to_string(),
            state: format!(
                "Scenario Store schema `{}` differs from this release (`{SCENARIO_STORE_SCHEMA}`; no implicit migration)",
                schema.unwrap_or("unknown")
            ),
            pending_approval: false,
            writer_release: writer_version.map(str::to_string),
        });
        return;
    }
    if let Some(writer) = writer_version
        && writer != VERSION
    {
        let has_runs = parsed
            .get("runs")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|runs| !runs.is_empty());
        if has_runs && (include_all_foreign || outgoing_versions.contains(writer)) {
            out.push(ActiveWorkItem {
                kind: ActiveWorkKind::UnreadableStore,
                store: store_dir.to_path_buf(),
                id: "scenarios.sqlite".to_string(),
                state: format!(
                    "Scenario Store written by af {writer} (not opened by af {VERSION}; finish under af {writer} or retain untouched)"
                ),
                pending_approval: false,
                writer_release: Some(writer.to_string()),
            });
        }
        return;
    }
    let Some(runs) = parsed.get("runs").and_then(serde_json::Value::as_object) else {
        return;
    };
    for (run_id, run) in runs {
        let status = run
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        if !matches!(status, "ready" | "running" | "waiting") {
            continue;
        }
        let waiting_kind = run
            .get("waiting")
            .and_then(|waiting| waiting.get("kind"))
            .and_then(serde_json::Value::as_str);
        let (state, pending_approval) = match waiting_kind {
            Some("decision") => ("waiting (decision approval)".to_string(), true),
            Some(other) => (format!("waiting ({other})"), false),
            None => (status.to_string(), false),
        };
        out.push(ActiveWorkItem {
            kind: ActiveWorkKind::ScenarioRun,
            store: store_dir.to_path_buf(),
            id: run_id.clone(),
            state,
            pending_approval,
            writer_release: writer_version
                .map(str::to_string)
                .or_else(|| Some(running_version().to_string())),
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
        assert_eq!(sha256(&db_path), before, "AFL Store bytes changed");
        assert!(!root.path().join("runs.sqlite-wal").exists());
        assert!(!root.path().join("runs.sqlite-shm").exists());

        // Incompatible older AFL Store format fails closed without modifying bytes.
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
        assert!(old_items[0].state.contains("afl/store@24"));
        assert_eq!(sha256(&old_db), old_before);
    }

    #[test]
    fn scenario_store_inspection_flags_waiting_decisions_and_ignores_terminal_runs() {
        let root = tempfile::tempdir().unwrap();
        let store_dir = root.path().join("scenarios");
        let runs_dir = store_dir.join("runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::write(
            runs_dir.join("scenario-owner"),
            format!("{SCENARIO_STORE_SCHEMA}\n"),
        )
        .unwrap();
        let db = runs_dir.join("scenarios.sqlite");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE journal (id INTEGER PRIMARY KEY CHECK(id=1), document TEXT NOT NULL, digest TEXT NOT NULL);",
            )
            .unwrap();
            let doc = serde_json::json!({
                "schema": SCENARIO_STORE_SCHEMA,
                "writer_version": VERSION,
                "runs": {
                    "sc-waiting": {
                        "status": "waiting",
                        "waiting": { "kind": "decision", "step": "approve-pr" }
                    },
                    "sc-done": {
                        "status": "succeeded"
                    }
                }
            });
            conn.execute(
                "INSERT INTO journal VALUES (1, ?1, 'digest')",
                [doc.to_string()],
            )
            .unwrap();
        }
        let before = sha256(&db);
        let outgoing = BTreeSet::from([VERSION.to_string()]);
        let mut items = Vec::new();
        inspect_scenario_store(&store_dir, &outgoing, false, &mut items);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].kind, ActiveWorkKind::ScenarioRun, "{items:?}");
        assert_eq!(items[0].id, "sc-waiting");
        assert!(items[0].pending_approval);
        assert_eq!(items[0].state, "waiting (decision approval)");
        assert_eq!(sha256(&db), before);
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
