//! Resolve declared read-only context before a signed inference turn.

use std::{
    cell::Cell,
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use af_connector::Error;
#[cfg(test)]
use afl_engine::{reducer::execution::capture_memory_snapshots, storage::Store};
use afl_engine::{
    reducer::{
        self,
        execution::{AgentMemoryBinding, AgentMemorySnapshot, memory_snapshot_digest},
    },
    storage::MemoryScopeKey,
};
use afl_ir::value::ArtifactRef;
use serde_json::{Value, json};

use super::{LocalGit, digest, refused};
use crate::lang::lifecycle::{io_failure, local_git::mount_error, open_regular};

pub(super) fn check_artifact_directory(directory: &Path) -> super::Result<()> {
    crate::lang::lifecycle::host::require_canonical(directory, "AFL inference artifact directory")?;
    if !std::fs::metadata(directory).map_err(io_failure)?.is_dir() {
        return Err(refused(format!(
            "AFL inference artifact directory '{}' must be a directory",
            directory.display()
        )));
    }
    #[cfg(not(test))]
    crate::lang::lifecycle::host::check_root_directories(&directory.join("artifact"))?;
    Ok(())
}
pub(super) enum PrepareError {
    BudgetExceeded {
        needed_bytes: u64,
        limit_bytes: usize,
    },
    Reducer(reducer::Error),
}

impl From<Error> for PrepareError {
    fn from(error: Error) -> Self {
        Self::Reducer(error.into())
    }
}

impl From<reducer::Error> for PrepareError {
    fn from(error: reducer::Error) -> Self {
        Self::Reducer(error)
    }
}

impl PrepareError {
    fn into_reducer_error(self) -> reducer::Error {
        match self {
            Self::BudgetExceeded { .. } => not_dispatched(Error::MountUnavailable),
            Self::Reducer(err) => not_dispatched(err),
        }
    }

    fn into_subscription_error(self, provider_id: &str) -> reducer::Error {
        match self {
            Self::BudgetExceeded {
                needed_bytes,
                limit_bytes,
            } => not_dispatched(Error::AgentDiagnostic(format!(
                "[E_PROMPT_TOO_LARGE] provider `{provider_id}` mounted context ({needed_bytes} bytes) exceeded request_limit ({limit_bytes} bytes)"
            ))),
            Self::Reducer(err) => not_dispatched(err),
        }
    }
}

/// Whether a preparation step stopped without a verdict: it was interrupted, or a tool or the
/// confinement of the host failed. Such an error keeps the call unresolved.
pub(super) fn undecided(error: &reducer::Error) -> bool {
    matches!(
        error,
        reducer::Error::Connector(
            Error::Cancelled | Error::TimedOut | Error::ConfinementUnavailable | Error::AgentFailed
        )
    )
}

/// Marks an error found before any provider process or request started, so that a refusal fails
/// the call. An undecided error keeps the call unresolved.
pub(in crate::lang::lifecycle) fn not_dispatched(
    error: impl Into<reducer::Error>,
) -> reducer::Error {
    match error.into() {
        error @ reducer::Error::NotDispatched(_) => error,
        error if undecided(&error) => error,
        error => reducer::Error::NotDispatched(Box::new(error)),
    }
}

/// The part of an agent call that runs before any provider process or request starts.
pub(super) struct Preparation(Cell<bool>);

impl Preparation {
    pub(super) fn new() -> Self {
        Self(Cell::new(true))
    }

    /// Call this right before the first provider process or request can start.
    pub(super) fn finish(&self) {
        self.0.set(false);
    }

    /// An authority check depends on what the owner grants later, so its refusal is no verdict.
    pub(super) fn authority<T>(&self, result: reducer::Result<T>) -> reducer::Result<T> {
        if result.is_err() {
            self.finish();
        }
        result
    }
}

/// Runs one agent call. This is the one place that decides what an error means: a refusal during
/// the preparation fails the call, and any error after it leaves the call unresolved.
pub(super) fn prepare_then_run<T>(
    cancellation: &AtomicBool,
    run: impl FnOnce(&Preparation) -> reducer::Result<T>,
) -> reducer::Result<T> {
    let preparation = Preparation::new();
    run(&preparation).map_err(|error| {
        if preparation.0.get() && !cancellation.load(Ordering::Relaxed) {
            return not_dispatched(error);
        }
        match error {
            reducer::Error::NotDispatched(source) => *source,
            error => error,
        }
    })
}

pub(super) fn prepare(
    directory: Option<&Path>,
    arguments: &mut Value,
    limit: usize,
    local_git: Option<&LocalGit<'_>>,
) -> reducer::Result<()> {
    prepare_checked(directory, arguments, limit, local_git)
        .map_err(PrepareError::into_reducer_error)
}

pub(super) fn prepare_for_subscription(
    provider_id: &str,
    directory: Option<&Path>,
    arguments: &mut Value,
    limit: usize,
    local_git: Option<&LocalGit<'_>>,
) -> reducer::Result<()> {
    prepare_checked(directory, arguments, limit, local_git)
        .map_err(|err| err.into_subscription_error(provider_id))
}

fn prepare_checked(
    directory: Option<&Path>,
    arguments: &mut Value,
    limit: usize,
    local_git: Option<&LocalGit<'_>>,
) -> Result<(), PrepareError> {
    let mut include = Vec::new();
    if let Some(fs) = arguments
        .get("context")
        .and_then(|ctx| ctx.get("filesystem"))
        .and_then(Value::as_object)
    {
        let cwd = fs.get("cwd").and_then(Value::as_str).unwrap_or(".");
        let mut lines = vec![
            "[AF WORKSPACE]".to_owned(),
            "workspace_root: \".\"".to_owned(),
            format!("cwd: {cwd:?}"),
            "mode: read_only".to_owned(),
            "entries:".to_owned(),
        ];
        if let Some(entries) = fs.get("entries").and_then(Value::as_object) {
            for (path, entry) in entries {
                let kind = entry
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let access = entry
                    .get("access")
                    .and_then(Value::as_str)
                    .unwrap_or("read_only");
                let source = entry.get("source").and_then(Value::as_str).unwrap_or("");
                lines.push(format!(
                    "  - {path}: kind={kind} access={access} ref={source}"
                ));
            }
        }
        let header = lines.join("\n");
        if let Some(max_tokens) = arguments
            .get("context")
            .and_then(|ctx| ctx.get("max_tokens"))
            .and_then(Value::as_u64)
        {
            let header_tokens = (header.len() as u64).div_ceil(4);
            if header_tokens > max_tokens {
                return Err(Error::AgentDiagnostic(
                    "E_TOKEN_CEILING_EXCEEDED: pinned workspace header exceeds context max_tokens"
                        .into(),
                )
                .into());
            }
        }
        include.push(json!(header));
    }
    if let Some(role) = arguments.get("role") {
        include.push(json!(format!(
            "Reviewer role: {}",
            role.as_str().ok_or(Error::InvalidDeclaration)?
        )));
    }
    if let Some(input) = arguments.get("input") {
        include.push(json!(format!("Review input: {input}")));
    }
    let context = &mut arguments["context"];
    include.append(
        context["include"]
            .as_array_mut()
            .ok_or(Error::InvalidDeclaration)?,
    );
    let mounts = context["mounts"]
        .as_object()
        .ok_or(Error::InvalidDeclaration)?;
    let mut remaining = u64::try_from(limit).map_err(|_| Error::MountUnavailable)?;
    let mut total_mount_bytes = 0u64;
    for (name, reference) in mounts {
        let reference = ArtifactRef::parse(reference.as_str().ok_or(Error::MountUnavailable)?)
            .ok_or(Error::MountUnavailable)?;
        total_mount_bytes = total_mount_bytes.saturating_add(reference.size);
        remaining = remaining
            .checked_sub(reference.size)
            .ok_or(PrepareError::BudgetExceeded {
                needed_bytes: total_mount_bytes,
                limit_bytes: limit,
            })?;
        let local = match local_git {
            Some(repository) => repository.mount(name, &reference, directory.is_some())?,
            None => None,
        };
        let text = match local {
            Some(bytes) => {
                if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
                    return Err(Error::MountUnavailable.into());
                }
                String::from_utf8(bytes).map_err(|_| Error::MountUnavailable)?
            }
            None => read_text_artifact_inner(directory, &reference)?,
        };
        include.push(json!(format!("Context artifact {name}:\n{text}")));
    }
    context["include"] = Value::Array(include);
    Ok(())
}

