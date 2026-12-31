//! Durable local handoff. The Store holds exclusive execution ownership
//! across the synchronous run tree. SQLite keeps the immutable reservation and
//! the result across owner loss, while the coordinator reconstructs slot usage.

use super::*;

const AUTHORITY: &str = "afl/local-subrun@1";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    schema: String,
    recorded_at_ms: i64,
    record: SubrunRecord,
}

fn key(child_id: &str) -> EffectKey {
    EffectKey {
        authority_instance_id: AUTHORITY.into(),
        effect_id: child_id.into(),
    }
}

impl Handoff {
    fn effect(&self) -> Result<EffectRequest> {
        let record = &self.record;
        Ok(EffectRequest {
            key: key(&record.child_run_id),
            run_id: record.parent_run_id.clone(),
            frame: record.frame_key.clone(),
            idempotency_key: record.child_run_id.clone(),
            consumer: ConsumerBinding {
                op_id: SUBRUN_OP_ID.into(),
                args_jcs: serde_json::to_vec(&serde_json::to_value(self)?)?,
            },
        })
    }

    fn read(effect: &EffectRequest) -> Result<Self> {
        let handoff: Self = serde_json::from_slice(&effect.consumer.args_jcs)?;
        if handoff.recorded_at_ms < 0
            || !af_contracts::is_digest(&handoff.record.pin_digest)
            || !af_contracts::is_digest(&handoff.record.inputs_digest)
            || handoff.record.child_state_bytes == 0
            || handoff.record.child_state_bytes > MAX_ROOT_HEADER_BYTES
            || handoff.record.propagated_active_deadline_ms > handoff.record.propagated_deadline_ms
            || handoff.record.propagated_active_deadline_ms <= handoff.recorded_at_ms
            || handoff.schema != AUTHORITY
            || handoff.record.state != SubrunState::Recorded
            || handoff.record.outcome.is_some()
            || handoff.record.child_depth == 0
            || handoff.record.child_depth > MAX_SUBRUN_DEPTH
            || derive_child_run_id(&effect.run_id, &effect.frame)? != effect.key.effect_id
            || handoff.effect()? != *effect
        {
            return Err(Error::Invalid("local subrun handoff"));
        }
        Ok(handoff)
    }
}

const ADMISSION: &str = "afl/local-subrun-admission@1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalAdmission {
    schema: String,
    started_at_ms: i64,
    inputs_digest: String,
}

/// Durable status of a validated local subrun handoff.
#[derive(Debug, PartialEq, Eq)]
pub enum RecordedSubrunStatus {
    Unadmitted,
    Admitted,
    Settled(SubrunOutcome),
}

pub(crate) fn recorded_subrun(
    store: &Store,
    id: &str,
    require_admission: bool,
) -> Result<Option<(SubrunRecord, RecordedSubrunStatus)>> {
    let Some((request, state)) = store.effect(&key(id))? else {
        return Ok(None);
    };
    let handoff = Handoff::read(&request)?;
    let record = handoff.record;
    let started_at_ms = if let Some(header) = store.run(id)? {
        let admission: LocalAdmission = serde_json::from_slice(&header.bytes)?;
        if admission.schema != ADMISSION
            || header.pin_digest != record.pin_digest
            || admission.inputs_digest != record.inputs_digest
            || !(handoff.recorded_at_ms..record.propagated_deadline_ms)
                .contains(&admission.started_at_ms)
        {
            return Err(Error::Invalid("local subrun admission binding"));
        }
        Some(admission.started_at_ms)
    } else if require_admission {
        return Err(Error::Invalid("missing local subrun admission"));
    } else {
        None
    };
    let status = match state {
        EffectState::Reserved if started_at_ms.is_none() => RecordedSubrunStatus::Unadmitted,
        EffectState::Reserved => RecordedSubrunStatus::Admitted,
        EffectState::Completed(bytes) => {
            let earliest = started_at_ms.unwrap_or(handoff.recorded_at_ms);
            let (completion, _) = read_completion(&bytes, id, earliest, i64::MAX)?;
            // Before admission the only valid settlement is a cancellation with no outputs.
            if started_at_ms.is_none()
                && completion.outcome != cancelled(id.into(), &completion.outcome.output_summary)
            {
                return Err(Error::Invalid("local subrun completion without admission"));
            }
            RecordedSubrunStatus::Settled(completion.outcome)
        }
        EffectState::Absent | EffectState::Ambiguous => {
            return Err(Error::Invalid("local subrun effect state"));
        }
    };
    Ok(Some((record, status)))
}

const COMPLETION: &str = "afl/local-subrun-completion@1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalCompletion {
    schema: String,
    pub(crate) settled_at_ms: i64,
    pub(crate) outcome: SubrunOutcome,
}

const WAKE: &str = "afl/local-subrun-wake@1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalWake {
    schema: String,
    at_ms: i64,
}

// The frame namespace starting with '~' is outside compiler-generated paths.
fn wake_frame(child_id: &str) -> Result<FrameKey> {
    Ok(FrameKey::new(format!("fk1:~wake/{child_id}"))?)
}

pub(crate) fn validate_wake_checkpoint(bytes: &[u8]) -> Result<()> {
    let wake: LocalWake = serde_json::from_slice(bytes)?;
    if wake.schema != WAKE {
        return Err(Error::Invalid("local subrun wake schema"));
    }
    Ok(())
}

fn read_wake(store: &Store, parent: &str, child: &str) -> Result<Option<i64>> {
    store
        .checkpoint(parent, &wake_frame(child)?)?
        .map(|bytes| {
            let wake: LocalWake = serde_json::from_slice(&bytes)?;
            if wake.schema != WAKE {
                return Err(Error::Invalid("local subrun wake schema"));
            }
            Ok(wake.at_ms)
        })
        .transpose()
}

fn read_completion(
    bytes: &[u8],
    child: &str,
    recorded_at_ms: i64,
    now_ms: i64,
) -> Result<(LocalCompletion, SubrunState)> {
    let completion: LocalCompletion = serde_json::from_slice(bytes)?;
    if completion.schema != COMPLETION
        || !(recorded_at_ms..=now_ms).contains(&completion.settled_at_ms)
        || completion.outcome.child_run_id != child
        || !af_contracts::is_digest(&completion.outcome.outputs_digest)
    {
        return Err(Error::Invalid("local subrun completion"));
    }
    let state = match completion.outcome.status.as_str() {
        "succeeded" => SubrunState::Succeeded,
        "failed" => SubrunState::Failed,
        "cancelled" => SubrunState::Cancelled,
        _ => return Err(Error::Invalid("local subrun outcome")),
    };
    Ok((completion, state))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveClock {
    remaining_ms: i64,
    since_ms: i64,
    suspended_on: Option<String>,
}

// Record only the interval between a child returning an actual wait and
// admission to resume it. Nested handoffs already have their own journal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayPark {
    authority: String,
    effect: String,
    frame: String,
    token: String,
    until_utc: i64,
    until_boot: u64,
    at: i64,
}

fn gateway_frame(i: usize, edge: &str) -> Result<FrameKey> {
    Ok(FrameKey::new(format!("fk1:~child-park/{i}/{edge}"))?)
}

pub(crate) fn validate_child_park_checkpoint(edge: &str, bytes: &[u8]) -> Result<()> {
    match edge {
        "out" => {
            let _: GatewayPark = serde_json::from_slice(bytes)?;
            Ok(())
        }
        "in" => {
            let _: i64 = serde_json::from_slice(bytes)?;
            Ok(())
        }
        _ => Err(Error::Invalid("local child park frame")),
    }
}

