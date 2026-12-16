//! Durable Stage 5B bounded grant ledger, obligation settlement tracking,
//! and two-phase `suspend_wait` persistence backed by `afl/store@37`.

use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::{
    ClockEvidence, DecisionReceipt, EffectKey, EffectRequest, EffectState, Error, FrameKey, Result,
    Store, bind_receipt, insert_checkpoint, launch_recorded, note_unknown, read_effect,
};

/// Immutable grant record persisted when a `grant` step executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRecord {
    pub run_id: String,
    pub frame: FrameKey,
    pub grant_name: String,
    pub authority_json: Vec<u8>,
    pub scope_jcs: Vec<u8>,
    pub targets_json: Vec<u8>,
    pub max_sends: u64,
    pub expires_at_ms: i64,
}

/// Request to charge a bounded grant ledger entry keyed by `(authority_instance_id, effect_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantChargeRequest<'a> {
    pub key: &'a EffectKey,
    pub run_id: &'a str,
    pub grant_frame: &'a FrameKey,
    pub call_frame: &'a FrameKey,
    pub op_id: &'a str,
    pub now_ms: i64,
}

impl<'a> GrantChargeRequest<'a> {
    fn for_effect(effect: &'a EffectRequest, grant_frame: &'a FrameKey, now_ms: i64) -> Self {
        Self {
            key: &effect.key,
            run_id: &effect.run_id,
            grant_frame,
            call_frame: &effect.frame,
            op_id: &effect.consumer.op_id,
            now_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantChargeOutcome {
    Charged { used: u64, max_sends: u64 },
    Replayed { used: u64, max_sends: u64 },
}

/// Durable phase of a two-phase `execution_mode = "suspend_wait"` RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendWaitPhase {
    Initiating,
    Suspended,
    Completed,
    TimedOut,
}

impl SuspendWaitPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initiating => "initiating",
            Self::Suspended => "suspended",
            Self::Completed => "completed",
            Self::TimedOut => "timed_out",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "initiating" => Ok(Self::Initiating),
            "suspended" => Ok(Self::Suspended),
            "completed" => Ok(Self::Completed),
            "timed_out" => Ok(Self::TimedOut),
            _ => Err(Error::Invalid("suspend_wait phase")),
        }
    }
}

/// Durable `Initiating` -> `Suspended` -> `Completed` | `TimedOut` state row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendWaitRecord {
    pub key: EffectKey,
    pub run_id: String,
    pub frame: FrameKey,
    pub op_id: String,
    pub host_wait_token: String,
    pub phase: SuspendWaitPhase,
    pub boot_id: String,
    pub deadline_anchor_boot_ms: u64,
    pub deadline_anchor_utc_hi_ms: i64,
    pub suspend_deadline_boot_ms: Option<u64>,
    pub suspend_deadline_utc_hi_ms: Option<i64>,
    pub reconcile_active_bound_ms: u64,
    pub reconcile_timeout_ms: u64,
    pub reconcile_cancel_grace_ms: u64,
    pub initiate_reconciliation: SuspendProbeUsage,
    pub timeout_reconciliation: SuspendProbeUsage,
    pub result: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuspendProbeUsage {
    pub attempts: u64,
    pub reserved_ms: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum SuspendProbePhase {
    Initiating,
    Timeout,
}

impl SuspendWaitRecord {
    fn validate_recovery(
        &self,
        conn: &rusqlite::Connection,
        expected: &SuspendWaitIdentity<'_>,
    ) -> Result<()> {
        // A spent probe and a Suspended phase each require a prior launch claim.
        let launch_required = if self.initiate_reconciliation.attempts > 0
            || self.timeout_reconciliation.attempts > 0
        {
            Some("suspend_wait probe without recorded launch")
        } else if self.phase == SuspendWaitPhase::Suspended {
            Some("suspend_wait suspended without recorded launch")
        } else {
            None
        };
        if let Some(reason) = launch_required
            && !launch_recorded(conn, &self.key)?
        {
            return Err(Error::Conflict(reason));
        }
        if self.run_id != expected.run_id
            || self.frame != *expected.frame
            || self.op_id != expected.op_id
            || self.host_wait_token != expected.host_wait_token
            || self.reconcile_active_bound_ms != expected.reconcile_active_bound_ms
            || self.reconcile_timeout_ms != expected.reconcile_timeout_ms
            || self.reconcile_cancel_grace_ms != expected.reconcile_cancel_grace_ms
        {
            return Err(Error::Conflict("suspend_wait identity mismatch"));
        }
        Ok(())
    }

    fn validate_probe_accounting(&self) -> Result<()> {
        let initiate = self.initiate_reconciliation;
        let timeout = self.timeout_reconciliation;
        let bound = self.reconcile_active_bound_ms;
        let grace = self.reconcile_cancel_grace_ms;
        if self.reconcile_timeout_ms == 0 {
            if bound == 0 && grace == 0 && [initiate, timeout] == [SuspendProbeUsage::default(); 2]
            {
                return Ok(());
            }
            return Err(Error::Unrecognized);
        }
        // The fields were read as nonnegative SQLite i64 values, so each sum fits u64.
        let slot = self.reconcile_timeout_ms + grace;
        if !bound.is_multiple_of(slot)
            || initiate.attempts + timeout.attempts.max(1) > bound / slot
            || initiate.reserved_ms + timeout.reserved_ms > bound
        {
            return Err(Error::Unrecognized);
        }
        // The shared attempt cap above ensures these per-phase products fit.
        for usage in [initiate, timeout] {
            let allowed = usage.attempts * (1 + grace)..=usage.attempts * slot;
            if !allowed.contains(&usage.reserved_ms) {
                return Err(Error::Unrecognized);
            }
        }
        Ok(())
    }

    pub(crate) fn remaining(&self, now: &ClockEvidence) -> Duration {
        let ms = if now.boot_id == self.boot_id
            && (self.phase == SuspendWaitPhase::Initiating
                || self.suspend_deadline_boot_ms.is_some())
        {
            self.suspend_deadline_boot_ms
                .unwrap_or(self.deadline_anchor_boot_ms)
                .saturating_sub(now.boot_ms)
        } else {
            self.suspend_deadline_utc_hi_ms
                .unwrap_or(self.deadline_anchor_utc_hi_ms)
                .checked_sub(now.utc_upper_ms)
                .and_then(|remaining| u64::try_from(remaining).ok())
                .unwrap_or(0)
        };
        Duration::from_millis(ms)
    }
}

/// Public key returned when a run parks in `Outcome::Suspended`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendWaitKey {
    pub authority_instance_id: String,
    pub effect_id: String,
    pub run_id: String,
    pub frame: FrameKey,
    pub host_wait_token: String,
    pub suspend_deadline_boot_ms: u64,
    pub suspend_deadline_utc_hi_ms: i64,
}