#[cfg(test)]
pub(super) fn append_memory_snapshots(
    arguments: &mut Value,
    bindings: &[AgentMemoryBinding],
    store: &Store,
    limit: usize,
) -> reducer::Result<()> {
    if bindings.is_empty() {
        return Ok(());
    }
    if bindings.iter().any(|binding| !binding.read_only) {
        return Err(not_dispatched(Error::InvalidDeclaration));
    }
    let snapshots =
        capture_memory_snapshots(store, bindings, limit).map_err(|error| match error {
            reducer::Error::Invalid(_) => not_dispatched(Error::InvalidDeclaration),
            _ => not_dispatched(Error::MountUnavailable),
        })?;
    append_captured_memory_snapshots(arguments, bindings, &snapshots, limit)
}

/// Renders already-captured read-only memory snapshots (persisted before
/// `reserve_operation`) into `arguments["context"]["include"]` without reading
/// live SQLite memory.
pub(super) fn append_captured_memory_snapshots(
    arguments: &mut Value,
    bindings: &[AgentMemoryBinding],
    snapshots: &[AgentMemorySnapshot],
    limit: usize,
) -> reducer::Result<()> {
    append_captured_memory_snapshots_checked(arguments, bindings, snapshots, limit)
        .map_err(PrepareError::into_reducer_error)
}

