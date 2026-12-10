//! Read-only inspection snapshots over `afl/store@23` for live monitoring and telemetry export.
//!
//! Every method in this module takes `&Store` and executes `SELECT`-only queries; it never opens
//! a write transaction or mutates store state.

use std::collections::BTreeSet;

use rusqlite::params;

use super::{
    DecisionKey, DecisionStatus, EffectKey, EffectState, FrameKey, MemoryScopeKey, Result, Store,
    read_run,
};

/// Maximum recursion depth when collecting child subruns (matches AFL `max_subrun_depth <= 4`).
pub const MAX_SUBRUN_INSPECT_DEPTH: u8 = 4;

const SPAWN_SUBRUN_OP_ID: &str = "@std/control@1.spawn_subrun@1";
const SUBRUN_RECORD_SCHEMA: &str = "afl/subrun@1";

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

/// Summary of a join barrier observed in checkpoints or durable memory.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BarrierRecord {
    pub name: String,
    pub epoch: i64,
    pub frame: Option<String>,
}

/// Summary of a durable grant or monitor observed in checkpoints/effects.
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

/// Complete read-only snapshot of an AFL run in `afl/store@23`.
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
        let tx = ReadSnapshotTx::begin(self.connection())?;
        let Some(header) = read_run(self.connection(), run_id)? else {
            tx.finish()?;
            return Ok(None);
        };

        let checkpoints = self.list_checkpoints(run_id)?;
        let effects = self.list_effects(run_id)?;
        let decisions = self.list_decisions(run_id)?;
        let memory = self.list_memory_records(run_id)?;
        let barriers = extract_barriers(&checkpoints, &memory);
        let (grants, monitors) = extract_grants_and_monitors(&checkpoints, &effects);

        let mut visited = BTreeSet::new();
        visited.insert(run_id.to_string());
        let subruns = self.collect_subruns(run_id, &checkpoints, &effects, 1, &mut visited)?;
        tx.finish()?;

        Ok(Some(RunSnapshot {
            run_id: run_id.to_string(),
            pin_digest: header.pin_digest,
            header_bytes: header.bytes,
            checkpoints,
            effects,
            decisions,
            memory,
            barriers,
            grants,
            monitors,
            subruns,
        }))
    }

    fn list_checkpoints(&self, run_id: &str) -> Result<Vec<CheckpointRecord>> {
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
        checkpoints: &[CheckpointRecord],
        effects: &[EffectRecord],
        depth: u8,
        visited: &mut BTreeSet<String>,
    ) -> Result<Vec<SubrunNode>> {
        if depth > MAX_SUBRUN_INSPECT_DEPTH {
            return Ok(Vec::new());
        }

        let mut discovered: Vec<(String, Option<String>)> = Vec::new();
        let mut seen_local = BTreeSet::new();

        // 1. Discover child_run_id references only from runtime-owned subrun records:
        //    - checkpoints carrying an explicit `afl/subrun@1` schema tag
        //    - effects with `op_id == "@std/control@1.spawn_subrun@1"` or an `afl/subrun@1` body
        for cp in checkpoints {
            if let Some(child_id) = extract_typed_subrun_child_id(&cp.bytes)
                && seen_local.insert(child_id.clone())
            {
                discovered.push((child_id, Some(cp.frame.as_str().to_string())));
            }
        }
        for eff in effects {
            let Some(bytes) = &eff.completed_bytes else {
                continue;
            };
            let child_id = if eff.op_id == SPAWN_SUBRUN_OP_ID {
                extract_spawn_subrun_child_id(bytes)
            } else {
                extract_typed_subrun_child_id(bytes)
            };
            if let Some(child_id) = child_id
                && seen_local.insert(child_id.clone())
            {
                discovered.push((child_id, Some(eff.frame.as_str().to_string())));
            }
        }

        // 2. Discover runs whose header JSON records `parent_run_id == parent_run_id`.
        let mut stmt = self
            .connection()
            .prepare("SELECT run_id, header FROM runs WHERE run_id <> ?1 ORDER BY run_id ASC")?;
        let rows = stmt.query_map([parent_run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (candidate_id, header_bytes) = row?;
            if let Some((parent, frame)) = extract_parent_link(&header_bytes)
                && parent == parent_run_id
                && seen_local.insert(candidate_id.clone())
            {
                discovered.push((candidate_id, frame));
            }
        }

        discovered.sort_by(|a, b| a.0.cmp(&b.0));

        let mut nodes = Vec::new();
        for (child_id, parent_frame) in discovered {
            // Only accept subruns that actually exist in `runs` and whose stored parent linkage
            // (if present) matches `parent_run_id`.
            let Some(child_header) = read_run(self.connection(), &child_id)? else {
                continue;
            };
            let stored_parent_frame = match extract_parent_link(&child_header.bytes) {
                Some((stored_parent, stored_frame)) => {
                    if stored_parent != parent_run_id {
                        continue;
                    }
                    stored_frame
                }
                None => None,
            };
            if !visited.insert(child_id.clone()) {
                continue;
            }
            let child_checkpoints = self.list_checkpoints(&child_id)?;
            let child_effects = self.list_effects(&child_id)?;
            let child_decisions = self.list_decisions(&child_id)?;
            let pending_decisions = child_decisions
                .iter()
                .filter(|d| matches!(d.status, DecisionDisposition::Pending))
                .count();
            let children = self.collect_subruns(
                &child_id,
                &child_checkpoints,
                &child_effects,
                depth + 1,
                visited,
            )?;
            nodes.push(SubrunNode {
                run_id: child_id,
                parent_frame: parent_frame.or(stored_parent_frame),
                pin_digest: Some(child_header.pin_digest),
                depth,
                checkpoint_count: child_checkpoints.len(),
                pending_decisions,
                children,
            });
        }
        Ok(nodes)
    }
}

