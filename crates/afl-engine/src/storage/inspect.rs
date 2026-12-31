//! Read-only inspection snapshots over `afl/store@24` for live monitoring and telemetry export.
//!
//! Every method in this module takes `&Store` and executes `SELECT`-only queries; it never opens
//! a write transaction or mutates store state.

use std::collections::BTreeSet;

use rusqlite::params;
use sha2::{Digest, Sha256};

use super::{
    DecisionKey, DecisionStatus, EffectKey, EffectState, FrameKey, MemoryScopeKey, Result, Store,
    read_run,
};

/// Maximum recursion depth when collecting child subruns (matches AFL `max_subrun_depth <= 4`).
pub const MAX_SUBRUN_INSPECT_DEPTH: u8 = 4;

const SPAWN_SUBRUN_OP_ID: &str = "@std/control@1.spawn_subrun@1";

/// A single durable checkpoint entry recorded for a run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CheckpointRecord {
    pub frame: FrameKey,
    pub bytes: Vec<u8>,
}

/// A single durable effect entry recorded for a run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EffectRecord {
    pub authority_id: String,
    pub effect_id: String,
    pub idempotency_key: String,
    pub frame: FrameKey,
    pub op_id: String,
    pub state: EffectStateKind,
    pub completed_bytes: Option<Vec<u8>>,
}

/// Serializable summary of an effect's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStateKind {
    Reserved,
    Absent,
    Ambiguous,
    Completed,
}

impl From<&EffectState> for EffectStateKind {
    fn from(value: &EffectState) -> Self {
        match value {
            EffectState::Reserved => Self::Reserved,
            EffectState::Absent => Self::Absent,
            EffectState::Ambiguous => Self::Ambiguous,
            EffectState::Completed(_) => Self::Completed,
        }
    }
}

/// A single durable decision record (pending, revoked, denied, or consumed).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DecisionRecord {
    pub frame: FrameKey,
    pub step_id: String,
    pub nonce: String,
    pub expires_at_ms: i64,
    pub consuming_choice: String,
    pub op_id: String,
    pub status: DecisionDisposition,
}

/// Serializable disposition of a decision row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionDisposition {
    Pending,
    Revoked,
    Denied,
    Consumed {
        receipt_id: String,
        authority_id: String,
        effect_id: String,
    },
}

impl From<DecisionStatus> for DecisionDisposition {
    fn from(status: DecisionStatus) -> Self {
        match status {
            DecisionStatus::Pending => Self::Pending,
            DecisionStatus::Revoked => Self::Revoked,
            DecisionStatus::Denied => Self::Denied,
            DecisionStatus::Consumed { receipt_id, effect } => Self::Consumed {
                receipt_id,
                authority_id: effect.authority_instance_id,
                effect_id: effect.effect_id,
            },
        }
    }
}

/// A single durable memory or barrier-epoch record associated with a run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MemoryRecord {
    pub kind: String,
    pub scope_key: String,
    pub memory_name: String,
    pub seq: i64,
    pub version: i64,
    pub join_barrier_epoch: i64,
    pub canonical_frame_key: Option<String>,
    pub local_seq: i64,
    pub meta: String,
}

/// Summary of an allocated join-barrier epoch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BarrierRecord {
    pub name: String,
    pub epoch: i64,
    pub frame: Option<String>,
}

/// Summary of a grant or monitor backed by a typed runtime record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResourceRecord {
    pub kind: ResourceKind,
    pub frame: String,
    pub name: String,
    pub state: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Grant,
    Monitor,
}

/// Node in the read-only subrun hierarchy rooted at a run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SubrunNode {
    pub run_id: String,
    pub parent_frame: Option<String>,
    pub pin_digest: Option<String>,
    pub depth: u8,
    pub checkpoint_count: usize,
    pub pending_decisions: usize,
    pub children: Vec<SubrunNode>,
}

/// Complete read-only snapshot of an AFL run in `afl/store@24`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RunSnapshot {
    pub run_id: String,
    pub pin_digest: String,
    pub header_bytes: Vec<u8>,
    pub checkpoints: Vec<CheckpointRecord>,
    pub effects: Vec<EffectRecord>,
    pub decisions: Vec<DecisionRecord>,
    pub memory: Vec<MemoryRecord>,
    pub barriers: Vec<BarrierRecord>,
    pub grants: Vec<ResourceRecord>,
    pub monitors: Vec<ResourceRecord>,
    pub subruns: Vec<SubrunNode>,
}

