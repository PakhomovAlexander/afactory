//! Durable two-phase `MonitorEpoch` persistence.

use rusqlite::{OptionalExtension, params};

use super::{Error, FrameKey, Result, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    OnDiff,
    OnTick,
}

impl MonitorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnDiff => "on_diff",
            Self::OnTick => "on_tick",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "on_diff" => Ok(Self::OnDiff),
            "on_tick" => Ok(Self::OnTick),
            _ => Err(Error::Invalid("monitor mode")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorPhase {
    Phase1Idle,
    Phase2Running,
    Completed,
}

impl MonitorPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phase1Idle => "phase1_idle",
            Self::Phase2Running => "phase2_running",
            Self::Completed => "completed",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "phase1_idle" => Ok(Self::Phase1Idle),
            "phase2_running" => Ok(Self::Phase2Running),
            "completed" => Ok(Self::Completed),
            _ => Err(Error::Invalid("monitor phase")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorOutcome {
    Succeeded,
    Cancelled,
    Escalated,
}

impl MonitorOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Cancelled => "cancelled",
            Self::Escalated => "escalated",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "succeeded" => Ok(Self::Succeeded),
            "cancelled" => Ok(Self::Cancelled),
            "escalated" => Ok(Self::Escalated),
            _ => Err(Error::Invalid("monitor outcome")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorPollSchedule {
    pub boot_id: String,
    pub next_poll_boot_ns: u64,
    pub next_poll_utc_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorEpochState {
    pub mode: MonitorMode,
    pub phase: MonitorPhase,
    pub poll_count: u64,
    pub diff_epoch: u64,
    pub has_baseline: bool,
    pub last_poll_digest: Option<String>,
    pub ev_payload_ref: Option<String>,
    pub ev_payload: Option<Vec<u8>>,
    pub anchor_boot_id: Option<String>,
    pub anchor_boot_ns: Option<u64>,
    pub anchor_utc_ms: Option<i64>,
    pub cursor_utc_ms: Option<i64>,
    pub next_poll_at: Option<MonitorPollSchedule>,
    pub outcome: Option<MonitorOutcome>,
    pub outcome_reason: Option<String>,
}

fn non_empty(value: &str, what: &'static str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::Invalid(what));
    }
    Ok(())
}

fn to_i64(value: u64, what: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid(what))
}

fn to_u64(value: i64, what: &'static str) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::Invalid(what))
}

fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MonitorEpochState>> {
    let mode_raw: String = row.get(0)?;
    let phase_raw: String = row.get(1)?;
    let poll_count_raw: i64 = row.get(2)?;
    let diff_epoch_raw: i64 = row.get(3)?;
    let has_baseline_raw: i64 = row.get(4)?;
    let last_poll_digest: Option<String> = row.get(5)?;
    let ev_payload_ref: Option<String> = row.get(6)?;
    let ev_payload: Option<Vec<u8>> = row.get(7)?;
    let anchor_boot_id: Option<String> = row.get(8)?;
    let anchor_boot_ns_raw: Option<i64> = row.get(9)?;
    let anchor_utc_ms: Option<i64> = row.get(10)?;
    let cursor_utc_ms: Option<i64> = row.get(11)?;
    let next_poll_boot_id: Option<String> = row.get(12)?;
    let next_poll_boot_ns_raw: Option<i64> = row.get(13)?;
    let next_poll_utc_ms: Option<i64> = row.get(14)?;
    let outcome_raw: Option<String> = row.get(15)?;
    let outcome_reason: Option<String> = row.get(16)?;

    Ok((|| {
        let mode = MonitorMode::parse(&mode_raw)?;
        let phase = MonitorPhase::parse(&phase_raw)?;
        let poll_count = to_u64(poll_count_raw, "monitor poll_count")?;
        let diff_epoch = to_u64(diff_epoch_raw, "monitor diff_epoch")?;
        let has_baseline = match has_baseline_raw {
            0 => false,
            1 => true,
            _ => return Err(Error::Invalid("monitor has_baseline")),
        };
        let anchor_boot_ns = anchor_boot_ns_raw
            .map(|v| to_u64(v, "monitor anchor_boot_ns"))
            .transpose()?;
        let next_poll_at = match (next_poll_boot_id, next_poll_boot_ns_raw, next_poll_utc_ms) {
            (Some(boot_id), Some(boot_ns), Some(utc_ms)) => Some(MonitorPollSchedule {
                boot_id,
                next_poll_boot_ns: to_u64(boot_ns, "monitor next_poll_boot_ns")?,
                next_poll_utc_ms: utc_ms,
            }),
            (None, None, None) => None,
            _ => return Err(Error::Invalid("monitor next_poll_at")),
        };
        let outcome = outcome_raw
            .as_deref()
            .map(MonitorOutcome::parse)
            .transpose()?;
        Ok(MonitorEpochState {
            mode,
            phase,
            poll_count,
            diff_epoch,
            has_baseline,
            last_poll_digest,
            ev_payload_ref,
            ev_payload,
            anchor_boot_id,
            anchor_boot_ns,
            anchor_utc_ms,
            cursor_utc_ms,
            next_poll_at,
            outcome,
            outcome_reason,
        })
    })())
}

const SELECT_EPOCH: &str = "SELECT mode, phase, poll_count, diff_epoch, has_baseline,
        last_poll_digest, ev_payload_ref, ev_payload,
        anchor_boot_id, anchor_boot_ns, anchor_utc_ms, cursor_utc_ms,
        next_poll_boot_id, next_poll_boot_ns, next_poll_utc_ms,
        outcome, outcome_reason
    FROM monitor_epochs
    WHERE run_id = ?1 AND frame_key = ?2";

fn read_epoch(
    conn: &rusqlite::Connection,
    run_id: &str,
    frame_key: &FrameKey,
) -> Result<Option<MonitorEpochState>> {
    conn.query_row(
        SELECT_EPOCH,
        params![run_id, frame_key.as_str()],
        decode_row,
    )
    .optional()?
    .transpose()
}

impl Store {
    pub fn monitor_epoch(
        &self,
        run_id: &str,
        frame_key: &FrameKey,
    ) -> Result<Option<MonitorEpochState>> {
        non_empty(run_id, "run ID")?;
        read_epoch(self.connection(), run_id, frame_key)
    }

    /// Idempotently initializes a `MonitorEpoch` row anchored to the initial boot/UTC clock.
    #[allow(clippy::too_many_arguments)]
    pub fn init_monitor_epoch(
        &mut self,
        run_id: &str,
        frame_key: &FrameKey,
        mode: MonitorMode,
        anchor_boot_id: &str,
        anchor_boot_ns: u64,
        anchor_utc_ms: i64,
        cursor_utc_ms: i64,
    ) -> Result<MonitorEpochState> {
        non_empty(run_id, "run ID")?;
        non_empty(anchor_boot_id, "anchor boot_id")?;
        let anchor_boot_ns_i64 = to_i64(anchor_boot_ns, "anchor_boot_ns")?;
        let tx = self.writer()?;
        if let Some(existing) = read_epoch(&tx, run_id, frame_key)? {
            if existing.mode != mode {
                return Err(Error::Conflict("monitor mode"));
            }
            tx.commit()?;
            return Ok(existing);
        }
        tx.execute(
            "INSERT INTO monitor_epochs (
                run_id, frame_key, mode, phase, poll_count, diff_epoch, has_baseline,
                anchor_boot_id, anchor_boot_ns, anchor_utc_ms, cursor_utc_ms
            ) VALUES (?1, ?2, ?3, 'phase1_idle', 0, 0, 0, ?4, ?5, ?6, ?7)",
            params![
                run_id,
                frame_key.as_str(),
                mode.as_str(),
                anchor_boot_id,
                anchor_boot_ns_i64,
                anchor_utc_ms,
                cursor_utc_ms,
            ],
        )?;
        let state = read_epoch(&tx, run_id, frame_key)?.ok_or(Error::Missing("monitor epoch"))?;
        tx.commit()?;
        Ok(state)
    }

    /// Atomically commits a Phase-1 quiet poll (or baseline poll 0) with durable
    /// `(poll_count, last_poll_digest, next_poll_at)` or immediate terminal completion.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_monitor_quiet_poll(
        &mut self,
        run_id: &str,
        frame_key: &FrameKey,
        expected_poll_count: u64,
        has_baseline: bool,
        last_poll_digest: &str,
        cursor_utc_ms: i64,
        next_poll_at: Option<&MonitorPollSchedule>,
        terminal: Option<(MonitorOutcome, Option<&str>)>,
    ) -> Result<MonitorEpochState> {
        non_empty(run_id, "run ID")?;
        non_empty(last_poll_digest, "last_poll_digest")?;
        let next_poll_count = expected_poll_count
            .checked_add(1)
            .ok_or(Error::Invalid("monitor poll_count overflow"))?;
        let expected_i64 = to_i64(expected_poll_count, "expected_poll_count")?;
        let next_i64 = to_i64(next_poll_count, "next_poll_count")?;
        let (next_boot_id, next_boot_ns, next_utc_ms) = match next_poll_at {
            Some(schedule) => {
                non_empty(&schedule.boot_id, "next_poll_at boot_id")?;
                (
                    Some(schedule.boot_id.as_str()),
                    Some(to_i64(schedule.next_poll_boot_ns, "next_poll_boot_ns")?),
                    Some(schedule.next_poll_utc_ms),
                )
            }
            None => (None, None, None),
        };
        let (phase, outcome, outcome_reason) = match terminal {
            Some((outcome, reason)) => (MonitorPhase::Completed, Some(outcome.as_str()), reason),
            None => (MonitorPhase::Phase1Idle, None, None),
        };

        let tx = self.writer()?;
        let updated = tx.execute(
            "UPDATE monitor_epochs
             SET poll_count = ?1,
                 has_baseline = ?2,
                 last_poll_digest = ?3,
                 cursor_utc_ms = ?4,
                 next_poll_boot_id = ?5,
                 next_poll_boot_ns = ?6,
                 next_poll_utc_ms = ?7,
                 phase = ?8,
                 outcome = ?9,
                 outcome_reason = ?10
             WHERE run_id = ?11
               AND frame_key = ?12
               AND phase = 'phase1_idle'
               AND poll_count = ?13",
            params![
                next_i64,
                i64::from(has_baseline),
                last_poll_digest,
                cursor_utc_ms,
                next_boot_id,
                next_boot_ns,
                next_utc_ms,
                phase.as_str(),
                outcome,
                outcome_reason,
                run_id,
                frame_key.as_str(),
                expected_i64,
            ],
        )?;
        if updated != 1 {
            return Err(Error::Conflict("monitor quiet-poll transition"));
        }
        let state = read_epoch(&tx, run_id, frame_key)?.ok_or(Error::Missing("monitor epoch"))?;
        tx.commit()?;
        Ok(state)
    }

    /// Atomically commits a Phase-1 diff (or `on_tick` event) handoff into
    /// `(poll_count + 1, last_poll_digest, diff_epoch, phase = Phase2Running, ev_payload_ref, ev_payload)`
    /// in one SQLite transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_monitor_diff(
        &mut self,
        run_id: &str,
        frame_key: &FrameKey,
        expected_poll_count: u64,
        expected_diff_epoch: u64,
        last_poll_digest: &str,
        cursor_utc_ms: i64,
        ev_payload_ref: &str,
        ev_payload: &[u8],
    ) -> Result<MonitorEpochState> {
        non_empty(run_id, "run ID")?;
        non_empty(last_poll_digest, "last_poll_digest")?;
        non_empty(ev_payload_ref, "ev_payload_ref")?;
        if ev_payload.is_empty() {
            return Err(Error::Invalid("ev_payload"));
        }
        let next_poll_count = expected_poll_count
            .checked_add(1)
            .ok_or(Error::Invalid("monitor poll_count overflow"))?;
        let expected_poll_i64 = to_i64(expected_poll_count, "expected_poll_count")?;
        let next_poll_i64 = to_i64(next_poll_count, "next_poll_count")?;
        let expected_epoch_i64 = to_i64(expected_diff_epoch, "expected_diff_epoch")?;

        let tx = self.writer()?;
        let updated = tx.execute(
            "UPDATE monitor_epochs
             SET poll_count = ?1,
                 has_baseline = 1,
                 last_poll_digest = ?2,
                 cursor_utc_ms = ?3,
                 phase = 'phase2_running',
                 ev_payload_ref = ?4,
                 ev_payload = ?5,
                 next_poll_boot_id = NULL,
                 next_poll_boot_ns = NULL,
                 next_poll_utc_ms = NULL
             WHERE run_id = ?6
               AND frame_key = ?7
               AND phase = 'phase1_idle'
               AND poll_count = ?8
               AND diff_epoch = ?9",
            params![
                next_poll_i64,
                last_poll_digest,
                cursor_utc_ms,
                ev_payload_ref,
                ev_payload,
                run_id,
                frame_key.as_str(),
                expected_poll_i64,
                expected_epoch_i64,
            ],
        )?;
        if updated != 1 {
            return Err(Error::Conflict("monitor diff commit transition"));
        }
        let state = read_epoch(&tx, run_id, frame_key)?.ok_or(Error::Missing("monitor epoch"))?;
        tx.commit()?;
        Ok(state)
    }

    /// Atomically completes Phase 2 for `expected_diff_epoch`, either returning to
    /// `Phase1Idle` with durable `next_poll_at` or terminating in `Completed`.
    pub fn complete_monitor_phase2(
        &mut self,
        run_id: &str,
        frame_key: &FrameKey,
        expected_diff_epoch: u64,
        next_poll_at: Option<&MonitorPollSchedule>,
        terminal: Option<(MonitorOutcome, Option<&str>)>,
    ) -> Result<MonitorEpochState> {
        self.complete_monitor_phase2_with_checkpoint(
            run_id,
            frame_key,
            expected_diff_epoch,
            next_poll_at,
            terminal,
            None,
        )
    }

    pub(crate) fn complete_monitor_phase2_with_checkpoint(
        &mut self,
        run_id: &str,
        frame_key: &FrameKey,
        expected_diff_epoch: u64,
        next_poll_at: Option<&MonitorPollSchedule>,
        terminal: Option<(MonitorOutcome, Option<&str>)>,
        checkpoint: Option<(&FrameKey, &[u8])>,
    ) -> Result<MonitorEpochState> {
        non_empty(run_id, "run ID")?;
        let next_diff_epoch = expected_diff_epoch
            .checked_add(1)
            .ok_or(Error::Invalid("monitor diff_epoch overflow"))?;
        let expected_epoch_i64 = to_i64(expected_diff_epoch, "expected_diff_epoch")?;
        let next_epoch_i64 = to_i64(next_diff_epoch, "next_diff_epoch")?;
        let (next_boot_id, next_boot_ns, next_utc_ms) = match next_poll_at {
            Some(schedule) => {
                non_empty(&schedule.boot_id, "next_poll_at boot_id")?;
                (
                    Some(schedule.boot_id.as_str()),
                    Some(to_i64(schedule.next_poll_boot_ns, "next_poll_boot_ns")?),
                    Some(schedule.next_poll_utc_ms),
                )
            }
            None => (None, None, None),
        };
        let (phase, outcome, outcome_reason) = match terminal {
            Some((outcome, reason)) => (MonitorPhase::Completed, Some(outcome.as_str()), reason),
            None => (MonitorPhase::Phase1Idle, None, None),
        };

        let tx = self.writer()?;
        let updated = tx.execute(
            "UPDATE monitor_epochs
             SET diff_epoch = ?1,
                 phase = ?2,
                 ev_payload_ref = NULL,
                 ev_payload = NULL,
                 next_poll_boot_id = ?3,
                 next_poll_boot_ns = ?4,
                 next_poll_utc_ms = ?5,
                 outcome = ?6,
                 outcome_reason = ?7
             WHERE run_id = ?8
               AND frame_key = ?9
               AND phase = 'phase2_running'
               AND diff_epoch = ?10",
            params![
                next_epoch_i64,
                phase.as_str(),
                next_boot_id,
                next_boot_ns,
                next_utc_ms,
                outcome,
                outcome_reason,
                run_id,
                frame_key.as_str(),
                expected_epoch_i64,
            ],
        )?;
        if updated != 1 {
            return Err(Error::Conflict("monitor phase2 completion transition"));
        }
        let mut inserted = None;
        if let Some((frame, bytes)) = checkpoint {
            if !matches!(
                super::migration::run_fence_status_tx(&tx, run_id)?,
                super::RunFenceStatus::Unfenced
            ) {
                return Err(Error::RunFenced);
            }
            if super::insert_checkpoint(&tx, run_id, frame, bytes)? {
                inserted = Some(frame);
            }
        }
        let state = read_epoch(&tx, run_id, frame_key)?.ok_or(Error::Missing("monitor epoch"))?;
        tx.commit()?;
        if let Some(frame) = inserted {
            self.observe(run_id, super::RunCommit::Checkpoint(frame));
        }
        Ok(state)
    }
}
