//! Durable SQLite persistence for 4-state live migration cutovers and the
//! paid-key Copy-on-Write (COW) index backed by `afl/store@38`.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    ConsumerBinding, EffectKey, EffectRequest, EffectState, Error, FrameKey, Result, RunHeader,
    Store,
};

const MAX_COW_LINEAGE_DEPTH: usize = 1024;

/// Durable 4-state live migration cutover state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutoverState {
    CutoverPending,
    Reconciling,
    Committed,
    AbortedUnfenced,
}

impl CutoverState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CutoverPending => "cutover_pending",
            Self::Reconciling => "reconciling",
            Self::Committed => "committed",
            Self::AbortedUnfenced => "aborted_unfenced",
        }
    }

    pub(crate) fn from_str(raw: &str) -> Result<Self> {
        match raw {
            "cutover_pending" => Ok(Self::CutoverPending),
            "reconciling" => Ok(Self::Reconciling),
            "committed" => Ok(Self::Committed),
            "aborted_unfenced" => Ok(Self::AbortedUnfenced),
            _ => Err(Error::Unrecognized),
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::CutoverPending | Self::Reconciling)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::AbortedUnfenced)
    }
}

/// Durable row in the `migrations` ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationRecord {
    pub migration_id: String,
    pub source_run_id: String,
    pub target_run_id: String,
    pub old_pin_digest: String,
    pub new_pin_digest: String,
    pub from_step: String,
    pub fence_owner_id: String,
    pub fence_epoch: u64,
    pub state: CutoverState,
    pub abort_reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub committed_at_ms: Option<i64>,
}

/// Fence status for a run in the Store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunFenceStatus {
    Unfenced,
    CutoverActive {
        migration_id: String,
        fence_owner_id: String,
        fence_epoch: u64,
        state: CutoverState,
    },
    Migrated {
        migration_id: String,
        target_run_id: String,
        fence_epoch: u64,
    },
}

/// Durable paid-key COW lineage pointer (`run_id -> parent_run_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CowLineageEntry {
    pub run_id: String,
    pub parent_run_id: String,
    pub migration_id: String,
    pub generation: u64,
    pub created_at_ms: i64,
}

/// Compact metadata for a settled/paid idempotency key in the COW index.
/// Historical effect payloads are never copied across migrations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidKeyEntry {
    pub origin_run_id: String,
    pub inherited: bool,
    pub authority_instance_id: String,
    pub idempotency_key: String,
    pub effect_id: String,
    pub op_id: String,
    pub args_digest: String,
    pub result_digest: String,
    pub cost_microusd: u64,
    pub recorded_at_ms: i64,
}

/// Input to record a new paid/idempotent key into a run's COW overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaidKeyOverlayRecord {
    pub authority_instance_id: String,
    pub idempotency_key: String,
    pub effect_id: String,
    pub op_id: String,
    pub args_digest: String,
    pub result_digest: String,
    pub cost_microusd: u64,
    pub recorded_at_ms: i64,
}

/// Outcome of writing to the paid-key COW overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaidKeyWrite {
    /// Newly recorded in this run's local COW overlay.
    Recorded,
    /// Already paid in an ancestor run (read-only inherited); identical metadata.
    AlreadyPaidInherited(PaidKeyEntry),
    /// Already paid in this run's local overlay; identical metadata.
    AlreadyPaidLocal(PaidKeyEntry),
}

/// Stored effect summary for migration inspection and reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEffectRecord {
    pub request: EffectRequest,
    pub state: EffectState,
    pub cost_microusd: u64,
}

/// Request to create a new `CutoverPending` migration record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMigrationRow {
    pub migration_id: String,
    pub source_run_id: String,
    pub target_run_id: String,
    pub old_pin_digest: String,
    pub new_pin_digest: String,
    pub from_step: String,
    pub fence_owner_id: String,
    pub now_ms: i64,
}

/// Atomic commit inputs for transitioning `Reconciling -> Committed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitMigrationParams {
    pub migration_id: String,
    pub fence_owner_id: String,
    pub fence_epoch: u64,
    pub target_header: RunHeader,
    /// Optional `(nonce, proof)` to atomically admit the target run's `AuthChallenge`
    /// in `requester_challenges` so `approval::read_run` and `af lang resume` accept it.
    pub target_challenge: Option<(String, Vec<u8>)>,
    pub prefix_checkpoints: Vec<(FrameKey, Vec<u8>)>,
    pub restored_checkpoints: Vec<(FrameKey, Vec<u8>)>,
    pub prefix_obligations: Vec<FrameKey>,
    pub now_ms: i64,
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