struct ReadSnapshotTx<'a> {
    conn: &'a rusqlite::Connection,
    finished: bool,
}

impl<'a> ReadSnapshotTx<'a> {
    fn begin(conn: &'a rusqlite::Connection) -> Result<Self> {
        conn.execute_batch("BEGIN DEFERRED")?;
        Ok(Self {
            conn,
            finished: false,
        })
    }

    fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }
}

impl Drop for ReadSnapshotTx<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

impl Store {
    /// Captures a read-only snapshot of `run_id` without modifying the database.
    ///
    /// Executes all queries inside a single SQLite `BEGIN DEFERRED` read transaction so every
    /// section of the snapshot observes the same committed database revision.
    ///
    /// Returns `Ok(None)` when `run_id` is not present in the store.
    pub fn inspect_run(&self, run_id: &str) -> Result<Option<RunSnapshot>> {
        self.inspect_run_with(run_id, std::convert::identity)
    }

    /// Project a snapshot while related Store reads still see the same database revision.
    pub fn inspect_run_with<T>(
        &self,
        run_id: &str,
        project: impl FnOnce(RunSnapshot) -> T,
    ) -> Result<Option<T>> {
        let tx = ReadSnapshotTx::begin(self.connection())?;
        let Some(snapshot) = self.load_run_snapshot(run_id)? else {
            tx.finish()?;
            return Ok(None);
        };
        let projected = project(snapshot);
        tx.finish()?;
        Ok(Some(projected))
    }

    /// Execute a read-only projection alongside an optional run snapshot inside
    /// a single SQLite `BEGIN DEFERRED` read transaction so run header, subrun
    /// handoff, terminal, decision, and checkpoint projections all observe the
    /// exact same committed database revision (including for unadmitted subruns
    /// that do not yet have a `runs` row).
    pub fn with_read_transaction<T>(
        &self,
        run_id: &str,
        project: impl FnOnce(Option<RunSnapshot>) -> T,
    ) -> Result<T> {
        let tx = ReadSnapshotTx::begin(self.connection())?;
        let snapshot = self.load_run_snapshot(run_id)?;
        let projected = project(snapshot);
        tx.finish()?;
        Ok(projected)
    }

    fn load_run_snapshot(&self, run_id: &str) -> Result<Option<RunSnapshot>> {
        let Some(header) = read_run(self.connection(), run_id)? else {
            return Ok(None);
        };

        let checkpoints = self.list_checkpoint_records(run_id)?;
        let effects = self.list_effects(run_id)?;
        let decisions = self.list_decisions(run_id)?;
        let memory = self.list_memory_records(run_id)?;
        let barriers = memory
            .iter()
            .filter(|record| record.kind == "barrier_epoch")
            .map(|record| BarrierRecord {
                name: record.memory_name.clone(),
                epoch: record.version,
                frame: record.canonical_frame_key.clone(),
            })
            .collect();

        let mut visited = BTreeSet::new();
        visited.insert(run_id.to_string());
        let subruns = self.collect_subruns(run_id, &effects, 1, &mut visited)?;
        Ok(Some(RunSnapshot {
            run_id: run_id.to_string(),
            pin_digest: header.pin_digest,
            header_bytes: header.bytes,
            checkpoints,
            effects,
            decisions,
            memory,
            barriers,
            // The runtime currently persists no typed grant or monitor transitions.
            grants: Vec::new(),
            monitors: Vec::new(),
            subruns,
        }))
    }

    fn list_checkpoint_records(&self, run_id: &str) -> Result<Vec<CheckpointRecord>> {
        let mut stmt = self.connection().prepare(
            "SELECT frame_key, checkpoint FROM checkpoints
             WHERE run_id = ?1
             ORDER BY frame_key ASC",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (frame, bytes) = row?;
            out.push(CheckpointRecord {
                frame: FrameKey::new(frame)?,
                bytes,
            });
        }
        Ok(out)
    }

