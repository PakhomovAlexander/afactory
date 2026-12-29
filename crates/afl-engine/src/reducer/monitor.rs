//! Two-phase `MonitorEpoch` runtime execution in the AFL reducer.
//!
//! - Phase 1 `watch` polls key `FrameKey@1` & `E_idem` on `<monitor>#poll@<poll_count>`.
//! - Quiet polls (and baseline poll 0 in `on_diff`) durably checkpoint
//!   `(poll_count, last_poll_digest, next_poll_at)` and immediately evaluate
//!   `ev`-independent `until:` predicates.
//! - Non-empty diffs (and every `on_tick` poll) atomically commit
//!   `(poll_count, last_poll_digest, diff_epoch, phase = Phase2Running, ev_payload_ref, ev_payload)`
//!   in one SQLite transaction before entering Phase 2 (`on_event(ev)`).
//! - Phase 2 steps key `FrameKey@1` on `<monitor>@<diff_epoch>/on_event/<step>`,
//!   preventing cache aliasing across quiet polls and preserving exactly-once
//!   diff-epoch processing across crashes.

use serde_json::Value;

use super::{
    Control, Error, Journal, Reducer, Result, State, Step,
    clock::{
        RetentionCheckInput, check_retention_safety, effective_local_ppm, elapsed_local,
        inflate_local,
    },
    effects::dispatch_watch_call,
    execution::ClockEvidence,
    expression::boolean,
    string,
};
use crate::{
    approval::encoding::{canonical, hash},
    storage::{
        FrameKey, MonitorEpochState, MonitorMode, MonitorOutcome, MonitorPhase, MonitorPollSchedule,
    },
};

/// Suspension payload returned when a monitor awaits its durable `next_poll_at` deadline.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorWait {
    pub frame_key: FrameKey,
    pub poll_count: u64,
    pub diff_epoch: u64,
    pub next_poll_at: MonitorPollSchedule,
}