fn extract_barriers(
    checkpoints: &[CheckpointRecord],
    memory: &[MemoryRecord],
) -> Vec<BarrierRecord> {
    let mut barriers = Vec::new();
    let mut seen = BTreeSet::new();

    for rec in memory {
        // `barrier_epoch` rows store their allocated epoch (>= 1) in `version`, whereas
        // regular durable memory rows written at a join barrier record it in `join_barrier_epoch`.
        let epoch = if rec.kind == "barrier_epoch" {
            rec.version
        } else if rec.join_barrier_epoch > 0 {
            rec.join_barrier_epoch
        } else {
            continue;
        };
        let key = (
            rec.memory_name.clone(),
            epoch,
            rec.canonical_frame_key.clone(),
        );
        if seen.insert(key) {
            barriers.push(BarrierRecord {
                name: rec.memory_name.clone(),
                epoch,
                frame: rec.canonical_frame_key.clone(),
            });
        }
    }

    for cp in checkpoints {
        let frame_str = cp.frame.as_str();
        if (frame_str.contains("/barrier") || frame_str.contains("#barrier"))
            && seen.insert((frame_str.to_string(), 0, Some(frame_str.to_string())))
        {
            barriers.push(BarrierRecord {
                name: frame_str.to_string(),
                epoch: 0,
                frame: Some(frame_str.to_string()),
            });
        }
    }

    barriers
}

fn extract_grants_and_monitors(
    checkpoints: &[CheckpointRecord],
    effects: &[EffectRecord],
) -> (Vec<ResourceRecord>, Vec<ResourceRecord>) {
    let mut grants = Vec::new();
    let mut monitors = Vec::new();

    for cp in checkpoints {
        let frame = cp.frame.as_str();
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&cp.bytes) {
            if let Some(kind) = json.get("kind").and_then(|v| v.as_str()) {
                let name = json
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(frame)
                    .to_string();
                let state = json
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("recorded")
                    .to_string();
                if kind.contains("grant") {
                    grants.push(ResourceRecord {
                        kind: ResourceKind::Grant,
                        frame: frame.to_string(),
                        name,
                        state,
                    });
                    continue;
                }
                if kind.contains("monitor") {
                    monitors.push(ResourceRecord {
                        kind: ResourceKind::Monitor,
                        frame: frame.to_string(),
                        name,
                        state,
                    });
                    continue;
                }
            }
        }
        if frame.contains("grant") {
            grants.push(ResourceRecord {
                kind: ResourceKind::Grant,
                frame: frame.to_string(),
                name: frame.to_string(),
                state: "checkpointed".to_string(),
            });
        } else if frame.contains("monitor") || frame.contains("#poll") {
            monitors.push(ResourceRecord {
                kind: ResourceKind::Monitor,
                frame: frame.to_string(),
                name: frame.to_string(),
                state: "checkpointed".to_string(),
            });
        }
    }

    for eff in effects {
        let state = format!("{:?}", eff.state).to_lowercase();
        if eff.op_id.contains("grant") {
            grants.push(ResourceRecord {
                kind: ResourceKind::Grant,
                frame: eff.frame.as_str().to_string(),
                name: eff.op_id.clone(),
                state,
            });
        } else if eff.op_id.contains("monitor") {
            monitors.push(ResourceRecord {
                kind: ResourceKind::Monitor,
                frame: eff.frame.as_str().to_string(),
                name: eff.op_id.clone(),
                state,
            });
        }
    }

    (grants, monitors)
}