pub(super) fn append_captured_memory_snapshots_for_subscription(
    provider_id: &str,
    arguments: &mut Value,
    bindings: &[AgentMemoryBinding],
    snapshots: &[AgentMemorySnapshot],
    limit: usize,
) -> reducer::Result<()> {
    append_captured_memory_snapshots_checked(arguments, bindings, snapshots, limit)
        .map_err(|err| err.into_subscription_error(provider_id))
}

fn append_captured_memory_snapshots_checked(
    arguments: &mut Value,
    bindings: &[AgentMemoryBinding],
    snapshots: &[AgentMemorySnapshot],
    limit: usize,
) -> Result<(), PrepareError> {
    if bindings.is_empty() {
        if !snapshots.is_empty() {
            return Err(Error::InvalidDeclaration.into());
        }
        return Ok(());
    }
    if bindings.len() != snapshots.len() {
        return Err(Error::MountUnavailable.into());
    }
    let include = arguments["context"]["include"]
        .as_array_mut()
        .ok_or(Error::InvalidDeclaration)?;
    let mut remaining = limit;
    let mut total_bytes = 0u64;
    for (binding, snapshot) in bindings.iter().zip(snapshots.iter()) {
        if !binding.read_only
            || !snapshot.read_only
            || binding.name != snapshot.name
            || binding.scope_key != snapshot.scope_key
            || binding.kind != snapshot.kind
            || binding.min_trust != snapshot.min_trust
            || MemoryScopeKey::parse(&snapshot.scope_key).is_err()
            || !matches!(snapshot.kind.as_str(), "key_value" | "event_log")
        {
            return Err(Error::InvalidDeclaration.into());
        }
        let expected_digest = memory_snapshot_digest(
            &snapshot.name,
            &snapshot.scope_key,
            &snapshot.kind,
            &snapshot.min_trust,
            snapshot.read_only,
            &snapshot.entries,
        )
        .map_err(|_| Error::MountUnavailable)?;
        if snapshot.digest != expected_digest {
            return Err(Error::MountUnavailable.into());
        }
        let rendered_payload = json!({
            "memory": snapshot.name,
            "kind": snapshot.kind,
            "min_trust": snapshot.min_trust,
            "read_only": true,
            "entries": snapshot.entries,
        });
        let rendered = format!(
            "Read-only memory {} ({}, min_trust={}):\n{}",
            snapshot.name,
            snapshot.kind,
            snapshot.min_trust,
            serde_json::to_string(&rendered_payload).map_err(|_| Error::MountUnavailable)?
        );
        total_bytes = total_bytes.saturating_add(rendered.len() as u64);
        remaining = remaining
            .checked_sub(rendered.len())
            .ok_or(PrepareError::BudgetExceeded {
                needed_bytes: total_bytes,
                limit_bytes: limit,
            })?;
        include.push(Value::String(rendered));
    }
    Ok(())
}