impl Reducer<'_> {
    pub(super) fn monitor(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let watch = &step.operands["watch"];
        let watch_op = string(&watch["operation"])?;
        if !matches!(
            journal,
            Some(Journal {
                execution: Some(_),
                ..
            })
        ) {
            return Err(Error::AdapterUnavailable(watch_op.into()));
        }

        let mode = match string(&step.operands["mode"])? {
            "on_diff" => MonitorMode::OnDiff,
            "on_tick" => MonitorMode::OnTick,
            _ => return Err(Error::Invalid("monitor mode")),
        };
        let every_ms = step.operands["every_ms"]
            .as_u64()
            .filter(|ms| *ms > 0)
            .ok_or(Error::Invalid("monitor every_ms"))?;
        let max_events_upper = step.operands["max_events_upper"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(Error::Invalid("monitor max_events_upper"))?;
        let max_events = self
            .eval(&step.operands["max_events"]["expression"], state)?
            .as_u64()
            .filter(|n| *n > 0 && *n <= max_events_upper)
            .ok_or(Error::Invalid("monitor max_events"))?;

        let max_polls = match mode {
            MonitorMode::OnDiff => {
                let upper = step.operands["max_polls_upper"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or(Error::Invalid("monitor max_polls_upper"))?;
                let value = self
                    .eval(&step.operands["max_polls"]["expression"], state)?
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= upper)
                    .ok_or(Error::Invalid("monitor max_polls"))?;
                Some(value)
            }
            MonitorMode::OnTick => {
                if step.operands["max_polls"].is_null() {
                    None
                } else {
                    let upper = step.operands["max_polls_upper"]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .ok_or(Error::Invalid("monitor max_polls_upper"))?;
                    let value = self
                        .eval(&step.operands["max_polls"]["expression"], state)?
                        .as_u64()
                        .filter(|n| *n > 0 && *n <= upper)
                        .ok_or(Error::Invalid("monitor max_polls"))?;
                    Some(value)
                }
            }
        };

        let event_binding = string(&step.operands["event_binding"])?;
        let handler_path = step.operands["handler_path"].as_str();
        let until_expr = (!step.operands["until"].is_null()).then_some(&step.operands["until"]);
        let until_uses_event = step.operands["until_uses_event"].as_bool().unwrap_or(false);
        let monitor_frame = state.frame(step.path)?;
        let mut restored_epochs = 0;

        loop {
            let epoch = {
                let j = journal.as_mut().expect("verified execution journal");
                let exec = j.execution.as_ref().expect("verified execution");
                let run_id = j.run_id;
                j.store
                    .with(|store| match store.monitor_epoch(run_id, &monitor_frame)? {
                        Some(existing) => Ok::<_, Error>(existing),
                        None => {
                            let _ = exec.time(store)?;
                            let now = exec.host.clock()?.evidence;
                            validate_poll_clock(&now)?;
                            let anchor_boot_ns =
                                now.boot_ms.checked_mul(1_000_000).ok_or(Error::Deadline)?;
                            Ok(store.init_monitor_epoch(
                                run_id,
                                &monitor_frame,
                                mode,
                                &now.boot_id,
                                anchor_boot_ns,
                                now.utc_upper_ms,
                                now.utc_lower_ms,
                            )?)
                        }
                    })?
            };

            let j = journal.as_mut().expect("verified execution journal");
            let run_id = j.run_id;
            for index in restored_epochs..epoch.diff_epoch {
                let frame = FrameKey::new(format!("{}@{index}", monitor_frame.as_str()))?;
                if let Some(bytes) = j.store.with(|store| store.checkpoint(run_id, &frame))? {
                    j.restore_registrations(&bytes)?;
                }
            }
            restored_epochs = epoch.diff_epoch;

            match epoch.phase {
                MonitorPhase::Completed => {
                    return completed_control(&epoch);
                }
                MonitorPhase::Phase1Idle => {
                    let j = journal.as_mut().expect("verified execution journal");
                    let poll_frame = FrameKey::new(format!(
                        "{}#poll@{}",
                        monitor_frame.as_str(),
                        epoch.poll_count
                    ))?;
                    j.replay_body_failure(&poll_frame)?;
                    let exec = j.execution.as_ref().expect("verified execution");
                    let due = j.store.with(|store| {
                        exec.time(store)?;
                        if let Some(schedule) = &epoch.next_poll_at {
                            poll_is_due(schedule, &exec.host.clock()?.evidence)
                        } else {
                            Ok(true)
                        }
                    })?;
                    if !due && let Some(schedule) = &epoch.next_poll_at {
                        return Err(Error::WaitingMonitor(MonitorWait {
                            frame_key: monitor_frame,
                            poll_count: epoch.poll_count,
                            diff_epoch: epoch.diff_epoch,
                            next_poll_at: schedule.clone(),
                        }));
                    }

                    let contract = exec.host.clock_contract(watch_op);
                    let max_slew_ppm = exec.pin.max_slew_ppm;
                    let (watch_value, cursor_utc_ms) = dispatch_watch_call(
                        self,
                        watch,
                        state,
                        poll_frame,
                        (&monitor_frame, &epoch),
                        j,
                        |utc_hi, retries| {
                            if let Some(contract) = contract {
                                let timing = &watch["timing"];
                                check_retention_safety(&RetentionCheckInput {
                                    cursor_utc_ms: epoch.cursor_utc_ms.ok_or(Error::Deadline)?,
                                    now_utc_hi_ms: utc_hi,
                                    active_bound_ms: watch_active_bound_ms(timing, retries)?,
                                    suspend_timeout_ms: 0,
                                    poll_jitter_ms: every_ms,
                                    reconcile_grace_ms: timing["cancel_grace_ms"]
                                        .as_u64()
                                        .unwrap_or(0),
                                    rho_local_ppm: effective_local_ppm(max_slew_ppm, 0)?,
                                    contract,
                                })?;
                            }
                            Ok(())
                        },
                    )?;
                    let ev_bytes = canonical(&watch_value)?;
                    let digest = hash(&ev_bytes);

                    match mode {
                        MonitorMode::OnDiff => {
                            let max_polls = max_polls.expect("on_diff requires max_polls");
                            let is_baseline = !epoch.has_baseline;
                            let is_quiet = !is_baseline
                                && epoch.last_poll_digest.as_deref() == Some(digest.as_str());

                            if is_baseline || is_quiet {
                                let external_until = self.eval_external_until(
                                    until_expr,
                                    until_uses_event,
                                    state,
                                    journal,
                                )?;

                                if external_until {
                                    let j = journal.as_mut().expect("verified execution journal");
                                    let run_id = j.run_id;
                                    j.store.with(|store| {
                                        store.commit_monitor_quiet_poll(
                                            run_id,
                                            &monitor_frame,
                                            epoch.poll_count,
                                            true,
                                            &digest,
                                            cursor_utc_ms,
                                            None,
                                            Some((MonitorOutcome::Succeeded, None)),
                                        )
                                    })?;
                                    return Ok(Control::Next);
                                }

                                if !is_baseline && epoch.poll_count >= max_polls {
                                    let (outcome, reason) =
                                        self.eval_exhaust(&step.operands["on_exhaust"], state)?;
                                    let j = journal.as_mut().expect("verified execution journal");
                                    let run_id = j.run_id;
                                    j.store.with(|store| {
                                        store.commit_monitor_quiet_poll(
                                            run_id,
                                            &monitor_frame,
                                            epoch.poll_count,
                                            true,
                                            &digest,
                                            cursor_utc_ms,
                                            None,
                                            Some((outcome, Some(&reason))),
                                        )
                                    })?;
                                    return Ok(outcome_to_control(outcome, reason));
                                }

                                let next_poll_index =
                                    epoch.poll_count.checked_add(1).ok_or(Error::Deadline)?;
                                let j = journal.as_mut().expect("verified execution journal");
                                let exec = j.execution.as_ref().expect("verified execution");
                                let run_id = j.run_id;
                                j.store.with(|store| {
                                    exec.time(store)?;
                                    let next_at = compute_next_poll_at(
                                        &epoch,
                                        next_poll_index,
                                        every_ms,
                                        &exec.host.clock()?.evidence,
                                        exec.pin.max_slew_ppm,
                                    )?;
                                    Ok::<_, Error>(store.commit_monitor_quiet_poll(
                                        run_id,
                                        &monitor_frame,
                                        epoch.poll_count,
                                        true,
                                        &digest,
                                        cursor_utc_ms,
                                        Some(&next_at),
                                        None,
                                    )?)
                                })?;
                            } else {
                                // Non-empty diff: atomic Phase-1 -> Phase-2 handoff in one SQLite txn.
                                let j = journal.as_mut().expect("verified execution journal");
                                let run_id = j.run_id;
                                j.store.with(|store| {
                                    store.commit_monitor_diff(
                                        run_id,
                                        &monitor_frame,
                                        epoch.poll_count,
                                        epoch.diff_epoch,
                                        &digest,
                                        cursor_utc_ms,
                                        &digest,
                                        &ev_bytes,
                                    )
                                })?;
                            }
                        }
                        MonitorMode::OnTick => {
                            let j = journal.as_mut().expect("verified execution journal");
                            let run_id = j.run_id;
                            j.store.with(|store| {
                                store.commit_monitor_diff(
                                    run_id,
                                    &monitor_frame,
                                    epoch.poll_count,
                                    epoch.diff_epoch,
                                    &digest,
                                    cursor_utc_ms,
                                    &digest,
                                    &ev_bytes,
                                )
                            })?;
                        }
                    }
                }
                MonitorPhase::Phase2Running => {
                    let ev_bytes = epoch
                        .ev_payload
                        .as_ref()
                        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                    let ev_ref = epoch
                        .ev_payload_ref
                        .as_deref()
                        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                    if hash(ev_bytes) != ev_ref {
                        return Err(Error::Invalid("monitor ev_payload digest mismatch"));
                    }
                    let ev_value: Value = serde_json::from_slice(ev_bytes)?;

                    let mut phase2_state = state.clone();
                    phase2_state
                        .epochs
                        .push((step.path.to_owned(), epoch.diff_epoch));
                    phase2_state
                        .values
                        .insert(event_binding.to_owned(), ev_value);

                    let j = journal.as_mut().expect("verified execution journal");
                    let registration_start = j.registration_counts();
                    let exit = match handler_path {
                        Some(path) => self.block(ops, path, &mut phase2_state, journal)?,
                        None => Control::Next,
                    };
                    let j = journal.as_mut().expect("verified execution journal");
                    let registrations = j.checkpoint_registrations(registration_start)?;
                    let epoch_frame = phase2_state.frame(step.path)?;
                    let checkpoint = registrations.as_deref().map(|bytes| (&epoch_frame, bytes));
                    let terminal = match exit {
                        Control::Next => None,
                        Control::Cancelled(reason) => Some((MonitorOutcome::Cancelled, reason)),
                        Control::Escalated(reason) => Some((MonitorOutcome::Escalated, reason)),
                        _ => return Err(Error::Invalid("monitor on_event exit")),
                    };
                    if let Some((outcome, reason)) = terminal {
                        let run_id = j.run_id;
                        j.store.with(|store| {
                            store.complete_monitor_phase2_with_checkpoint(
                                run_id,
                                &monitor_frame,
                                epoch.diff_epoch,
                                None,
                                Some((outcome, Some(&reason))),
                                checkpoint,
                            )
                        })?;
                        return Ok(outcome_to_control(outcome, reason));
                    }

                    let until_satisfied =
                        self.eval_phase2_until(until_expr, &phase2_state, journal)?;
                    let completed_events =
                        epoch.diff_epoch.checked_add(1).ok_or(Error::Deadline)?;
                    let poll_exhausted = match mode {
                        MonitorMode::OnDiff => {
                            let max_polls = max_polls.expect("on_diff requires max_polls");
                            epoch.poll_count > max_polls
                        }
                        MonitorMode::OnTick => {
                            max_polls.is_some_and(|limit| epoch.poll_count >= limit)
                        }
                    };

                    if until_satisfied {
                        let j = journal.as_mut().expect("verified execution journal");
                        let run_id = j.run_id;
                        j.store.with(|store| {
                            store.complete_monitor_phase2_with_checkpoint(
                                run_id,
                                &monitor_frame,
                                epoch.diff_epoch,
                                None,
                                Some((MonitorOutcome::Succeeded, None)),
                                checkpoint,
                            )
                        })?;
                        return Ok(Control::Next);
                    }

                    if completed_events >= max_events || poll_exhausted {
                        let (outcome, reason) =
                            self.eval_exhaust(&step.operands["on_exhaust"], state)?;
                        let j = journal.as_mut().expect("verified execution journal");
                        let run_id = j.run_id;
                        j.store.with(|store| {
                            store.complete_monitor_phase2_with_checkpoint(
                                run_id,
                                &monitor_frame,
                                epoch.diff_epoch,
                                None,
                                Some((outcome, Some(&reason))),
                                checkpoint,
                            )
                        })?;
                        return Ok(outcome_to_control(outcome, reason));
                    }

                    let j = journal.as_mut().expect("verified execution journal");
                    let exec = j.execution.as_ref().expect("verified execution");
                    let run_id = j.run_id;
                    j.store.with(|store| {
                        exec.time(store)?;
                        let next_at = compute_next_poll_at(
                            &epoch,
                            epoch.poll_count,
                            every_ms,
                            &exec.host.clock()?.evidence,
                            exec.pin.max_slew_ppm,
                        )?;
                        Ok::<_, Error>(store.complete_monitor_phase2_with_checkpoint(
                            run_id,
                            &monitor_frame,
                            epoch.diff_epoch,
                            Some(&next_at),
                            None,
                            checkpoint,
                        )?)
                    })?;
                    restored_epochs = completed_events;
                }
            }
        }
    }

    fn eval_external_until(
        &self,
        until_expr: Option<&Value>,
        until_uses_event: bool,
        state: &State,
        journal: &Option<Journal<'_, '_, '_>>,
    ) -> Result<bool> {
        let Some(expr) = until_expr else {
            return Ok(false);
        };
        if until_uses_event {
            return Ok(false);
        }
        let host = journal
            .as_ref()
            .and_then(|j| j.execution.as_ref())
            .map(|exec| exec.host);
        boolean(&self.eval_with_host(expr, state, Some(host))?)
    }

    fn eval_phase2_until(
        &self,
        until_expr: Option<&Value>,
        phase2_state: &State,
        journal: &Option<Journal<'_, '_, '_>>,
    ) -> Result<bool> {
        let Some(expr) = until_expr else {
            return Ok(false);
        };
        let host = journal
            .as_ref()
            .and_then(|j| j.execution.as_ref())
            .map(|exec| exec.host);
        boolean(&self.eval_with_host(expr, phase2_state, Some(host))?)
    }

    fn eval_exhaust(&self, exhaust: &Value, state: &State) -> Result<(MonitorOutcome, String)> {
        let outcome = match string(&exhaust["action"])? {
            "cancel" => MonitorOutcome::Cancelled,
            "escalate" => MonitorOutcome::Escalated,
            _ => return Err(Error::Invalid("monitor on_exhaust action")),
        };
        let reason = string(&self.eval(&exhaust["reason"], state)?)?.to_owned();
        Ok((outcome, reason))
    }
}