type Span = (i64, Option<i64>, String);
fn gateway_history(store: &Store, id: &str, now: i64) -> Result<(Vec<Span>, bool)> {
    let mut history = Vec::new();
    for i in 0usize.. {
        let Some(bytes) = store.checkpoint(id, &gateway_frame(i, "out")?)? else {
            return Ok((history, false));
        };
        let mark: GatewayPark = serde_json::from_slice(&bytes)?;
        let key = EffectKey {
            authority_instance_id: mark.authority,
            effect_id: mark.effect,
        };
        let wait = store
            .suspend_wait(&key)?
            .ok_or(Error::Invalid("missing child wait"))?;
        let wake = store.checkpoint(id, &gateway_frame(i, "in")?)?;
        let at = match &wake {
            Some(bytes) => serde_json::from_slice::<i64>(bytes)?,
            None => now,
        };
        if wait.run_id != id
            || wait.frame.as_str() != mark.frame
            || wait.host_wait_token != mark.token
            || wait.suspend_deadline_boot_ms != Some(mark.until_boot)
            || wait.suspend_deadline_utc_hi_ms != Some(mark.until_utc)
            || !(mark.at..=now).contains(&at)
            || (wake.is_none() && wait.phase != storage::SuspendWaitPhase::Suspended)
        {
            return Err(Error::Invalid("local child wait history"));
        }
        history.push((mark.at, Some(at), format!("gateway/{i}")));
        if wake.is_none() {
            return Ok((history, true));
        }
    }
    unreachable!()
}

pub(crate) fn park_gateway(
    store: &mut Store,
    wait: &storage::SuspendWaitKey,
    at: i64,
) -> Result<()> {
    let id = &wait.run_id;
    let (history, open) = gateway_history(store, id, at)?;
    if open {
        return Err(Error::Invalid("duplicate pending child wait"));
    }
    let mark = GatewayPark {
        authority: wait.authority_instance_id.clone(),
        effect: wait.effect_id.clone(),
        frame: wait.frame.as_str().to_owned(),
        token: wait.host_wait_token.clone(),
        until_utc: wait.suspend_deadline_utc_hi_ms,
        until_boot: wait.suspend_deadline_boot_ms,
        at,
    };
    store.record_checkpoint(
        id,
        &gateway_frame(history.len(), "out")?,
        &serde_json::to_vec(&mark)?,
    )?;
    Ok(())
}

impl ActiveClock {
    fn recover(
        store: &Store,
        run_id: &str,
        depth: u8,
        total_deadline_ms: i64,
        started_at_ms: i64,
        allowance_ms: u64,
        now_ms: i64,
    ) -> Result<Self> {
        let mut clock = Self {
            remaining_ms: i64::try_from(allowance_ms).unwrap_or(i64::MAX),
            since_ms: started_at_ms,
            suspended_on: None,
        };
        let effects = store.effect_requests(run_id, AUTHORITY, false)?;
        // Equal millisecond stamps are possible. A wake-free handoff at the
        // same stamp as a completed interval must come after that interval.
        let mut intervals = Vec::with_capacity(effects.len());
        for effect in effects {
            let handoff = Handoff::read(&effect)?;
            let child = &handoff.record.child_run_id;
            if handoff.record.child_depth != depth + 1
                || !(started_at_ms..=now_ms).contains(&handoff.recorded_at_ms)
                || handoff.record.propagated_deadline_ms > total_deadline_ms
            {
                return Err(Error::Invalid("local subrun suspension history"));
            }
            let wake = read_wake(store, run_id, child)?;
            let (_, state) = store
                .effect(&key(child))?
                .ok_or(Error::Invalid("missing local subrun handoff"))?;
            match (state, wake) {
                (EffectState::Completed(bytes), wake) => {
                    let (completion, _) =
                        read_completion(&bytes, child, handoff.recorded_at_ms, now_ms)?;
                    if wake.is_none() && store.checkpoint(&effect.run_id, &effect.frame)?.is_some()
                    {
                        return Err(Error::Invalid("completed subrun frame without a wake"));
                    }
                    if wake.is_some_and(|at| {
                        !(completion.settled_at_ms..=now_ms).contains(&at)
                            || at >= total_deadline_ms
                    }) {
                        return Err(Error::Invalid("local subrun wake time"));
                    }
                }
                (EffectState::Reserved, None) => {}
                _ => return Err(Error::Invalid("local subrun suspension history")),
            }
            intervals.push((handoff.recorded_at_ms, wake, handoff.record.child_run_id));
        }
        intervals.extend(gateway_history(store, run_id, now_ms)?.0);
        intervals.sort_unstable_by_key(|(start, wake, _)| (*start, wake.unwrap_or(i64::MAX)));
        for (start, wake, child) in intervals {
            clock.suspend(child, start)?;
            if let Some(wake) = wake {
                clock.resume(wake);
            }
        }
        Ok(clock)
    }

    fn deadline(&self) -> Option<i64> {
        self.suspended_on
            .is_none()
            .then(|| self.since_ms.saturating_add(self.remaining_ms))
    }

    fn suspend(&mut self, child: String, at_ms: i64) -> Result<()> {
        let deadline = self
            .deadline()
            .ok_or(Error::Invalid("overlapping local subrun suspensions"))?;
        if at_ms < self.since_ms {
            return Err(Error::Invalid("local subrun clock regressed"));
        }
        if at_ms >= deadline {
            return Err(Error::DeadlineExpired {
                run_id: child,
                deadline_ms: deadline,
                now_ms: at_ms,
            });
        }
        self.remaining_ms -= at_ms - self.since_ms;
        self.suspended_on = Some(child);
        Ok(())
    }

    fn resume(&mut self, at_ms: i64) {
        self.since_ms = at_ms;
        self.suspended_on = None;
    }
}

pub(crate) enum HandoffState {
    Pending(Box<SubrunRecord>, i64),
    Completed(LocalCompletion),
}

impl SubrunCoordinator {
    pub(crate) fn admit_local_root(
        &mut self,
        store: &Store,
        spec: RunSlotSpec,
        started_at_ms: i64,
        allowance_ms: u64,
        now_ms: i64,
    ) -> Result<()> {
        let clock = ActiveClock::recover(
            store,
            &spec.run_id,
            0,
            spec.deadline_ms,
            started_at_ms,
            allowance_ms,
            now_ms,
        )?;
        let deadline_ms = clock.deadline().unwrap_or(i64::MAX).min(spec.deadline_ms);
        if now_ms >= deadline_ms {
            return Err(Error::DeadlineExpired {
                run_id: spec.run_id,
                deadline_ms,
                now_ms,
            });
        }
        if let Some(run) = self.runs.get(&spec.run_id) {
            // A local retry can still hold the original slots. Reuse them
            // only while the admitted binding and durable clock agree.
            if run.depth == spec.depth
                && run.workflow_id == spec.workflow_id
                && run.pin_digest == spec.pin_digest
                && run.fence == spec.fence
                && run.state_bytes == spec.state_bytes
                && run.deadline_ms == spec.deadline_ms
                && run.active_deadline_ms == spec.active_deadline_ms
                && run.authority_ops == spec.authority_ops
                && !run.lifecycle.is_terminal()
                && run.local_clock.as_ref() == Some(&clock)
            {
                return Ok(());
            }
            return Err(Error::DuplicateRun(spec.run_id));
        }
        let run_id = spec.run_id.clone();
        self.admit_root(spec, now_ms)?;
        self.runs
            .get_mut(&run_id)
            .expect("admitted root")
            .local_clock = Some(clock);
        Ok(())
    }