pub(super) fn read_text_artifact(
    directory: Option<&Path>,
    reference: &ArtifactRef<'_>,
) -> reducer::Result<String> {
    read_text_artifact_inner(directory, reference).map_err(not_dispatched)
}

fn read_text_artifact_inner(
    directory: Option<&Path>,
    reference: &ArtifactRef<'_>,
) -> reducer::Result<String> {
    if !reference.media_type.starts_with("text/") {
        return Err(Error::MountUnavailable.into());
    }
    let filename = reference
        .digest
        .strip_prefix("sha256:")
        .ok_or(Error::MountUnavailable)?;
    let directory = directory.ok_or(Error::MountUnavailable)?;
    let mut bytes = Vec::new();
    open_regular(&directory.join(filename))
        .map_err(mount_error)?
        .take(reference.size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| mount_error(io_failure(error)))?;
    if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
        return Err(Error::MountUnavailable.into());
    }
    String::from_utf8(bytes).map_err(|_| Error::MountUnavailable.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_named_mounts_in_context_order_with_a_shared_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = ("first\n", "second\n");
        let first_id = digest(first.as_bytes());
        let second_id = digest(second.as_bytes());
        let first_path = dir.path().join(&first_id[7..]);
        std::fs::write(&first_path, first).unwrap();
        std::fs::write(dir.path().join(&second_id[7..]), second).unwrap();
        let arguments = json!({
            "role": "Contract reviewer",
            "input": {"focus": "invariants"},
            "context": {
                "include": ["issue title", "checks passed"],
                "mounts": {
                    "z_patch": format!("artifact:{first_id}@text/x-patch:{}", first.len()),
                    "a_requirements": format!("artifact:{second_id}@text/markdown:{}", second.len()),
                }
            }
        });
        let directory = Some(dir.path());
        let limit = first.len() + second.len();
        let mut actual = arguments.clone();
        prepare(directory, &mut actual, limit, None).unwrap();
        assert_eq!(
            actual["context"]["include"],
            json!([
                "Reviewer role: Contract reviewer",
                "Review input: {\"focus\":\"invariants\"}",
                "issue title",
                "checks passed",
                "Context artifact z_patch:\nfirst\n",
                "Context artifact a_requirements:\nsecond\n",
            ])
        );
        assert_eq!(actual["context"]["mounts"], arguments["context"]["mounts"]);
        assert!(matches!(
            prepare(directory, &mut arguments.clone(), limit - 1, None),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));
        assert!(matches!(
            prepare(None, &mut arguments.clone(), limit, None),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));
        std::fs::write(first_path, "wrong\n").unwrap();
        assert!(matches!(
            prepare(directory, &mut arguments.clone(), limit, None),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
                    && !error.stops_teardown()
        ));
    }

    #[test]
    fn missing_text_mount_is_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let id = digest(b"text");
        let mut arguments = json!({
            "context": {
                "include": [],
                "mounts": {"requirements": format!("artifact:{id}@text/plain:4")},
            },
        });
        assert!(matches!(
            prepare(Some(dir.path()), &mut arguments, 4, None),
            Err(reducer::Error::NotDispatched(error))
                if matches!(&*error, reducer::Error::HostUnavailable(message)
                    if message.contains("MountUnavailable"))
        ));
    }

    #[test]
    fn only_a_refusal_during_the_preparation_fails_the_call() {
        let settle = |cancelled: bool, run: &dyn Fn(&Preparation) -> reducer::Result<()>| {
            prepare_then_run(&AtomicBool::new(cancelled), |preparation| run(preparation))
                .unwrap_err()
        };
        let refused = || reducer::Error::from(Error::InvalidDeclaration);
        assert!(matches!(
            settle(false, &|_| Err(refused())),
            reducer::Error::NotDispatched(source)
                if matches!(*source, reducer::Error::Connector(Error::InvalidDeclaration))
        ));
        let unresolved = |error| !matches!(error, reducer::Error::NotDispatched(_));
        assert!(unresolved(settle(true, &|_| Err(refused()))));
        assert!(unresolved(settle(false, &|preparation| {
            preparation.finish();
            Err(not_dispatched(refused()))
        })));
        assert!(unresolved(settle(false, &|preparation| {
            preparation.authority(Err(refused()))
        })));
        for error in [
            Error::Cancelled,
            Error::TimedOut,
            Error::ConfinementUnavailable,
            Error::AgentFailed,
        ] {
            let error = std::cell::RefCell::new(Some(error));
            assert!(unresolved(settle(false, &|_| {
                Err(error.borrow_mut().take().unwrap().into())
            })));
        }
    }

    #[test]
    fn missing_local_diff_mount_is_resumable_without_artifact_directory() {
        use crate::lang::lifecycle::{State, local_git::Configuration};

        let dir = tempfile::tempdir().unwrap();
        let state = State(dir.path().into());
        let git = LocalGit {
            config: Configuration::read_only_git(),
            repository: "owner/repo",
            state: &state,
            run: "fixture",
        };
        let id = digest(b"patch");
        let mut arguments = json!({
            "context": {
                "include": [],
                "mounts": {"diff_patch": format!("artifact:{id}@text/x-patch:5")},
            },
        });
        assert!(matches!(
            prepare(None, &mut arguments.clone(), 5, Some(&git)),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::HostUnavailable(_)) && error.stops_teardown()
        ));

        std::fs::write(dir.path().join(&id[7..]), "patch").unwrap();
        prepare(Some(dir.path()), &mut arguments, 5, Some(&git)).unwrap();
        assert_eq!(
            arguments["context"]["include"],
            json!(["Context artifact diff_patch:\npatch"])
        );
    }

    #[test]
    fn materializes_read_only_memory_snapshots_and_rejects_writable_or_oversized() {
        use afl_engine::storage::{EventLogAppend, FrameKey, RunHeader};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("runs.sqlite")).unwrap();
        store
            .record_run(
                "run-1",
                &RunHeader {
                    pin_digest: digest(b"pin"),
                    bytes: Vec::new(),
                },
            )
            .unwrap();
        let run_scope = MemoryScopeKey::for_run("run-1").unwrap();
        let ent_scope = MemoryScopeKey::for_entity("org:acme", br#""e1""#).unwrap();
        store
            .memory_kv_put(&run_scope, "kv_run", br#""alpha""#, br#""v1""#)
            .unwrap();
        store
            .memory_event_log_append(&EventLogAppend {
                run_id: "run-1",
                scope: &ent_scope,
                memory_name: "log_ent",
                idempotency_key: "ev-1",
                join_barrier_epoch: 0,
                canonical_frame_key: &FrameKey::new("fk1:/step").unwrap(),
                local_seq: 0,
                payload: br#""hello""#,
            })
            .unwrap();

        let bindings = vec![
            AgentMemoryBinding {
                name: "kv_run".into(),
                scope_key: run_scope.as_str().into(),
                kind: "key_value".into(),
                min_trust: "TaskOutput".into(),
                read_only: true,
            },
            AgentMemoryBinding {
                name: "log_ent".into(),
                scope_key: ent_scope.as_str().into(),
                kind: "event_log".into(),
                min_trust: "VerifiedOp".into(),
                read_only: true,
            },
        ];

        let base = json!({"context": {"include": ["prompt"]}});
        let mut actual = base.clone();
        append_memory_snapshots(&mut actual, &bindings, &store, 4096).unwrap();
        let include = actual["context"]["include"].as_array().unwrap();
        assert_eq!(include.len(), 3);
        assert_eq!(include[0], "prompt");
        assert!(include[1].as_str().unwrap().contains("\"key\":\"alpha\""));
        assert!(include[1].as_str().unwrap().contains("\"value\":\"v1\""));
        assert!(
            include[2]
                .as_str()
                .unwrap()
                .contains("\"payload\":\"hello\"")
        );

        // Oversized snapshot fails closed.
        assert!(matches!(
            append_memory_snapshots(&mut base.clone(), &bindings, &store, 16),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));

        // Writable binding fails closed.
        let mut writable = bindings.clone();
        writable[0].read_only = false;
        assert!(matches!(
            append_memory_snapshots(&mut base.clone(), &writable, &store, 4096),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::InvalidDeclaration))
        ));
    }

    #[test]
    fn bounded_streaming_rejects_large_table_without_loading_all_rows() {
        use afl_engine::storage::{EventLogAppend, FrameKey, RunHeader};

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("large.sqlite")).unwrap();
        store
            .record_run(
                "run-large",
                &RunHeader {
                    pin_digest: digest(b"pin"),
                    bytes: Vec::new(),
                },
            )
            .unwrap();
        let scope = MemoryScopeKey::for_run("run-large").unwrap();
        let payload = format!("\"{}\"", "y".repeat(2048));
        for i in 0..250 {
            let key = format!("\"k{i:04}\"");
            store
                .memory_kv_put(&scope, "large_kv", key.as_bytes(), payload.as_bytes())
                .unwrap();
            store
                .memory_event_log_append(&EventLogAppend {
                    run_id: "run-large",
                    scope: &scope,
                    memory_name: "large_log",
                    idempotency_key: &format!("ev-{i:04}"),
                    join_barrier_epoch: 0,
                    canonical_frame_key: &FrameKey::new("fk1:/step").unwrap(),
                    local_seq: i as u64,
                    payload: payload.as_bytes(),
                })
                .unwrap();
        }

        let kv_binding = vec![AgentMemoryBinding {
            name: "large_kv".into(),
            scope_key: scope.as_str().into(),
            kind: "key_value".into(),
            min_trust: "TaskOutput".into(),
            read_only: true,
        }];
        let log_binding = vec![AgentMemoryBinding {
            name: "large_log".into(),
            scope_key: scope.as_str().into(),
            kind: "event_log".into(),
            min_trust: "TaskOutput".into(),
            read_only: true,
        }];

        let base = json!({"context": {"include": ["prompt"]}});
        assert!(matches!(
            append_memory_snapshots(&mut base.clone(), &kv_binding, &store, 4096),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));
        assert!(matches!(
            append_memory_snapshots(&mut base.clone(), &log_binding, &store, 4096),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));
    }

    #[test]
    fn local_git_fallback_allows_large_text_artifacts_and_rejects_absent_repo_trees() {
        let state_dir = tempfile::tempdir().unwrap();
        let artifact_dir = tempfile::tempdir().unwrap();
        let state = crate::lang::lifecycle::State(state_dir.path().to_path_buf());
        let local_git = LocalGit {
            state: &state,
            run: "run-context-fallback",
            repository: "org/repo",
            config: crate::lang::lifecycle::local_git::Configuration::read_only_git(),
        };

        // Non-local-git text/plain mount larger than MAX_DIFF (4 MiB) falls back cleanly.
        let large_text = vec![b'a'; af_connector::MAX_DIFF + 1024];
        let large_id = digest(&large_text);
        std::fs::write(artifact_dir.path().join(&large_id[7..]), &large_text).unwrap();
        let mut large_args = json!({
            "context": {
                "include": [],
                "mounts": {
                    "large_notes": format!("artifact:{large_id}@text/plain:{}", large_text.len()),
                }
            }
        });
        prepare(
            Some(artifact_dir.path()),
            &mut large_args,
            large_text.len(),
            Some(&local_git),
        )
        .expect("oversized text/plain mount must fall back to artifact_directory");
        let included = large_args["context"]["include"][0].as_str().unwrap();
        assert!(included.starts_with("Context artifact large_notes:\n"));
        assert_eq!(
            included.len(),
            "Context artifact large_notes:\n".len() + large_text.len()
        );

        // Absent RepoTree gets Ok(None) from LocalGit::mount and is still refused by
        // read_text_artifact even if a file with that digest exists in artifact_directory.
        let fake_tree = br#"{"schema":"afl/repo-tree@2"}"#;
        let tree_id = digest(fake_tree);
        std::fs::write(artifact_dir.path().join(&tree_id[7..]), fake_tree).unwrap();
        let mut tree_args = json!({
            "context": {
                "include": [],
                "mounts": {
                    "review_snapshot": format!(
                        "artifact:{tree_id}@{}:{}",
                        afl_engine::publication::LOCAL_TREE_MEDIA_TYPE,
                        fake_tree.len()
                    ),
                }
            }
        });
        assert!(matches!(
            prepare(
                Some(artifact_dir.path()),
                &mut tree_args,
                fake_tree.len(),
                Some(&local_git),
            ),
            Err(reducer::Error::NotDispatched(error))
                if matches!(*error, reducer::Error::Connector(Error::MountUnavailable))
        ));
    }
}