fn extract_typed_subrun_child_id(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if value.get("schema").and_then(|v| v.as_str()) != Some(SUBRUN_RECORD_SCHEMA) {
        return None;
    }
    value
        .get("child_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_spawn_subrun_child_id(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    value
        .get("child_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_parent_link(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let parent = value
        .get("parent_run_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?
        .to_string();
    let frame = value
        .get("parent_frame")
        .or_else(|| value.get("parent_frame_key"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Some((parent, frame))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ConsumerBinding, EffectRequest, RunHeader};

    fn test_pin() -> String {
        "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef".to_string()
    }

    #[test]
    fn ordinary_effect_or_checkpoint_child_run_id_is_not_treated_as_subrun() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("runs.sqlite");
        let mut store = Store::create(&store_path).unwrap();
        let pin = test_pin();

        store
            .record_run(
                "run-parent",
                &RunHeader {
                    pin_digest: pin.clone(),
                    bytes: br#"{"workflow":"parent"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_run(
                "some-other-run",
                &RunHeader {
                    pin_digest: pin.clone(),
                    bytes: br#"{"workflow":"unrelated"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_run(
                "wrong-parent-child",
                &RunHeader {
                    pin_digest: pin.clone(),
                    bytes: br#"{"workflow":"child","parent_run_id":"different-parent"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_run(
                "spawn-child",
                &RunHeader {
                    pin_digest: pin.clone(),
                    bytes: br#"{"workflow":"child","parent_run_id":"run-parent"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_run(
                "typed-child",
                &RunHeader {
                    pin_digest: pin,
                    bytes: br#"{"workflow":"child"}"#.to_vec(),
                },
            )
            .unwrap();

        // Ordinary effect returning arbitrary `child_run_id` must be ignored.
        let ordinary_eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-ordinary".to_string(),
            },
            run_id: "run-parent".to_string(),
            frame: FrameKey::new("fk1:workflow/open_pr").unwrap(),
            idempotency_key: "idem-ordinary".to_string(),
            consumer: ConsumerBinding {
                op_id: "@af/git@1.open_pr".to_string(),
                args_jcs: br#"{}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&ordinary_eff).unwrap();
        store
            .record_reconciliation(
                &ordinary_eff,
                &EffectState::Completed(br#"{"child_run_id":"some-other-run"}"#.to_vec()),
            )
            .unwrap();

        // Ordinary untyped checkpoint carrying `child_run_id` must be ignored.
        store
            .record_checkpoint(
                "run-parent",
                &FrameKey::new("fk1:workflow/ordinary_step").unwrap(),
                br#"{"child_run_id":"some-other-run"}"#,
            )
            .unwrap();

        // `spawn_subrun@1` pointing to a non-existent run must be ignored.
        let ghost_eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-ghost".to_string(),
            },
            run_id: "run-parent".to_string(),
            frame: FrameKey::new("fk1:workflow/spawn_ghost").unwrap(),
            idempotency_key: "idem-ghost".to_string(),
            consumer: ConsumerBinding {
                op_id: SPAWN_SUBRUN_OP_ID.to_string(),
                args_jcs: br#"{}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&ghost_eff).unwrap();
        store
            .record_reconciliation(
                &ghost_eff,
                &EffectState::Completed(br#"{"child_run_id":"ghost-run"}"#.to_vec()),
            )
            .unwrap();

        // `spawn_subrun@1` pointing to a run belonging to a different parent must be ignored.
        let wrong_parent_eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-wrong-parent".to_string(),
            },
            run_id: "run-parent".to_string(),
            frame: FrameKey::new("fk1:workflow/spawn_wrong").unwrap(),
            idempotency_key: "idem-wrong".to_string(),
            consumer: ConsumerBinding {
                op_id: SPAWN_SUBRUN_OP_ID.to_string(),
                args_jcs: br#"{}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&wrong_parent_eff).unwrap();
        store
            .record_reconciliation(
                &wrong_parent_eff,
                &EffectState::Completed(br#"{"child_run_id":"wrong-parent-child"}"#.to_vec()),
            )
            .unwrap();

        // Legitimate runtime-owned `spawn_subrun@1` effect.
        let spawn_eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-spawn".to_string(),
            },
            run_id: "run-parent".to_string(),
            frame: FrameKey::new("fk1:workflow/spawn_legit").unwrap(),
            idempotency_key: "idem-spawn".to_string(),
            consumer: ConsumerBinding {
                op_id: SPAWN_SUBRUN_OP_ID.to_string(),
                args_jcs: br#"{}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&spawn_eff).unwrap();
        store
            .record_reconciliation(
                &spawn_eff,
                &EffectState::Completed(br#"{"child_run_id":"spawn-child"}"#.to_vec()),
            )
            .unwrap();

        // Legitimate runtime-owned `afl/subrun@1` typed checkpoint.
        store
            .record_checkpoint(
                "run-parent",
                &FrameKey::new("fk1:workflow/typed_spawn").unwrap(),
                br#"{"schema":"afl/subrun@1","child_run_id":"typed-child"}"#,
            )
            .unwrap();

        let snapshot = store.inspect_run("run-parent").unwrap().unwrap();
        let subrun_ids: Vec<&str> = snapshot.subruns.iter().map(|s| s.run_id.as_str()).collect();
        assert_eq!(subrun_ids, vec!["spawn-child", "typed-child"]);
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

        let snapshot = store.inspect_run("run-barrier").unwrap().unwrap();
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