fn completed_control(epoch: &MonitorEpochState) -> Result<Control> {
    let outcome = epoch.outcome.ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
    let reason = epoch
        .outcome_reason
        .clone()
        .unwrap_or_else(|| "monitor_exhausted".into());
    Ok(outcome_to_control(outcome, reason))
}

fn outcome_to_control(outcome: MonitorOutcome, reason: String) -> Control {
    match outcome {
        MonitorOutcome::Succeeded => Control::Next,
        MonitorOutcome::Cancelled => Control::Cancelled(reason),
        MonitorOutcome::Escalated => Control::Escalated(reason),
    }
}

fn validate_poll_clock(now: &ClockEvidence) -> Result<()> {
    if now.boot_id.is_empty() || now.utc_lower_ms < 0 || now.utc_upper_ms < now.utc_lower_ms {
        return Err(Error::Deadline);
    }
    Ok(())
}

pub(super) fn poll_is_due(schedule: &MonitorPollSchedule, now: &ClockEvidence) -> Result<bool> {
    validate_poll_clock(now)?;
    if now.boot_id == schedule.boot_id {
        Ok(
            now.boot_ms.checked_mul(1_000_000).ok_or(Error::Deadline)?
                >= schedule.next_poll_boot_ns,
        )
    } else {
        Ok(now.utc_lower_ms >= schedule.next_poll_utc_ms)
    }
}

