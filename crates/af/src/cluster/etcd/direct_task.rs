use std::collections::BTreeMap;

use af_contracts::task::is_name;

use super::super::artifacts::{self, Object};
use super::super::direct_task::{
    Answer, AnswerVersion, Candidate, Choice, Completion, Confirmation, Execution,
    FinishAssignment, GateResult, MAX_CONFIRMATION_BYTES, Stage, Status, WorkerPresence,
};
use super::super::placement::Capability;
use super::super::profile::label;
use super::*;

const PRESENCE_SECONDS: u32 = 90;

enum ArtifactCheck<'a, 'object> {
    Committed(&'object Object),
    Takeover(&'a FinishAssignment),
}

type DirectTransaction = (Vec<Value>, Vec<Value>, Confirmation, Execution);

impl Client<'_> {
    fn task_key(&self, task_id: &str) -> Result<String> {
        if !is_name(task_id) {
            return Err(Failure::InvalidInput);
        }
        Ok(self.profile.key(&format!("direct-tasks/{task_id}")))
    }

    fn confirmation(&self, row: &Kv, task_id: &str) -> Result<Confirmation> {
        row.immutable()?;
        if row.value.len() > MAX_CONFIRMATION_BYTES.div_ceil(3) * 4
            || row.lease.as_deref().is_some_and(|lease| lease != "0")
        {
            return Err(Failure::InvalidResponse);
        }
        let confirmation: Confirmation = row.decode()?;
        confirmation
            .validate(task_id, self.profile)
            .map_err(|_| Failure::InvalidResponse)?;
        Ok(confirmation)
    }

    pub(in crate::cluster) fn confirmed_task(&self, task_id: &str) -> Result<Option<Status>> {
        let key = self.task_key(task_id)?;
        let run_key = self.execution_key(task_id);
        let answer_key = self.answer_key(task_id);
        let prefix = self.profile.key("worker-presence/");
        let session_prefix = self.profile.key("worker-sessions/");
        let (header, rows) = self.read(vec![
            range(&self.profile.key("identity")),
            range(&self.profile.key("capacity")),
            range(&key),
            range_prefix(&prefix, MAX_SLOTS + 1),
            range_prefix(&session_prefix, MAX_SLOTS + 1),
            range(&run_key),
            range(&answer_key),
            self.mac_epoch_range(),
        ])?;
        let (_, capacity) = self.authority(&rows)?;
        let Some(row) = one(&rows[2], &key)? else {
            return Ok(None);
        };
        let confirmation = self.confirmation(row, task_id)?;
        let workers = self.live_workers(&capacity, &rows[3], &rows[4])?;
        let run_row = one(&rows[5], &run_key)?.ok_or(Failure::InvalidResponse)?;
        let run = self.execution(run_row, &confirmation)?;
        let answer = self.direct_answer(one(&rows[6], &answer_key)?, &run)?;
        let revision = run_row
            .mod_revision
            .parse()
            .map_err(|_| Failure::InvalidResponse)?;
        let reconciliation = Self::needs_reconciliation(&run, &workers);
        Ok(Some(
            Status::new(header.revision()?, confirmation, &workers).with_execution(
                revision,
                run,
                answer,
                reconciliation,
            ),
        ))
    }

    fn needs_reconciliation(run: &Execution, workers: &[WorkerPresence]) -> bool {
        match &run.stage {
            Stage::Computing { compute } => !workers.contains(compute),
            Stage::Building { builder, .. } => !workers.contains(builder),
            Stage::Finishing {
                assignment,
                provider_started: true,
                provider_reconciliation,
                completion_package: None,
                ..
            } => *provider_reconciliation || !workers.contains(&assignment.worker),
            _ => false,
        }
    }

    fn live_workers(
        &self,
        capacity: &Capacity,
        presence_rows: &Range,
        session_rows: &Range,
    ) -> Result<Vec<WorkerPresence>> {
        let prefix = self.profile.key("worker-presence/");
        let sessions = self.worker_sessions(session_rows, &self.profile.key("worker-sessions/"))?;
        let mut workers = Vec::new();
        let mut last = String::new();
        if presence_rows.kvs.len() as u64 > MAX_SLOTS {
            return Err(Failure::BoundsExceeded);
        }
        for row in &presence_rows.kvs {
            let key = row.key()?;
            let worker = self.presence(row, &key, &prefix)?;
            let epoch = capacity.epochs.get(&worker.worker);
            if key <= last
                || epoch.is_none_or(|&epoch| epoch < worker.epoch)
                || sessions.get(&worker.worker) != Some(&worker)
            {
                return Err(Failure::InvalidResponse);
            }
            if epoch == Some(&worker.epoch) {
                workers.push(worker);
            }
            last = key;
        }
        Ok(workers)
    }

    fn presence(&self, row: &Kv, key: &str, prefix: &str) -> Result<WorkerPresence> {
        let presence: WorkerPresence = row.decode()?;
        if !presence.valid()
            || key.strip_prefix(prefix) != Some(&presence.worker)
            || !row.lease.as_deref().is_some_and(valid_lease)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(presence)
    }

    fn worker_sessions(
        &self,
        rows: &Range,
        prefix: &str,
    ) -> Result<BTreeMap<String, WorkerPresence>> {
        if rows.kvs.len() as u64 > MAX_SLOTS {
            return Err(Failure::BoundsExceeded);
        }
        let mut sessions = BTreeMap::new();
        for row in &rows.kvs {
            let key = row.key()?;
            let worker = key.strip_prefix(prefix).ok_or(Failure::InvalidResponse)?;
            if sessions
                .insert(worker.to_owned(), self.session(row, worker)?)
                .is_some()
            {
                return Err(Failure::InvalidResponse);
            }
        }
        Ok(sessions)
    }

    fn session(&self, row: &Kv, worker: &str) -> Result<WorkerPresence> {
        let session: WorkerPresence = row.decode()?;
        if !session.valid()
            || session.worker != worker
            || row.lease.as_deref().is_some_and(|value| value != "0")
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(session)
    }

    pub(in crate::cluster) fn advertise_worker(&self, presence: &WorkerPresence) -> Result<()> {
        if !presence.valid() {
            return Err(Failure::InvalidInput);
        }
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        let session_key = self
            .profile
            .key(&format!("worker-sessions/{}", presence.worker));
        let prefix = self.profile.key("worker-presence/");
        let key = format!("{prefix}{}", presence.worker);
        for _ in 0..4 {
            let (_, rows) = self.read(vec![
                range(&identity_key),
                range(&capacity_key),
                range(&session_key),
                range(&key),
                self.mac_epoch_range(),
            ])?;
            let (_, capacity) = self.authority(&rows)?;
            if capacity.epochs.get(&presence.worker) != Some(&presence.epoch) {
                return Err(Failure::StaleEpoch);
            }
            let session = one(&rows[2], &session_key)?;
            let current = one(&rows[3], &key)?;
            let previous = if let Some(row) = session {
                let previous = self.session(row, &presence.worker)?;
                if previous.epoch > presence.epoch {
                    return Err(Failure::InvalidResponse);
                }
                if previous.epoch == presence.epoch && previous != *presence {
                    return Err(Failure::RetryMismatch);
                }
                Some(previous)
            } else {
                None
            };
            if let Some(row) = current
                && Some(self.presence(row, &key, &prefix)?) != previous
            {
                return Err(Failure::InvalidResponse);
            }
            let lease = self.grant_lease(PRESENCE_SECONDS)?;
            let mut writes = vec![leased_put(&key, presence, &lease)];
            if previous.as_ref() != Some(presence) {
                writes.push(put(&session_key, presence));
            }
            if self
                .write(
                    vec![
                        compare(&identity_key, one(&rows[0], &identity_key)?),
                        compare(&capacity_key, one(&rows[1], &capacity_key)?),
                        compare(&session_key, session),
                        compare(&key, current),
                    ],
                    writes,
                )?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn confirm_task(
        &self,
        record: &Confirmation,
        run: &Execution,
        parent: Option<&crate::cluster::scenario::Attachment>,
    ) -> Result<()> {
        record.validate(&record.task_id, self.profile)?;
        run.validate(self.profile, record)?;
        if !matches!(run.stage, Stage::ComputeQueued) {
            return Err(Failure::InvalidInput);
        }
        if serde_json::to_vec(record)
            .map_err(|_| Failure::InvalidInput)?
            .len()
            > MAX_CONFIRMATION_BYTES
        {
            return Err(Failure::BoundsExceeded);
        }
        let task_key = self.task_key(&record.task_id)?;
        let run_key = self.execution_key(&record.task_id);
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        for _ in 0..4 {
            let (_, rows) = self.read(vec![
                range(&identity_key),
                range(&capacity_key),
                range(&task_key),
                range(&run_key),
                self.mac_epoch_range(),
            ])?;
            self.authority(&rows)?;
            let run_row = one(&rows[3], &run_key)?;
            if let Some(row) = one(&rows[2], &task_key)? {
                if let Some(parent) = parent {
                    self.scenario_child(parent)?.ok_or(Failure::RetryMismatch)?;
                }
                let current = self.confirmation(row, &record.task_id)?;
                return if current == *record
                    && self
                        .execution(run_row.ok_or(Failure::InvalidResponse)?, &current)?
                        .input
                        == run.input
                {
                    Ok(())
                } else {
                    Err(Failure::RetryMismatch)
                };
            }
            if run_row.is_some() {
                return Err(Failure::InvalidResponse);
            }
            let mut checks = artifacts::check_direct_object(
                &record.placement.context,
                self.profile,
                self,
                &run.input,
            )?;
            checks.extend([
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&task_key, None),
                compare(&run_key, None),
            ]);
            if let Some(parent) = parent {
                checks.push(self.scenario_confirmation(record, parent)?);
            }
            if self
                .write(checks, vec![put(&task_key, record), put(&run_key, run)])?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    fn execution_key(&self, task: &str) -> String {
        self.profile.key(&format!("direct-dispatch/{task}"))
    }

    fn answer_key(&self, task: &str) -> String {
        self.profile.key(&format!("direct-answers/{task}"))
    }

    fn execution(&self, row: &Kv, record: &Confirmation) -> Result<Execution> {
        if row.lease.as_deref().is_some_and(|lease| lease != "0") {
            return Err(Failure::InvalidResponse);
        }
        let run: Execution = row.decode()?;
        run.validate(self.profile, record)?;
        Ok(run)
    }

    fn direct_answer(&self, row: Option<&Kv>, run: &Execution) -> Result<Option<Answer>> {
        if row.is_none() && matches!(run.stage, Stage::Finishing { .. } | Stage::Finished { .. }) {
            return Err(Failure::InvalidResponse);
        }
        row.map(|row| {
            row.immutable()?;
            let answer: Answer = row.decode()?;
            if !run.stage.result().is_some_and(|result| {
                result.receipt == answer.result
                    && (result.passed || answer.choice == Choice::Reject)
            }) || matches!(&run.stage, Stage::Finished { completion, .. }
                if completion.accepted && answer.choice != Choice::Accept)
            {
                return Err(Failure::InvalidResponse);
            }
            Ok(answer)
        })
        .transpose()
    }

    pub(in crate::cluster) fn registered_direct_worker(
        &self,
        worker: &str,
        epoch: u64,
    ) -> Result<WorkerPresence> {
        if !label(worker) || epoch == 0 {
            return Err(Failure::InvalidInput);
        }
        let session_key = self.profile.key(&format!("worker-sessions/{worker}"));
        let (_, rows) = self.read(vec![
            range(&self.profile.key("identity")),
            range(&self.profile.key("capacity")),
            range(&session_key),
            self.mac_epoch_range(),
        ])?;
        if self.authority(&rows)?.1.epochs.get(worker) != Some(&epoch) {
            return Err(Failure::StaleEpoch);
        }
        let row = one(&rows[2], &session_key)?.ok_or(Failure::Unauthorized)?;
        let session = self.session(row, worker)?;
        if session.epoch != epoch || !session.machine_matches() {
            return Err(Failure::Unauthorized);
        }
        Ok(session)
    }

    pub(in crate::cluster) fn claim_direct(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        expected: &Execution,
    ) -> Result<(Confirmation, Execution)> {
        self.change_direct(task_id, presence, false, |record, run, capacity, _| {
            if run != expected {
                return Err(Failure::Conflict);
            }
            let stage = match (&run.stage, presence.capability) {
                (Stage::ComputeQueued, Capability::Compute) => {
                    capacity.budget = capacity
                        .budget
                        .checked_sub(record.limits.tokens)
                        .ok_or(Failure::BudgetExhausted)?;
                    Stage::Computing {
                        compute: presence.clone(),
                    }
                }
                (Stage::GateQueued { candidate }, Capability::Build) => Stage::Building {
                    candidate: candidate.clone(),
                    builder: presence.clone(),
                },
                _ => return Err(Failure::AlreadyAssigned),
            };
            capacity.slots = capacity
                .slots
                .checked_sub(1)
                .ok_or(Failure::CapacityExhausted)?;
            Ok((stage, None))
        })
    }

    // Replica quorum and Publishing commit in the same etcd transaction.
    pub(in crate::cluster) fn candidate_publication(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        candidate: &Candidate,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let (checks, writes, _, _) =
            self.prepare_direct_change(task_id, presence, false, &|_, run, _, _| {
                if !matches!(&run.stage, Stage::Computing { compute } if compute == &candidate.compute
                    && presence.can_recover_candidate(compute))
                {
                    return Err(Failure::AlreadyAssigned);
                }
                Ok((
                    Stage::Publishing {
                        candidate: candidate.clone(),
                    },
                    None,
                ))
            })?;
        Ok((checks, writes))
    }

    pub(in crate::cluster) fn reconcile_direct_candidate(&self, task_id: &str) -> Result<()> {
        let task_key = self.task_key(task_id)?;
        let run_key = self.execution_key(task_id);
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        for _ in 0..4 {
            let (_, rows) = self.read(vec![
                range(&identity_key),
                range(&capacity_key),
                range(&task_key),
                range(&run_key),
                self.mac_epoch_range(),
            ])?;
            let (_, mut capacity) = self.authority(&rows)?;
            let task_row = one(&rows[2], &task_key)?.ok_or(Failure::MissingDispatch)?;
            let record = self.confirmation(task_row, task_id)?;
            let run_row = one(&rows[3], &run_key)?.ok_or(Failure::InvalidResponse)?;
            let mut run = self.execution(run_row, &record)?;
            let Stage::Publishing { candidate } = run.stage else {
                return if run.stage.candidate().is_some() {
                    Ok(())
                } else {
                    Err(Failure::MissingDispatch)
                };
            };
            let mut checks = artifacts::check_direct_object(
                &record.placement.context,
                self.profile,
                self,
                &candidate.package,
            )?;
            capacity.slots = capacity
                .slots
                .checked_add(1)
                .ok_or(Failure::InvalidResponse)?;
            capacity.validate(self.profile)?;
            run.stage = Stage::GateQueued { candidate };
            checks.extend(self.scenario_child_fence(&record)?);
            checks.extend([
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&capacity_key, one(&rows[1], &capacity_key)?),
                compare(&task_key, Some(task_row)),
                compare(&run_key, Some(run_row)),
            ]);
            if self
                .write(
                    checks,
                    vec![put(&run_key, &run), put(&capacity_key, &capacity)],
                )?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn claim_direct_finish(
        &self,
        task: &str,
        presence: &WorkerPresence,
        expected: &GateResult,
        answer: &Answer,
        previous: Option<&FinishAssignment>,
    ) -> Result<FinishAssignment> {
        if presence.capability != Capability::Compute {
            return Err(Failure::Unauthorized);
        }
        let (_, run) =
            self.change_direct(task, presence, false, |_, run, capacity, recorded| {
                if run.stage.result() != Some(expected) || recorded != Some(answer) {
                    return Err(Failure::IdentityMismatch);
                }
                let (generation, artifact_check) = match &run.stage {
                    Stage::AwaitingDecision { .. } if previous.is_none() => {
                        capacity.slots = capacity
                            .slots
                            .checked_sub(1)
                            .ok_or(Failure::CapacityExhausted)?;
                        (1, None)
                    }
                    Stage::Finishing {
                        assignment,
                        provider_started: false,
                        completion_package: None,
                        ..
                    } if previous == Some(assignment) => (
                        assignment.generation + 1,
                        (&assignment.worker != presence)
                            .then_some(ArtifactCheck::Takeover(assignment)),
                    ),
                    _ => return Err(Failure::AlreadyAssigned),
                };
                Ok((
                    Stage::Finishing {
                        result: expected.clone(),
                        assignment: FinishAssignment {
                            worker: presence.clone(),
                            generation,
                        },
                        provider_started: false,
                        provider_reconciliation: false,
                        completion_package: None,
                    },
                    artifact_check,
                ))
            })?;
        let Stage::Finishing { assignment, .. } = run.stage else {
            return Err(Failure::InvalidResponse);
        };
        Ok(assignment)
    }

    pub(in crate::cluster) fn mark_direct_provider_started(
        &self,
        task: &str,
        expected: &FinishAssignment,
    ) -> Result<()> {
        self.change_direct(task, &expected.worker, false, |_, run, _, answer| {
            let Stage::Finishing {
                result,
                assignment,
                provider_started: false,
                provider_reconciliation: false,
                completion_package: None,
            } = &run.stage
            else {
                return Err(Failure::AlreadyAssigned);
            };
            if assignment != expected || !answer.is_some_and(|value| value.choice == Choice::Accept)
            {
                return Err(Failure::StaleEpoch);
            }
            Ok((
                Stage::Finishing {
                    result: result.clone(),
                    assignment: assignment.clone(),
                    provider_started: true,
                    provider_reconciliation: false,
                    completion_package: None,
                },
                None,
            ))
        })
        .map(|_| ())
    }

    pub(in crate::cluster) fn check_direct_provider_active(
        &self,
        task: &str,
        expected: &FinishAssignment,
    ) -> Result<()> {
        for _ in 0..4 {
            let (checks, _, _, _) =
                self.prepare_direct_change(task, &expected.worker, false, &|_, run, _, _| {
                    if !matches!(&run.stage, Stage::Finishing {
                    assignment,
                    provider_started: true,
                    provider_reconciliation: false,
                    completion_package: None,
                    ..
                } if assignment == expected)
                    {
                        return Err(Failure::StaleEpoch);
                    }
                    Ok((run.stage.clone(), None))
                })?;
            if self
                .write(checks, vec![range(&self.profile.key("identity"))])?
                .is_some()
            {
                return Ok(());
            }
        }
        Err(Failure::Conflict)
    }

    pub(in crate::cluster) fn note_direct_finish_interrupted(
        &self,
        task: &str,
        expected: &FinishAssignment,
    ) -> Result<()> {
        self.change_direct(task, &expected.worker, false, |_, run, _, _| {
            let Stage::Finishing {
                result,
                assignment,
                provider_started: true,
                provider_reconciliation: false,
                completion_package: None,
            } = &run.stage
            else {
                return Err(Failure::AlreadyAssigned);
            };
            if assignment != expected {
                return Err(Failure::StaleEpoch);
            }
            Ok((
                Stage::Finishing {
                    result: result.clone(),
                    assignment: assignment.clone(),
                    provider_started: true,
                    provider_reconciliation: true,
                    completion_package: None,
                },
                None,
            ))
        })
        .map(|_| ())
    }

    // A completion from this exact assignment becomes visible only with committed bytes.
    pub(in crate::cluster) fn completion_publication(
        &self,
        task: &str,
        expected: &FinishAssignment,
        package: &Object,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let (checks, writes, _, _) =
            self.prepare_direct_change(task, &expected.worker, false, &|_, run, _, _| {
                let Stage::Finishing {
                    result,
                    assignment,
                    provider_started,
                    provider_reconciliation: false,
                    completion_package: None,
                } = &run.stage
                else {
                    return Err(Failure::AlreadyAssigned);
                };
                if assignment != expected {
                    return Err(Failure::StaleEpoch);
                }
                Ok((
                    Stage::Finishing {
                        result: result.clone(),
                        assignment: assignment.clone(),
                        provider_started: *provider_started,
                        provider_reconciliation: false,
                        completion_package: Some(package.clone()),
                    },
                    None,
                ))
            })?;
        Ok((checks, writes))
    }

    pub(in crate::cluster) fn finish_direct(
        &self,
        task: &str,
        presence: &WorkerPresence,
        expected: &GateResult,
        answer: &Answer,
        completion: &Completion,
    ) -> Result<()> {
        if presence.capability != Capability::Compute {
            return Err(Failure::Unauthorized);
        }
        self.change_direct(task, presence, false, |_, run, capacity, recorded| {
            let Stage::Finishing {
                result,
                assignment,
                completion_package: Some(package),
                ..
            } = &run.stage
            else {
                return Err(Failure::AlreadyAssigned);
            };
            if &completion.assignment != assignment {
                return Err(Failure::StaleEpoch);
            }
            if result != expected || recorded != Some(answer) || package != &completion.package {
                return Err(Failure::IdentityMismatch);
            }
            capacity.slots = capacity
                .slots
                .checked_add(1)
                .ok_or(Failure::InvalidResponse)?;
            Ok((
                Stage::Finished {
                    result: result.clone(),
                    completion: completion.clone(),
                },
                Some(ArtifactCheck::Committed(&completion.package)),
            ))
        })
        .map(|_| ())
    }

    pub(in crate::cluster) fn accept_direct_gate(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        result: &GateResult,
    ) -> Result<()> {
        self.change_direct(task_id, presence, false, |_, run, capacity, _| {
            let Stage::Building { candidate, builder } = &run.stage else {
                return Err(Failure::AlreadyAssigned);
            };
            if builder != presence || &result.builder != builder {
                return Err(Failure::StaleEpoch);
            }
            if &result.candidate != candidate {
                return Err(Failure::IdentityMismatch);
            }
            capacity.slots = capacity
                .slots
                .checked_add(1)
                .ok_or(Failure::InvalidResponse)?;
            Ok((
                Stage::AwaitingDecision {
                    result: result.clone(),
                },
                Some(ArtifactCheck::Committed(&result.package)),
            ))
        })
        .map(|_| ())
    }

    pub(in crate::cluster) fn note_direct_unreadable(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        expected: &Execution,
    ) -> Result<()> {
        self.change_direct(task_id, presence, true, |_, run, _, _| {
            if run != expected {
                return Err(Failure::Conflict);
            }
            Ok((run.stage.clone(), None))
        })
        .map(|_| ())
    }

    fn change_direct<'object>(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        artifact_unreadable: bool,
        transition: impl for<'a> Fn(
            &Confirmation,
            &'a Execution,
            &mut Capacity,
            Option<&Answer>,
        ) -> Result<(Stage, Option<ArtifactCheck<'a, 'object>>)>,
    ) -> Result<(Confirmation, Execution)> {
        for _ in 0..4 {
            let (checks, writes, record, run) =
                self.prepare_direct_change(task_id, presence, artifact_unreadable, &transition)?;
            if self.write(checks, writes)?.is_some() {
                return Ok((record, run));
            }
        }
        Err(Failure::Conflict)
    }

    fn prepare_direct_change<'object>(
        &self,
        task_id: &str,
        presence: &WorkerPresence,
        artifact_unreadable: bool,
        transition: &impl for<'a> Fn(
            &Confirmation,
            &'a Execution,
            &mut Capacity,
            Option<&Answer>,
        ) -> Result<(Stage, Option<ArtifactCheck<'a, 'object>>)>,
    ) -> Result<DirectTransaction> {
        let task_key = self.task_key(task_id)?;
        let run_key = self.execution_key(task_id);
        let answer_key = self.answer_key(task_id);
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        let prefix = self.profile.key("worker-presence/");
        let presence_key = format!("{prefix}{}", presence.worker);
        let session_key = self
            .profile
            .key(&format!("worker-sessions/{}", presence.worker));
        let (_, rows) = self.read(vec![
            range(&identity_key),
            range(&capacity_key),
            range(&task_key),
            range(&run_key),
            range(&presence_key),
            range(&session_key),
            range(&answer_key),
            self.mac_epoch_range(),
        ])?;
        let (_, mut capacity) = self.authority(&rows)?;
        if capacity.epochs.get(&presence.worker) != Some(&presence.epoch) {
            return Err(Failure::StaleEpoch);
        }
        let worker_row = one(&rows[4], &presence_key)?.ok_or(Failure::Unauthorized)?;
        let session_row = one(&rows[5], &session_key)?.ok_or(Failure::Unauthorized)?;
        if self.presence(worker_row, &presence_key, &prefix)? != *presence
            || self.session(session_row, &presence.worker)? != *presence
        {
            return Err(Failure::Unauthorized);
        }
        let task_row = one(&rows[2], &task_key)?.ok_or(Failure::MissingDispatch)?;
        let record = self.confirmation(task_row, task_id)?;
        if !record.eligible_worker(presence) {
            return Err(Failure::Unauthorized);
        }
        let run_row = one(&rows[3], &run_key)?.ok_or(Failure::InvalidResponse)?;
        let mut run = self.execution(run_row, &record)?;
        let answer_row = one(&rows[6], &answer_key)?;
        let answer = self.direct_answer(answer_row, &run)?;
        let (stage, object) = transition(&record, &run, &mut capacity, answer.as_ref())?;
        let mut checks = match object {
            Some(ArtifactCheck::Committed(object)) => artifacts::check_direct_object(
                &record.placement.context,
                self.profile,
                self,
                object,
            )?,
            Some(ArtifactCheck::Takeover(prior)) => {
                let mut checks = vec![];
                if capacity.epochs.get(&prior.worker.worker) == Some(&prior.worker.epoch) {
                    let prior_key = format!("{prefix}{}", prior.worker.worker);
                    let (_, prior_rows) = self.read(vec![range(&prior_key)])?;
                    if one(&prior_rows[0], &prior_key)?.is_some() {
                        return Err(Failure::AlreadyAssigned);
                    }
                    checks.push(compare(&prior_key, None));
                }
                checks
            }
            None => vec![],
        };
        run.stage = stage;
        run.artifact_unreadable = artifact_unreadable;
        run.validate(self.profile, &record)?;
        capacity.validate(self.profile)?;
        checks.extend(self.scenario_child_fence(&record)?);
        checks.extend([
            compare(&identity_key, one(&rows[0], &identity_key)?),
            compare(&capacity_key, one(&rows[1], &capacity_key)?),
            compare(&task_key, Some(task_row)),
            compare(&run_key, Some(run_row)),
            compare(&answer_key, answer_row),
            compare(&presence_key, Some(worker_row)),
            compare(&session_key, Some(session_row)),
        ]);
        let mut writes = vec![put(&run_key, &run)];
        if !artifact_unreadable {
            writes.push(put(&capacity_key, &capacity));
        }
        Ok((checks, writes, record, run))
    }

    pub(in crate::cluster) fn answer_direct_decision(
        &self,
        task: &str,
        revision: u64,
        choice: Choice,
    ) -> Result<Answer> {
        let task_key = self.task_key(task)?;
        let run_key = self.execution_key(task);
        let answer_key = self.answer_key(task);
        let identity_key = self.profile.key("identity");
        let (_, rows) = self.read(vec![
            range(&identity_key),
            range(&self.profile.key("capacity")),
            range(&task_key),
            range(&run_key),
            range(&answer_key),
            self.mac_epoch_range(),
        ])?;
        self.authority(&rows)?;
        let task_row = one(&rows[2], &task_key)?.ok_or(Failure::MissingDispatch)?;
        let record = self.confirmation(task_row, task)?;
        let run_row = one(&rows[3], &run_key)?.ok_or(Failure::InvalidResponse)?;
        let run = self.execution(run_row, &record)?;
        if self
            .direct_answer(one(&rows[4], &answer_key)?, &run)?
            .is_some()
            || run_row.mod_revision != revision.to_string()
        {
            return Err(Failure::Conflict);
        }
        let Stage::AwaitingDecision { result } = run.stage else {
            return Err(Failure::MissingDispatch);
        };
        if !result.passed && choice == Choice::Accept {
            return Err(Failure::InvalidInput);
        }
        let answer = Answer {
            schema: AnswerVersion::V1,
            result: result.receipt,
            choice,
        };
        let mut checks = self.scenario_child_fence(&record)?;
        checks.extend([
            compare(&identity_key, one(&rows[0], &identity_key)?),
            compare(&task_key, Some(task_row)),
            compare(&run_key, Some(run_row)),
            compare(&answer_key, None),
        ]);
        self.write(checks, vec![put(&answer_key, &answer)])?
            .ok_or(Failure::Conflict)?;
        Ok(answer)
    }

    pub(in crate::cluster) fn direct_inbox(&self) -> Result<Value> {
        let tasks = self.profile.key("direct-tasks/");
        let runs = self.profile.key("direct-dispatch/");
        let answers = self.profile.key("direct-answers/");
        let limit = artifacts::MAX_VERSIONS as u64;
        let (header, mut rows) = self.read(vec![
            range(&self.profile.key("identity")),
            range(&self.profile.key("capacity")),
            range_prefix(&tasks, limit + 1),
            range_prefix(&runs, limit + 1),
            range_prefix(&answers, limit + 1),
            range_prefix(&self.profile.key("worker-presence/"), MAX_SLOTS + 1),
            range_prefix(&self.profile.key("worker-sessions/"), MAX_SLOTS + 1),
            self.mac_epoch_range(),
        ])?;
        let (_, capacity) = self.authority(&rows)?;
        let workers = self.live_workers(&capacity, &rows[5], &rows[6])?;
        rows.truncate(5);
        if rows[2..].iter().any(|row| row.kvs.len() as u64 > limit) {
            return Err(Failure::BoundsExceeded);
        }
        let keyed = |range: Range| -> Result<BTreeMap<String, Kv>> {
            range
                .kvs
                .into_iter()
                .map(|kv| Ok((kv.key()?, kv)))
                .collect()
        };
        let mut rows = rows.into_iter().skip(2);
        let records = keyed(rows.next().ok_or(Failure::InvalidResponse)?)?;
        let dispatch = keyed(rows.next().ok_or(Failure::InvalidResponse)?)?;
        let completed = keyed(rows.next().ok_or(Failure::InvalidResponse)?)?;
        let mut decisions = Vec::new();
        let mut work = Vec::new();
        let revision = header.revision()?;
        for (key, row) in records {
            let task = key.strip_prefix(&tasks).ok_or(Failure::InvalidResponse)?;
            let record = self.confirmation(&row, task)?;
            let row = dispatch
                .get(&self.execution_key(task))
                .ok_or(Failure::InvalidResponse)?;
            let run = self.execution(row, &record)?;
            let answered = self.direct_answer(completed.get(&self.answer_key(task)), &run)?;
            let reconciliation = Self::needs_reconciliation(&run, &workers);
            let revision_of_run = row
                .mod_revision
                .parse()
                .map_err(|_| Failure::InvalidResponse)?;
            let status = Status::new(revision, record, &workers).with_execution(
                revision_of_run,
                run,
                answered,
                reconciliation,
            );
            if !matches!(status.phase(), "completed" | "failed" | "rejected") {
                match self.scenario_child_fence(&status.record) {
                    Ok(_) => {}
                    Err(Failure::ScenarioFenced) => continue,
                    Err(err) => return Err(err),
                }
            }
            if let Some(decision) = status.decision() {
                decisions.push(decision);
            } else if !matches!(status.phase(), "completed" | "failed" | "rejected") {
                work.push(status.inbox_item());
            }
        }
        Ok(json!({"schema": "af/cluster-direct-inbox@2", "decisions": decisions, "work": work}))
    }
}