    pub(crate) fn handoff(
        &mut self,
        store: &mut Store,
        request: &SubrunSpawnRequest,
        now_ms: i64,
    ) -> Result<HandoffState> {
        let child_id = derive_child_run_id(&request.parent_run_id, &request.frame_key)?;
        let saved = store.effect(&key(&child_id))?;
        let original = saved
            .as_ref()
            .map(|(effect, _)| Handoff::read(effect))
            .transpose()?;
        let recorded_at_ms = original
            .as_ref()
            .map_or(now_ms, |entry| entry.recorded_at_ms);
        if recorded_at_ms > now_ms {
            return Err(Error::Invalid("local subrun clock regressed"));
        }
        let mut clock = self
            .runs
            .get(&request.parent_run_id)
            .and_then(|run| run.local_clock.clone());
        if original.is_none()
            && let Some(clock) = &mut clock
        {
            clock.suspend(child_id.clone(), recorded_at_ms)?;
        }
        let mut record = self
            .record_and_suspend_parent(request, None, recorded_at_ms)?
            .record()
            .clone();
        // The journal binds the original reservation. The retained owner
        // may already have admitted the child or recorded its outcome.
        let retained_state = std::mem::replace(&mut record.state, SubrunState::Recorded);
        let retained_outcome = record.outcome.take();
        let handoff = Handoff {
            schema: AUTHORITY.into(),
            recorded_at_ms,
            record,
        };
        if original.as_ref().is_some_and(|saved| *saved != handoff) {
            return Err(Error::Invalid("local subrun handoff replay"));
        }
        let reservation = store.reserve_effect(&handoff.effect()?)?;
        self.runs
            .get_mut(&request.parent_run_id)
            .expect("validated parent")
            .local_clock = clock;
        match reservation {
            Reservation::Send | Reservation::Replay(EffectState::Reserved) => Ok(
                HandoffState::Pending(Box::new(handoff.record), recorded_at_ms),
            ),
            Reservation::Replay(EffectState::Completed(bytes)) => {
                let (completion, state) =
                    read_completion(&bytes, &child_id, recorded_at_ms, now_ms)?;
                if !matches!(
                    recorded_subrun(store, &child_id, false)?,
                    Some((_, RecordedSubrunStatus::Settled(outcome))) if outcome == completion.outcome
                ) {
                    return Err(Error::Invalid("local subrun completion replay"));
                }
                if retained_state.is_terminal() || retained_outcome.is_some() {
                    if handoff.record.recorded_fence != request.parent_fence {
                        return Err(Error::StaleOwnerFence {
                            run_id: request.parent_run_id.clone(),
                            expected: handoff.record.recorded_fence,
                            provided: request.parent_fence,
                        });
                    }
                    if retained_state != state
                        || retained_outcome.as_ref() != Some(&completion.outcome)
                    {
                        return Err(Error::Invalid("local subrun completion replay"));
                    }
                } else {
                    self.complete_child(&child_id, state, completion.outcome.clone(), None)?;
                }
                Ok(HandoffState::Completed(completion))
            }
            Reservation::Replay(_) => Err(Error::Invalid("local subrun effect state")),
        }
    }

    pub(crate) fn admit_local_child(
        &mut self,
        store: &mut Store,
        record: &SubrunRecord,
        request: &SubrunSpawnRequest,
        recorded_at_ms: i64,
        admission_wait_ms: u64,
        now_ms: i64,
    ) -> Result<()> {
        let id = &record.child_run_id;
        let admit_by =
            recorded_at_ms.saturating_add(i64::try_from(admission_wait_ms).unwrap_or(i64::MAX));
        let header = store.run(id)?;
        let admission = match &header {
            Some(header) => {
                let admission: LocalAdmission = serde_json::from_slice(&header.bytes)?;
                if header.pin_digest != record.pin_digest
                    || admission.schema != ADMISSION
                    || admission.inputs_digest != record.inputs_digest
                    || !(recorded_at_ms..=now_ms.min(admit_by)).contains(&admission.started_at_ms)
                {
                    return Err(Error::Invalid("local subrun admission replay"));
                }
                admission
            }
            None => LocalAdmission {
                schema: ADMISSION.into(),
                started_at_ms: now_ms,
                inputs_digest: record.inputs_digest.clone(),
            },
        };
        let clock = ActiveClock::recover(
            store,
            id,
            record.child_depth,
            record.propagated_deadline_ms,
            admission.started_at_ms,
            request.child_max_active_wall_ms,
            now_ms,
        )?;
        let deadline = clock
            .deadline()
            .unwrap_or(i64::MAX)
            .min(record.propagated_deadline_ms);
        if (header.is_none() && now_ms > admit_by) || now_ms >= deadline {
            return Err(Error::DeadlineExpired {
                run_id: id.clone(),
                deadline_ms: if header.is_none() {
                    admit_by.min(deadline)
                } else {
                    deadline
                },
                now_ms,
            });
        }
        if let Some(run) = self.runs.get(id)
            && run.lifecycle == RunLifecycle::SubrunSuspended
        {
            if run.fence != request.parent_fence {
                return Err(Error::StaleOwnerFence {
                    run_id: id.clone(),
                    expected: run.fence,
                    provided: request.parent_fence,
                });
            }
            // A suspended child already owns its return slot. Follow its
            // original handoff before asking for a worker.
            if header.is_none()
                || self.subrun(id).map(|saved| saved.state) != Some(SubrunState::Running)
                || run.worker_id.is_some()
                || run.local_clock.as_ref() != Some(&clock)
                || !clock
                    .suspended_on
                    .as_ref()
                    .is_some_and(|child| run.children.contains(child))
            {
                return Err(Error::Invalid("local subrun suspension replay"));
            }
            return Ok(());
        }
        self.admit_recorded_child(
            id,
            request.parent_fence,
            request.preferred_worker.as_deref(),
            now_ms,
        )?;
        let (history, parked) = gateway_history(store, id, now_ms)?;
        if parked {
            store.record_checkpoint(
                id,
                &gateway_frame(history.len() - 1, "in")?,
                &serde_json::to_vec(&now_ms)?,
            )?;
        }
        self.runs.get_mut(id).expect("admitted child").local_clock = Some(clock);
        if header.is_none() {
            store.record_run(
                id,
                &storage::RunHeader {
                    pin_digest: record.pin_digest.clone(),
                    bytes: serde_json::to_vec(&admission)?,
                },
            )?;
        }
        Ok(())
    }

    pub(crate) fn local_active_deadline(&self, run_id: &str) -> Option<i64> {
        self.runs.get(run_id)?.local_clock.as_ref()?.deadline()
    }

    #[cfg(test)]
    pub(crate) fn local_suspension(&self, run_id: &str) -> Option<(i64, &str)> {
        let clock = self.runs.get(run_id)?.local_clock.as_ref()?;
        Some((clock.remaining_ms, clock.suspended_on.as_deref()?))
    }

    pub(crate) fn wake_local(
        &mut self,
        store: &mut Store,
        parent: &str,
        completion: &LocalCompletion,
        fence: OwnerFence,
        now_ms: i64,
        wake_by_ms: i64,
    ) -> Result<()> {
        let child = &completion.outcome.child_run_id;
        let saved = read_wake(store, parent, child)?;
        let at_ms = saved.unwrap_or(now_ms);
        if !(completion.settled_at_ms..=now_ms.min(wake_by_ms)).contains(&at_ms) {
            return Err(Error::DeadlineExpired {
                run_id: parent.into(),
                deadline_ms: wake_by_ms,
                now_ms,
            });
        }
        if saved.is_none()
            && let Some(clock) = self
                .runs
                .get(parent)
                .and_then(|run| run.local_clock.as_ref())
            && clock.suspended_on.as_deref() != Some(child)
        {
            return Err(Error::Invalid("local subrun wake binding"));
        }
        self.reacquire_parent_slot(parent, child, fence, None, now_ms)?;
        if saved.is_none() {
            store.record_checkpoint(
                parent,
                &wake_frame(child)?,
                &serde_json::to_vec(&LocalWake {
                    schema: WAKE.into(),
                    at_ms,
                })?,
            )?;
            if let Some(clock) = self
                .runs
                .get_mut(parent)
                .and_then(|run| run.local_clock.as_mut())
            {
                clock.resume(at_ms);
            }
        }
        Ok(())
    }

