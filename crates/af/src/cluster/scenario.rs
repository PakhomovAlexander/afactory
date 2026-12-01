//! Controller for pinned Scenarios whose effects are native direct Tasks.
use super::{Failure, direct_task, etcd::Client};
use crate::scenario::host::AfHost;
use crate::task_commands::cluster_execution::ScenarioCompletion;
use af_scenario::{
    contract::{Datum, Kind, Result, TaskTarget, hash, require, text},
    runtime::now,
    state::{Cancellation, CancellationState, ChildCancellation, Run, Status, Waiting},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
enum Version {
    #[serde(rename = "af/cluster-scenario-run@1")]
    V1,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum ChildVersion {
    #[serde(rename = "af/cluster-scenario-child@1")]
    V1,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    schema: ChildVersion,
    pub run_id: String,
    execution_id: String,
    pin_id: String,
    pub namespace_id: String,
    controller_epoch: u64,
    step: String,
    intent_id: String,
    pub task_id: String,
    pub plan_id: String,
    pub revision_id: String,
    pub deadline_unix_ms: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    schema: Version,
    pub(super) namespace_id: String,
    pub(super) controller_epoch: u64,
    pub(crate) run: Run,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) pending: Option<Binding>,
    settled: BTreeMap<String, Binding>,
}

pub(crate) struct Attachment {
    pub(super) binding: Binding,
    pub(super) epoch: u64,
}

impl Record {
    fn new(run: Run, namespace_id: String) -> Self {
        Self {
            schema: Version::V1,
            namespace_id,
            controller_epoch: 1,
            run,
            pending: None,
            settled: BTreeMap::new(),
        }
    }

    pub(super) fn active(&self) -> bool {
        self.run.status.active()
    }

    pub(super) fn validate(&self) -> Result<()> {
        self.run.validate(&AfHost)?;
        require(
            self.controller_epoch > 0,
            "Missing Scenario controller epoch",
        )?;
        let mut tasks = BTreeSet::new();
        let mut nested = BTreeSet::new();
        require(
            self.run.ant.is_none()
                && self.run.goal_claim.is_none()
                && self.run.pin.policy.implementation_startup.is_none(),
            "Cluster Scenarios require a manually started pin without roadmap or startup scope",
        )?;
        for definition in self.run.pin.bundle.definitions.values() {
            require(
                definition.admission.is_none(),
                "Cluster Scenarios do not admit roadmaps",
            )?;
            for step in &definition.steps {
                match &step.operation {
                    Kind::Task { target } => require(
                        step.max_attempts == 1 && tasks.insert(&target.task_id),
                        "Cluster Scenario requires one intent per unique direct Task ID",
                    )?,
                    Kind::Scenario { scenario } => require(
                        nested.insert(scenario),
                        "Cluster Scenario pin repeats a nested Scenario",
                    )?,
                    _ => return Err(
                        "Cluster Scenario steps require pinned direct Tasks or nested Scenarios"
                            .into(),
                    ),
                }
            }
        }
        for (path, child) in &self.settled {
            require(path == &child.step, "Invalid settled child path")?;
            self.validate_child(child, true)?;
        }
        if let Some(child) = &self.pending {
            require(
                !self.settled.contains_key(&child.step),
                "Child is already settled",
            )?;
            self.validate_child(child, false)?;
            require(
                !self.run.status.active()
                    || self.run.waiting
                        == Some(Waiting::Task {
                            step: child.step.clone(),
                            task_id: child.task_id.clone(),
                        }),
                "Pending child is not the Scenario wait",
            )?;
        } else {
            require(
                self.run.status != Status::Waiting,
                "Waiting Run has no child binding",
            )?;
        }
        Ok(())
    }

    fn validate_child(&self, child: &Binding, settled: bool) -> Result<()> {
        let (frame, step) = self.child_step(child)?;
        let progress = frame
            .steps
            .iter()
            .find(|p| p.step == step.id)
            .ok_or("Missing child progress")?;
        let target = self.target(child)?;
        let charge_key = hash(&(&target.state, &target.task_id, &target.revision_id))?;
        require(
            child.valid()
                && child.run_id == self.run.id
                && child.execution_id == self.run.execution_id
                && child.pin_id == self.run.pin.revision
                && child.namespace_id == self.namespace_id
                && child.controller_epoch > 0
                && child.controller_epoch <= self.controller_epoch
                && child.matches(target)
                && self
                    .run
                    .task_charges
                    .get(&charge_key)
                    .is_some_and(|charge| {
                        charge.step == child.step && charge.maximum == target.max_tokens
                    })
                && child.deadline_unix_ms == self.deadline(child)?
                && progress
                    .intents
                    .last()
                    .is_some_and(|i| i.id == child.intent_id)
                && progress.complete() == settled,
            "Cluster child identity differs from its Scenario intent",
        )
    }

    fn child_step(
        &self,
        child: &Binding,
    ) -> Result<(&af_scenario::state::Frame, &af_scenario::contract::Step)> {
        let (path, step) = child.step.rsplit_once('/').ok_or("Invalid child path")?;
        let frame = self.run.frames.get(path).ok_or("Missing child frame")?;
        let step = self.run.pin.bundle.definitions[&frame.scenario]
            .steps
            .iter()
            .find(|s| s.id == step)
            .ok_or("Missing child step")?;
        Ok((frame, step))
    }

    pub(super) fn target(&self, child: &Binding) -> Result<&TaskTarget> {
        match &self.child_step(child)?.1.operation {
            Kind::Task { target } => Ok(target),
            _ => Err("Missing pinned direct Task".into()),
        }
    }

    fn deadline(&self, child: &Binding) -> Result<u64> {
        self.run
            .frames
            .iter()
            .filter_map(|(path, frame)| {
                let step = child
                    .step
                    .strip_prefix(path.as_str())?
                    .strip_prefix('/')?
                    .split('/')
                    .next()?;
                Some((step, frame))
            })
            .try_fold(
                self.run.created_unix_ms + self.run.limits.max_wall_ms,
                |deadline, (step, frame)| {
                    let progress = frame
                        .steps
                        .iter()
                        .find(|p| p.step == step)
                        .ok_or("Missing step deadline")?;
                    Ok(deadline.min(progress.deadline_unix_ms).min(
                        frame.started_unix_ms
                            + self.run.pin.bundle.definitions[&frame.scenario]
                                .limits
                                .max_wall_ms,
                    ))
                },
            )
    }

    fn prepare(&mut self) -> Result<()> {
        while self.run.status.active() {
            let at = now()?.max(self.run.updated_unix_ms);
            let dispatch = match self.run.prepare(&AfHost, at) {
                Ok(Some(dispatch)) => dispatch,
                Ok(None) => continue,
                Err(why) => {
                    self.run.fail(why);
                    break;
                }
            };
            let Kind::Task { target } = dispatch.definition.operation else {
                return Err("Expected a pinned direct Task dispatch".into());
            };
            let step = format!("{}/{}", dispatch.frame, dispatch.step);
            let child = Binding {
                schema: ChildVersion::V1,
                run_id: self.run.id.clone(),
                execution_id: self.run.execution_id.clone(),
                pin_id: self.run.pin.revision.clone(),
                namespace_id: self.namespace_id.clone(),
                step: step.clone(),
                controller_epoch: self.controller_epoch,
                intent_id: dispatch.intent.id,
                task_id: target.task_id,
                plan_id: target.plan_id,
                revision_id: target.revision_id,
                deadline_unix_ms: at + dispatch.timeout_ms,
            };
            let progress = self
                .run
                .frames
                .get_mut(&dispatch.frame)
                .unwrap()
                .steps
                .last_mut()
                .unwrap();
            progress.status = Status::Waiting;
            self.run.status = Status::Waiting;
            self.run.waiting = Some(Waiting::Task {
                step,
                task_id: child.task_id.clone(),
            });
            self.pending = Some(child);
            break;
        }
        Ok(())
    }

    fn settle(
        &mut self,
        child: &Binding,
        ScenarioCompletion {
            outcome,
            mut outputs,
        }: ScenarioCompletion,
    ) -> Result<()> {
        outcome.validate()?;
        let target = self.target(child)?;
        let charge_key = hash(&(&target.state, &target.task_id, &target.revision_id))?;
        let charge = self
            .run
            .task_charges
            .get_mut(&charge_key)
            .ok_or("Missing child token reservation")?;
        charge.charged = Some(outcome.receipt.charged_tokens);
        charge.unknown_usage = outcome.unknown_usage;
        self.run.updated_unix_ms = now()?.max(self.run.updated_unix_ms);
        if outcome.receipt.charged_tokens > charge.maximum
            || self.run.tokens()? > u128::from(self.run.token_allowance())
        {
            self.run
                .fail("Direct Task exceeded its Scenario token reservation".into());
            return Ok(());
        }
        if !outcome.accepted() {
            self.run.fail(format!(
                "Direct Task {} ended {:?}. Native result {}",
                child.task_id, outcome.outcome, outcome.receipt.result_id,
            ));
            return Ok(());
        }
        let output = Datum::Task(outcome.receipt);
        let (frame, step) = child.step.rsplit_once('/').ok_or("Invalid child path")?;
        self.run.complete_with_task_outputs(
            frame,
            step,
            BTreeMap::from([("result".into(), output)]),
            |_, _, port| {
                outputs
                    .remove(port)
                    .ok_or_else(|| "Missing native Task output".into())
            },
        )?;
        self.run.status = Status::Running;
        self.run.waiting = None;
        self.settled.insert(child.step.clone(), child.clone());
        self.pending = None;
        Ok(())
    }
}

impl Binding {
    pub(super) fn valid(&self) -> bool {
        af_contracts::task::is_name(&self.run_id)
            && af_contracts::task::is_name(&self.task_id)
            && self.controller_epoch > 0
            && self.deadline_unix_ms > 0
            && self.deadline_unix_ms <= af_contracts::json::SAFE_INTEGER_MAX as u64
            && [
                &self.execution_id,
                &self.pin_id,
                &self.namespace_id,
                &self.intent_id,
                &self.plan_id,
                &self.revision_id,
            ]
            .into_iter()
            .all(|id| af_contracts::is_digest(id))
            && self
                .step
                .strip_prefix("root/")
                .is_some_and(|path| path.split('/').all(af_contracts::task::is_name))
    }

    fn matches(&self, target: &TaskTarget) -> bool {
        self.task_id == target.task_id
            && self.plan_id == target.plan_id
            && self.revision_id == target.revision_id
    }
}

pub(crate) fn start(context: &str, run: Run, execute: bool) -> Result<Record> {
    let profile = direct_task::profile(context)?;
    let record = Record::new(run, profile.namespace_id(context));
    record.validate()?;
    let record = Client::with(&profile, None, |client| client.admit_scenario(&record))
        .map_err(|err| direct_task::diagnostic(context, err))?;
    if execute {
        resume(context, &record.run.id)
    } else {
        Ok(record)
    }
}

pub(crate) fn show(context: &str, id: &str) -> Result<Record> {
    let profile = direct_task::profile(context)?;
    Client::with(&profile, None, |client| {
        client.scenario(context, id).map(|(record, _)| record)
    })
    .map_err(|err| direct_task::diagnostic(context, err))
}

pub(crate) fn cancel(context: &str, id: &str, reason: String) -> Result<Record> {
    text(&reason)?;
    require(
        reason.len() <= 1024,
        "Cluster cancellation reason exceeds 1024 bytes",
    )?;
    let profile = direct_task::profile(context)?;
    for _ in 0..4 {
        let (mut record, revision) =
            Client::with(&profile, None, |client| client.scenario(context, id))
                .map_err(|err| direct_task::diagnostic(context, err))?;
        if record.run.status == Status::Cancelled {
            return Ok(record);
        }
        require(
            record.run.status.active(),
            "A terminal Run cannot be cancelled",
        )?;
        let at = now()?.max(record.run.updated_unix_ms);
        record.run.status = Status::Cancelled;
        record.run.waiting = None;
        record.run.updated_unix_ms = at;
        record.run.cancellation = Some(Cancellation {
            requested_unix_ms: at,
            reason: reason.clone(),
            child_requests: record.pending.iter().map(|child| (child.step.clone(), ChildCancellation {
                run: None,
                state: CancellationState::Confirmed,
                evidence: format!("Quorum fence acknowledged for Task {} and intent {}; prior effects remain",
                    child.task_id, child.intent_id),
            })).collect(),
        });
        match Client::with(&profile, None, |client| {
            client.save_scenario(&record, revision)
        }) {
            Ok(_) => return Ok(record),
            Err(Failure::Conflict) => {}
            Err(err) => return Err(direct_task::diagnostic(context, err)),
        }
    }
    Err(direct_task::diagnostic(context, Failure::Conflict))
}

pub(crate) fn resume(context: &str, id: &str) -> Result<Record> {
    let profile = direct_task::profile(context)?;
    let error = |err| direct_task::diagnostic(context, err);
    let (mut record, mut revision) =
        Client::with(&profile, None, |client| client.scenario(context, id)).map_err(error)?;
    if !record.run.status.active() {
        return Ok(record);
    }
    record.controller_epoch = record
        .controller_epoch
        .checked_add(1)
        .ok_or("Controller epoch exhausted")?;
    revision = Client::with(&profile, None, |client| {
        client.save_scenario(&record, revision)
    })
    .map_err(error)?;
    loop {
        if record.pending.is_none() {
            record.prepare()?;
            revision = Client::with(&profile, None, |client| {
                client.save_scenario(&record, revision)
            })
            .map_err(error)?;
        }
        let Some(child) = record.pending.clone() else {
            return Ok(record);
        };
        if now()? >= child.deadline_unix_ms {
            record.run.updated_unix_ms = now()?.max(record.run.updated_unix_ms);
            record
                .run
                .fail("Direct Task exceeded the Scenario elapsed-time allowance".into());
            Client::with(&profile, None, |client| {
                client.save_scenario(&record, revision)
            })
            .map_err(error)?;
            return Ok(record);
        }
        let parent = Attachment {
            binding: child.clone(),
            epoch: record.controller_epoch,
        };
        let known =
            Client::with(&profile, None, |client| client.scenario_child(&parent)).map_err(error)?;
        let status = if let Some(known) = known {
            known
        } else {
            crate::task_commands::cluster_execution::confirm_scenario_child(
                record.target(&child)?,
                context,
                &parent,
            )?
        };
        let Some(outcome) = status.scenario_outcome(&profile)? else {
            #[cfg(debug_assertions)]
            crate::task_commands::runs::observation_barrier("cluster-scenario-child-wait")?;
            return Ok(record);
        };
        record.settle(&child, outcome)?;
        revision = Client::with(&profile, None, |client| {
            client.save_scenario(&record, revision)
        })
        .map_err(error)?;
        if !record.run.status.active() {
            return Ok(record);
        }
    }
}