    fn list_effects(&self, run_id: &str) -> Result<Vec<EffectRecord>> {
        let mut stmt = self.connection().prepare(
            "SELECT authority_id, effect_id, idem, frame_key, op_id, state, result
             FROM effects
             WHERE run_id = ?1
             ORDER BY frame_key ASC, authority_id ASC, effect_id ASC",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (authority_id, effect_id, idempotency_key, frame_key, op_id, state_str, result) =
                row?;
            let state = match state_str.as_str() {
                "reserved" => EffectStateKind::Reserved,
                "absent" => EffectStateKind::Absent,
                "ambiguous" => EffectStateKind::Ambiguous,
                "completed" => EffectStateKind::Completed,
                _ => return Err(super::Error::Unrecognized),
            };
            out.push(EffectRecord {
                authority_id,
                effect_id,
                idempotency_key,
                frame: FrameKey::new(frame_key)?,
                op_id,
                state,
                completed_bytes: result,
            });
        }
        Ok(out)
    }

    fn list_decisions(&self, run_id: &str) -> Result<Vec<DecisionRecord>> {
        let mut stmt = self.connection().prepare(
            "SELECT d.frame_key, d.step_id, d.nonce, d.expires_at_ms, d.choice, d.op_id,
                    d.revoked, u.receipt_id, u.authority_id, u.effect_id
             FROM decisions AS d
             LEFT JOIN decision_uses AS u
               ON u.run_id = d.run_id
              AND u.frame_key = d.frame_key
              AND u.step_id = d.step_id
              AND u.nonce = d.nonce
             WHERE d.run_id = ?1
             ORDER BY d.frame_key ASC, d.step_id ASC, d.nonce ASC",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                frame_key,
                step_id,
                nonce,
                expires_at_ms,
                consuming_choice,
                op_id,
                revoked,
                receipt_id,
                authority_id,
                effect_id,
            ) = row?;
            let frame = FrameKey::new(frame_key)?;
            let status = if let (Some(receipt_id), Some(authority_id), Some(effect_id)) =
                (receipt_id, authority_id, effect_id)
            {
                DecisionStatus::Consumed {
                    receipt_id,
                    effect: EffectKey {
                        authority_instance_id: authority_id,
                        effect_id,
                    },
                }
            } else {
                match revoked {
                    0 => DecisionStatus::Pending,
                    1 => DecisionStatus::Revoked,
                    2 => DecisionStatus::Denied,
                    _ => return Err(super::Error::Unrecognized),
                }
            };
            // Ensure key structure stays consistent with `DecisionKey`.
            let _key = DecisionKey {
                run_id: run_id.to_string(),
                frame: frame.clone(),
                step_id: step_id.clone(),
                nonce: nonce.clone(),
            };
            out.push(DecisionRecord {
                frame,
                step_id,
                nonce,
                expires_at_ms,
                consuming_choice,
                op_id,
                status: status.into(),
            });
        }
        Ok(out)
    }

    fn list_memory_records(&self, run_id: &str) -> Result<Vec<MemoryRecord>> {
        let run_scope = MemoryScopeKey::for_run(run_id)?;
        let mut stmt = self.connection().prepare(
            "SELECT kind, scope_key, memory_name, seq, version, join_barrier_epoch,
                    canonical_frame_key, local_seq, meta
             FROM memory_store
             WHERE run_id = ?1 OR scope_key = ?2
             ORDER BY kind ASC, memory_name ASC, version ASC, join_barrier_epoch ASC, seq ASC, local_seq ASC",
        )?;
        let rows = stmt.query_map(params![run_id, run_scope.as_str()], |row| {
            Ok(MemoryRecord {
                kind: row.get(0)?,
                scope_key: row.get(1)?,
                memory_name: row.get(2)?,
                seq: row.get(3)?,
                version: row.get(4)?,
                join_barrier_epoch: row.get(5)?,
                canonical_frame_key: row.get(6)?,
                local_seq: row.get(7)?,
                meta: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn collect_subruns(
        &self,
        parent_run_id: &str,
        effects: &[EffectRecord],
        depth: u8,
        visited: &mut BTreeSet<String>,
    ) -> Result<Vec<SubrunNode>> {
        if depth > MAX_SUBRUN_INSPECT_DEPTH {
            return Ok(Vec::new());
        }

        let mut nodes = Vec::new();
        for effect in effects.iter().filter(|effect| {
            effect.op_id == SPAWN_SUBRUN_OP_ID && effect.state == EffectStateKind::Completed
        }) {
            let Some(result) = effect
                .completed_bytes
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<SpawnSubrunResult>(bytes).ok())
            else {
                continue;
            };
            let child_id = result.child_run_id;
            if child_id != bound_subrun_id(parent_run_id, &effect.frame) {
                continue;
            }
            let Some(child_header) = read_run(self.connection(), &child_id)? else {
                continue;
            };
            let Ok(binding) = serde_json::from_slice::<SubrunParent>(&child_header.bytes) else {
                continue;
            };
            if binding.parent_run_id != parent_run_id
                || binding.parent_frame != effect.frame.as_str()
                || !visited.insert(child_id.clone())
            {
                continue;
            }

            let checkpoint_count = self.list_checkpoint_records(&child_id)?.len();
            let pending_decisions = self
                .list_decisions(&child_id)?
                .iter()
                .filter(|d| matches!(d.status, DecisionDisposition::Pending))
                .count();
            let child_effects = self.list_effects(&child_id)?;
            let children = self.collect_subruns(&child_id, &child_effects, depth + 1, visited)?;
            nodes.push(SubrunNode {
                run_id: child_id,
                parent_frame: Some(binding.parent_frame),
                pin_digest: Some(child_header.pin_digest),
                depth,
                checkpoint_count,
                pending_decisions,
                children,
            });
        }
        nodes.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        Ok(nodes)
    }
}

// These read-only projections are only used together, when the stored host effect
// and the child header agree on the identity derived from the parent and frame.
#[derive(serde::Deserialize)]
struct SpawnSubrunResult {
    child_run_id: String,
}

#[derive(serde::Deserialize)]
struct SubrunParent {
    parent_run_id: String,
    parent_frame: String,
}

fn bound_subrun_id(parent_run_id: &str, frame: &FrameKey) -> String {
    let mut hash = Sha256::new();
    hash.update(b"afl/subrun@1");
    hash.update(parent_run_id.as_bytes());
    hash.update(frame.as_str().as_bytes());
    af_contracts::hex::encode(&hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ConsumerBinding, EffectRequest, RunHeader};

    fn test_pin() -> String {
        "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef".to_string()
    }

    #[test]
    fn subrun_requires_a_bound_host_effect_and_matching_child_header() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("runs.sqlite")).unwrap();
        let parent = "run-parent";
        let pin = test_pin();
        let header = |value: serde_json::Value| RunHeader {
            pin_digest: pin.clone(),
            bytes: serde_json::to_vec(&value).unwrap(),
        };
        store
            .record_run(parent, &header(serde_json::json!({})))
            .unwrap();

        for (name, op, stored_parent, stored_frame) in [
            ("genuine", SPAWN_SUBRUN_OP_ID, parent, "fk1:genuine"),
            ("wrong-frame", SPAWN_SUBRUN_OP_ID, parent, "fk1:other"),
            (
                "wrong-parent",
                SPAWN_SUBRUN_OP_ID,
                "other-parent",
                "fk1:wrong-parent",
            ),
            (
                "ordinary",
                "@af/github@2.fetch_issue@2",
                parent,
                "fk1:ordinary",
            ),
            ("header-only", "", parent, "fk1:header-only"),
        ] {
            let frame = FrameKey::new(format!("fk1:{name}")).unwrap();
            let child_id = bound_subrun_id(parent, &frame);
            store
                .record_run(
                    &child_id,
                    &header(serde_json::json!({
                        "parent_run_id": stored_parent,
                        "parent_frame": stored_frame
                    })),
                )
                .unwrap();
            let bytes = serde_json::to_vec(&serde_json::json!({
                "schema": "afl/subrun@1",
                "child_run_id": child_id
            }))
            .unwrap();
            store.record_checkpoint(parent, &frame, &bytes).unwrap();
            if !op.is_empty() {
                let request = EffectRequest {
                    key: EffectKey {
                        authority_instance_id: "auth".into(),
                        effect_id: name.into(),
                    },
                    run_id: parent.into(),
                    frame,
                    idempotency_key: name.into(),
                    consumer: ConsumerBinding {
                        op_id: op.into(),
                        args_jcs: b"{}".to_vec(),
                    },
                };
                assert_eq!(
                    store.reserve_effect(&request).unwrap(),
                    crate::storage::Reservation::Send
                );
                store
                    .record_reconciliation(&request, &EffectState::Completed(bytes))
                    .unwrap();
            }
        }

        let snapshot = store.inspect_run(parent).unwrap().unwrap();
        let [child] = snapshot.subruns.as_slice() else {
            panic!("expected a single bound subrun: {:?}", snapshot.subruns);
        };
        assert_eq!(child.parent_frame.as_deref(), Some("fk1:genuine"));
        assert_eq!(
            child.run_id,
            bound_subrun_id(parent, &FrameKey::new("fk1:genuine").unwrap())
        );
    }

    #[test]
    fn allocated_barrier_epochs_report_monotonic_nonzero_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("runs.sqlite");
        let mut store = Store::create(&store_path).unwrap();

        store
            .record_run(
                "run-barrier",
                &RunHeader {
                    pin_digest: test_pin(),
                    bytes: br#"{"workflow":"barriers"}"#.to_vec(),
                },
            )
            .unwrap();

        let f1 = FrameKey::new("fk1:workflow/join_a").unwrap();
        let f2 = FrameKey::new("fk1:workflow/join_b").unwrap();
        assert_eq!(store.allocate_barrier_epoch("run-barrier", &f1).unwrap(), 1);
        assert_eq!(store.allocate_barrier_epoch("run-barrier", &f2).unwrap(), 2);

        let scope = MemoryScopeKey::for_run("run-barrier").unwrap();
        let item = FrameKey::new("fk1:workflow/join_a/item").unwrap();
        for (seq, name) in ["first_log", "second_log"].into_iter().enumerate() {
            store
                .memory_event_log_append(&super::super::EventLogAppend {
                    run_id: "run-barrier",
                    scope: &scope,
                    memory_name: name,
                    idempotency_key: name,
                    join_barrier_epoch: 1,
                    canonical_frame_key: &item,
                    local_seq: seq as u64,
                    payload: b"{}",
                })
                .unwrap();
        }

        let snapshot = store.inspect_run("run-barrier").unwrap().unwrap();
        assert_eq!(
            snapshot
                .memory
                .iter()
                .filter(|row| row.join_barrier_epoch == 1)
                .count(),
            2
        );
        assert_eq!(snapshot.barriers.len(), 2);
        assert_eq!(snapshot.barriers[0].epoch, 1);
        assert_eq!(
            snapshot.barriers[0].frame.as_deref(),
            Some("fk1:workflow/join_a")
        );
        assert_eq!(snapshot.barriers[1].epoch, 2);
        assert_eq!(
            snapshot.barriers[1].frame.as_deref(),
            Some("fk1:workflow/join_b")
        );
        assert!(
            snapshot.barriers.iter().all(|b| b.epoch > 0),
            "allocated barrier epochs must never be zero: {:?}",
            snapshot.barriers
        );
    }

    #[test]
    fn inspect_run_reads_consistent_snapshot_and_leaves_connection_clean() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("runs.sqlite");
        let mut store = Store::create(&store_path).unwrap();

        store
            .record_run(
                "run-tx",
                &RunHeader {
                    pin_digest: test_pin(),
                    bytes: br#"{"workflow":"tx"}"#.to_vec(),
                },
            )
            .unwrap();

        // Missing run inside read transaction must still close cleanly.
        assert!(store.inspect_run("run-missing").unwrap().is_none());

        // Existing run snapshot succeeds and leaves no open transaction blocking later writes.
        let snap1 = store.inspect_run("run-tx").unwrap().unwrap();
        assert_eq!(snap1.checkpoints.len(), 0);

        store
            .record_checkpoint(
                "run-tx",
                &FrameKey::new("fk1:workflow/step_1").unwrap(),
                br#"{"ok":true}"#,
            )
            .unwrap();
        let snap2 = store.inspect_run("run-tx").unwrap().unwrap();
        assert_eq!(snap2.checkpoints.len(), 1);
    }
}
