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

use std::time::Duration;

use serde_json::Value;

use super::{
    Control, Error, Journal, Reducer, Result, State, Step,
    clock::{RetentionCheckInput, check_retention_safety, effective_local_ppm},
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

impl Reducer {
    pub(super) fn monitor(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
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

        loop {
            let epoch = {
                let j = journal.as_mut().expect("verified execution journal");
                let exec = j.execution.as_ref().expect("verified execution");
                match j.store.monitor_epoch(j.run_id, &monitor_frame)? {
                    Some(existing) => existing,
                    None => {
                        let _ = exec.time()?;
                        let now = exec.host.clock()?;
                        let anchor_boot_ns =
                            now.boot_ms.checked_mul(1_000_000).ok_or(Error::Deadline)?;
                        j.store.init_monitor_epoch(
                            j.run_id,
                            &monitor_frame,
                            mode,
                            &now.boot_id,
                            anchor_boot_ns,
                            now.utc_upper_ms,
                        )?
                    }
                }
            };

            match epoch.phase {
                MonitorPhase::Completed => {
                    return completed_control(&epoch);
                }
                MonitorPhase::Phase1Idle => {
                    let (now, utc_hi, remaining) = {
                        let j = journal.as_ref().expect("verified execution journal");
                        let exec = j.execution.as_ref().expect("verified execution");
                        let (utc_hi, remaining) = exec.time_utc_hi()?;
                        let now = exec.host.clock()?;
                        (now, utc_hi, remaining)
                    };

                    if let Some(schedule) = &epoch.next_poll_at
                        && !poll_is_due(schedule, &now)
                    {
                        return Err(Error::WaitingMonitor(MonitorWait {
                            frame_key: monitor_frame,
                            poll_count: epoch.poll_count,
                            diff_epoch: epoch.diff_epoch,
                            next_poll_at: schedule.clone(),
                        }));
                    }

                    // Enforce per-op NTP slew + err_remote retention safety when declared.
                    {
                        let j = journal.as_ref().expect("verified execution journal");
                        let exec = j.execution.as_ref().expect("verified execution");
                        if let Some(contract) = exec.host.clock_contract(watch_op) {
                            let cursor_utc_ms = epoch.anchor_utc_ms.unwrap_or(now.utc_upper_ms);
                            let timing = &watch["timing"];
                            let active_bound_ms = watch_active_bound_ms(timing)?;
                            let cancel_grace_ms = timing["cancel_grace_ms"].as_u64().unwrap_or(0);
                            let rho_local_ppm = effective_local_ppm(exec.pin.max_slew_ppm, 0)?;
                            check_retention_safety(&RetentionCheckInput {
                                cursor_utc_ms,
                                now_utc_hi_ms: utc_hi,
                                active_bound_ms,
                                suspend_timeout_ms: 0,
                                poll_jitter_ms: every_ms,
                                reconcile_grace_ms: cancel_grace_ms,
                                rho_local_ppm,
                                contract,
                            })?;
                        }
                    }

                    let poll_frame = FrameKey::new(format!(
                        "{}#poll@{}",
                        monitor_frame.as_str(),
                        epoch.poll_count
                    ))?;
                    let watch_value = {
                        let j = journal.as_mut().expect("verified execution journal");
                        dispatch_watch_call(self, watch, state, &poll_frame, j)?
                    };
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
                                    step.path,
                                    epoch.poll_count,
                                    until_expr,
                                    until_uses_event,
                                    state,
                                    journal,
                                )?;

                                if external_until {
                                    let j = journal.as_mut().expect("verified execution journal");
                                    j.store.commit_monitor_quiet_poll(
                                        j.run_id,
                                        &monitor_frame,
                                        epoch.poll_count,
                                        true,
                                        &digest,
                                        None,
                                        Some((MonitorOutcome::Succeeded, None)),
                                    )?;
                                    return Ok(Control::Next);
                                }

                                if !is_baseline && epoch.poll_count >= max_polls {
                                    let (outcome, reason) =
                                        self.eval_exhaust(&step.operands["on_exhaust"], state)?;
                                    let j = journal.as_mut().expect("verified execution journal");
                                    j.store.commit_monitor_quiet_poll(
                                        j.run_id,
                                        &monitor_frame,
                                        epoch.poll_count,
                                        true,
                                        &digest,
                                        None,
                                        Some((outcome, Some(&reason))),
                                    )?;
                                    return Ok(outcome_to_control(outcome, reason));
                                }

                                let next_poll_index =
                                    epoch.poll_count.checked_add(1).ok_or(Error::Deadline)?;
                                let next_at = compute_next_poll_at(
                                    &epoch,
                                    next_poll_index,
                                    every_ms,
                                    remaining,
                                )?;
                                let j = journal.as_mut().expect("verified execution journal");
                                j.store.commit_monitor_quiet_poll(
                                    j.run_id,
                                    &monitor_frame,
                                    epoch.poll_count,
                                    true,
                                    &digest,
                                    Some(&next_at),
                                    None,
                                )?;
                            } else {
                                // Non-empty diff: atomic Phase-1 -> Phase-2 handoff in one SQLite txn.
                                let j = journal.as_mut().expect("verified execution journal");
                                j.store.commit_monitor_diff(
                                    j.run_id,
                                    &monitor_frame,
                                    epoch.poll_count,
                                    epoch.diff_epoch,
                                    &digest,
                                    &digest,
                                    &ev_bytes,
                                )?;
                            }
                        }
                        MonitorMode::OnTick => {
                            let j = journal.as_mut().expect("verified execution journal");
                            j.store.commit_monitor_diff(
                                j.run_id,
                                &monitor_frame,
                                epoch.poll_count,
                                epoch.diff_epoch,
                                &digest,
                                &digest,
                                &ev_bytes,
                            )?;
                        }
                    }
                }
                MonitorPhase::Phase2Running => {
                    let ev_bytes = epoch
                        .ev_payload
                        .as_ref()
                        .ok_or(Error::Invalid("missing monitor ev_payload"))?;
                    let ev_ref = epoch
                        .ev_payload_ref
                        .as_deref()
                        .ok_or(Error::Invalid("missing monitor ev_payload_ref"))?;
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

                    if let Some(handler_path) = handler_path {
                        match self.block(ops, handler_path, &mut phase2_state, journal)? {
                            Control::Next => {}
                            Control::Cancelled(reason) => {
                                let j = journal.as_mut().expect("verified execution journal");
                                j.store.complete_monitor_phase2(
                                    j.run_id,
                                    &monitor_frame,
                                    epoch.diff_epoch,
                                    None,
                                    Some((MonitorOutcome::Cancelled, Some(&reason))),
                                )?;
                                return Ok(Control::Cancelled(reason));
                            }
                            Control::Escalated(reason) => {
                                let j = journal.as_mut().expect("verified execution journal");
                                j.store.complete_monitor_phase2(
                                    j.run_id,
                                    &monitor_frame,
                                    epoch.diff_epoch,
                                    None,
                                    Some((MonitorOutcome::Escalated, Some(&reason))),
                                )?;
                                return Ok(Control::Escalated(reason));
                            }
                            _ => return Err(Error::Invalid("monitor on_event exit")),
                        }
                    }

                    let until_satisfied = self.eval_phase2_until(
                        step.path,
                        epoch.poll_count,
                        until_expr,
                        &phase2_state,
                        journal,
                    )?;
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
                        j.store.complete_monitor_phase2(
                            j.run_id,
                            &monitor_frame,
                            epoch.diff_epoch,
                            None,
                            Some((MonitorOutcome::Succeeded, None)),
                        )?;
                        return Ok(Control::Next);
                    }

                    if completed_events >= max_events || poll_exhausted {
                        let (outcome, reason) =
                            self.eval_exhaust(&step.operands["on_exhaust"], state)?;
                        let j = journal.as_mut().expect("verified execution journal");
                        j.store.complete_monitor_phase2(
                            j.run_id,
                            &monitor_frame,
                            epoch.diff_epoch,
                            None,
                            Some((outcome, Some(&reason))),
                        )?;
                        return Ok(outcome_to_control(outcome, reason));
                    }

                    let remaining = {
                        let j = journal.as_ref().expect("verified execution journal");
                        let exec = j.execution.as_ref().expect("verified execution");
                        let (_, remaining) = exec.time()?;
                        remaining
                    };
                    let next_at =
                        compute_next_poll_at(&epoch, epoch.poll_count, every_ms, remaining)?;
                    let j = journal.as_mut().expect("verified execution journal");
                    j.store.complete_monitor_phase2(
                        j.run_id,
                        &monitor_frame,
                        epoch.diff_epoch,
                        Some(&next_at),
                        None,
                    )?;
                }
            }
        }
    }

    fn eval_external_until(
        &self,
        monitor_path: &str,
        poll_count: u64,
        until_expr: Option<&Value>,
        until_uses_event: bool,
        state: &State,
        journal: &Option<Journal<'_, '_>>,
    ) -> Result<bool> {
        if let Some(j) = journal.as_ref()
            && let Some(exec) = j.execution.as_ref()
            && let Some(satisfied) = exec.host.monitor_until_external(monitor_path, poll_count)?
        {
            return Ok(satisfied);
        }
        if let Some(expr) = until_expr
            && !until_uses_event
        {
            return boolean(&self.eval(expr, state)?);
        }
        Ok(false)
    }

    fn eval_phase2_until(
        &self,
        monitor_path: &str,
        poll_count: u64,
        until_expr: Option<&Value>,
        phase2_state: &State,
        journal: &Option<Journal<'_, '_>>,
    ) -> Result<bool> {
        if let Some(j) = journal.as_ref()
            && let Some(exec) = j.execution.as_ref()
            && let Some(true) = exec.host.monitor_until_external(monitor_path, poll_count)?
        {
            return Ok(true);
        }
        if let Some(expr) = until_expr {
            return boolean(&self.eval(expr, phase2_state)?);
        }
        Ok(false)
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
    let outcome = epoch
        .outcome
        .ok_or(Error::Invalid("completed monitor outcome"))?;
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

fn poll_is_due(schedule: &MonitorPollSchedule, now: &ClockEvidence) -> bool {
    if now.boot_id == schedule.boot_id {
        now.boot_ms.saturating_mul(1_000_000) >= schedule.next_poll_boot_ns
    } else {
        now.utc_upper_ms >= schedule.next_poll_utc_ms
    }
}

/// Computes the next durable poll schedule clamped strictly to the monitor's
/// initial `(anchor_boot_id, anchor_boot_ns, anchor_utc_ms)` schedule anchor.
fn compute_next_poll_at(
    epoch: &MonitorEpochState,
    next_poll_index: u64,
    every_ms: u64,
    _remaining: Duration,
) -> Result<MonitorPollSchedule> {
    let boot_id = epoch
        .anchor_boot_id
        .clone()
        .ok_or(Error::Invalid("monitor anchor_boot_id"))?;
    let anchor_boot_ns = epoch
        .anchor_boot_ns
        .ok_or(Error::Invalid("monitor anchor_boot_ns"))?;
    let anchor_utc_ms = epoch
        .anchor_utc_ms
        .ok_or(Error::Invalid("monitor anchor_utc_ms"))?;
    let offset_ms = next_poll_index
        .checked_mul(every_ms)
        .ok_or(Error::Deadline)?;
    let offset_ns = offset_ms.checked_mul(1_000_000).ok_or(Error::Deadline)?;
    let offset_i64 = i64::try_from(offset_ms).map_err(|_| Error::Deadline)?;
    let next_poll_boot_ns = anchor_boot_ns
        .checked_add(offset_ns)
        .ok_or(Error::Deadline)?;
    let next_poll_utc_ms = anchor_utc_ms
        .checked_add(offset_i64)
        .ok_or(Error::Deadline)?;
    Ok(MonitorPollSchedule {
        boot_id,
        next_poll_boot_ns,
        next_poll_utc_ms,
    })
}

fn watch_active_bound_ms(timing: &Value) -> Result<u64> {
    let timeout_ms = timing["timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .ok_or(Error::Invalid("watch timeout_ms"))?;
    let retries = timing["retries"].as_u64().unwrap_or(0);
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