/// Parameters for persisting Phase 1 (`Initiating`) before RPC dispatch.
#[derive(Debug, Clone)]
pub struct InitiateSuspendWait<'a> {
    pub key: &'a EffectKey,
    pub run_id: &'a str,
    pub frame: &'a FrameKey,
    pub op_id: &'a str,
    pub host_wait_token: &'a str,
    pub boot_id: &'a str,
    pub deadline_anchor_boot_ms: u64,
    pub deadline_anchor_utc_hi_ms: i64,
    pub reconcile_active_bound_ms: u64,
    pub reconcile_timeout_ms: u64,
    pub reconcile_cancel_grace_ms: u64,
}

pub(crate) struct SuspendWaitIdentity<'a> {
    pub run_id: &'a str,
    pub frame: &'a FrameKey,
    pub op_id: &'a str,
    pub host_wait_token: String,
    pub reconcile_active_bound_ms: u64,
    pub reconcile_timeout_ms: u64,
    pub reconcile_cancel_grace_ms: u64,
}

fn ensure_unfenced(tx: &rusqlite::Connection, run_id: &str) -> Result<()> {
    if !matches!(
        super::migration::run_fence_status_tx(tx, run_id)?,
        super::RunFenceStatus::Unfenced
    ) {
        return Err(Error::RunFenced);
    }
    Ok(())
}