/// Computes the next durable poll schedule clamped strictly to the monitor's
/// initial `(anchor_boot_id, anchor_boot_ns, anchor_utc_ms)` schedule anchor.
fn compute_next_poll_at(
    epoch: &MonitorEpochState,
    next_poll_index: u64,
    every_ms: u64,
    now: &ClockEvidence,
    max_slew_ppm: u32,
) -> Result<MonitorPollSchedule> {
    validate_poll_clock(now)?;
    let rho_local = effective_local_ppm(max_slew_ppm, 0)?;
    let boot_id = epoch
        .anchor_boot_id
        .clone()
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
    let anchor_boot_ns = epoch
        .anchor_boot_ns
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
    let anchor_utc_ms = epoch
        .anchor_utc_ms
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
    let elapsed_ms = if now.boot_id == boot_id {
        now.boot_ms
            .checked_sub(anchor_boot_ns / 1_000_000)
            .ok_or(Error::Deadline)?
    } else {
        // Select the next slot on the same inflated cadence used by the UTC
        // due check. A slow boot clock must not cause an extra skipped slot.
        let utc_elapsed = now
            .utc_upper_ms
            .checked_sub(anchor_utc_ms)
            .ok_or(Error::Deadline)?;
        elapsed_local(
            u64::try_from(utc_elapsed).map_err(|_| Error::Deadline)?,
            rho_local,
        )
    };
    let future_index = (elapsed_ms / every_ms)
        .checked_add(1)
        .ok_or(Error::Deadline)?;
    let offset_ms = next_poll_index
        .max(future_index)
        .checked_mul(every_ms)
        .ok_or(Error::Deadline)?;
    let offset_ns = offset_ms.checked_mul(1_000_000).ok_or(Error::Deadline)?;
    let utc_offset =
        i64::try_from(inflate_local(offset_ms, rho_local)?).map_err(|_| Error::Deadline)?;
    let next_poll_boot_ns = anchor_boot_ns
        .checked_add(offset_ns)
        .ok_or(Error::Deadline)?;
    let next_poll_utc_ms = anchor_utc_ms
        .checked_add(utc_offset)
        .ok_or(Error::Deadline)?;
    Ok(MonitorPollSchedule {
        boot_id,
        next_poll_boot_ns,
        next_poll_utc_ms,
    })
}