    pub(crate) fn settle_local(
        &mut self,
        store: &mut Store,
        state: SubrunState,
        outcome: SubrunOutcome,
        settled_at_ms: i64,
    ) -> Result<LocalCompletion> {
        let (effect, _) = store
            .effect(&key(&outcome.child_run_id))?
            .ok_or(Error::Invalid("missing local subrun handoff"))?;
        let handoff = Handoff::read(&effect)?;
        // A replay can exit before it reaches an unresolved effect.
        // Only the journal can establish that its handoff is safe to close.
        if let Some(error) = inspect_pending(
            store,
            &handoff.record.child_run_id,
            handoff.record.child_depth,
            settled_at_ms,
            &mut Vec::new(),
        )? {
            return Err(error);
        }
        self.complete_child(&outcome.child_run_id, state, outcome.clone(), None)?;
        settle(store, &effect, outcome, settled_at_ms)
    }
}

fn settle(
    store: &mut Store,
    effect: &EffectRequest,
    outcome: SubrunOutcome,
    settled_at_ms: i64,
) -> Result<LocalCompletion> {
    if settled_at_ms < Handoff::read(effect)?.recorded_at_ms {
        return Err(Error::Invalid("local subrun settlement clock regressed"));
    }
    let completion = LocalCompletion {
        schema: COMPLETION.into(),
        settled_at_ms,
        outcome,
    };
    store.record_reconciliation(
        effect,
        &EffectState::Completed(serde_json::to_vec(&completion)?),
    )?;
    Ok(completion)
}

/// Settle safe descendants bottom-up while keeping every unresolved effect
/// reachable through its pending ancestors. The caller holds the execution lease.
#[cfg(test)]
fn cancel_pending(
    store: &mut Store,
    parent: &str,
    depth: u8,
    reason: &str,
    settled_at_ms: i64,
) -> Result<()> {
    cancel_pending_with_owner(store, parent, depth, reason, settled_at_ms, None)
}

pub(crate) fn cancel_root(
    store: &mut Store,
    root: &str,
    reason: &str,
    settled_at_ms: i64,
    mut owner: Option<&mut SubrunCoordinator>,
) -> Result<()> {
    // Keep the root's return slot reserved until every descendant is safe.
    cancel_pending_with_owner(store, root, 0, reason, settled_at_ms, owner.as_deref_mut())?;
    if let Some(owner) = owner
        && owner.run_state(root).is_some()
    {
        owner.cancel_run(root, reason)?;
    }
    Ok(())
}

pub(crate) fn cancel_pending_with_owner(
    store: &mut Store,
    parent: &str,
    depth: u8,
    reason: &str,
    settled_at_ms: i64,
    mut owner: Option<&mut SubrunCoordinator>,
) -> Result<()> {
    let mut safe = Vec::new();
    let unresolved = inspect_pending(store, parent, depth, settled_at_ms, &mut safe)?;
    for effect in safe {
        let outcome = cancelled(effect.key.effect_id.clone(), reason);
        // The journal settles first. A live owner releases only that same
        // settled child, even when an unrelated descendant blocks cleanup.
        let completion = settle(store, &effect, outcome, settled_at_ms)?;
        if let Some(owner) = owner.as_deref_mut()
            && owner
                .subrun(&effect.key.effect_id)
                .is_some_and(|record| !record.state.is_terminal())
        {
            owner.complete_child(
                &effect.key.effect_id,
                SubrunState::Cancelled,
                completion.outcome,
                None,
            )?;
        }
    }
    unresolved.map_or(Ok(()), Err)
}

#[cfg(test)]
pub(crate) fn recovered_suspension(
    store: &Store,
    effect: &EffectRequest,
    allowance_ms: u64,
    now_ms: i64,
) -> (i64, Option<String>) {
    let record = Handoff::read(effect).unwrap().record;
    let header = store.run(&record.child_run_id).unwrap().unwrap();
    let admission: LocalAdmission = serde_json::from_slice(&header.bytes).unwrap();
    let clock = ActiveClock::recover(
        store,
        &record.child_run_id,
        record.child_depth,
        record.propagated_deadline_ms,
        admission.started_at_ms,
        allowance_ms,
        now_ms,
    )
    .unwrap();
    (clock.remaining_ms, clock.suspended_on)
}

fn inspect_pending(
    store: &Store,
    parent: &str,
    depth: u8,
    settled_at_ms: i64,
    safe: &mut Vec<EffectRequest>,
) -> Result<Option<Error>> {
    let mut unresolved = store
        .unresolved_effect(parent)?
        .map(|effect| Error::UnresolvedLaunch {
            run_id: parent.into(),
            effect,
        });
    for effect in store.effect_requests(parent, AUTHORITY, true)? {
        let handoff = Handoff::read(&effect).map_err(|error| match error {
            Error::Invalid(reason) => storage::Error::Invalid(reason).into(),
            other => other,
        })?;
        if depth >= MAX_SUBRUN_DEPTH || handoff.record.child_depth != depth + 1 {
            return Err(storage::Error::Invalid("persisted subrun depth").into());
        }
        if settled_at_ms < handoff.recorded_at_ms {
            return Err(storage::Error::Invalid("local subrun settlement clock regressed").into());
        }
        if !matches!(store.effect(&effect.key)?, Some((saved, EffectState::Reserved)) if saved == effect)
        {
            return Err(storage::Error::Invalid("local subrun effect state").into());
        }
        if let Some(blocked) = inspect_pending(
            store,
            &handoff.record.child_run_id,
            depth + 1,
            settled_at_ms,
            safe,
        )? {
            unresolved.get_or_insert(blocked);
        } else {
            safe.push(effect);
        }
    }
    Ok(unresolved)
}