impl Store {
    /// Persist a grant definition idempotently. Re-recording the exact same
    /// grant record is a no-op; conflicting definitions fail closed.
    pub fn record_grant(&mut self, record: &GrantRecord) -> Result<()> {
        let tx = self.writer()?;
        ensure_unfenced(&tx, &record.run_id)?;
        insert_grant(&tx, record)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn issue_grant(
        &mut self,
        record: &GrantRecord,
        checkpoint: &[u8],
        endorsement: Option<(&DecisionReceipt, &EffectRequest, i64)>,
    ) -> Result<()> {
        let tx = self.writer()?;
        ensure_unfenced(&tx, &record.run_id)?;
        insert_grant(&tx, record)?;
        if let Some((receipt, effect, now_ms)) = endorsement {
            if effect.run_id != record.run_id
                || effect.frame != record.frame
                || effect.consumer.op_id != afl_ir::ISSUE_GRANT_OP
            {
                return Err(Error::BindingMismatch);
            }
            let replay = if let Some(saved) = read_effect(&tx, &effect.key)? {
                if saved.request != *effect
                    || saved.receipt_id.as_deref() != Some(receipt.receipt_id.as_str())
                    || saved.state != EffectState::Completed(b"null".to_vec())
                {
                    return Err(Error::Conflict("grant receipt use"));
                }
                true
            } else {
                tx.execute(
                    "INSERT INTO effects VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'completed', ?8)",
                    params![
                        effect.key.authority_instance_id,
                        effect.key.effect_id,
                        effect.idempotency_key,
                        effect.run_id,
                        effect.frame.as_str(),
                        effect.consumer.op_id,
                        effect.consumer.args_jcs,
                        b"null".as_slice(),
                    ],
                )?;
                false
            };
            bind_receipt(&tx, receipt, effect, now_ms, replay)?;
        }
        insert_checkpoint(&tx, &record.run_id, &record.frame, checkpoint)?;
        tx.commit()?;
        Ok(())
    }

    pub fn grant(&self, run_id: &str, frame: &FrameKey) -> Result<Option<GrantRecord>> {
        self.connection()
            .query_row(
                "SELECT grant_name, authority_json, scope_jcs, targets_json, max_sends, expires_at_ms
                 FROM grants WHERE run_id = ?1 AND frame_key = ?2",
                params![run_id, frame.as_str()],
                |row| {
                    let max_sends: i64 = row.get(4)?;
                    Ok(GrantRecord {
                        run_id: run_id.to_owned(),
                        frame: frame.clone(),
                        grant_name: row.get(0)?,
                        authority_json: row.get(1)?,
                        scope_jcs: row.get(2)?,
                        targets_json: row.get(3)?,
                        max_sends: u64::try_from(max_sends).unwrap_or(0),
                        expires_at_ms: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Atomically charge one send against a bounded grant under `(authority_instance_id, effect_id)`.
    /// Retries with the same `(authority_instance_id, effect_id)` replay idempotently without
    /// consuming an additional send. A persisted suspend wait requires its matching charge.
    pub fn charge_grant(&mut self, request: &GrantChargeRequest<'_>) -> Result<GrantChargeOutcome> {
        self.charge_grant_inner(request, None)
    }

    /// Recover a call's existing charge or charge a new call. For an expired grant,
    /// commit any eligible wait timeout before returning `GrantExpired`.
    pub(crate) fn charge_grant_for_call(
        &mut self,
        effect: &EffectRequest,
        grant_frame: &FrameKey,
        now_ms: i64,
        identity: Option<&SuspendWaitIdentity<'_>>,
    ) -> Result<GrantChargeOutcome> {
        self.charge_grant_inner(
            &GrantChargeRequest::for_effect(effect, grant_frame, now_ms),
            Some((effect, identity)),
        )
    }

    fn charge_grant_inner(
        &mut self,
        request: &GrantChargeRequest<'_>,
        call: Option<(&EffectRequest, Option<&SuspendWaitIdentity<'_>>)>,
    ) -> Result<GrantChargeOutcome> {
        if request.key.authority_instance_id.is_empty()
            || request.key.effect_id.is_empty()
            || request.op_id.is_empty()
        {
            return Err(Error::Invalid("grant charge request"));
        }
        let tx = self.writer()?;
        ensure_unfenced(&tx, request.run_id)?;
        let Some((max_sends_i64, expires_at_ms)): Option<(i64, i64)> = tx
            .query_row(
                "SELECT max_sends, expires_at_ms FROM grants WHERE run_id = ?1 AND frame_key = ?2",
                params![request.run_id, request.grant_frame.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        else {
            return Err(Error::Missing("grant record"));
        };
        let max_sends = u64::try_from(max_sends_i64).map_err(|_| Error::Invalid("max_sends"))?;

        let charged = matching_grant_charge(&tx, request)?;
        if !charged
            && call.is_none()
            && tx
                .prepare(
                    "SELECT 1 FROM suspend_waits WHERE authority_instance_id = ?1 AND effect_id = ?2",
                )?
                .exists(params![
                    request.key.authority_instance_id,
                    request.key.effect_id
                ])?
        {
            return Err(Error::Missing("grant charge"));
        }
        let wait = if let Some((effect, expected)) = call
            && let Some(record) = read_suspend_wait(&tx, request.key)?
        {
            let expected = expected.ok_or(Error::Conflict("suspend_wait identity mismatch"))?;
            record.validate_recovery(&tx, expected)?;
            if !charged {
                return Err(Error::Missing("grant charge"));
            }
            Some((record, effect))
        } else {
            None
        };

        if request.now_ms >= expires_at_ms
            && (!charged
                || !tx
                    .prepare(
                        "SELECT 1 FROM effects LEFT JOIN operation_attempts USING (authority_id, effect_id)
                         WHERE authority_id = ?1 AND effect_id = ?2
                           AND (launched = 1 OR state = 'completed')",
                    )?
                    .exists(params![
                        request.key.authority_instance_id,
                        request.key.effect_id
                    ])?)
        {
            if let Some((record, effect)) = wait {
                timeout_unlaunched_grant_wait(&tx, effect, &record)?;
            }
            tx.commit()?;
            return Err(Error::GrantExpired);
        }

        let used_i64: i64 = tx.query_row(
            "WITH RECURSIVE lineage(run_id) AS (
                SELECT ?1
                UNION ALL
                SELECT l.parent_run_id
                FROM paid_key_cow_lineage l
                JOIN lineage a ON l.run_id = a.run_id
             )
             SELECT count(*) FROM grant_ledger
             WHERE grant_frame_key = ?2 AND run_id IN (SELECT run_id FROM lineage)",
            params![request.run_id, request.grant_frame.as_str()],
            |row| row.get(0),
        )?;
        let used = u64::try_from(used_i64).map_err(|_| Error::Invalid("grant usage count"))?;

        if charged {
            tx.commit()?;
            return Ok(GrantChargeOutcome::Replayed { used, max_sends });
        }

        if used >= max_sends {
            return Err(Error::GrantExhausted);
        }

        tx.execute(
            "INSERT INTO grant_ledger (
                authority_instance_id, effect_id, run_id, grant_frame_key, call_frame_key, op_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &request.key.authority_instance_id,
                &request.key.effect_id,
                request.run_id,
                request.grant_frame.as_str(),
                request.call_frame.as_str(),
                request.op_id,
            ],
        )?;
        tx.commit()?;
        Ok(GrantChargeOutcome::Charged {
            used: used + 1,
            max_sends,
        })
    }

    /// Return `(used_sends, max_sends)` for a recorded grant.
    pub fn grant_usage(&self, run_id: &str, grant_frame: &FrameKey) -> Result<Option<(u64, u64)>> {
        let Some(max_sends_i64): Option<i64> = self
            .connection()
            .query_row(
                "SELECT max_sends FROM grants WHERE run_id = ?1 AND frame_key = ?2",
                params![run_id, grant_frame.as_str()],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let used_i64: i64 = self.connection().query_row(
            "WITH RECURSIVE lineage(run_id) AS (
                SELECT ?1
                UNION ALL
                SELECT l.parent_run_id
                FROM paid_key_cow_lineage l
                JOIN lineage a ON l.run_id = a.run_id
             )
             SELECT count(*) FROM grant_ledger
             WHERE grant_frame_key = ?2 AND run_id IN (SELECT run_id FROM lineage)",
            params![run_id, grant_frame.as_str()],
            |row| row.get(0),
        )?;
        Ok(Some((
            u64::try_from(used_i64).map_err(|_| Error::Invalid("grant usage count"))?,
            u64::try_from(max_sends_i64).map_err(|_| Error::Invalid("max_sends"))?,
        )))
    }

    /// Register an obligation idempotently (preserving `settled = 1` on replay).
    pub fn register_obligation(
        &mut self,
        run_id: &str,
        obligation_name: &str,
        frame: &FrameKey,
        on_mode: &str,
    ) -> Result<()> {
        if obligation_name.is_empty()
            || !matches!(on_mode, "always" | "cancel" | "escalate" | "error")
        {
            return Err(Error::Invalid("obligation registration"));
        }
        let tx = self.writer()?;
        ensure_unfenced(&tx, run_id)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT obligation_name, on_mode FROM obligations
                 WHERE run_id = ?1 AND frame_key = ?2",
                params![run_id, frame.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match existing {
            None => {
                tx.execute(
                    "INSERT INTO obligations (run_id, obligation_name, frame_key, on_mode, settled)
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![run_id, obligation_name, frame.as_str(), on_mode],
                )?;
            }
            Some((existing_name, existing_mode)) => {
                if existing_name != obligation_name || existing_mode != on_mode {
                    return Err(Error::Conflict("obligation registration mismatch"));
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark an obligation as durably settled.
    pub fn mark_obligation_settled(&mut self, run_id: &str, frame: &FrameKey) -> Result<()> {
        let tx = self.writer()?;
        ensure_unfenced(&tx, run_id)?;
        let updated = tx.execute(
            "UPDATE obligations SET settled = 1 WHERE run_id = ?1 AND frame_key = ?2",
            params![run_id, frame.as_str()],
        )?;
        if updated != 1 {
            return Err(Error::Missing("obligation"));
        }
        tx.commit()?;
        Ok(())
    }

    /// Query whether an obligation instance has settled (`None` if not registered).
    pub fn obligation_settled(&self, run_id: &str, frame: &FrameKey) -> Result<Option<bool>> {
        self.connection()
            .query_row(
                "SELECT settled FROM obligations WHERE run_id = ?1 AND frame_key = ?2",
                params![run_id, frame.as_str()],
                |row| Ok(row.get::<_, i64>(0)? != 0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Return the frames of all registered obligation instances for a run.
    pub fn list_obligation_frames(&self, run_id: &str) -> Result<Vec<FrameKey>> {
        let mut stmt = self.connection().prepare(
            "SELECT frame_key FROM obligations
             WHERE run_id = ?1
             ORDER BY frame_key ASC",
        )?;
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter().map(FrameKey::new).collect()
    }

    /// Return the frames of registered obligation instances for a run that remain unsettled.
    pub fn unsettled_obligations(&self, run_id: &str) -> Result<Vec<FrameKey>> {
        let mut stmt = self.connection().prepare(
            "SELECT frame_key FROM obligations
             WHERE run_id = ?1 AND settled = 0
             ORDER BY frame_key ASC",
        )?;
        let rows = stmt
            .query_map([run_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter().map(FrameKey::new).collect()
    }

    /// Phase 1: Persist durable `Initiating` state BEFORE dispatching the RPC.
    /// If a record already exists for `(authority_instance_id, effect_id)`, returns
    /// the existing record so crash recovery preserves the original `deadline_anchor`
    /// and `host_wait_token`.
    pub fn initiate_suspend_wait(
        &mut self,
        request: &InitiateSuspendWait<'_>,
    ) -> Result<SuspendWaitRecord> {
        if request.key.authority_instance_id.is_empty()
            || request.key.effect_id.is_empty()
            || request.op_id.is_empty()
            || request.host_wait_token.is_empty()
            || request.boot_id.is_empty()
        {
            return Err(Error::Invalid("suspend_wait initiation"));
        }
        let anchor_boot = i64::try_from(request.deadline_anchor_boot_ms)
            .map_err(|_| Error::Invalid("deadline_anchor_boot_ms"))?;
        let reconcile_active = i64::try_from(request.reconcile_active_bound_ms)
            .map_err(|_| Error::Invalid("reconcile_active_bound_ms"))?;
        let reconcile_timeout = i64::try_from(request.reconcile_timeout_ms)
            .map_err(|_| Error::Invalid("reconcile_timeout_ms"))?;
        let reconcile_cancel_grace = i64::try_from(request.reconcile_cancel_grace_ms)
            .map_err(|_| Error::Invalid("reconcile_cancel_grace_ms"))?;

        let tx = self.writer()?;
        ensure_unfenced(&tx, request.run_id)?;
        if let Some(existing) = read_suspend_wait(&tx, request.key)? {
            existing.validate_recovery(
                &tx,
                &SuspendWaitIdentity {
                    run_id: request.run_id,
                    frame: request.frame,
                    op_id: request.op_id,
                    host_wait_token: request.host_wait_token.to_owned(),
                    reconcile_active_bound_ms: request.reconcile_active_bound_ms,
                    reconcile_timeout_ms: request.reconcile_timeout_ms,
                    reconcile_cancel_grace_ms: request.reconcile_cancel_grace_ms,
                },
            )?;
            tx.commit()?;
            return Ok(existing);
        }
        if tx.query_row(
            "SELECT launched FROM operation_attempts WHERE authority_id = ?1 AND effect_id = ?2",
            params![request.key.authority_instance_id, request.key.effect_id],
            |row| row.get::<_, bool>(0),
        ).optional()? == Some(true) {
            return Err(Error::Missing("suspend_wait for launched operation"));
        }
        tx.execute(
            "INSERT INTO suspend_waits (
                authority_instance_id, effect_id, run_id, frame_key, op_id,
                host_wait_token, phase, boot_id, deadline_anchor_boot_ms,
                deadline_anchor_utc_hi_ms, suspend_deadline_boot_ms,
                suspend_deadline_utc_hi_ms, reconcile_active_bound_ms,
                reconcile_timeout_ms, reconcile_cancel_grace_ms,
                initiate_probes, initiate_reserved_ms, timeout_probes, timeout_reserved_ms, result
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'initiating', ?7, ?8, ?9, NULL, NULL, ?10, ?11, ?12, 0, 0, 0, 0, NULL)",
            params![
                &request.key.authority_instance_id,
                &request.key.effect_id,
                request.run_id,
                request.frame.as_str(),
                request.op_id,
                request.host_wait_token,
                request.boot_id,
                anchor_boot,
                request.deadline_anchor_utc_hi_ms,
                reconcile_active,
                reconcile_timeout,
                reconcile_cancel_grace,
            ],
        )?;
        let record = read_suspend_wait(&tx, request.key)?
            .ok_or(Error::Missing("suspend_wait after insert"))?;
        tx.commit()?;
        Ok(record)
    }

    /// Consume a probe slot and its whole allowance before handing control to the adapter.
    /// Errors and interruptions leave the reservation spent. Both phases share the
    /// compiled budget, with at least one slot held for the mandatory timeout probe.
    pub(crate) fn reserve_suspend_probe(
        &mut self,
        effect: &EffectRequest,
        phase: SuspendProbePhase,
        clock: &ClockEvidence,
        remaining: Duration,
    ) -> Result<Option<Duration>> {
        let key = &effect.key;
        let tx = self.writer()?;
        let wait = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
        let saved = read_effect(&tx, key)?.ok_or(Error::Missing("suspend_wait effect"))?;
        if saved.request != *effect
            || wait.run_id != effect.run_id
            || wait.frame != effect.frame
            || wait.op_id != effect.consumer.op_id
        {
            return Err(Error::Conflict("suspend_wait probe identity"));
        }
        let wait_remaining = wait.remaining(clock);
        let (remaining, attempts_column, allowance_column) = match (phase, wait.phase) {
            (SuspendProbePhase::Initiating, SuspendWaitPhase::Initiating)
                if wait.timeout_reconciliation.attempts == 0 =>
            {
                (
                    remaining.min(wait_remaining),
                    "initiate_probes",
                    "initiate_reserved_ms",
                )
            }
            (
                SuspendProbePhase::Timeout,
                SuspendWaitPhase::Initiating | SuspendWaitPhase::Suspended,
            ) if wait.timeout_reconciliation.attempts > 0 || wait_remaining.is_zero() => {
                (remaining, "timeout_probes", "timeout_reserved_ms")
            }
            _ => return Err(Error::Conflict("suspend_wait probe phase")),
        };
        if wait.reconcile_active_bound_ms == 0 || !launch_recorded(&tx, key)? {
            return Ok(None);
        }
        if !matches!(saved.state, EffectState::Reserved | EffectState::Ambiguous) {
            return Err(Error::Conflict("suspend_wait probe effect state"));
        }
        let grace = wait.reconcile_cancel_grace_ms;
        let per_attempt = wait
            .reconcile_timeout_ms
            .checked_add(grace)
            .filter(|ms| *ms > 0)
            .ok_or(Error::Unrecognized)?;
        let attempt_limit = wait.reconcile_active_bound_ms / per_attempt;
        let attempts = wait.initiate_reconciliation.attempts + wait.timeout_reconciliation.attempts;
        let held_for_timeout = u64::from(matches!(phase, SuspendProbePhase::Initiating));
        let probe_limit = attempt_limit
            .checked_sub(held_for_timeout)
            .ok_or(Error::Unrecognized)?;
        if attempts >= probe_limit {
            return Ok(None);
        }
        // Each spent slot charged at most `per_attempt`, so holding a slot also
        // holds its full active allowance, including cancellation grace.
        let available = wait
            .reconcile_active_bound_ms
            .checked_sub(
                wait.initiate_reconciliation.reserved_ms + wait.timeout_reconciliation.reserved_ms,
            )
            .ok_or(Error::Unrecognized)?;
        let reserved_ms = remaining
            .as_millis()
            .min(u128::from(per_attempt.min(available))) as u64;
        if reserved_ms <= grace {
            return Ok(None);
        }
        let stored_ms = i64::try_from(reserved_ms).map_err(|_| Error::Unrecognized)?;
        tx.execute(
            &format!(
                "UPDATE suspend_waits SET {attempts_column} = {attempts_column} + 1,
                     {allowance_column} = {allowance_column} + ?3
                     WHERE authority_instance_id = ?1 AND effect_id = ?2"
            ),
            params![key.authority_instance_id, key.effect_id, stored_ms],
        )?;
        tx.commit()?;
        Ok(Some(Duration::from_millis(reserved_ms - grace)))
    }

    /// Transition `Initiating -> Suspended` clamping the deadline to
    /// `min(deadline_anchor, suspended_at + suspend_timeout)` on both boot and UTC clocks.
    pub fn mark_suspend_wait_suspended(
        &mut self,
        key: &EffectKey,
        clock: &ClockEvidence,
        suspend_timeout_ms: u64,
        err_local_suspend_ms: u64,
    ) -> Result<SuspendWaitRecord> {
        let tx = self.writer()?;
        let record = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
        match record.phase {
            SuspendWaitPhase::Initiating => {
                if record.timeout_reconciliation.attempts > 0 {
                    return Err(Error::Conflict(
                        "suspend_wait timeout reconciliation started",
                    ));
                }
                // Boot counters are comparable only within the initiating boot.
                let clamped_boot = (clock.boot_id == record.boot_id).then(|| {
                    record
                        .deadline_anchor_boot_ms
                        .min(clock.boot_ms.saturating_add(suspend_timeout_ms))
                });
                let utc_delta =
                    i64::try_from(suspend_timeout_ms.saturating_add(err_local_suspend_ms))
                        .map_err(|_| Error::Invalid("suspend_timeout utc delta"))?;
                let candidate_utc = clock.utc_upper_ms.saturating_add(utc_delta);
                let clamped_utc = record.deadline_anchor_utc_hi_ms.min(candidate_utc);
                let clamped_boot_i64 = clamped_boot
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| Error::Invalid("suspend_deadline_boot_ms"))?;
                tx.execute(
                    "UPDATE suspend_waits
                     SET phase = 'suspended',
                         suspend_deadline_boot_ms = ?3,
                         suspend_deadline_utc_hi_ms = ?4
                     WHERE authority_instance_id = ?1 AND effect_id = ?2",
                    params![
                        &key.authority_instance_id,
                        &key.effect_id,
                        clamped_boot_i64,
                        clamped_utc,
                    ],
                )?;
                let updated = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
                tx.commit()?;
                Ok(updated)
            }
            SuspendWaitPhase::Suspended => {
                tx.commit()?;
                Ok(record)
            }
            SuspendWaitPhase::Completed | SuspendWaitPhase::TimedOut => {
                Err(Error::Conflict("suspend_wait already terminal"))
            }
        }
    }

    /// Complete a `suspend_wait` record durably with canonical result bytes.
    pub fn complete_suspend_wait(
        &mut self,
        key: &EffectKey,
        result: Vec<u8>,
    ) -> Result<SuspendWaitRecord> {
        let tx = self.writer()?;
        let record = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
        match record.phase {
            SuspendWaitPhase::Initiating | SuspendWaitPhase::Suspended => {
                tx.execute(
                    "UPDATE suspend_waits
                     SET phase = 'completed', result = ?3
                     WHERE authority_instance_id = ?1 AND effect_id = ?2",
                    params![&key.authority_instance_id, &key.effect_id, &result],
                )?;
                let updated = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
                tx.commit()?;
                Ok(updated)
            }
            SuspendWaitPhase::Completed => {
                if record.result.as_deref() != Some(result.as_slice()) {
                    return Err(Error::Conflict(
                        "suspend_wait completed with different result",
                    ));
                }
                tx.commit()?;
                Ok(record)
            }
            SuspendWaitPhase::TimedOut => Err(Error::Conflict("suspend_wait already timed out")),
        }
    }

    /// Mark a `suspend_wait` record as durably timed out.
    pub fn timeout_suspend_wait(&mut self, key: &EffectKey) -> Result<()> {
        let tx = self.writer()?;
        let record = read_suspend_wait(&tx, key)?.ok_or(Error::Missing("suspend_wait"))?;
        timeout_suspend_wait(&tx, &record)?;
        tx.commit()?;
        Ok(())
    }

    /// Recheck the wait and charge when expiry was first observed at launch.
    pub(crate) fn timeout_expired_grant_wait(
        &mut self,
        effect: &EffectRequest,
        expected: &SuspendWaitIdentity<'_>,
        grant_frame: &FrameKey,
        now_ms: i64,
    ) -> Result<()> {
        let tx = self.writer()?;
        let record = read_suspend_wait(&tx, &effect.key)?.ok_or(Error::Missing("suspend_wait"))?;
        record.validate_recovery(&tx, expected)?;
        let request = GrantChargeRequest::for_effect(effect, grant_frame, now_ms);
        if !matching_grant_charge(&tx, &request)? {
            return Err(Error::Missing("grant charge"));
        }
        if now_ms < paid_grant_expiry(&tx, &effect.key)? {
            return Err(Error::Conflict("suspend_wait grant has not expired"));
        }
        timeout_unlaunched_grant_wait(&tx, effect, &record)?;
        tx.commit()?;
        Ok(())
    }

    pub fn suspend_wait(&self, key: &EffectKey) -> Result<Option<SuspendWaitRecord>> {
        read_suspend_wait(self.connection(), key)
    }
}

fn matching_grant_charge(
    conn: &rusqlite::Connection,
    request: &GrantChargeRequest<'_>,
) -> Result<bool> {
    let existing: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT run_id, grant_frame_key, call_frame_key, op_id
             FROM grant_ledger WHERE authority_instance_id = ?1 AND effect_id = ?2",
            params![request.key.authority_instance_id, request.key.effect_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((run_id, grant_frame, call_frame, op_id)) = existing else {
        return Ok(false);
    };
    if run_id != request.run_id
        || grant_frame != request.grant_frame.as_str()
        || call_frame != request.call_frame.as_str()
        || op_id != request.op_id
    {
        return Err(Error::Conflict("grant ledger entry mismatch"));
    }
    Ok(true)
}

fn timeout_unlaunched_grant_wait(
    conn: &rusqlite::Connection,
    effect: &EffectRequest,
    record: &SuspendWaitRecord,
) -> Result<()> {
    let key = &effect.key;
    let saved = read_effect(conn, key)?.ok_or(Error::Missing("suspend_wait effect"))?;
    if saved.request != *effect {
        return Err(Error::Conflict("suspend_wait effect identity mismatch"));
    }
    if launch_recorded(conn, key)? || saved.state != EffectState::Reserved {
        return Err(Error::Conflict(
            "suspend_wait grant expiry requires an unlaunched effect",
        ));
    }
    timeout_suspend_wait(conn, record)
}

fn timeout_suspend_wait(conn: &rusqlite::Connection, record: &SuspendWaitRecord) -> Result<()> {
    match record.phase {
        SuspendWaitPhase::Initiating | SuspendWaitPhase::Suspended => {
            let key = &record.key;
            conn.execute(
                "UPDATE suspend_waits
                 SET phase = 'timed_out', result = NULL
                 WHERE authority_instance_id = ?1 AND effect_id = ?2",
                params![&key.authority_instance_id, &key.effect_id],
            )?;
            note_unknown(conn, key)
        }
        SuspendWaitPhase::TimedOut => Ok(()),
        SuspendWaitPhase::Completed => Err(Error::Conflict("suspend_wait already completed")),
    }
}

pub(super) fn paid_grant_expiry(conn: &rusqlite::Connection, key: &EffectKey) -> Result<i64> {
    conn.query_row(
        "SELECT grants.expires_at_ms FROM grant_ledger JOIN grants
         ON grants.run_id = grant_ledger.run_id AND grants.frame_key = grant_frame_key
         WHERE authority_instance_id = ?1 AND effect_id = ?2",
        params![key.authority_instance_id, key.effect_id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::Missing("grant charge"))
}

fn insert_grant(conn: &rusqlite::Connection, record: &GrantRecord) -> Result<()> {
    if record.grant_name.is_empty()
        || record.authority_json.is_empty()
        || record.scope_jcs.is_empty()
        || record.targets_json.is_empty()
        || record.max_sends == 0
    {
        return Err(Error::Invalid("grant record"));
    }
    let max_sends = i64::try_from(record.max_sends).map_err(|_| Error::Invalid("max_sends"))?;
    type ExistingGrantRow = (String, Vec<u8>, Vec<u8>, Vec<u8>, i64, i64);
    let existing: Option<ExistingGrantRow> = conn
        .query_row(
            "SELECT grant_name, authority_json, scope_jcs, targets_json, max_sends, expires_at_ms
                 FROM grants WHERE run_id = ?1 AND frame_key = ?2",
            params![&record.run_id, record.frame.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    match existing {
        None => {
            conn.execute(
                "INSERT INTO grants (
                        run_id, frame_key, grant_name, authority_json, scope_jcs,
                        targets_json, max_sends, expires_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    &record.run_id,
                    record.frame.as_str(),
                    &record.grant_name,
                    &record.authority_json,
                    &record.scope_jcs,
                    &record.targets_json,
                    max_sends,
                    record.expires_at_ms,
                ],
            )?;
        }
        Some((name, auth, scope, targets, max, expires)) => {
            if name != record.grant_name
                || auth != record.authority_json
                || scope != record.scope_jcs
                || targets != record.targets_json
                || max != max_sends
                || expires != record.expires_at_ms
            {
                return Err(Error::Conflict("grant record mismatch"));
            }
        }
    }
    Ok(())
}

fn read_suspend_wait(
    conn: &rusqlite::Connection,
    key: &EffectKey,
) -> Result<Option<SuspendWaitRecord>> {
    conn.query_row(
        "SELECT run_id, frame_key, op_id, host_wait_token, phase, boot_id,
                deadline_anchor_boot_ms, deadline_anchor_utc_hi_ms,
                suspend_deadline_boot_ms, suspend_deadline_utc_hi_ms,
                reconcile_active_bound_ms, reconcile_timeout_ms, reconcile_cancel_grace_ms,
                initiate_probes, initiate_reserved_ms, timeout_probes, timeout_reserved_ms, result
         FROM suspend_waits
         WHERE authority_instance_id = ?1 AND effect_id = ?2",
        params![&key.authority_instance_id, &key.effect_id],
        |row| {
            let run_id: String = row.get(0)?;
            let frame_raw: String = row.get(1)?;
            let op_id: String = row.get(2)?;
            let host_wait_token: String = row.get(3)?;
            let phase_raw: String = row.get(4)?;
            let boot_id: String = row.get(5)?;
            let anchor_boot: i64 = row.get(6)?;
            let anchor_utc: i64 = row.get(7)?;
            let suspend_boot: Option<i64> = row.get(8)?;
            let suspend_utc: Option<i64> = row.get(9)?;
            let reconcile_active: i64 = row.get(10)?;
            let reconcile_timeout: i64 = row.get(11)?;
            let reconcile_cancel_grace: i64 = row.get(12)?;
            let initiate_reconciliation = (row.get::<_, i64>(13)?, row.get::<_, i64>(14)?);
            let timeout_reconciliation = (row.get::<_, i64>(15)?, row.get::<_, i64>(16)?);
            let result: Option<Vec<u8>> = row.get(17)?;
            Ok((
                run_id,
                frame_raw,
                op_id,
                host_wait_token,
                phase_raw,
                boot_id,
                anchor_boot,
                anchor_utc,
                suspend_boot,
                suspend_utc,
                reconcile_active,
                reconcile_timeout,
                reconcile_cancel_grace,
                initiate_reconciliation,
                timeout_reconciliation,
                result,
            ))
        },
    )
    .optional()?
    .map(
        |(
            run_id,
            frame_raw,
            op_id,
            host_wait_token,
            phase_raw,
            boot_id,
            anchor_boot,
            anchor_utc,
            suspend_boot,
            suspend_utc,
            reconcile_active,
            reconcile_timeout,
            reconcile_cancel_grace,
            initiate_reconciliation,
            timeout_reconciliation,
            result,
        )| {
            let parse_usage = |(attempts, reserved_ms)| -> Result<SuspendProbeUsage> {
                Ok(SuspendProbeUsage {
                    attempts: u64::try_from(attempts).map_err(|_| Error::Unrecognized)?,
                    reserved_ms: u64::try_from(reserved_ms).map_err(|_| Error::Unrecognized)?,
                })
            };
            let record = SuspendWaitRecord {
                key: key.clone(),
                run_id,
                frame: FrameKey::new(frame_raw)?,
                op_id,
                host_wait_token,
                phase: SuspendWaitPhase::parse(&phase_raw)?,
                boot_id,
                deadline_anchor_boot_ms: u64::try_from(anchor_boot)
                    .map_err(|_| Error::Invalid("deadline_anchor_boot_ms"))?,
                deadline_anchor_utc_hi_ms: anchor_utc,
                suspend_deadline_boot_ms: suspend_boot
                    .map(|v| {
                        u64::try_from(v).map_err(|_| Error::Invalid("suspend_deadline_boot_ms"))
                    })
                    .transpose()?,
                suspend_deadline_utc_hi_ms: suspend_utc,
                reconcile_active_bound_ms: u64::try_from(reconcile_active)
                    .map_err(|_| Error::Invalid("reconcile_active_bound_ms"))?,
                reconcile_timeout_ms: u64::try_from(reconcile_timeout)
                    .map_err(|_| Error::Invalid("reconcile_timeout_ms"))?,
                reconcile_cancel_grace_ms: u64::try_from(reconcile_cancel_grace)
                    .map_err(|_| Error::Unrecognized)?,
                initiate_reconciliation: parse_usage(initiate_reconciliation)?,
                timeout_reconciliation: parse_usage(timeout_reconciliation)?,
                result,
            };
            record.validate_probe_accounting()?;
            Ok(record)
        },
    )
    .transpose()
}