pub(crate) fn run_fence_status_tx(conn: &Connection, run_id: &str) -> Result<RunFenceStatus> {
    if let Some((migration_id, target_run_id, fence_epoch)) = conn
        .query_row(
            "SELECT migration_id, target_run_id, fence_epoch FROM migrations
             WHERE source_run_id = ?1 AND state = 'committed'",
            [run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?
    {
        return Ok(RunFenceStatus::Migrated {
            migration_id,
            target_run_id,
            fence_epoch: u64::try_from(fence_epoch).map_err(|_| Error::Unrecognized)?,
        });
    }
    if let Some((migration_id, fence_owner_id, fence_epoch, state_str)) = conn
        .query_row(
            "SELECT migration_id, fence_owner_id, fence_epoch, state FROM migrations
             WHERE source_run_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
            [run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    {
        return Ok(RunFenceStatus::CutoverActive {
            migration_id,
            fence_owner_id,
            fence_epoch: u64::try_from(fence_epoch).map_err(|_| Error::Unrecognized)?,
            state: CutoverState::from_str(&state_str)?,
        });
    }
    Ok(RunFenceStatus::Unfenced)
}

// Each committed cutover creates one immutable parent link. UNION also
// prevents counting any run twice while walking that lineage.
const RUN_LINEAGE: &str = "
    WITH RECURSIVE lineage(run_id) AS (
        VALUES (?1)
        UNION
        SELECT parent_run_id FROM paid_key_cow_lineage JOIN lineage USING (run_id)
    )";

pub(crate) fn lineage_usage(conn: &Connection, run_id: &str) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        &format!(
            "{RUN_LINEAGE}
             SELECT coalesce(sum(cost_microusd), 0), coalesce(sum(tokens), 0)
             FROM operation_attempts JOIN lineage USING (run_id)"
        ),
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn completed_effect_frames(conn: &Connection, run_id: &str) -> Result<Vec<FrameKey>> {
    let mut stmt = conn.prepare(&format!(
        "{RUN_LINEAGE}
         SELECT DISTINCT frame_key FROM effects JOIN lineage USING (run_id)
         WHERE state = 'completed' ORDER BY frame_key"
    ))?;
    stmt.query_map([run_id], |row| row.get::<_, String>(0))?
        .map(|row| FrameKey::new(row?))
        .collect()
}

fn infer_restart_step_tx(
    conn: &Connection,
    run_id: &str,
    old_ir: &afl_ir::Ir,
    new_ir: &afl_ir::Ir,
) -> Result<String> {
    let mut stmt = conn.prepare("SELECT frame_key FROM checkpoints WHERE run_id = ?1")?;
    let checkpoints = stmt
        .query_map([run_id], |row| row.get::<_, String>(0))?
        .map(|row| FrameKey::new(row?))
        .collect::<Result<Vec<_>>>()?;
    let mut preserved = completed_effect_frames(conn, run_id)?;
    // A publication reservation and its dispatch are written together before
    // the remote mutation. Its boundary must survive even before settlement.
    let mut stmt = conn.prepare(
        "SELECT effects.frame_key FROM effects JOIN checkpoints USING (run_id)
         WHERE run_id = ?1 AND effects.state <> 'completed'
           AND effects.op_id IN (?2, ?3)
           AND checkpoints.frame_key = 'fk1:git-publication/' || effects.effect_id",
    )?;
    for frame in stmt.query_map(
        params![run_id, crate::publication::OPEN, crate::publication::MERGE],
        |row| row.get::<_, String>(0),
    )? {
        preserved.push(FrameKey::new(frame?)?);
    }
    crate::migration::verify::infer_from_frames(old_ir, new_ir, &checkpoints, &preserved)
        .ok_or(Error::Invalid("workflow has no restartable steps"))
}

pub(crate) fn lookup_paid_key_tx(
    conn: &Connection,
    run_id: &str,
    authority_instance_id: &str,
    idempotency_key: &str,
) -> Result<Option<PaidKeyEntry>> {
    let mut current = run_id.to_string();
    for depth in 0..=MAX_COW_LINEAGE_DEPTH {
        if depth == MAX_COW_LINEAGE_DEPTH {
            return Err(Error::Invalid("paid-key COW lineage depth exceeded"));
        }
        let inherited = current != run_id;

        if let Some(entry) = conn
            .query_row(
                "SELECT effect_id, op_id, args_digest, result_digest, cost_microusd, recorded_at_ms
                 FROM paid_key_cow_overlay
                 WHERE run_id = ?1 AND authority_id = ?2 AND idem = ?3",
                params![current, authority_instance_id, idempotency_key],
                |row| {
                    let cost: i64 = row.get(4)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        cost,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?
        {
            return Ok(Some(PaidKeyEntry {
                origin_run_id: current,
                inherited,
                authority_instance_id: authority_instance_id.to_string(),
                idempotency_key: idempotency_key.to_string(),
                effect_id: entry.0,
                op_id: entry.1,
                args_digest: entry.2,
                result_digest: entry.3,
                cost_microusd: u64::try_from(entry.4).map_err(|_| Error::Unrecognized)?,
                recorded_at_ms: entry.5,
            }));
        }

        if let Some(row) = conn
            .query_row(
                "SELECT e.effect_id, e.op_id, e.args_jcs, e.result,
                        coalesce(a.cost_microusd, 0)
                 FROM effects e
                 LEFT JOIN operation_attempts a
                   ON a.authority_id = e.authority_id AND a.effect_id = e.effect_id
                 WHERE e.run_id = ?1 AND e.authority_id = ?2 AND e.idem = ?3
                   AND e.state = 'completed'",
                params![current, authority_instance_id, idempotency_key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?
        {
            return Ok(Some(PaidKeyEntry {
                origin_run_id: current,
                inherited,
                authority_instance_id: authority_instance_id.to_string(),
                idempotency_key: idempotency_key.to_string(),
                effect_id: row.0,
                op_id: row.1,
                args_digest: sha256_hex(&row.2),
                result_digest: sha256_hex(&row.3),
                cost_microusd: u64::try_from(row.4).map_err(|_| Error::Unrecognized)?,
                recorded_at_ms: 0,
            }));
        }

        let parent: Option<String> = conn
            .query_row(
                "SELECT parent_run_id FROM paid_key_cow_lineage WHERE run_id = ?1",
                [&current],
                |row| row.get(0),
            )
            .optional()?;
        match parent {
            Some(parent_id) => current = parent_id,
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn read_migration_tx(conn: &Connection, migration_id: &str) -> Result<Option<MigrationRecord>> {
    let row = conn
        .query_row(
            "SELECT migration_id, source_run_id, target_run_id, old_pin_digest, new_pin_digest,
                    from_step, fence_owner_id, fence_epoch, state, abort_reason,
                    created_at_ms, updated_at_ms, committed_at_ms
             FROM migrations WHERE migration_id = ?1",
            [migration_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, i64>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                ))
            },
        )
        .optional()?;
    row.map(decode_migration_row).transpose()
}

type RawMigrationRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    i64,
    i64,
    Option<i64>,
);

fn decode_migration_row(raw: RawMigrationRow) -> Result<MigrationRecord> {
    Ok(MigrationRecord {
        migration_id: raw.0,
        source_run_id: raw.1,
        target_run_id: raw.2,
        old_pin_digest: raw.3,
        new_pin_digest: raw.4,
        from_step: raw.5,
        fence_owner_id: raw.6,
        fence_epoch: u64::try_from(raw.7).map_err(|_| Error::Unrecognized)?,
        state: CutoverState::from_str(&raw.8)?,
        abort_reason: raw.9,
        created_at_ms: raw.10,
        updated_at_ms: raw.11,
        committed_at_ms: raw.12,
    })
}

fn abort_migration_tx(
    conn: &Connection,
    migration_id: &str,
    reason: &str,
    now_ms: i64,
) -> Result<MigrationRecord> {
    conn.execute(
        "UPDATE migrations
             SET state = 'aborted_unfenced', abort_reason = ?2, updated_at_ms = ?3
             WHERE migration_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
        params![migration_id, reason, now_ms],
    )?;
    read_migration_tx(conn, migration_id)?.ok_or(Error::Missing("migration"))
}

fn unsettled_launches(conn: &Connection, run_id: &str) -> Result<(bool, bool)> {
    // Only a reserved attempt with launched = 0 proves that dispatch never
    // became possible. A missing attempt or any other unsettled state is unsafe.
    Ok(conn.query_row(
        "SELECT
             coalesce(max(e.state = 'reserved' AND coalesce(a.launched, 1) = 0), 0),
             coalesce(max(e.state <> 'reserved' OR coalesce(a.launched, 1) <> 0), 0)
         FROM effects e LEFT JOIN operation_attempts a USING (run_id, authority_id, effect_id)
         WHERE e.run_id = ?1 AND e.state <> 'completed'",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn reconciling_owner(
    conn: &Connection,
    migration_id: &str,
    owner: &str,
    epoch: u64,
) -> crate::migration::Result<MigrationRecord> {
    use crate::migration::MigrationError;

    let current = read_migration_tx(conn, migration_id)?
        .ok_or_else(|| MigrationError::MigrationNotFound(migration_id.into()))?;
    if current.state != CutoverState::Reconciling {
        return Err(MigrationError::InvalidStateTransition {
            from: current.state,
            to: CutoverState::Reconciling,
        });
    }
    if current.fence_owner_id != owner || current.fence_epoch != epoch {
        return Err(MigrationError::FenceMismatch {
            expected_owner: current.fence_owner_id,
            expected_epoch: current.fence_epoch,
            actual_owner: owner.into(),
            actual_epoch: epoch,
        });
    }
    Ok(current)
}

impl Store {
    pub(crate) fn completed_effect_frames(&self, run_id: &str) -> Result<Vec<FrameKey>> {
        completed_effect_frames(self.connection(), run_id)
    }

    pub(crate) fn infer_restart_step(
        &self,
        run_id: &str,
        old_ir: &afl_ir::Ir,
        new_ir: &afl_ir::Ir,
    ) -> Result<String> {
        infer_restart_step_tx(self.connection(), run_id, old_ir, new_ir)
    }

    /// Returns the current fence status of `run_id`.
    pub fn run_fence_status(&self, run_id: &str) -> Result<RunFenceStatus> {
        run_fence_status_tx(self.connection(), run_id)
    }

    /// Lists all checkpoints persisted for `run_id`, ordered by `frame_key`.
    pub fn list_checkpoints(&self, run_id: &str) -> Result<Vec<(FrameKey, Vec<u8>)>> {
        let mut stmt = self.connection().prepare(
            "SELECT frame_key, checkpoint FROM checkpoints WHERE run_id = ?1 ORDER BY frame_key",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (frame, bytes) = row?;
            out.push((FrameKey::new(frame)?, bytes));
        }
        Ok(out)
    }

    /// Lists all effect reservations and states recorded for `run_id`.
    pub fn list_run_effects(&self, run_id: &str) -> Result<Vec<RunEffectRecord>> {
        let mut stmt = self.connection().prepare(
            "SELECT e.authority_id, e.effect_id, e.idem, e.frame_key, e.op_id, e.args_jcs,
                    e.state, e.result, coalesce(a.cost_microusd, 0)
             FROM effects e
             LEFT JOIN operation_attempts a
               ON a.authority_id = e.authority_id AND a.effect_id = e.effect_id
             WHERE e.run_id = ?1
             ORDER BY e.frame_key, e.authority_id, e.effect_id",
        )?;
        let rows = stmt.query_map([run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Vec<u8>>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<Vec<u8>>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (auth, eff_id, idem, fk, op_id, args_jcs, state_str, result, cost) = row?;
            let state = match (state_str.as_str(), result) {
                ("reserved", None) => EffectState::Reserved,
                ("absent", None) => EffectState::Absent,
                ("ambiguous", None) => EffectState::Ambiguous,
                ("completed", Some(bytes)) => EffectState::Completed(bytes),
                _ => return Err(Error::Unrecognized),
            };
            out.push(RunEffectRecord {
                request: EffectRequest {
                    key: EffectKey {
                        authority_instance_id: auth,
                        effect_id: eff_id,
                    },
                    run_id: run_id.to_string(),
                    frame: FrameKey::new(fk)?,
                    idempotency_key: idem,
                    consumer: ConsumerBinding { op_id, args_jcs },
                },
                state,
                cost_microusd: u64::try_from(cost).map_err(|_| Error::Unrecognized)?,
            });
        }
        Ok(out)
    }

    /// Reads a migration record by its `migration_id`.
    pub(crate) fn is_committed_migration_target(&self, run_id: &str) -> Result<bool> {
        let found: Option<i64> = self
            .connection()
            .query_row(
                "SELECT 1 FROM migrations WHERE target_run_id = ?1 AND state = 'committed' LIMIT 1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn migration(&self, migration_id: &str) -> Result<Option<MigrationRecord>> {
        read_migration_tx(self.connection(), migration_id)
    }

    /// Reads the currently active (`cutover_pending` or `reconciling`) migration for `source_run_id`.
    pub fn active_migration_for_source(
        &self,
        source_run_id: &str,
    ) -> Result<Option<MigrationRecord>> {
        let id: Option<String> = self
            .connection()
            .query_row(
                "SELECT migration_id FROM migrations
                 WHERE source_run_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
                [source_run_id],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|migration_id| read_migration_tx(self.connection(), &migration_id))
            .transpose()
            .map(Option::flatten)
    }

    /// Lists all migrations referencing `source_run_id`, ordered by `fence_epoch`.
    pub fn migrations_for_source(&self, source_run_id: &str) -> Result<Vec<MigrationRecord>> {
        let mut stmt = self.connection().prepare(
            "SELECT migration_id, source_run_id, target_run_id, old_pin_digest, new_pin_digest,
                    from_step, fence_owner_id, fence_epoch, state, abort_reason,
                    created_at_ms, updated_at_ms, committed_at_ms
             FROM migrations WHERE source_run_id = ?1 ORDER BY fence_epoch ASC",
        )?;
        let rows = stmt.query_map([source_run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_migration_row(row?)?);
        }
        Ok(out)
    }

    /// Begins a new cutover in `CutoverPending`, fencing `source_run_id` with a monotonic `fence_epoch`.
    pub(crate) fn begin_migration_cutover(
        &mut self,
        req: &NewMigrationRow,
    ) -> Result<MigrationRecord> {
        self.begin_migration(req, None)
    }

    pub(crate) fn begin_inferred_migration_cutover(
        &mut self,
        req: &NewMigrationRow,
        old_ir: &afl_ir::Ir,
        new_ir: &afl_ir::Ir,
    ) -> Result<MigrationRecord> {
        self.begin_migration(req, Some((old_ir, new_ir)))
    }

    fn begin_migration(
        &mut self,
        req: &NewMigrationRow,
        infer: Option<(&afl_ir::Ir, &afl_ir::Ir)>,
    ) -> Result<MigrationRecord> {
        if req.migration_id.is_empty()
            || req.source_run_id.is_empty()
            || req.target_run_id.is_empty()
            || req.source_run_id == req.target_run_id
            || req.old_pin_digest.is_empty()
            || req.new_pin_digest.is_empty()
            || req.from_step.is_empty() && infer.is_none()
            || req.fence_owner_id.is_empty()
        {
            return Err(Error::Invalid("migration cutover parameters"));
        }

        let tx = self.writer()?;
        let source_pin: Option<String> = tx
            .query_row(
                "SELECT pin_digest FROM runs WHERE run_id = ?1",
                [&req.source_run_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(source_pin) = source_pin else {
            return Err(Error::Missing("source run"));
        };
        if source_pin != req.old_pin_digest {
            return Err(Error::Conflict("source run pin digest"));
        }
        if tx
            .query_row(
                "SELECT 1 FROM runs WHERE run_id = ?1",
                [&req.target_run_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            return Err(Error::Conflict("target run already exists"));
        }

        // The writer transaction serializes inference and fence installation
        // with source checkpoint writes, effect settlement and launch claims.
        let inferred_step;
        let from_step = if let Some((old_ir, new_ir)) = infer {
            inferred_step = infer_restart_step_tx(&tx, &req.source_run_id, old_ir, new_ir)?;
            &inferred_step
        } else {
            &req.from_step
        };
        if let Some(existing) = read_migration_tx(&tx, &req.migration_id)? {
            if existing.source_run_id == req.source_run_id
                && existing.target_run_id == req.target_run_id
                && existing.old_pin_digest == req.old_pin_digest
                && existing.new_pin_digest == req.new_pin_digest
                && existing.from_step == *from_step
                && existing.fence_owner_id == req.fence_owner_id
            {
                tx.commit()?;
                return Ok(existing);
            }
            return Err(Error::Conflict("migration_id"));
        }

        match run_fence_status_tx(&tx, &req.source_run_id)? {
            RunFenceStatus::Unfenced => {}
            RunFenceStatus::CutoverActive { .. } | RunFenceStatus::Migrated { .. } => {
                return Err(Error::RunFenced);
            }
        }

        let max_epoch: i64 = tx.query_row(
            "SELECT coalesce(max(fence_epoch), 0) FROM migrations WHERE source_run_id = ?1",
            [&req.source_run_id],
            |row| row.get(0),
        )?;
        let next_epoch = max_epoch
            .checked_add(1)
            .ok_or(Error::Invalid("fence epoch overflow"))?;

        let inserted = tx.execute(
            "INSERT INTO migrations (
                migration_id, source_run_id, target_run_id, old_pin_digest, new_pin_digest,
                from_step, fence_owner_id, fence_epoch, state, abort_reason,
                created_at_ms, updated_at_ms, committed_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'cutover_pending', NULL, ?9, ?9, NULL)",
            params![
                req.migration_id,
                req.source_run_id,
                req.target_run_id,
                req.old_pin_digest,
                req.new_pin_digest,
                from_step,
                req.fence_owner_id,
                next_epoch,
                req.now_ms
            ],
        );
        if let Err(err) = inserted {
            if matches!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            ) {
                return Err(Error::Conflict("migration constraint"));
            }
            return Err(Error::Sqlite(err));
        }

        let record =
            read_migration_tx(&tx, &req.migration_id)?.ok_or(Error::Missing("migration record"))?;
        tx.commit()?;
        Ok(record)
    }

    /// Transitions `CutoverPending -> Reconciling` under matching `(fence_owner_id, fence_epoch)`.
    /// Idempotent if already in `Reconciling` with the same owner and epoch.
    pub fn transition_migration_reconciling(
        &mut self,
        migration_id: &str,
        fence_owner_id: &str,
        fence_epoch: u64,
        now_ms: i64,
    ) -> Result<MigrationRecord> {
        let tx = self.writer()?;
        let current = read_migration_tx(&tx, migration_id)?.ok_or(Error::Missing("migration"))?;
        if current.fence_owner_id != fence_owner_id || current.fence_epoch != fence_epoch {
            return Err(Error::Conflict("migration fence ownership"));
        }
        match current.state {
            CutoverState::Reconciling => {
                tx.commit()?;
                return Ok(current);
            }
            CutoverState::CutoverPending => {
                tx.execute(
                    "UPDATE migrations SET state = 'reconciling', updated_at_ms = ?2
                     WHERE migration_id = ?1 AND state = 'cutover_pending'",
                    params![migration_id, now_ms],
                )?;
            }
            CutoverState::Committed | CutoverState::AbortedUnfenced => {
                return Err(Error::Conflict("migration already terminal"));
            }
        }
        let updated = read_migration_tx(&tx, migration_id)?.ok_or(Error::Missing("migration"))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Atomically takes over an active (`CutoverPending` or `Reconciling`) migration fence
    /// during crash recovery by incrementing `fence_epoch` and assigning `new_fence_owner_id`.
    /// Terminal migrations (`Committed` or `AbortedUnfenced`) are returned unchanged.
    pub fn takeover_migration_fence(
        &mut self,
        migration_id: &str,
        new_fence_owner_id: &str,
        now_ms: i64,
    ) -> Result<MigrationRecord> {
        if new_fence_owner_id.is_empty() {
            return Err(Error::Invalid("fence_owner_id"));
        }
        let tx = self.writer()?;
        let current = read_migration_tx(&tx, migration_id)?.ok_or(Error::Missing("migration"))?;
        if current.state.is_terminal() {
            tx.commit()?;
            return Ok(current);
        }
        let next_epoch = i64::try_from(current.fence_epoch)
            .map_err(|_| Error::Invalid("fence epoch overflow"))?
            .checked_add(1)
            .ok_or(Error::Invalid("fence epoch overflow"))?;
        tx.execute(
            "UPDATE migrations SET fence_owner_id = ?2, fence_epoch = ?3, updated_at_ms = ?4
             WHERE migration_id = ?1 AND state IN ('cutover_pending', 'reconciling')",
            params![migration_id, new_fence_owner_id, next_epoch, now_ms],
        )?;
        let updated = read_migration_tx(&tx, migration_id)?.ok_or(Error::Missing("migration"))?;
        tx.commit()?;
        Ok(updated)
    }

    pub(crate) fn abort_migration_with_unlaunched_effects(
        &mut self,
        migration_id: &str,
        owner: &str,
        epoch: u64,
        now_ms: i64,
    ) -> crate::migration::Result<Option<MigrationRecord>> {
        let tx = self.writer()?;
        let current = reconciling_owner(&tx, migration_id, owner, epoch)?;
        let (unlaunched, unresolved) = unsettled_launches(&tx, &current.source_run_id)?;
        if !unlaunched || unresolved {
            return Ok(None);
        }
        let aborted = abort_migration_tx(
            &tx,
            migration_id,
            "cutover aborted: source has an unlaunched effect reservation",
            now_ms,
        )?;
        tx.commit()?;
        Ok(Some(aborted))
    }

    pub(crate) fn reconcile_migration_effect(
        &mut self,
        migration_id: &str,
        owner: &str,
        epoch: u64,
        effect: &EffectRequest,
        state: &EffectState,
        checkpoint: Option<&[u8]>,
    ) -> crate::migration::Result<()> {
        let tx = self.writer()?;
        let current = reconciling_owner(&tx, migration_id, owner, epoch)?;
        if current.source_run_id != effect.run_id {
            return Err(Error::Conflict("migration effect source").into());
        }
        Self::reconcile_tx(&tx, effect, state, None)?;
        if let Some(bytes) = checkpoint {
            tx.execute(
                "INSERT INTO checkpoints VALUES (?1, ?2, ?3)",
                params![effect.run_id, effect.frame.as_str(), bytes],
            )
            .map_err(Error::from)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn check_reconciling_owner(
        &self,
        migration: &MigrationRecord,
    ) -> crate::migration::Result<()> {
        let current = reconciling_owner(
            self.connection(),
            &migration.migration_id,
            &migration.fence_owner_id,
            migration.fence_epoch,
        )?;
        if current.source_run_id != migration.source_run_id
            || current.old_pin_digest != migration.old_pin_digest
        {
            return Err(Error::Conflict("migration source binding").into());
        }
        Ok(())
    }

    /// Atomically transitions `Reconciling -> Committed`, creating the target run,
    /// copying only the verified committed-prefix checkpoints, establishing the
    /// paid-key COW lineage pointer, and keeping `source_run_id` permanently fenced.
    pub(crate) fn commit_migration_cutover(
        &mut self,
        params: &CommitMigrationParams,
    ) -> Result<MigrationRecord> {
        let tx = self.writer()?;
        let current =
            read_migration_tx(&tx, &params.migration_id)?.ok_or(Error::Missing("migration"))?;
        if current.state == CutoverState::Committed {
            tx.commit()?;
            return Ok(current);
        }
        if current.fence_owner_id != params.fence_owner_id
            || current.fence_epoch != params.fence_epoch
        {
            return Err(Error::Conflict("migration fence ownership"));
        }
        if current.state != CutoverState::Reconciling {
            return Err(Error::Conflict("migration must be in reconciling state"));
        }
        if params.target_header.pin_digest != current.new_pin_digest {
            return Err(Error::Conflict("target header pin_digest"));
        }
        if params.target_header.bytes.is_empty() {
            return Err(Error::Conflict("empty target run header"));
        }

        // Fail closed inside the commit transaction if any effect on source_run_id is unsettled.
        let unsettled: i64 = tx.query_row(
            "SELECT count(*) FROM effects WHERE run_id = ?1 AND state <> 'completed'",
            [&current.source_run_id],
            |row| row.get(0),
        )?;
        if unsettled > 0 {
            return Err(Error::Conflict("unreconciled source effects"));
        }

        for (frame, bytes) in &params.restored_checkpoints {
            tx.execute(
                "INSERT INTO checkpoints VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
                params![current.source_run_id, frame.as_str(), bytes],
            )?;
        }
        let copied: std::collections::BTreeMap<_, _> = params
            .prefix_checkpoints
            .iter()
            .map(|(frame, bytes)| (frame.as_str(), bytes.as_slice()))
            .collect();
        for frame in completed_effect_frames(&tx, &current.source_run_id)? {
            let checkpoint = super::read_checkpoint(&tx, &current.source_run_id, &frame)?;
            if checkpoint.is_none() || checkpoint.as_deref() != copied.get(frame.as_str()).copied()
            {
                return Err(Error::Conflict(
                    "completed effect must replay a source checkpoint",
                ));
            }
        }

        // Create target run header (and optional admitted requester challenge).
        if let Some((nonce, proof)) = &params.target_challenge {
            if crate::approval::requester::is_local_proof(proof) {
                tx.execute(
                    "INSERT INTO requester_challenges VALUES (?1, ?2, ?3)",
                    params![nonce, params.target_header.bytes, proof],
                )?;
            } else if tx.execute(
                "UPDATE requester_challenges SET proof = ?3
                 WHERE nonce = ?1 AND challenge = ?2 AND proof IS NULL",
                params![nonce, params.target_header.bytes, proof],
            )? != 1
            {
                return Err(Error::ReceiptUsed);
            }
        }
        let admitted_at_ms = params
            .target_challenge
            .as_ref()
            .filter(|_| params.now_ms >= 0)
            .map(|_| params.now_ms);
        if tx.execute(
            "INSERT INTO runs (run_id, pin_digest, header, admitted_at_ms) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (run_id) DO NOTHING",
            params![
                current.target_run_id,
                params.target_header.pin_digest,
                params.target_header.bytes,
                admitted_at_ms
            ],
        )? != 1
        {
            return Err(Error::Conflict("target run already exists"));
        }

        // Copy verified committed-prefix checkpoints into target_run_id.
        for (frame, bytes) in &params.prefix_checkpoints {
            tx.execute(
                "INSERT INTO checkpoints VALUES (?1, ?2, ?3)",
                params![current.target_run_id, frame.as_str(), bytes],
            )?;
            // Copy any durable grant record bound to this copied prefix frame so
            // post-boundary calls can enforce original scope, expiry, and send limits.
            tx.execute(
                "INSERT INTO grants (
                    run_id, frame_key, grant_name, authority_json,
                    scope_jcs, targets_json, max_sends, expires_at_ms
                 )
                 SELECT ?2, frame_key, grant_name, authority_json,
                        scope_jcs, targets_json, max_sends, expires_at_ms
                 FROM grants WHERE run_id = ?1 AND frame_key = ?3
                 ON CONFLICT (run_id, frame_key) DO NOTHING",
                params![current.source_run_id, current.target_run_id, frame.as_str()],
            )?;
        }

        // Copy durable obligation records and settlement state only for obligations
        // belonging to the verified committed prefix; suffix obligations register afresh.
        for frame in &params.prefix_obligations {
            tx.execute(
                "INSERT INTO obligations (run_id, obligation_name, frame_key, on_mode, settled)
                 SELECT ?2, obligation_name, frame_key, on_mode, settled
                 FROM obligations WHERE run_id = ?1 AND frame_key = ?3
                 ON CONFLICT (run_id, frame_key) DO NOTHING",
                params![current.source_run_id, current.target_run_id, frame.as_str()],
            )?;
        }

        // Preserve source run clock continuity (elapsed floor, UTC upper bound, and boot anchors).
        tx.execute(
            "INSERT INTO run_clocks (
                run_id, boot_id, boot_ms, elapsed_ms, utc_upper_ms,
                anchor_boot_ms, anchor_utc_ms, last_raw_utc_ms
             )
             SELECT ?2, boot_id, boot_ms, elapsed_ms, utc_upper_ms,
                    anchor_boot_ms, anchor_utc_ms, last_raw_utc_ms
             FROM run_clocks WHERE run_id = ?1
             ON CONFLICT (run_id) DO NOTHING",
            params![current.source_run_id, current.target_run_id],
        )?;

        // Compute generation for paid-key COW lineage pointer (O(1), zero payload copy).
        let parent_gen: i64 = tx
            .query_row(
                "SELECT generation FROM paid_key_cow_lineage WHERE run_id = ?1",
                [&current.source_run_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let next_gen = parent_gen
            .checked_add(1)
            .ok_or(Error::Invalid("COW lineage generation overflow"))?;
        if usize::try_from(next_gen).is_err_and(|_| true)
            || (next_gen as usize) >= MAX_COW_LINEAGE_DEPTH
        {
            return Err(Error::Invalid("paid-key COW lineage depth exceeded"));
        }

        // Mark migration committed before inserting lineage (FK references migrations).
        tx.execute(
            "UPDATE migrations
             SET state = 'committed', updated_at_ms = ?2, committed_at_ms = ?2
             WHERE migration_id = ?1 AND state = 'reconciling'",
            params![params.migration_id, params.now_ms],
        )?;

        tx.execute(
            "INSERT INTO paid_key_cow_lineage (run_id, parent_run_id, migration_id, generation, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                current.target_run_id,
                current.source_run_id,
                current.migration_id,
                next_gen,
                params.now_ms
            ],
        )?;

        let committed =
            read_migration_tx(&tx, &params.migration_id)?.ok_or(Error::Missing("migration"))?;
        tx.commit()?;
        Ok(committed)
    }

    /// Transitions `CutoverPending | Reconciling -> AbortedUnfenced`, releasing the fence
    /// on `source_run_id` so it can safely resume or escalate.
    pub fn abort_migration_cutover(
        &mut self,
        migration_id: &str,
        fence_owner_id: &str,
        fence_epoch: u64,
        reason: &str,
        now_ms: i64,
    ) -> Result<MigrationRecord> {
        if reason.is_empty() {
            return Err(Error::Invalid("abort reason"));
        }
        let tx = self.writer()?;
        let current = read_migration_tx(&tx, migration_id)?.ok_or(Error::Missing("migration"))?;
        if current.state == CutoverState::AbortedUnfenced {
            tx.commit()?;
            return Ok(current);
        }
        if current.state == CutoverState::Committed {
            return Err(Error::Conflict("cannot abort committed migration"));
        }
        if current.fence_owner_id != fence_owner_id || current.fence_epoch != fence_epoch {
            return Err(Error::Conflict("migration fence ownership"));
        }
        if unsettled_launches(&tx, &current.source_run_id)?.1 {
            return Err(Error::UnresolvedMigrationEffect);
        }
        let aborted = abort_migration_tx(&tx, migration_id, reason, now_ms)?;
        tx.commit()?;
        Ok(aborted)
    }

    /// Looks up `(authority_instance_id, idempotency_key)` in the paid-key COW index
    /// for `run_id`, traversing read-only ancestor lineage without copying payloads.
    pub fn lookup_paid_key(
        &self,
        run_id: &str,
        authority_instance_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<PaidKeyEntry>> {
        lookup_paid_key_tx(
            self.connection(),
            run_id,
            authority_instance_id,
            idempotency_key,
        )
    }

    /// Records a new paid/idempotent key in `run_id`'s local COW overlay.
    /// Ancestor runs are never mutated, and double-spending an already-paid key
    /// (inherited or local) with different metadata fails closed with `Error::PaidKeyDoubleSpend`.
    pub fn record_paid_key_overlay(
        &mut self,
        run_id: &str,
        record: &PaidKeyOverlayRecord,
    ) -> Result<PaidKeyWrite> {
        let tx = self.writer()?;
        if !matches!(run_fence_status_tx(&tx, run_id)?, RunFenceStatus::Unfenced) {
            return Err(Error::RunFenced);
        }
        if let Some(existing) = lookup_paid_key_tx(
            &tx,
            run_id,
            &record.authority_instance_id,
            &record.idempotency_key,
        )? {
            let matches_existing = existing.effect_id == record.effect_id
                && existing.op_id == record.op_id
                && existing.args_digest == record.args_digest
                && existing.result_digest == record.result_digest;
            if !matches_existing {
                return Err(Error::PaidKeyDoubleSpend);
            }
            tx.commit()?;
            return Ok(if existing.inherited {
                PaidKeyWrite::AlreadyPaidInherited(existing)
            } else {
                PaidKeyWrite::AlreadyPaidLocal(existing)
            });
        }

        let cost = i64::try_from(record.cost_microusd).map_err(|_| Error::Budget)?;
        tx.execute(
            "INSERT INTO paid_key_cow_overlay (
                run_id, authority_id, idem, effect_id, op_id,
                args_digest, result_digest, cost_microusd, recorded_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                run_id,
                record.authority_instance_id,
                record.idempotency_key,
                record.effect_id,
                record.op_id,
                record.args_digest,
                record.result_digest,
                cost,
                record.recorded_at_ms
            ],
        )?;
        tx.commit()?;
        Ok(PaidKeyWrite::Recorded)
    }

    /// Returns the read-only COW lineage chain for `run_id` (nearest parent first).
    pub fn paid_key_lineage(&self, run_id: &str) -> Result<Vec<CowLineageEntry>> {
        let mut chain = Vec::new();
        let mut current = run_id.to_string();
        for _ in 0..MAX_COW_LINEAGE_DEPTH {
            let entry = self
                .connection()
                .query_row(
                    "SELECT run_id, parent_run_id, migration_id, generation, created_at_ms
                     FROM paid_key_cow_lineage WHERE run_id = ?1",
                    [&current],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((rid, parent, mig, generation, created)) = entry else {
                break;
            };
            chain.push(CowLineageEntry {
                run_id: rid,
                parent_run_id: parent.clone(),
                migration_id: mig,
                generation: u64::try_from(generation).map_err(|_| Error::Unrecognized)?,
                created_at_ms: created,
            });
            current = parent;
        }
        Ok(chain)
    }

    /// Lists all effective paid keys visible to `run_id` (local overlay + completed effects
    /// + read-only inherited ancestor keys).
    pub fn list_effective_paid_keys(&self, run_id: &str) -> Result<Vec<PaidKeyEntry>> {
        use std::collections::BTreeSet;

        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut entries = Vec::new();
        let mut current = run_id.to_string();

        for depth in 0..=MAX_COW_LINEAGE_DEPTH {
            if depth == MAX_COW_LINEAGE_DEPTH {
                return Err(Error::Invalid("paid-key COW lineage depth exceeded"));
            }
            let inherited = current != run_id;

            let mut overlay_stmt = self.connection().prepare(
                "SELECT authority_id, idem, effect_id, op_id, args_digest, result_digest,
                        cost_microusd, recorded_at_ms
                 FROM paid_key_cow_overlay
                 WHERE run_id = ?1
                 ORDER BY authority_id, idem",
            )?;
            let overlay_rows = overlay_stmt.query_map([&current], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })?;
            for row in overlay_rows {
                let (auth, idem, effect_id, op_id, args_digest, result_digest, cost, ts) = row?;
                if seen.insert((auth.clone(), idem.clone())) {
                    entries.push(PaidKeyEntry {
                        origin_run_id: current.clone(),
                        inherited,
                        authority_instance_id: auth,
                        idempotency_key: idem,
                        effect_id,
                        op_id,
                        args_digest,
                        result_digest,
                        cost_microusd: u64::try_from(cost).map_err(|_| Error::Unrecognized)?,
                        recorded_at_ms: ts,
                    });
                }
            }

            let mut eff_stmt = self.connection().prepare(
                "SELECT e.authority_id, e.idem, e.effect_id, e.op_id, e.args_jcs, e.result,
                        coalesce(a.cost_microusd, 0)
                 FROM effects e
                 LEFT JOIN operation_attempts a
                   ON a.authority_id = e.authority_id AND a.effect_id = e.effect_id
                 WHERE e.run_id = ?1 AND e.state = 'completed'
                 ORDER BY e.authority_id, e.idem",
            )?;
            let eff_rows = eff_stmt.query_map([&current], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                    row.get::<_, Vec<u8>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })?;
            for row in eff_rows {
                let (auth, idem, effect_id, op_id, args_jcs, result, cost) = row?;
                if seen.insert((auth.clone(), idem.clone())) {
                    entries.push(PaidKeyEntry {
                        origin_run_id: current.clone(),
                        inherited,
                        authority_instance_id: auth,
                        idempotency_key: idem,
                        effect_id,
                        op_id,
                        args_digest: sha256_hex(&args_jcs),
                        result_digest: sha256_hex(&result),
                        cost_microusd: u64::try_from(cost).map_err(|_| Error::Unrecognized)?,
                        recorded_at_ms: 0,
                    });
                }
            }

            let parent: Option<String> = self
                .connection()
                .query_row(
                    "SELECT parent_run_id FROM paid_key_cow_lineage WHERE run_id = ?1",
                    [&current],
                    |row| row.get(0),
                )
                .optional()?;
            match parent {
                Some(parent_id) => current = parent_id,
                None => break,
            }
        }
        Ok(entries)
    }
}