pub(super) fn retry_poll_at(
    now: &ClockEvidence,
    delay_ms: u64,
    max_slew_ppm: u32,
) -> Result<MonitorPollSchedule> {
    validate_poll_clock(now)?;
    let utc_delay = i64::try_from(inflate_local(
        delay_ms,
        effective_local_ppm(max_slew_ppm, 0)?,
    )?)
    .map_err(|_| Error::Deadline)?;
    Ok(MonitorPollSchedule {
        boot_id: now.boot_id.clone(),
        next_poll_boot_ns: now
            .boot_ms
            .checked_add(delay_ms)
            .and_then(|ms| ms.checked_mul(1_000_000))
            .ok_or(Error::Deadline)?,
        next_poll_utc_ms: now
            .utc_upper_ms
            .checked_add(utc_delay)
            .ok_or(Error::Deadline)?,
    })
}

fn watch_active_bound_ms(timing: &Value, retries: u64) -> Result<u64> {
    let timeout_ms = timing["timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .ok_or(Error::Invalid("watch timeout_ms"))?;
    let retry_backoff_ms = timing["retry_backoff_ms"].as_u64().unwrap_or(0);
    let cancel_grace_ms = timing["cancel_grace_ms"].as_u64().unwrap_or(0);
    let attempts = retries.checked_add(1).ok_or(Error::Deadline)?;
    let per_attempt = timeout_ms
        .checked_add(cancel_grace_ms)
        .ok_or(Error::Deadline)?;
    attempts
        .checked_mul(per_attempt)
        .and_then(|all| {
            retries
                .checked_mul(retry_backoff_ms)
                .and_then(|backoff| all.checked_add(backoff))
        })
        .ok_or(Error::Deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_poll_deadlines_refuse_invalid_clock_and_overflow() {
        let epoch = MonitorEpochState {
            mode: MonitorMode::OnDiff,
            phase: MonitorPhase::Phase1Idle,
            poll_count: 0,
            diff_epoch: 0,
            has_baseline: false,
            last_poll_digest: None,
            ev_payload_ref: None,
            ev_payload: None,
            anchor_boot_id: Some("anchor".into()),
            anchor_boot_ns: Some(0),
            anchor_utc_ms: Some(i64::MAX - 10_000),
            cursor_utc_ms: None,
            next_poll_at: None,
            outcome: None,
            outcome_reason: None,
        };
        let now = ClockEvidence {
            boot_id: "anchor".into(),
            boot_ms: 0,
            utc_lower_ms: i64::MAX - 10_000,
            utc_upper_ms: i64::MAX - 10_000,
        };
        assert!(matches!(
            compute_next_poll_at(&epoch, 1, 10_000, &now, 100_500),
            Err(Error::Deadline)
        ));
        assert!(matches!(
            compute_next_poll_at(&epoch, u64::MAX, 2, &now, 100_500),
            Err(Error::Deadline)
        ));
        assert!(matches!(
            compute_next_poll_at(&epoch, 1, u64::MAX, &now, 100_500),
            Err(Error::Deadline)
        ));
        assert!(matches!(
            compute_next_poll_at(&epoch, 1, 1, &now, 1_000_000),
            Err(Error::Deadline)
        ));
        let schedule = compute_next_poll_at(&epoch, 1, 1, &now, 100_500).unwrap();
        let mut invalid = now;
        invalid.boot_ms = u64::MAX;
        assert!(matches!(
            poll_is_due(&schedule, &invalid),
            Err(Error::Deadline)
        ));
        invalid.boot_id = "reboot".into();
        invalid.utc_lower_ms = i64::MAX;
        assert!(matches!(
            poll_is_due(&schedule, &invalid),
            Err(Error::Deadline)
        ));
    }
}