pub(crate) fn cancelled(child_run_id: String, reason: &str) -> SubrunOutcome {
    SubrunOutcome {
        child_run_id,
        status: "cancelled".into(),
        outputs_digest: format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(b"null"))
        ),
        output_summary: reason.into(),
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    const FENCE: OwnerFence = OwnerFence::new(1, 1);

    fn coordinator(capacity: usize) -> SubrunCoordinator {
        let mut coordinator = empty_coordinator(capacity);
        coordinator.admit_root(root_slot(), 10).unwrap();
        coordinator
    }

    fn empty_coordinator(capacity: usize) -> SubrunCoordinator {
        let quota = DepthTierQuota {
            max_active_slots: 1,
            max_suspended_slots: 1,
            max_state_bytes: 1024,
        };
        let mut quotas = [quota; DEPTH_TIER_COUNT];
        quotas[2].max_active_slots = capacity;
        SubrunCoordinator::new(quotas, vec![WorkerCapacity::new("local", 1, 1024)]).unwrap()
    }

    fn root_slot() -> RunSlotSpec {
        RunSlotSpec {
            run_id: "root".into(),
            workflow_id: "root_workflow".into(),
            pin_digest: "root-pin".into(),
            depth: 0,
            fence: FENCE,
            state_bytes: 128,
            deadline_ms: 1000,
            active_deadline_ms: 1000,
            authority_ops: BTreeSet::new(),
            preferred_worker: None,
        }
    }

    fn request(parent: &str, target: &str) -> SubrunSpawnRequest {
        SubrunSpawnRequest {
            parent_run_id: parent.into(),
            parent_fence: FENCE,
            frame_key: FrameKey::new("fk1:child").unwrap(),
            workflow_id: target.into(),
            pin_digest: format!("sha256:{}", "1".repeat(64)),
            inputs_digest: format!("sha256:{}", "2".repeat(64)),
            child_max_active_wall_ms: 400,
            child_max_wall_ms: 900,
            child_state_bytes: 128,
            authority_ops: BTreeSet::new(),
            preferred_worker: None,
        }
    }

    fn reservation(state: HandoffState) -> (Box<SubrunRecord>, i64) {
        match state {
            HandoffState::Pending(record, at) => (record, at),
            HandoffState::Completed(_) => panic!("expected pending handoff"),
        }
    }

    fn validate(schema: &str, bytes: &[u8]) {
        let schema = serde_json::from_str(schema).unwrap();
        let document = serde_json::from_slice(bytes).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&document), "{document}");
    }

    fn admit_root_for_replay(owner: &mut SubrunCoordinator, store: &Store, now: i64) {
        owner
            .admit_local_root(store, root_slot(), 0, 200, now)
            .unwrap();
    }

    fn replay_store(directory: &std::path::Path) -> Store {
        let mut store = Store::subrun_fixture(directory, true).unwrap();
        store
            .record_run(
                "root",
                &storage::RunHeader {
                    pin_digest: root_slot().pin_digest,
                    bytes: vec![],
                },
            )
            .unwrap();
        store
    }

    fn assert_released(owner: &mut SubrunCoordinator) {
        owner.complete_run("root", true).unwrap();
        for depth in 0..=2 {
            assert_eq!(*owner.tier_usage(depth).unwrap(), DepthTierUsage::default());
        }
        assert_eq!(
            owner.worker("local").unwrap(),
            &WorkerCapacity::new("local", 1, 1024)
        );
    }

    #[test]
    fn recorded_unadmitted_handoff_requires_a_bound_cancellation() {
        for invalid in ["time", "child", "outputs", "succeeded", "failed"] {
            let temp = tempfile::tempdir().unwrap();
            let mut store = replay_store(temp.path());
            let spawn = request("root", "child");
            let id = derive_child_run_id("root", &spawn.frame_key).unwrap();
            assert_eq!(recorded_subrun(&store, &id, false).unwrap(), None);
            let (child, at) = reservation(coordinator(1).handoff(&mut store, &spawn, 20).unwrap());
            assert!(store.run(&id).unwrap().is_none());
            assert_eq!(
                recorded_subrun(&store, &id, false).unwrap(),
                Some((*child, RecordedSubrunStatus::Unadmitted))
            );
            assert!(matches!(
                recorded_subrun(&store, &id, true),
                Err(Error::Invalid("missing local subrun admission"))
            ));

            let mut completion = LocalCompletion {
                schema: COMPLETION.into(),
                settled_at_ms: at,
                outcome: cancelled(id.clone(), "parent cancelled"),
            };
            match invalid {
                "time" => completion.settled_at_ms -= 1,
                "child" => completion.outcome.child_run_id.push('0'),
                "outputs" => completion
                    .outcome
                    .outputs_digest
                    .clone_from(&spawn.inputs_digest),
                status => completion.outcome.status = status.into(),
            }
            let (effect, _) = store.effect(&key(&id)).unwrap().unwrap();
            store
                .record_reconciliation(
                    &effect,
                    &EffectState::Completed(serde_json::to_vec(&completion).unwrap()),
                )
                .unwrap();
            assert!(
                matches!(recorded_subrun(&store, &id, false), Err(Error::Invalid(_))),
                "{invalid}"
            );
        }
    }

    #[test]
    fn recorded_subrun_checks_present_admission_even_for_cancellation() {
        for invalid in ["schema", "pin", "inputs", "early", "late", "none"] {
            let temp = tempfile::tempdir().unwrap();
            let mut store = replay_store(temp.path());
            let (child, at) = reservation(
                coordinator(1)
                    .handoff(&mut store, &request("root", "child"), 20)
                    .unwrap(),
            );
            let id = &child.child_run_id;
            // The cancellation time is valid for the handoff but precedes admission.
            cancel_pending(&mut store, "root", 0, "parent cancelled", at).unwrap();
            let mut admission = LocalAdmission {
                schema: ADMISSION.into(),
                started_at_ms: at + 1,
                inputs_digest: child.inputs_digest.clone(),
            };
            let mut pin = child.pin_digest.clone();
            match invalid {
                "schema" => admission.schema.push('0'),
                "pin" => pin.clone_from(&child.inputs_digest),
                "inputs" => admission.inputs_digest.clone_from(&child.pin_digest),
                "early" => admission.started_at_ms = at - 1,
                "late" => admission.started_at_ms = child.propagated_deadline_ms,
                _ => {}
            }
            store
                .record_run(
                    id,
                    &storage::RunHeader {
                        pin_digest: pin,
                        bytes: serde_json::to_vec(&admission).unwrap(),
                    },
                )
                .unwrap();
            let reason = if invalid == "none" {
                "local subrun completion"
            } else {
                "local subrun admission binding"
            };
            assert!(
                matches!(recorded_subrun(&store, id, false), Err(Error::Invalid(actual)) if actual == reason),
                "{invalid}"
            );
        }
    }

    #[test]
    fn parent_replay_rejects_success_without_admission() {
        replay_parent_completion(
            None,
            SubrunState::Succeeded,
            Some("local subrun completion without admission"),
        );
    }

    #[test]
    fn parent_replay_rejects_admission_for_other_inputs() {
        replay_parent_completion(
            Some(LocalAdmission {
                inputs_digest: request("root", "child").pin_digest,
                ..replay_admission(30)
            }),
            SubrunState::Succeeded,
            Some("local subrun admission binding"),
        );
    }

    #[test]
    fn parent_replay_rejects_admission_after_settlement() {
        replay_parent_completion(
            Some(replay_admission(51)),
            SubrunState::Succeeded,
            Some("local subrun completion"),
        );
    }

    #[test]
    fn parent_replay_accepts_success_with_bound_admission() {
        replay_parent_completion(Some(replay_admission(30)), SubrunState::Succeeded, None);
    }

    #[test]
    fn parent_replay_accepts_bound_cancellation_without_admission() {
        replay_parent_completion(None, SubrunState::Cancelled, None);
    }

    fn replay_admission(started_at_ms: i64) -> LocalAdmission {
        LocalAdmission {
            schema: ADMISSION.into(),
            started_at_ms,
            inputs_digest: request("root", "child").inputs_digest,
        }
    }

    fn replay_parent_completion(
        admission: Option<LocalAdmission>,
        terminal_state: SubrunState,
        expected_error: Option<&str>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let mut store = replay_store(temp.path());
        let spawn = request("root", "child");
        let (child, _) = reservation(coordinator(1).handoff(&mut store, &spawn, 20).unwrap());
        let id = &child.child_run_id;
        let header = admission.map(|admission| storage::RunHeader {
            pin_digest: child.pin_digest.clone(),
            bytes: serde_json::to_vec(&admission).unwrap(),
        });
        if let Some(header) = &header {
            store.record_run(id, header).unwrap();
        }
        let outcome = if terminal_state == SubrunState::Cancelled {
            cancelled(id.clone(), "parent cancelled")
        } else {
            SubrunOutcome {
                child_run_id: id.clone(),
                status: "succeeded".into(),
                outputs_digest: spawn.inputs_digest.clone(),
                output_summary: "child outputs".into(),
            }
        };
        let completion = LocalCompletion {
            schema: COMPLETION.into(),
            settled_at_ms: 50,
            outcome,
        };
        let (effect, _) = store.effect(&key(id)).unwrap().unwrap();
        let settled = EffectState::Completed(serde_json::to_vec(&completion).unwrap());
        store.record_reconciliation(&effect, &settled).unwrap();
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        let mut owner = coordinator(1);
        let result = owner.handoff(&mut store, &spawn, 60);
        let replayed = owner.subrun(id).unwrap();
        if let Some(reason) = expected_error {
            assert!(matches!(result, Err(Error::Invalid(actual)) if actual == reason));
            assert_eq!(replayed, child.as_ref());
        } else {
            let HandoffState::Completed(actual) = result.unwrap() else {
                panic!("completed handoff replay requested child dispatch");
            };
            assert_eq!(actual.settled_at_ms, completion.settled_at_ms);
            assert_eq!(actual.outcome, completion.outcome);
            assert_eq!(replayed.state, terminal_state);
            assert_eq!(replayed.outcome.as_ref(), Some(&completion.outcome));
        }
        assert!(!owner.runs.contains_key(id));
        assert_eq!(store.run(id).unwrap(), header);
        assert_eq!(store.effect(&key(id)).unwrap(), Some((effect, settled)));
    }

    #[test]
    fn replay_settled_child_same_coordinator() {
        replay_settled_child(true);
    }

    #[test]
    fn replay_settled_child_fresh_coordinator() {
        replay_settled_child(false);
    }

    fn replay_settled_child(retain: bool) {
        let temp = tempfile::tempdir().unwrap();
        let mut store = replay_store(temp.path());
        let mut owner = empty_coordinator(1);
        admit_root_for_replay(&mut owner, &store, 0);
        let spawn = request("root", "child");
        let (child, recorded) = reservation(owner.handoff(&mut store, &spawn, 10).unwrap());
        let id = &child.child_run_id;
        owner
            .admit_local_child(&mut store, &child, &spawn, recorded, 50, 20)
            .unwrap();
        let outcome = cancelled(id.clone(), "child stopped");
        owner
            .settle_local(&mut store, SubrunState::Cancelled, outcome.clone(), 50)
            .unwrap();
        let saved = store.effect(&key(id)).unwrap().unwrap();
        let admission = store.run(id).unwrap().unwrap();
        assert_eq!(read_wake(&store, "root", id).unwrap(), None);
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        if !retain {
            owner = empty_coordinator(1);
        }
        admit_root_for_replay(&mut owner, &store, 60);
        let mut stale = spawn.clone();
        stale.parent_fence = OwnerFence::new(0, 1);
        assert!(matches!(
            owner.handoff(&mut store, &stale, 60),
            Err(Error::StaleOwnerFence { .. })
        ));
        if retain {
            let mut changed_owner = spawn.clone();
            changed_owner.parent_fence = OwnerFence::new(2, 1);
            owner.runs.get_mut("root").unwrap().fence = changed_owner.parent_fence;
            assert!(matches!(
                owner.handoff(&mut store, &changed_owner, 60),
                Err(Error::StaleOwnerFence { .. })
            ));
            owner.runs.get_mut("root").unwrap().fence = FENCE;
            let record = owner.subruns.get(id).unwrap().clone();
            owner
                .subruns
                .get_mut(id)
                .unwrap()
                .outcome
                .as_mut()
                .unwrap()
                .output_summary = "conflicting result".into();
            assert!(matches!(
                owner.handoff(&mut store, &spawn, 60),
                Err(Error::Invalid("local subrun completion replay"))
            ));
            owner.subruns.insert(id.clone(), record.clone());
            owner.subruns.get_mut(id).unwrap().state = SubrunState::Failed;
            assert!(matches!(
                owner.handoff(&mut store, &spawn, 60),
                Err(Error::Invalid("local subrun completion replay"))
            ));
            owner.subruns.insert(id.clone(), record);
        }
        let HandoffState::Completed(completion) = owner.handoff(&mut store, &spawn, 60).unwrap()
        else {
            panic!("expected durable completion");
        };
        assert_eq!(completion.settled_at_ms, 50);
        assert_eq!(completion.outcome, outcome);
        assert_eq!(owner.local_suspension("root"), Some((190, id.as_str())));
        assert_eq!(owner.tier_usage(0).unwrap().reserved_return_slots, 1);
        assert_eq!(*owner.tier_usage(1).unwrap(), DepthTierUsage::default());
        assert_eq!(owner.worker("local").unwrap().used_slots, 0);
        owner
            .wake_local(&mut store, "root", &completion, FENCE, 60, 70)
            .unwrap();
        assert_eq!(read_wake(&store, "root", id).unwrap(), Some(60));
        assert_eq!(owner.local_active_deadline("root"), Some(250));
        assert_eq!(owner.tier_usage(0).unwrap().reserved_return_slots, 0);
        assert_eq!(store.effect(&key(id)).unwrap(), Some(saved));
        assert_eq!(store.run(id).unwrap(), Some(admission));
        assert_released(&mut owner);
    }

    #[test]
    fn replay_reconciled_leaf_same_coordinator() {
        replay_reconciled_leaf(true);
    }

    #[test]
    fn replay_reconciled_leaf_fresh_coordinator() {
        replay_reconciled_leaf(false);
    }

    fn replay_reconciled_leaf(retain: bool) {
        let temp = tempfile::tempdir().unwrap();
        let mut store = replay_store(temp.path());
        let mut owner = empty_coordinator(1);
        admit_root_for_replay(&mut owner, &store, 0);
        let first = request("root", "child");
        let (child, recorded) = reservation(owner.handoff(&mut store, &first, 10).unwrap());
        owner
            .admit_local_child(&mut store, &child, &first, recorded, 50, 20)
            .unwrap();
        let child_id = &child.child_run_id;
        let second = request(child_id, "leaf");
        let (leaf, recorded) = reservation(owner.handoff(&mut store, &second, 30).unwrap());
        let leaf_id = &leaf.child_run_id;
        owner
            .admit_local_child(&mut store, &leaf, &second, recorded, 50, 40)
            .unwrap();
        let headers = [child_id, leaf_id].map(|id| store.run(id).unwrap().unwrap());
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: "adapter".into(),
                effect_id: "leaf-read".into(),
            },
            run_id: leaf_id.clone(),
            frame: FrameKey::new("fk1:read").unwrap(),
            idempotency_key: "read".into(),
            consumer: ConsumerBinding {
                op_id: "read".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let zero = storage::Allowance {
            cost_microusd: 0,
            tokens: 0,
        };
        let budget = storage::AttemptBudget {
            attempt: zero,
            run: zero,
        };
        assert_eq!(
            store.reserve_operation(&effect, budget).unwrap(),
            Reservation::Send
        );
        assert!(store.claim_operation_launch(&effect.key, None).unwrap());
        store
            .record_reconciliation(&effect, &EffectState::Ambiguous)
            .unwrap();
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        let leaf_outcome = cancelled(leaf_id.clone(), "leaf stopped");
        assert!(matches!(
            owner.settle_local(&mut store, SubrunState::Cancelled, leaf_outcome.clone(), 55),
            Err(Error::UnresolvedLaunch { run_id, effect: blocked })
                if run_id == *leaf_id && blocked == effect.key
        ));
        assert_eq!(
            store.reserve_operation(&effect, budget).unwrap(),
            Reservation::Replay(EffectState::Ambiguous)
        );
        let observation = EffectState::Completed(b"{}".to_vec());
        store.record_reconciliation(&effect, &observation).unwrap();

        if !retain {
            owner = empty_coordinator(1);
        }
        admit_root_for_replay(&mut owner, &store, 60);
        let (replayed, recorded) = reservation(owner.handoff(&mut store, &first, 60).unwrap());
        assert_eq!(replayed, child);
        assert_eq!(recorded, 10);
        if retain {
            let mut wrong = first.clone();
            wrong.parent_fence = OwnerFence::new(0, 1);
            assert!(matches!(
                owner.admit_local_child(&mut store, &replayed, &wrong, recorded, 50, 60),
                Err(Error::StaleOwnerFence { .. })
            ));
            wrong.parent_fence = FENCE;
            wrong.child_max_active_wall_ms -= 1;
            assert!(matches!(
                owner.admit_local_child(&mut store, &replayed, &wrong, recorded, 50, 60),
                Err(Error::Invalid("local subrun suspension replay"))
            ));
        }
        owner
            .admit_local_child(&mut store, &replayed, &first, recorded, 50, 60)
            .unwrap();
        assert_eq!(
            owner.local_suspension(child_id),
            Some((390, leaf_id.as_str()))
        );
        assert_eq!(owner.run_fence(child_id), Some(FENCE));
        if retain {
            assert_eq!(owner.tier_usage(1).unwrap().reserved_return_slots, 1);
            assert_eq!(owner.tier_usage(1).unwrap().active_slots, 0);
            assert_eq!(owner.runs[child_id].worker_id, None);
        }
        let (replayed, recorded) = reservation(owner.handoff(&mut store, &second, 60).unwrap());
        assert_eq!(replayed, leaf);
        assert_eq!(recorded, 30);
        owner
            .admit_local_child(&mut store, &replayed, &second, recorded, 50, 60)
            .unwrap();
        assert_eq!(owner.local_active_deadline(leaf_id), Some(440));
        assert_eq!(
            store.reserve_operation(&effect, budget).unwrap(),
            Reservation::Replay(observation)
        );
        assert!(!store.claim_operation_launch(&effect.key, None).unwrap());
        assert_eq!(
            [child_id, leaf_id].map(|id| store.run(id).unwrap().unwrap()),
            headers
        );
        let completion = owner
            .settle_local(&mut store, SubrunState::Cancelled, leaf_outcome, 65)
            .unwrap();
        owner
            .wake_local(&mut store, child_id, &completion, FENCE, 70, 80)
            .unwrap();
        assert_eq!(read_wake(&store, child_id, leaf_id).unwrap(), Some(70));
        assert_eq!(owner.local_active_deadline(child_id), Some(460));
        let completion = owner
            .settle_local(
                &mut store,
                SubrunState::Cancelled,
                cancelled(child_id.clone(), "child stopped"),
                75,
            )
            .unwrap();
        owner
            .wake_local(&mut store, "root", &completion, FENCE, 80, 90)
            .unwrap();
        assert_eq!(read_wake(&store, "root", child_id).unwrap(), Some(80));
        assert_eq!(owner.local_active_deadline("root"), Some(270));
        assert_released(&mut owner);
    }

    #[test]
    fn durable_handoff_rejects_invalid_child_identity() {
        let mut coordinator = coordinator(0);
        let request = request("root", "child");
        let record = coordinator
            .record_and_suspend_parent(&request, None, 10)
            .unwrap()
            .record()
            .clone();
        let mut handoff = Handoff {
            schema: AUTHORITY.into(),
            recorded_at_ms: 10,
            record,
        };
        assert_eq!(Handoff::read(&handoff.effect().unwrap()).unwrap(), handoff);

        // Change both the effect and its embedded record so their equality
        // cannot substitute for deriving the identity from parent and frame.
        handoff.record.parent_run_id = "other-root".into();
        assert!(Handoff::read(&handoff.effect().unwrap()).is_err());
        handoff.record.parent_run_id = request.parent_run_id;
        handoff.record.frame_key = FrameKey::new("fk1:other-child").unwrap();
        assert!(Handoff::read(&handoff.effect().unwrap()).is_err());
        handoff.record.frame_key = request.frame_key;
        handoff.record.child_run_id = "subrun:bad".into();
        assert!(Handoff::read(&handoff.effect().unwrap()).is_err());
        handoff.record.child_run_id = format!("subrun:{}", "A".repeat(64));
        assert!(Handoff::read(&handoff.effect().unwrap()).is_err());
    }

    #[test]
    fn cleanup_keeps_a_claimed_launch_and_settles_safe_reservations() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::subrun_fixture(temp.path(), true).unwrap();
        store
            .record_run(
                "root",
                &storage::RunHeader {
                    pin_digest: "root-pin".into(),
                    bytes: vec![],
                },
            )
            .unwrap();
        let mut owner = coordinator(0);
        let child_request = request("root", "child");
        let (child, recorded) = reservation(owner.handoff(&mut store, &child_request, 10).unwrap());
        owner
            .admit_local_child(&mut store, &child, &child_request, recorded, 50, 10)
            .unwrap();
        let effect = EffectRequest {
            key: EffectKey {
                authority_instance_id: "adapter".into(),
                effect_id: "read".into(),
            },
            run_id: child.child_run_id.clone(),
            frame: FrameKey::new("fk1:read").unwrap(),
            idempotency_key: "read".into(),
            consumer: ConsumerBinding {
                op_id: "read".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let zero = storage::Allowance {
            cost_microusd: 0,
            tokens: 0,
        };
        assert_eq!(
            store
                .reserve_operation(
                    &effect,
                    storage::AttemptBudget {
                        attempt: zero,
                        run: zero
                    }
                )
                .unwrap(),
            Reservation::Send
        );
        assert!(store.claim_operation_launch(&effect.key, None).unwrap());
        let safe_request = request(&child.child_run_id, "leaf");
        let (safe, _) = reservation(owner.handoff(&mut store, &safe_request, 20).unwrap());
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        assert!(matches!(
            cancel_pending(&mut store, "root", 0, "parent cancelled", 30),
            Err(Error::UnresolvedLaunch { run_id, effect: key })
                if run_id == child.child_run_id && key == effect.key
        ));
        assert_eq!(
            store.effect(&effect.key).unwrap().unwrap().1,
            EffectState::Reserved
        );
        assert_eq!(
            store.effect(&key(&child.child_run_id)).unwrap().unwrap().1,
            EffectState::Reserved
        );
        let (_, EffectState::Completed(bytes)) =
            store.effect(&key(&safe.child_run_id)).unwrap().unwrap()
        else {
            panic!("safe reservation was not cleaned up");
        };
        let completion: LocalCompletion = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            completion.outcome,
            cancelled(safe.child_run_id, "parent cancelled")
        );

        store
            .complete_operation(&effect, b"{}".to_vec(), None)
            .unwrap();
        cancel_pending(&mut store, "root", 0, "parent cancelled", 40).unwrap();
        assert!(matches!(
            store.effect(&key(&child.child_run_id)).unwrap().unwrap().1,
            EffectState::Completed(_)
        ));
    }

    #[test]
    fn cleanup_keeps_ambiguous_effects_without_attempts_across_reopens() {
        for nested in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let mut store = Store::subrun_fixture(temp.path(), true).unwrap();
            store
                .record_run(
                    "root",
                    &storage::RunHeader {
                        pin_digest: "root-pin".into(),
                        bytes: vec![],
                    },
                )
                .unwrap();
            let mut owner = coordinator(1);
            let mut affected_run = "root".to_owned();
            let mut chain = Vec::new();
            for target in ["child", "leaf"]
                .into_iter()
                .take(if nested { 2 } else { 1 })
            {
                let spawn = request(&affected_run, target);
                let (child, recorded) = reservation(owner.handoff(&mut store, &spawn, 10).unwrap());
                owner
                    .admit_local_child(&mut store, &child, &spawn, recorded, 50, 10)
                    .unwrap();
                affected_run = child.child_run_id;
                chain.push(store.effect(&key(&affected_run)).unwrap().unwrap());
            }
            let (safe_child, _) = reservation(
                owner
                    .handoff(&mut store, &request(&affected_run, "safe"), 20)
                    .unwrap(),
            );
            let safe_effect = EffectRequest {
                key: EffectKey {
                    authority_instance_id: "adapter".into(),
                    effect_id: "ordinary-reservation".into(),
                },
                run_id: affected_run.clone(),
                frame: FrameKey::new("fk1:safe-read").unwrap(),
                idempotency_key: "safe-read".into(),
                consumer: ConsumerBinding {
                    op_id: "read".into(),
                    args_jcs: b"{}".to_vec(),
                },
            };
            assert_eq!(
                store.reserve_effect(&safe_effect).unwrap(),
                Reservation::Send
            );
            let mut effect = safe_effect.clone();
            effect.key.effect_id = "unresolved-read".into();
            effect.frame = FrameKey::new("fk1:read").unwrap();
            effect.idempotency_key = "read".into();
            assert_eq!(store.reserve_effect(&effect).unwrap(), Reservation::Send);
            store
                .record_reconciliation(&effect, &EffectState::Ambiguous)
                .unwrap();
            drop(store);

            for at in [30, 31] {
                let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
                assert!(matches!(
                    store.launch_recorded(&effect.key),
                    Err(storage::Error::Sqlite(rusqlite::Error::QueryReturnedNoRows))
                ));
                assert_eq!(
                    store.effect(&effect.key).unwrap(),
                    Some((effect.clone(), EffectState::Ambiguous))
                );
                assert_eq!(
                    store.reserve_effect(&effect).unwrap(),
                    Reservation::Replay(EffectState::Ambiguous)
                );
                for result in [
                    inspect_pending(&store, "root", 0, at, &mut Vec::new()).unwrap(),
                    cancel_pending(&mut store, "root", 0, "parent cancelled", at).err(),
                ] {
                    assert!(matches!(
                        result,
                        Some(Error::UnresolvedLaunch { run_id, effect: reported })
                            if run_id == affected_run && reported == effect.key
                    ));
                }
                for saved in &chain {
                    assert_eq!(saved.1, EffectState::Reserved);
                    assert_eq!(&store.effect(&saved.0.key).unwrap().unwrap(), saved);
                }
                assert_eq!(
                    store.effect(&safe_effect.key).unwrap(),
                    Some((safe_effect.clone(), EffectState::Reserved))
                );
                let (_, EffectState::Completed(bytes)) = store
                    .effect(&key(&safe_child.child_run_id))
                    .unwrap()
                    .unwrap()
                else {
                    panic!("safe handoff was not cleaned up");
                };
                let completed: LocalCompletion = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(completed.settled_at_ms, 30);
            }

            let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
            let completed = EffectState::Completed(b"{}".to_vec());
            store.record_reconciliation(&effect, &completed).unwrap();
            cancel_pending(&mut store, "root", 0, "parent cancelled", 40).unwrap();
            assert_eq!(
                store.reserve_effect(&effect).unwrap(),
                Reservation::Replay(completed)
            );
            for (request, _) in chain {
                let (saved, state) = store.effect(&request.key).unwrap().unwrap();
                assert_eq!(saved, request);
                assert!(matches!(state, EffectState::Completed(_)));
            }
        }
    }

    #[test]
    fn suspended_tree_recovers_original_admission_and_reaps_pending_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::subrun_fixture(temp.path(), true).unwrap();
        store
            .record_run(
                "root",
                &storage::RunHeader {
                    pin_digest: "root-pin".into(),
                    bytes: vec![],
                },
            )
            .unwrap();
        let request_one = request("root", "child");
        let mut first_owner = coordinator(0);
        let (child, recorded) =
            reservation(first_owner.handoff(&mut store, &request_one, 10).unwrap());
        // Suspended/admission time uses the total deadline. Active time starts at admission.
        first_owner
            .admit_local_child(&mut store, &child, &request_one, recorded, 200, 100)
            .unwrap();
        assert_eq!(
            first_owner.local_active_deadline(&child.child_run_id),
            Some(500)
        );
        let (effect, _) = store.effect(&key(&child.child_run_id)).unwrap().unwrap();
        validate(
            include_str!("../../../../schemas/afl-local-subrun-v1.json"),
            &effect.consumer.args_jcs,
        );
        validate(
            include_str!("../../../../schemas/afl-local-subrun-admission-v1.json"),
            &store.run(&child.child_run_id).unwrap().unwrap().bytes,
        );
        let request_two = request(&child.child_run_id, "leaf");
        let (leaf, recorded) =
            reservation(first_owner.handoff(&mut store, &request_two, 110).unwrap());
        assert!(matches!(
            first_owner.admit_local_child(&mut store, &leaf, &request_two, recorded, 200, 110),
            Err(Error::DepthTierSaturated { depth: 2, .. }),
        ));
        assert_eq!(first_owner.tier_usage(1).unwrap().reserved_return_slots, 1);
        assert!(store.run(&leaf.child_run_id).unwrap().is_none());
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        let mut successor = coordinator(1);
        let (recovered, recorded) =
            reservation(successor.handoff(&mut store, &request_one, 550).unwrap());
        assert_eq!(child, recovered);
        assert!(matches!(
            successor.admit_local_child(&mut store, &recovered, &request_one, recorded, 80, 550),
            Err(Error::Invalid("local subrun admission replay"))
        ));
        successor
            .admit_local_child(&mut store, &recovered, &request_one, recorded, 200, 550)
            .unwrap();
        assert_eq!(successor.local_active_deadline(&child.child_run_id), None);
        let (recovered_leaf, recorded) =
            reservation(successor.handoff(&mut store, &request_two, 550).unwrap());
        assert_eq!(leaf, recovered_leaf);
        successor
            .admit_local_child(&mut store, &leaf, &request_two, recorded, 500, 550)
            .unwrap();
        let completion = successor
            .settle_local(
                &mut store,
                SubrunState::Cancelled,
                cancelled(leaf.child_run_id.clone(), "leaf stopped"),
                555,
            )
            .unwrap();
        successor
            .wake_local(
                &mut store,
                &child.child_run_id,
                &completion,
                FENCE,
                560,
                565,
            )
            .unwrap();
        let wake = store
            .checkpoint(
                &child.child_run_id,
                &wake_frame(&leaf.child_run_id).unwrap(),
            )
            .unwrap()
            .unwrap();
        validate(
            include_str!("../../../../schemas/afl-local-subrun-wake-v1.json"),
            &wake,
        );
        assert_eq!(
            successor.local_active_deadline(&child.child_run_id),
            Some(950)
        );
        drop(store);

        let mut store = Store::subrun_fixture(temp.path(), false).unwrap();
        let mut successor = coordinator(1);
        let (recovered, recorded) =
            reservation(successor.handoff(&mut store, &request_one, 565).unwrap());
        successor
            .admit_local_child(&mut store, &recovered, &request_one, recorded, 200, 565)
            .unwrap();
        assert_eq!(
            successor.local_active_deadline(&child.child_run_id),
            Some(950)
        );
        let mut second = request_two;
        second.frame_key = FrameKey::new("fk1:second").unwrap();
        let (pending, _) = reservation(successor.handoff(&mut store, &second, 570).unwrap());

        cancel_pending(&mut store, "root", 0, "parent expired", 580).unwrap();
        cancel_pending(&mut store, "root", 0, "parent expired", 581).unwrap();
        for record in [&child, &pending] {
            let (_, state) = store.effect(&key(&record.child_run_id)).unwrap().unwrap();
            let EffectState::Completed(bytes) = state else {
                panic!("pending orphan")
            };
            validate(
                include_str!("../../../../schemas/afl-local-subrun-completion-v1.json"),
                &bytes,
            );
            let completed: LocalCompletion = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(completed.settled_at_ms, 580);
            assert_eq!(
                completed.outcome,
                cancelled(record.child_run_id.clone(), "parent expired")
            );
        }
    }
}
