//! Durable invocation/admission/settlement shared by every new Task kind. The scheduler and
//! domain adapters call this boundary; no Worker output can bypass plan or lease admission.

mod encoding;
pub mod experiment;
mod knowledge;
#[cfg(test)]
mod optimization_billing_tests;
pub mod owned;
pub mod usage_observation;
pub use encoding::{DecodedTaskExecutionRecord, read_execution_record};

use af_attempt::task_budget::{TaskBudget, TaskReservation};
use af_attempt::{AttemptId, AttemptLedger, ExactReceipt, Selection};
use af_contracts::task::diff_subject::{
    DIFF_SUBJECT_OPERATION, DIFF_SUBJECT_PORT, DIFF_SUBJECT_V1, DiffSubjectV1,
};
use af_contracts::task::execution::*;
use af_graph::task::{CompiledOperator, CompiledTask, condition_input};

use super::*;

#[derive(Debug, Clone)]
pub struct TaskExecutionProjection {
    pub graph: CompiledTask,
    pub budget: TaskBudget,
    pub invocations: BTreeMap<String, (String, TaskInvocationV1)>,
    pub outputs: BTreeMap<String, (String, TaskOutputV1)>,
    ledger: AttemptLedger,
    attempts: BTreeMap<String, RecordedAttempt>,
    pub(super) owned: BTreeMap<String, owned::RecordedChildren>,
    pub(super) experiments: BTreeMap<String, experiment::RecordedExperiment>,
    /// Attempts whose selected output a gate retry (`TaskGateRetried@1`) superseded: their check
    /// node, or a node after it, runs again. They keep their settlement and charge; they are
    /// never an output to recover again.
    retired: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct RecordedAttempt {
    invocation_id: String,
    plan_id: String,
    reservation: TaskReservation,
    prepared_epoch: u64,
    context_id: Option<String>,
    feedback_ids: Vec<String>,
    started: bool,
    started_unix_ms: Option<u64>,
    settled_unix_ms: Option<u64>,
    released: bool,
    settlement: Option<TaskExecutionRecordV1>,
    /// A `UsageObserved` record names this Attempt, so its usage was reported, even when it
    /// reported 0 tokens: whether usage is known is its own fact, never read from the charge
    /// (ADR-0143).
    usage_observed: bool,
    capped_reask: bool,
    /// Why this Attempt was settled as abandoned, read from who settled it (ADR-0209).
    abandoned: Option<TaskAbandonCause>,
    /// When abandoned work stopped: its own writer's settlement, or the last time its lost
    /// writer recorded anything.
    abandoned_unix_ms: Option<u64>,
}

impl RecordedAttempt {
    fn abandoned_unix_ms(&self) -> Option<u64> {
        self.abandoned_unix_ms
    }
}

/// Why an Attempt was abandoned, read from the writer epoch that recorded its settlement
/// (ADR-0209): a later writer settles an Attempt whose writer was lost (its process died, or
/// its lease expired or was taken), and the writer that started an Attempt settles it as
/// abandoned only when its host cancelled it (SIGINT or SIGTERM). Neither is an answer of the
/// Attempt, so neither counts against an Attempt limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskAbandonCause {
    WriterLost,
    HostCancelled,
}

impl TaskAbandonCause {
    /// The word `af task show`, `af task list` and the resume messages use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WriterLost => "writer_lost",
            Self::HostCancelled => "host_cancelled",
        }
    }
}

/// One node's abandoned Attempts against the recovery allowance that bounds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNodeRecovery {
    pub node: String,
    /// Begun Attempts that count against the node's Attempt limit.
    pub chargeable: u32,
    pub writer_lost: u32,
    pub host_cancelled: u32,
    pub allowance: u32,
    /// When the latest abandoned Attempt stopped: its settlement by its own writer, or the
    /// last time its lost writer recorded anything.
    pub last_abandoned_unix_ms: Option<u64>,
}

impl TaskNodeRecovery {
    pub fn abandoned(&self) -> u32 {
        self.writer_lost + self.host_cancelled
    }

    /// Whether the abandoned Attempts used up the allowance, so the node is not dispatched
    /// again.
    pub fn exhausted(&self) -> bool {
        self.abandoned() > self.allowance
    }
}

/// Read-only accounting from the common ledger. The effective charge includes observations
/// received after settlement; the terminal result and original reservation stay unchanged.
#[derive(Debug, Clone)]
pub struct TaskAttemptAccounting {
    pub attempt_id: String,
    pub invocation_id: String,
    pub plan_id: String,
    pub reservation: TaskReservation,
    pub started: bool,
    pub started_unix_ms: Option<u64>,
    pub settled_unix_ms: Option<u64>,
    pub released: bool,
    pub charged_tokens: u128,
    pub state: Option<af_attempt::AttemptState>,
    pub result: Option<TaskAttemptResultV1>,
    /// The exact bound context this Attempt rendered, present from ContextBound onward for
    /// admitted, failed, fenced and released Attempts alike.
    pub context_id: Option<String>,
    pub raw_artifact_ids: Vec<String>,
    pub usage_id: Option<String>,
    /// Why this settled Attempt's usage is unknown. A certified format-repair charge may
    /// coexist with this marker. None for Attempts whose usage was reported, including a
    /// late observation or a reported zero.
    pub unknown_usage: Option<task::usage::TaskUnknownUsageCauseV1>,
    /// Why this Attempt was abandoned, when it was (ADR-0209). An abandoned Attempt counts
    /// against its node's recovery allowance, not against any Attempt limit.
    pub abandoned: Option<TaskAbandonCause>,
}

impl TaskAttemptAccounting {
    /// Settlement closes a started reservation; release is the alternative for work
    /// that never started. Explicit incomplete native observations remain incomplete.
    pub fn billing_complete(&self, cas: &Cas, native: bool) -> Result<bool, StoreError> {
        if !self.started
            || self.settled_unix_ms.is_none()
            || self.result.is_none()
            || self.usage_id.is_none()
        {
            return Ok(false);
        }
        if native {
            let usage_id = self.usage_id.as_ref().expect("checked usage identity");
            let usage = cas
                .get_artifact(usage_id)
                .map_err(|error| artifact_read_error(usage_id, error))?;
            // A reservation-floor charge with absent native counters is not a bill.
            if ["input_tokens", "output_tokens"].iter().any(|name| {
                usage
                    .payload
                    .get(name)
                    .is_none_or(serde_json::Value::is_null)
            }) {
                return Ok(false);
            }
        }
        for id in &self.raw_artifact_ids {
            let Some(artifact) = cas
                .get_optional_artifact(id)
                .map_err(|error| artifact_read_error(id, error))?
            else {
                continue;
            };
            if artifact.artifact_type == task::usage::TASK_USAGE_OBSERVATION_V1 {
                let observation: task::usage::TaskUsageObservationV1 =
                    serde_json::from_value(artifact.payload)?;
                observation.validate().map_err(conflict)?;
                if !observation.charge_complete {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Unstarted reservation authority. Only the Store can construct this capability; a Worker
/// cannot choose its identity, feedback, writer epoch or resource allowance.
#[derive(Debug, Clone)]
pub struct ReservedTaskAttempt {
    task_id: String,
    invocation_id: String,
    plan_id: String,
    writer_epoch: u64,
    id: String,
    node: String,
    reservation: TaskReservation,
    /// Attempt deadline in the reserving host's wall clock: equals `reservation.deadline_unix_ms`
    /// unless the Store applied a monotonic clock floor on a lagging cluster host, in which case
    /// the floor offset is subtracted so physical execution never exceeds the declared Attempt wall.
    host_deadline_unix_ms: u64,
    feedback_ids: Vec<String>,
}

impl ReservedTaskAttempt {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
    pub fn plan_id(&self) -> &str {
        &self.plan_id
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn node(&self) -> &str {
        &self.node
    }
    pub fn reservation(&self) -> &TaskReservation {
        &self.reservation
    }
    pub fn host_deadline_unix_ms(&self) -> u64 {
        self.host_deadline_unix_ms
    }
    pub fn invocation_id(&self) -> &str {
        &self.invocation_id
    }
    pub fn feedback_ids(&self) -> &[String] {
        &self.feedback_ids
    }
}

/// The common Store returns this after publishing the reservation. It is not a wire type.
#[derive(Debug, Clone)]
pub struct PreparedTaskAttempt {
    task_id: String,
    writer_epoch: u64,
    id: String,
    node: String,
    reservation: TaskReservation,
    /// Attempt deadline in the executing host's wall clock (see [`ReservedTaskAttempt`]).
    host_deadline_unix_ms: u64,
    context_id: String,
}

/// Returned only after the original Attempt charge and conclusion are durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskSettlement {
    Settled,
    OutputRejected { reason: String },
}

impl PreparedTaskAttempt {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn node(&self) -> &str {
        &self.node
    }
    pub fn reservation(&self) -> &TaskReservation {
        &self.reservation
    }
    pub fn host_deadline_unix_ms(&self) -> u64 {
        self.host_deadline_unix_ms
    }
    pub fn context_id(&self) -> &str {
        &self.context_id
    }
}

pub(super) fn invocation(cas: &Cas, id: &str) -> Result<TaskInvocationV1, StoreError> {
    let value: TaskInvocationV1 = payload(cas, id, TASK_INVOCATION_V1)?;
    value.validate().map_err(conflict)?;
    Ok(value)
}

pub(super) fn output(cas: &Cas, id: &str) -> Result<TaskOutputV1, StoreError> {
    let value: TaskOutputV1 = payload(cas, id, TASK_OUTPUT_V1)?;
    value.validate().map_err(conflict)?;
    Ok(value)
}

fn verify_attempt_producer(
    cas: &Cas,
    task_id: &str,
    node: &str,
    attempt_id: &str,
    output_id: &str,
    output: &TaskOutputV1,
) -> Result<(), StoreError> {
    let expected = af_contracts::Producer::Attempt {
        run_id: task_run_id(task_id)?,
        node_id: node.into(),
        attempt_id: attempt_id.into(),
    };
    if envelope(cas, output_id, TASK_OUTPUT_V1)?.producer != expected {
        return Err(conflict("Task output wrapper belongs to another Attempt"));
    }
    for port in output.outputs.values() {
        for id in &port.artifact_ids {
            if envelope(cas, id, &port.artifact_type)?.producer != expected {
                return Err(conflict("Task output artifact belongs to another Attempt"));
            }
        }
    }
    Ok(())
}

pub(super) fn references(cas: &Cas, id: &str) -> Result<Vec<String>, StoreError> {
    let record = read_execution_record(cas, id)?.record;
    let mut refs: BTreeSet<_> = record
        .artifact_refs()
        .into_iter()
        .map(str::to_owned)
        .collect();
    refs.insert(id.into());
    let mut invocation_ids = Vec::new();
    match &record {
        TaskExecutionRecordV1::Invocation { invocation_id }
        | TaskExecutionRecordV1::Reserved { invocation_id, .. } => {
            invocation_ids.push(invocation_id.clone())
        }
        TaskExecutionRecordV1::OwnedChildrenRegistered { child_set_id } => {
            refs.extend(
                owned::read_task_owned_children(cas, child_set_id)?
                    .artifact_refs()
                    .into_iter()
                    .map(str::to_owned),
            );
        }
        TaskExecutionRecordV1::Published { output_id, .. }
        | TaskExecutionRecordV1::OwnedChildPublished { output_id, .. }
        | TaskExecutionRecordV1::OwnedChildrenCompleted { output_id, .. }
        | TaskExecutionRecordV1::Settled {
            result: TaskAttemptResultV1::Succeeded { output_id },
            ..
        } => {
            let out = output(cas, output_id)?;
            invocation_ids.push(out.invocation_id.clone());
            // The root inputs receipt republishes the Task's own input ports, which admission
            // holds equal to the revision's, so it is judged as those inputs are.
            let root = invocation(cas, &out.invocation_id)?.node == "root.inputs";
            for port in out.outputs.values() {
                if root {
                    validate_bound_input_refs(cas, port, &mut refs)?;
                } else {
                    validate_input_refs(cas, port, &mut refs)?;
                }
            }
        }
        _ => (),
    }
    if let TaskExecutionRecordV1::OwnedChildPublished { child_set_id, .. }
    | TaskExecutionRecordV1::OwnedChildrenCompleted { child_set_id, .. } = &record
    {
        refs.extend(
            owned::read_task_owned_children(cas, child_set_id)?
                .artifact_refs()
                .into_iter()
                .map(str::to_owned),
        );
    }
    for id in invocation_ids {
        let input = invocation(cas, &id)?;
        refs.insert(id);
        refs.insert(input.plan_id);
        for port in input.inputs.values() {
            validate_bound_input_refs(cas, port, &mut refs)?;
        }
    }
    Ok(refs.into_iter().collect())
}

impl TaskExecutionProjection {
    fn check_reservation(
        &self,
        lease: &TaskLease,
        attempt: &ReservedTaskAttempt,
    ) -> Result<&RecordedAttempt, StoreError> {
        let recorded = self
            .attempts
            .get(&attempt.id)
            .ok_or_else(|| conflict("Unknown Task reservation"))?;
        if attempt.task_id != lease.task_id
            || attempt.writer_epoch != lease.epoch
            || recorded.prepared_epoch != lease.epoch
            || recorded.invocation_id != attempt.invocation_id
            || recorded.plan_id != attempt.plan_id
            || recorded.reservation != attempt.reservation
            || recorded.feedback_ids != attempt.feedback_ids
            || recorded.started
            || recorded.released
            || recorded.settlement.is_some()
            || self.invocations.get(&attempt.node).map(|(id, _)| id) != Some(&attempt.invocation_id)
        {
            return Err(conflict(
                "Task reservation is stale or belongs to another authority",
            ));
        }
        Ok(recorded)
    }

    pub(super) fn enter_execution(
        &mut self,
        graph: CompiledTask,
        time: u64,
    ) -> Result<(), StoreError> {
        if !self.pending_attempts().is_empty() {
            return Err(conflict("Planning handoff has pending Attempts"));
        }
        // Feasibility uses remaining capacity, while the existing ledger retains all spent
        // reservations, late usage and the original deadline. Never create a second budget.
        graph
            .budget(self.budget.remaining_limits())
            .map_err(conflict)?;
        self.budget
            .install_graph_with_owned_templates(
                graph.execution_allowances().map_err(conflict)?,
                graph
                    .calls
                    .iter()
                    .map(|(name, call)| (name.clone(), call.max_attempts))
                    .collect(),
                graph.token_scopes.clone(),
                owned::templates(&graph),
                time,
                false,
            )
            .map_err(conflict)?;
        self.budget
            .install_recovery_allowances(&graph.recovery_allowances())
            .map_err(conflict)?;
        self.graph = graph;
        self.invocations.clear();
        self.outputs.clear();
        self.experiments.clear();
        Ok(())
    }
    /// Settlement selects a result durably before the scheduler publishes its ports. A new
    /// writer may finish that publication without starting another paid Attempt.
    pub fn reusable_output(&self, node: &str) -> Option<(String, String)> {
        self.attempts.iter().find_map(|(id, attempt)| {
            if attempt.reservation.node != node
                || self.retired.contains(id)
                || self.invocations.get(node).map(|(_, i)| &i.plan_id) != Some(&attempt.plan_id)
                || self.ledger.attempt(&AttemptId(id.clone()))?.state
                    != af_attempt::AttemptState::Selected
            {
                return None;
            }
            match &attempt.settlement {
                Some(TaskExecutionRecordV1::Settled {
                    result: TaskAttemptResultV1::Succeeded { output_id },
                    ..
                }) => Some((output_id.clone(), id.clone())),
                _ => None,
            }
        })
    }

    pub fn retry_feedback(&self, node: &str) -> Vec<String> {
        self.attempts
            .values()
            .filter(|a| {
                a.reservation.node == node
                    && self.invocations.get(node).map(|(_, i)| &i.plan_id) == Some(&a.plan_id)
            })
            .filter_map(|a| match &a.settlement {
                Some(TaskExecutionRecordV1::Settled {
                    result:
                        TaskAttemptResultV1::Failed {
                            feedback_id: Some(id),
                            ..
                        },
                    ..
                }) => Some(id.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn validate_retry(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        plan: &ExecutionPlan,
        node: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<bool, StoreError> {
        let (invocation_id, input) = self
            .invocations
            .get(node)
            .ok_or_else(|| conflict("Unknown Task invocation"))?;
        let mut previous = BTreeMap::new();
        for (id, attempt) in self.attempts.iter().filter(|(id, a)| {
            &a.invocation_id == invocation_id && !a.released && !self.retired.contains(*id)
        }) {
            match &attempt.settlement {
                Some(TaskExecutionRecordV1::Settled {
                    result: TaskAttemptResultV1::Succeeded { .. },
                    ..
                }) => {
                    return Err(conflict(
                        "Task invocation already selected an output; recover its publication",
                    ));
                }
                Some(TaskExecutionRecordV1::Settled { result, .. }) => {
                    previous.insert(id.clone(), result.clone());
                }
                _ => return Err(conflict("Task invocation still has a pending Attempt")),
            }
        }
        if !previous.is_empty() {
            authority
                .validate_retry(cas, task, plan, input, &previous)
                .map_err(conflict)?;
        }
        Ok(!previous.is_empty())
    }

    pub(super) fn new(cas: &Cas, state: &TaskProjection) -> Result<Self, StoreError> {
        let plan = plan(
            cas,
            state
                .plan_id
                .as_ref()
                .ok_or_else(|| conflict("Task has no plan"))?,
            state,
        )?;
        let graph: CompiledTask = payload(
            cas,
            &plan.compiled_graph_id,
            af_graph::task::COMPILED_TASK_V5,
        )?;
        if graph.validate_schema().is_err() || graph.inputs != state.revision.inputs {
            return Err(conflict("Task execution requires its exact compiled graph"));
        }
        let planned = graph.scheduler_plan().map_err(conflict)?;
        if graph.order != planned.order {
            return Err(conflict("Compiled Task order is not canonical"));
        }
        // The deadline the Task's clock gives it, started at its first admission.
        let budget = graph.budget(state.limits()).map_err(conflict)?;
        let budget = if plan.preparation.is_some() {
            budget.with_deferred_verification().map_err(conflict)?
        } else {
            budget
        };
        Ok(Self {
            graph,
            budget,
            invocations: BTreeMap::new(),
            outputs: BTreeMap::new(),
            ledger: AttemptLedger::scoped(
                format!("af/task-attempts/1:{}", task_run_id(&state.task_id)?),
                BTreeMap::new(),
            ),
            attempts: BTreeMap::new(),
            owned: BTreeMap::new(),
            experiments: BTreeMap::new(),
            retired: BTreeSet::new(),
        })
    }

    /// Clear what a gate retry runs again: the check `node`'s published output, and every
    /// output and invocation after it. Their selected Attempts are retired; `node`'s own
    /// invocation stays, because its sealed candidate does not change.
    pub(super) fn reopen_gate(&mut self, node: &str) {
        let after = self.graph.downstream_of(node);
        self.outputs.remove(node);
        for later in &after {
            self.outputs.remove(later);
            self.invocations.remove(later);
        }
        let retired: Vec<String> = self
            .attempts
            .iter()
            .filter(|(_, attempt)| {
                attempt.reservation.node == node || after.contains(&attempt.reservation.node)
            })
            .filter(|(_, attempt)| {
                matches!(
                    attempt.settlement,
                    Some(TaskExecutionRecordV1::Settled {
                        result: TaskAttemptResultV1::Succeeded { .. },
                        ..
                    })
                )
            })
            .map(|(id, _)| id.clone())
            .collect();
        self.retired.extend(retired);
    }

    /// Whether any of `nodes` that a plan pays for started or reserved an Attempt: a reviewer or
    /// evaluator that ran.
    pub(super) fn attempts_of(&self, nodes: &BTreeSet<String>) -> bool {
        self.attempts.values().any(|attempt| {
            nodes.contains(&attempt.reservation.node)
                && self
                    .graph
                    .allowances
                    .contains_key(&attempt.reservation.node)
                && !attempt.released
        })
    }

    /// Whether any of `nodes` that a plan pays for started an Attempt and published no output:
    /// a reviewer or evaluator that ran and failed.
    pub(super) fn failed_attempts_of(&self, nodes: &BTreeSet<String>) -> bool {
        self.attempts.values().any(|attempt| {
            let node = &attempt.reservation.node;
            nodes.contains(node)
                && self.graph.allowances.contains_key(node)
                && !attempt.released
                && !self.outputs.contains_key(node)
        })
    }

    pub fn pending_attempts(&self) -> Vec<String> {
        self.attempts
            .iter()
            .filter(|(_, attempt)| !attempt.released && attempt.settlement.is_none())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Includes unstarted reservations so inspection can explain released work without
    /// counting it as an Attempt that began. Historical plans remain attached to each row.
    pub fn attempt_accounting(&self) -> Vec<TaskAttemptAccounting> {
        self.attempts
            .iter()
            .map(|(id, attempt)| {
                let ledger = self.ledger.attempt(&AttemptId(id.clone()));
                TaskAttemptAccounting {
                    attempt_id: id.clone(),
                    invocation_id: attempt.invocation_id.clone(),
                    plan_id: attempt.plan_id.clone(),
                    reservation: attempt.reservation.clone(),
                    started: attempt.started,
                    started_unix_ms: attempt.started_unix_ms,
                    settled_unix_ms: attempt.settled_unix_ms,
                    released: attempt.released,
                    context_id: attempt.context_id.clone(),
                    charged_tokens: ledger.map_or(0, |row| row.charged),
                    state: ledger.map(|row| row.state),
                    result: match &attempt.settlement {
                        Some(TaskExecutionRecordV1::Settled { result, .. }) => Some(result.clone()),
                        _ => None,
                    },
                    raw_artifact_ids: match &attempt.settlement {
                        Some(TaskExecutionRecordV1::Settled {
                            raw_artifact_ids, ..
                        }) => raw_artifact_ids.clone(),
                        _ => Vec::new(),
                    },
                    usage_id: match &attempt.settlement {
                        Some(TaskExecutionRecordV1::Settled { usage_id, .. }) => usage_id.clone(),
                        _ => None,
                    },
                    unknown_usage: match &attempt.settlement {
                        Some(TaskExecutionRecordV1::Settled {
                            unknown_usage: Some(unknown),
                            ..
                        }) if !attempt.usage_observed => Some(unknown.cause),
                        _ => None,
                    },
                    abandoned: attempt.abandoned,
                }
            })
            .collect()
    }

    /// Spend both ceilings inside a live reservation, independently of provider usage.
    pub(super) fn charge_capped_reask(
        &mut self,
        attempt_id: &str,
        epoch: u64,
        time: u64,
        ceiling: u64,
    ) -> Result<(), StoreError> {
        let attempt = self
            .attempts
            .get_mut(attempt_id)
            .ok_or_else(|| conflict("Unknown Task Attempt"))?;
        if attempt.prepared_epoch != epoch
            || time >= attempt.reservation.deadline_unix_ms
            || attempt.capped_reask
            || attempt.usage_observed
            || self.budget.breached()
            || ceiling == 0
            || ceiling > attempt.reservation.tokens / 2
        {
            return Err(conflict(
                "Capped format repair exceeds the live Attempt allowance",
            ));
        }
        let charge = u128::from(ceiling) * 2;
        self.budget
            .observe_charge_exact(&attempt.reservation.id, charge)
            .map_err(conflict)?;
        self.ledger
            .charge_exact(&AttemptId(attempt_id.into()), charge)
            .map_err(conflict)?;
        attempt.capped_reask = true;
        Ok(())
    }

    /// The recovery state of every node of the current graph that has abandoned Attempts,
    /// in node order (ADR-0209).
    pub fn recoveries(&self) -> Vec<TaskNodeRecovery> {
        let mut nodes: BTreeMap<&str, TaskNodeRecovery> = BTreeMap::new();
        for attempt in self.attempts.values() {
            let Some(cause) = attempt.abandoned else {
                continue;
            };
            let node = attempt.reservation.node.as_str();
            let Some(budget) = self.budget.recovery(node) else {
                continue;
            };
            let entry = nodes.entry(node).or_insert_with(|| TaskNodeRecovery {
                node: node.into(),
                chargeable: budget.chargeable,
                writer_lost: 0,
                host_cancelled: 0,
                allowance: budget.allowance,
                last_abandoned_unix_ms: None,
            });
            match cause {
                TaskAbandonCause::WriterLost => entry.writer_lost += 1,
                TaskAbandonCause::HostCancelled => entry.host_cancelled += 1,
            }
            entry.last_abandoned_unix_ms = entry
                .last_abandoned_unix_ms
                .max(attempt.abandoned_unix_ms());
        }
        nodes.into_values().collect()
    }

    /// The node and start time of every started Attempt nobody settled: work of a writer that
    /// may have been lost. Its successor settles it as abandoned before new dispatch.
    pub fn orphaned_attempts(&self) -> Vec<(String, Option<u64>)> {
        self.attempts
            .values()
            .filter(|a| a.started && !a.released && a.settlement.is_none())
            .map(|a| (a.reservation.node.clone(), a.started_unix_ms))
            .collect()
    }

    /// The recovery allowance and chargeable count of `node` in the current graph.
    pub fn node_recovery(&self, node: &str) -> Option<af_attempt::task_budget::NodeRecovery> {
        self.budget.recovery(node)
    }

    /// Immutable observations of settled Attempts, including failures. These references do
    /// not grant output selection; a domain must verify its own typed facts and provenance.
    pub fn settled_artifacts(&self) -> BTreeMap<String, (String, Vec<String>)> {
        self.attempts
            .iter()
            .filter_map(|(id, attempt)| match &attempt.settlement {
                Some(TaskExecutionRecordV1::Settled {
                    raw_artifact_ids, ..
                }) => Some((
                    id.clone(),
                    (attempt.reservation.node.clone(), raw_artifact_ids.clone()),
                )),
                _ => None,
            })
            .collect()
    }

    fn verify_invocation(
        &self,
        cas: &Cas,
        task_id: &str,
        input: &TaskInvocationV1,
    ) -> Result<(), StoreError> {
        self.check_owned_open(&input.node)?;
        let resolved = self.resolve_node(&input.node)?;
        let node = &resolved.definition;
        let mut graph_inputs = input.inputs.clone();
        if let Some(warm) =
            graph_inputs.remove(af_contracts::task::development::DEVELOPMENT_WARM_PORT)
        {
            use af_contracts::task::development::DEVELOPMENT_WARM_PORT;
            if !node
                .contract
                .inputs
                .get(DEVELOPMENT_WARM_PORT)
                .is_some_and(|port| {
                    port.optional && port.artifact_type == af_contracts::contract::WARM_SET_V3
                })
                || warm.artifact_ids.len() != 1
                || warm.artifact_type != af_contracts::contract::WARM_SET_V3
            {
                return Err(conflict("Undeclared development Warm Set"));
            }
            let envelope = cas
                .get_artifact(&warm.artifact_ids[0])
                .map_err(|error| conflict(error.to_string()))?;
            if envelope.artifact_type != af_contracts::contract::WARM_SET_V3
                || envelope.producer
                    != (af_contracts::Producer::KernelOperation {
                        run_id: super::task_run_id(task_id)?,
                        node_id: Some(input.node.clone()),
                        operation_id: "worker-development-warm@1".into(),
                    })
            {
                return Err(conflict(
                    "Development Warm Set has no kernel selection authority",
                ));
            }
            let set: af_contracts::WarmSetV3 = serde_json::from_value(envelope.payload)
                .map_err(|error| conflict(error.to_string()))?;
            set.validate().map_err(conflict)?;
            if set.node != input.node
                || warm.snapshot_id
                    != input
                        .inputs
                        .get("source")
                        .and_then(|value| value.snapshot_id.clone())
                || envelope.subject_snapshot_id != warm.snapshot_id
            {
                return Err(conflict("Development Warm Set belongs to another node"));
            }
        }
        if node
            .contract
            .inputs
            .get(af_contracts::task::knowledge::KNOWLEDGE_PORT)
            .is_some_and(|p| p.artifact_type == af_contracts::task::knowledge::CONTEXT_TYPE)
        {
            let knowledge = graph_inputs
                .remove(af_contracts::task::knowledge::KNOWLEDGE_PORT)
                .ok_or_else(|| conflict("Declared knowledge selection is missing"))?;
            self.verify_knowledge(cas, task_id, input, node, &knowledge)?;
        }
        if let Some(expected) = resolved.expected_inputs {
            return if graph_inputs == expected {
                Ok(())
            } else {
                Err(conflict("Owned invocation changed its registered inputs"))
            };
        }
        let sources = node.inputs.clone();
        let mut expected = BTreeMap::new();
        for (name, source) in sources {
            let value = self
                .outputs
                .get(&source.node)
                .and_then(|(_, output)| output.outputs.get(&source.port));
            if let Some(value) = value {
                expected.insert(name, value.clone());
            } else if node
                .contract
                .inputs
                .get(&name)
                .is_some_and(|port| !port.optional)
            {
                return Err(conflict("Required Task input has no admitted producer"));
            }
        }
        // A judging Worker's Diff Subject has no graph producer: the kernel builds it for this
        // node from its source (ADR-0254). Admitted only on the port the node's contract
        // declares, as one artifact of the kernel's own operation for this node of this Task,
        // about the Snapshot the node's source names; the pipeline checks its content.
        if let Some(subject) = graph_inputs.remove(DIFF_SUBJECT_PORT) {
            verify_diff_subject(cas, task_id, input, node, expected.get("source"), &subject)?;
        }
        if graph_inputs != expected {
            return Err(conflict(
                "Invocation does not match the exact admitted graph inputs",
            ));
        }
        let mut ids: BTreeMap<_, _> = input
            .inputs
            .iter()
            .map(|(name, port)| (name.clone(), port.artifact_ids.clone()))
            .collect();
        for (index, condition) in node.conditions.iter().enumerate() {
            if let Some(value) = self
                .outputs
                .get(&condition.source.node)
                .and_then(|(_, output)| output.outputs.get(&condition.source.port))
            {
                ids.insert(condition_input(index), value.artifact_ids.clone());
            }
        }
        let read_outcome = |id: &str| {
            let value: ArtifactEnvelope =
                serde_json::from_value(cas.get_json(id).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            validate_envelope(&value)?;
            serde_json::from_value(
                value
                    .payload
                    .get("outcome")
                    .cloned()
                    .ok_or("Typed branch receipt has no outcome")?,
            )
            .map_err(|e| e.to_string())
        };
        let selected = self
            .graph
            .node_selected(&input.node, &ids, read_outcome)
            .map_err(conflict)?;
        if !selected {
            return Err(conflict(
                "Inactive Task branch cannot publish an invocation",
            ));
        }
        if matches!(node.operator, CompiledOperator::Select) {
            // Inactive arms are optional, the chosen arm is not. Persisting an invocation
            // before its chosen value exists would freeze absence and prevent recovery when
            // an upstream domain publication is subsequently repaired.
            self.graph
                .select_output(&input.node, &ids, read_outcome)
                .map_err(conflict)?;
        }
        Ok(())
    }

    fn provider_receipt(
        cas: &Cas,
        input: &TaskInvocationV1,
        bindings: &BTreeSet<String>,
    ) -> Result<task::provider::TaskProviderAdmission, StoreError> {
        let plan: ExecutionPlan = payload(cas, &input.plan_id, task::EXECUTION_PLAN_V6)?;
        task::provider::TaskProviderAdmission::from_plan(&plan, &input.plan_id, bindings)
            .map_err(conflict)
    }

    fn verify_output(
        &self,
        cas: &Cas,
        receipt: &TaskOutputV1,
    ) -> Result<TaskInvocationV1, StoreError> {
        let input = invocation(cas, &receipt.invocation_id)?;
        if self.invocations.get(&input.node).map(|(id, _)| id) != Some(&receipt.invocation_id) {
            return Err(conflict("Output has no admitted invocation"));
        }
        let resolved = self.resolve_node(&input.node)?;
        let node = &resolved.definition;
        if matches!(node.operator, CompiledOperator::RootInputs)
            && receipt.outputs != self.graph.inputs
        {
            return Err(conflict(
                "Root input receipt changed the Task's normalized inputs",
            ));
        }
        if matches!(node.operator, CompiledOperator::Select) {
            let values = input
                .inputs
                .iter()
                .map(|(port, value)| (port.clone(), value.artifact_ids.clone()))
                .collect();
            let selected = self
                .graph
                .select_output(&input.node, &values, |id| {
                    let value = envelope(cas, id, &input.inputs["condition"].artifact_type)
                        .map_err(|e| e.to_string())?;
                    serde_json::from_value(
                        value
                            .payload
                            .get("outcome")
                            .cloned()
                            .ok_or("Typed branch receipt has no outcome")?,
                    )
                    .map_err(|e| e.to_string())
                })
                .map_err(conflict)?;
            let actual: BTreeMap<_, _> = receipt
                .outputs
                .iter()
                .map(|(port, value)| (port.clone(), value.artifact_ids.clone()))
                .collect();
            if actual != selected {
                return Err(conflict(
                    "Select output differs from its admitted condition and arm",
                ));
            }
        }
        for (name, contract) in &node.contract.outputs {
            match receipt.outputs.get(name) {
                None if contract.optional => (),
                None => return Err(conflict(format!("Task output lacks {name}"))),
                Some(value) => {
                    if value.artifact_type != contract.artifact_type
                        || value.cardinality != contract.cardinality
                    {
                        return Err(conflict("Task output changed its port contract"));
                    }
                    match &contract.affinity {
                        af_contracts::task::pipeline::PortAffinityV1::SameAs { input: source } => {
                            if input.inputs.get(source).map(|i| &i.snapshot_id)
                                != Some(&value.snapshot_id)
                            {
                                return Err(conflict(
                                    "Task output changed its input Snapshot affinity",
                                ));
                            }
                        }
                        af_contracts::task::pipeline::PortAffinityV1::DerivedFrom {
                            input: source,
                        } => {
                            let prior = input
                                .inputs
                                .get(source)
                                .and_then(|i| i.snapshot_id.as_ref());
                            if value.snapshot_id.is_none()
                                || prior.is_none()
                                || value.snapshot_id.as_ref() == prior
                            {
                                return Err(conflict(
                                    "Derived Task output did not produce a distinct Snapshot",
                                ));
                            }
                        }
                        _ => (),
                    }
                }
            }
        }
        if receipt
            .outputs
            .keys()
            .any(|port| !node.contract.outputs.contains_key(port))
        {
            return Err(conflict("Task output has an undeclared port"));
        }
        if let CompiledOperator::ProviderAdmission { bindings } = &node.operator {
            let result = &receipt.outputs["result"];
            let id = result
                .artifact_ids
                .first()
                .ok_or_else(|| conflict("Provider admission result is missing"))?;
            let recorded = envelope(cas, id, task::provider::TASK_PROVIDER_ADMISSION_V6)?;
            let expected = Self::provider_receipt(cas, &input, bindings)?;
            let af_contracts::Producer::Attempt {
                attempt_id,
                node_id,
                ..
            } = &recorded.producer
            else {
                return Err(conflict("Provider receipt lacks its probe Attempt"));
            };
            let attempt = self
                .attempts
                .get(attempt_id)
                .filter(|attempt| {
                    attempt.reservation.node == input.node && attempt.plan_id == input.plan_id
                })
                .ok_or_else(|| conflict("Provider receipt names another probe Attempt"))?;
            let context = attempt
                .context_id
                .as_ref()
                .ok_or_else(|| conflict("Provider receipt lacks its probe context"))?;
            if node_id != &input.node
                || recorded.input_artifacts
                    != [
                        context.clone(),
                        input.plan_id.clone(),
                        expected.invocation_policy_id.clone(),
                    ]
                || result.snapshot_id.is_some()
                || recorded.subject_snapshot_id.is_some()
                || recorded.payload != serde_json::to_value(expected)?
            {
                return Err(conflict("Provider receipt changed its exact capability"));
            }
        }
        Ok(input)
    }
}

impl TaskProjection {
    fn check_prepared_capability(
        &self,
        lease: &TaskLease,
        attempt: &PreparedTaskAttempt,
    ) -> Result<(), StoreError> {
        let recorded = self
            .execution
            .as_ref()
            .and_then(|e| e.attempts.get(&attempt.id))
            .ok_or_else(|| conflict("Unknown prepared Task Attempt"))?;
        if attempt.task_id != lease.task_id
            || attempt.writer_epoch != lease.epoch
            || recorded.prepared_epoch != lease.epoch
            || recorded.context_id.as_deref() != Some(attempt.context_id.as_str())
            || recorded.reservation != attempt.reservation
            || recorded.reservation.node != attempt.node
            || self.plan_id.as_ref() != Some(&recorded.plan_id)
        {
            return Err(conflict(
                "Prepared Task capability differs from admitted context or authority",
            ));
        }
        Ok(())
    }

    pub(super) fn apply_execution(
        &mut self,
        cas: &Cas,
        record_id: &str,
        time: u64,
    ) -> Result<(), StoreError> {
        let record = read_execution_record(cas, record_id)?.record;
        let dispatching = matches!(
            record,
            TaskExecutionRecordV1::Invocation { .. }
                | TaskExecutionRecordV1::Reserved { .. }
                | TaskExecutionRecordV1::ContextBound { .. }
                | TaskExecutionRecordV1::Started { .. }
                | TaskExecutionRecordV1::Published { .. }
        );
        if dispatching {
            if !self.admitted || self.phase != (TaskPhaseV1::Running {}) {
                return Err(conflict("Task execution is not admitted and running"));
            }
            self.check_approval(cas, time)?;
        }
        if owned::is_owned_record(&record) {
            if !self.admitted || self.phase != (TaskPhaseV1::Running {}) {
                return Err(conflict(
                    "Owned Task recording requires admitted running execution",
                ));
            }
            self.check_plan_decision(cas, time)?;
        }
        if experiment::is_experiment_record(&record) {
            match record {
                TaskExecutionRecordV1::ExperimentPrepared { .. } => {
                    if !self.admitted || self.phase != (TaskPhaseV1::Running {}) {
                        return Err(conflict(
                            "Experiment preparation requires admitted running execution",
                        ));
                    }
                    self.check_plan_decision(cas, time)?;
                }
                TaskExecutionRecordV1::ExperimentPlanDecided { .. }
                | TaskExecutionRecordV1::ExperimentChildrenRegistered { .. } => {
                    if !self.admitted
                        || self.phase
                            != (TaskPhaseV1::Waiting {
                                reason: TaskWaitingReasonV1::NeedsPlanReview,
                            })
                    {
                        return Err(conflict(
                            "Experiment decision requires its preparation pause",
                        ));
                    }
                }
                _ => unreachable!(),
            }
        }
        if self.execution.is_none() {
            self.execution = Some(TaskExecutionProjection::new(cas, self)?);
        }
        let execution = self.execution.as_mut().expect("execution initialized");
        match &record {
            TaskExecutionRecordV1::ExperimentPrepared { .. }
            | TaskExecutionRecordV1::ExperimentPlanDecided { .. }
            | TaskExecutionRecordV1::ExperimentChildrenRegistered { .. } => {
                let revision_id = self.revision_id.clone();
                let outer_plan_id = self
                    .plan_id
                    .clone()
                    .ok_or_else(|| conflict("Task has no plan"))?;
                execution.apply_experiment(cas, &revision_id, &outer_plan_id, &record, time)?;
                match record {
                    TaskExecutionRecordV1::ExperimentPrepared { .. } => {
                        self.phase = TaskPhaseV1::Waiting {
                            reason: TaskWaitingReasonV1::NeedsPlanReview,
                        };
                    }
                    TaskExecutionRecordV1::ExperimentChildrenRegistered { .. } => {
                        self.phase = TaskPhaseV1::Running {};
                    }
                    TaskExecutionRecordV1::ExperimentPlanDecided { prepared_id, .. } => {
                        let rejected = execution
                            .experiments
                            .get(&prepared_id)
                            .and_then(|experiment| experiment.decision.as_ref())
                            .is_some_and(|(_, decision)| {
                                decision.decision
                                    == task::optimization_experiment::ExperimentDecisionKindV1::Rejected
                            });
                        if rejected {
                            self.phase = TaskPhaseV1::Waiting {
                                reason: TaskWaitingReasonV1::NeedsHuman,
                            };
                        }
                    }
                    _ => {}
                }
            }
            TaskExecutionRecordV1::OwnedChildrenRegistered { .. }
            | TaskExecutionRecordV1::OwnedChildPublished { .. }
            | TaskExecutionRecordV1::OwnedChildrenCompleted { .. } => {
                execution.apply_owned(cas, &self.task_id, &record)?;
            }
            TaskExecutionRecordV1::UsageObserved {
                attempt_id,
                charged_tokens,
                raw_artifact_ids,
                ..
            } => {
                let attempt = execution
                    .attempts
                    .get(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?;
                if !attempt.started || attempt.released {
                    return Err(conflict("Usage observation requires started Task work"));
                }
                usage_observation::validate(
                    cas,
                    &self.task_id,
                    attempt_id,
                    attempt,
                    *charged_tokens,
                    raw_artifact_ids,
                    usage_observation::ObservedCharge::Observation,
                )?;
                execution
                    .budget
                    .observe_charge_exact(&attempt.reservation.id, *charged_tokens)
                    .map_err(conflict)?;
                let id = AttemptId(attempt_id.clone());
                let charged = execution
                    .ledger
                    .attempt(&id)
                    .map_or(0, |a| a.charged)
                    .max(*charged_tokens);
                execution
                    .ledger
                    .charge_exact(&id, charged)
                    .map_err(conflict)?;
                execution
                    .attempts
                    .get_mut(attempt_id)
                    .expect("known Attempt")
                    .usage_observed = true;
            }
            TaskExecutionRecordV1::Invocation { invocation_id } => {
                let input = invocation(cas, invocation_id)?;
                if self.plan_id.as_ref() != Some(&input.plan_id) {
                    return Err(conflict("Task invocation belongs to another plan"));
                }
                if execution.invocations.contains_key(&input.node) {
                    return Err(conflict("Task invocation is duplicated"));
                }
                execution.verify_invocation(cas, &self.task_id, &input)?;
                execution.verify_owned_invocation_id(&input.node, invocation_id)?;
                execution
                    .invocations
                    .insert(input.node.clone(), (invocation_id.clone(), input));
            }
            TaskExecutionRecordV1::Reserved {
                invocation_id,
                attempt_id,
                reservation_id,
                reserved_tokens,
                deadline_unix_ms,
                feedback_ids,
            } => {
                let input = invocation(cas, invocation_id)?;
                execution.check_owned_open(&input.node)?;
                if execution.invocations.get(&input.node).map(|(id, _)| id) != Some(invocation_id)
                    || execution.outputs.contains_key(&input.node)
                    || execution.reusable_output(&input.node).is_some()
                {
                    return Err(conflict("Task Attempt has no pending invocation"));
                }
                if execution.attempts.values().any(|a| {
                    &a.invocation_id == invocation_id && !a.released && a.settlement.is_none()
                }) {
                    return Err(conflict("Task invocation already has a live Attempt"));
                }
                let expected_feedback: Vec<_> = execution
                    .attempts
                    .values()
                    .filter(|a| &a.invocation_id == invocation_id)
                    .filter_map(|a| match &a.settlement {
                        Some(TaskExecutionRecordV1::Settled {
                            result:
                                TaskAttemptResultV1::Failed {
                                    feedback_id: Some(id),
                                    ..
                                },
                            ..
                        }) => Some(id.clone()),
                        _ => None,
                    })
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                if feedback_ids != &expected_feedback {
                    return Err(conflict(
                        "Retry input does not match admitted Task feedback",
                    ));
                }
                let reservation = execution
                    .budget
                    .prepare(&input.node, time)
                    .map_err(conflict)?;
                if reservation.id != *reservation_id
                    || reservation.tokens != *reserved_tokens
                    || reservation.deadline_unix_ms != *deadline_unix_ms
                {
                    return Err(conflict("Task reservation differs from shared accounting"));
                }
                let attempt = execution.ledger.dispatch(&input.node);
                if attempt.0 != *attempt_id {
                    return Err(conflict(
                        "Task Attempt identity differs from its durable namespace",
                    ));
                }
                execution.attempts.insert(
                    attempt_id.clone(),
                    RecordedAttempt {
                        invocation_id: invocation_id.clone(),
                        plan_id: input.plan_id.clone(),
                        reservation,
                        prepared_epoch: self.epoch,
                        context_id: None,
                        feedback_ids: feedback_ids.clone(),
                        started: false,
                        started_unix_ms: None,
                        settled_unix_ms: None,
                        released: false,
                        settlement: None,
                        usage_observed: false,
                        capped_reask: false,
                        abandoned: None,
                        abandoned_unix_ms: None,
                    },
                );
            }
            TaskExecutionRecordV1::ContextBound {
                attempt_id,
                context_id,
            } => {
                let node = &execution
                    .attempts
                    .get(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?
                    .reservation
                    .node;
                execution.check_owned_open(node)?;
                if let CompiledOperator::ProviderAdmission { bindings } =
                    &execution.resolve_node(node)?.definition.operator
                {
                    let (invocation_id, _) = execution
                        .invocations
                        .get(node)
                        .ok_or_else(|| conflict("Provider context lacks its invocation"))?;
                    let input = invocation(cas, invocation_id)?;
                    let expected =
                        TaskExecutionProjection::provider_receipt(cas, &input, bindings)?;
                    let recorded =
                        envelope(cas, context_id, task::provider::TASK_PROVIDER_CONTEXT_V4)?;
                    let rendered_id =
                        crate::canonical::blob_content_id(task::provider::PROBE_INPUT);
                    cas.verify(&rendered_id)
                        .map_err(|error| artifact_read_error(&rendered_id, error))?;
                    if recorded.input_artifacts != [input.plan_id.clone(), rendered_id.clone()]
                        || recorded.subject_snapshot_id.is_some()
                        || recorded.producer
                            != (af_contracts::Producer::KernelOperation {
                                run_id: task_run_id(&self.task_id)?,
                                node_id: Some(node.clone()),
                                operation_id: "task-builtin@1".into(),
                            })
                        || recorded.payload != expected.context_payload(&input, &rendered_id)
                    {
                        return Err(conflict(
                            "Provider context changed its admitted capability or input",
                        ));
                    }
                }
                let attempt = execution
                    .attempts
                    .get_mut(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?;
                if attempt.started
                    || attempt.released
                    || attempt.settlement.is_some()
                    || attempt.prepared_epoch != self.epoch
                    || attempt.context_id.is_some()
                    || self.plan_id.as_ref() != Some(&attempt.plan_id)
                {
                    return Err(conflict("Task context cannot bind this reservation"));
                }
                attempt.context_id = Some(context_id.clone());
            }
            TaskExecutionRecordV1::Started { attempt_id } => {
                let node = &execution
                    .attempts
                    .get(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?
                    .reservation
                    .node;
                execution.check_owned_open(node)?;
                let attempt = execution
                    .attempts
                    .get_mut(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?;
                if attempt.context_id.is_none()
                    || attempt.started
                    || attempt.released
                    || attempt.settlement.is_some()
                    || attempt.prepared_epoch != self.epoch
                {
                    return Err(conflict(
                        "Task Attempt cannot start under this writer epoch",
                    ));
                }
                execution
                    .budget
                    .begin(&attempt.reservation.id, time)
                    .map_err(conflict)?;
                attempt.started = true;
                attempt.started_unix_ms = Some(time);
            }
            TaskExecutionRecordV1::Released { attempt_id, .. } => {
                let attempt = execution
                    .attempts
                    .get_mut(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?;
                execution
                    .budget
                    .release(&attempt.reservation.id)
                    .map_err(conflict)?;
                execution.ledger.fence(&attempt.reservation.node);
                attempt.released = true;
            }
            TaskExecutionRecordV1::Settled {
                attempt_id,
                charged_tokens,
                result,
                raw_artifact_ids,
                usage_id,
                unknown_usage,
            } => {
                let attempt = execution
                    .attempts
                    .get(attempt_id)
                    .ok_or_else(|| conflict("Unknown Task Attempt"))?
                    .clone();
                if !attempt.started || attempt.released || attempt.settlement.is_some() {
                    return Err(conflict("Task settlement has no unsettled started Attempt"));
                }
                // Unknown usage means nothing was reported: an Attempt with any usage
                // observation, one that reported 0 tokens included, has known usage (ADR-0143).
                if unknown_usage.is_some() && attempt.usage_observed {
                    return Err(conflict(
                        "A Task Attempt with observed usage cannot settle as unknown",
                    ));
                }
                usage_observation::validate(
                    cas,
                    &self.task_id,
                    attempt_id,
                    &attempt,
                    *charged_tokens,
                    raw_artifact_ids,
                    if matches!(result, TaskAttemptResultV1::Abandoned { .. }) {
                        usage_observation::ObservedCharge::Abandoned
                    } else {
                        usage_observation::ObservedCharge::Settlement {
                            unknown_usage: unknown_usage.is_some(),
                        }
                    },
                )?;
                if let TaskAttemptResultV1::Succeeded { output_id } = result {
                    let out = output(cas, output_id)?;
                    verify_attempt_producer(
                        cas,
                        &self.task_id,
                        &attempt.reservation.node,
                        attempt_id,
                        output_id,
                        &out,
                    )?;
                    if out.invocation_id != attempt.invocation_id {
                        return Err(conflict(
                            "Task Attempt returned another invocation's output",
                        ));
                    }
                    execution.verify_output(cas, &out)?;
                }
                // An abandoned Attempt is charged what it was observed to use, never its
                // reservation (ADR-0209), and `settle_exact` refuses a charge below an
                // observation. Below its reservation it must say how it knows: a usage report,
                // or the unknown-usage marker of an Attempt that reported nothing (ADR-0143).
                if matches!(result, TaskAttemptResultV1::Abandoned { .. })
                    && unknown_usage.is_none()
                    && usage_id.is_none()
                    && !attempt.capped_reask
                    && !attempt.usage_observed
                    && *charged_tokens < u128::from(attempt.reservation.tokens)
                {
                    return Err(conflict(
                        "Abandoned Task work below its reservation needs a usage report or the \
                         unknown-usage marker",
                    ));
                }
                // Preserve the original terminal receipt for exact replay. The common
                // accounting projection also retains every earlier cumulative usage floor.
                let charge = execution
                    .ledger
                    .attempt(&AttemptId(attempt_id.clone()))
                    .map_or(0, |a| a.charged)
                    .max(*charged_tokens);
                execution
                    .budget
                    .settle_exact(&attempt.reservation.id, charge)
                    .map_err(conflict)?;
                execution
                    .ledger
                    .charge_exact(&AttemptId(attempt_id.clone()), charge)
                    .map_err(conflict)?;
                // Abandoned work is no answer of its Attempt: it leaves the Attempt limits and
                // counts against the node's recovery allowance instead (ADR-0209).
                let abandoned =
                    matches!(result, TaskAttemptResultV1::Abandoned { .. }).then(|| {
                        if attempt.prepared_epoch == self.epoch {
                            TaskAbandonCause::HostCancelled
                        } else {
                            TaskAbandonCause::WriterLost
                        }
                    });
                if abandoned.is_some() {
                    execution
                        .budget
                        .recover(&attempt.reservation.id)
                        .map_err(conflict)?;
                }
                if !matches!(result, TaskAttemptResultV1::Succeeded { .. })
                    || attempt.prepared_epoch != self.epoch
                {
                    execution.ledger.fence(&attempt.reservation.node);
                } else if execution
                    .ledger
                    .admit_exact(&ExactReceipt {
                        attempt: AttemptId(attempt_id.clone()),
                        cost: charge,
                    })
                    .map_err(conflict)?
                    != Selection::Selected
                {
                    return Err(conflict("Task settlement was quarantined"));
                }
                let recorded = execution
                    .attempts
                    .get_mut(attempt_id)
                    .expect("known Attempt");
                recorded.settlement = Some(record.clone());
                recorded.settled_unix_ms = Some(time);
                recorded.abandoned = abandoned;
                recorded.abandoned_unix_ms = abandoned.map(|cause| match cause {
                    TaskAbandonCause::HostCancelled => time,
                    TaskAbandonCause::WriterLost => self.previous_writer.0,
                });
            }
            TaskExecutionRecordV1::Published {
                output_id,
                attempt_id,
            } => {
                let out = output(cas, output_id)?;
                let input = execution.verify_output(cas, &out)?;
                if execution.resolve_node(&input.node)?.owned.is_some()
                    || execution.graph.owned_children.contains_key(&input.node)
                {
                    return Err(conflict(
                        "Owned child publication requires its registered ownership record",
                    ));
                }
                if execution.outputs.contains_key(&input.node) {
                    return Err(conflict("Task output has already been published"));
                }
                if let Some(id) = attempt_id {
                    let attempt = execution
                        .attempts
                        .get(id)
                        .ok_or_else(|| conflict("Unknown output Attempt"))?;
                    let Some(TaskExecutionRecordV1::Settled {
                        result:
                            TaskAttemptResultV1::Succeeded {
                                output_id: selected,
                            },
                        ..
                    }) = &attempt.settlement
                    else {
                        return Err(conflict("Task output has no successful settlement"));
                    };
                    if selected != output_id
                        || execution
                            .ledger
                            .attempt(&AttemptId(id.clone()))
                            .is_none_or(|a| a.state != af_attempt::AttemptState::Selected)
                    {
                        return Err(conflict("Task output is stale or fenced"));
                    }
                } else if execution.resolve_node(&input.node)?.allowance.is_some() {
                    return Err(conflict(
                        "A paid Task node needs a settled selected Attempt",
                    ));
                }
                execution
                    .outputs
                    .insert(input.node, (output_id.clone(), out));
            }
        }
        Ok(())
    }
}

/// The `af/TaskAttemptWallEnd@1` a lost writer kept for one of its Attempts (ADR-0257): it
/// must be that Attempt's own record, produced by it, naming its Task, node and Attempt.
fn recorded_wall_end(
    cas: &Cas,
    task_id: &str,
    attempt_id: &str,
    attempt: &RecordedAttempt,
    wall_end_id: &str,
) -> Result<af_contracts::task::attempt_wall::TaskAttemptWallEndV1, StoreError> {
    use af_contracts::task::attempt_wall::{TASK_ATTEMPT_WALL_END_V1, TaskAttemptWallEndV1};
    let envelope = cas
        .get_optional_artifact(wall_end_id)
        .map_err(|error| artifact_read_error(wall_end_id, error))?
        .ok_or_else(|| conflict("A recorded Attempt wall end is not in the CAS"))?;
    let producer = af_contracts::Producer::Attempt {
        run_id: task_run_id(task_id)?,
        node_id: attempt.reservation.node.clone(),
        attempt_id: attempt_id.into(),
    };
    if envelope.artifact_type != TASK_ATTEMPT_WALL_END_V1 || envelope.producer != producer {
        return Err(conflict(
            "A recorded Attempt wall end is not that Attempt's own record",
        ));
    }
    let end: TaskAttemptWallEndV1 = serde_json::from_value(envelope.payload)?;
    end.validate().map_err(conflict)?;
    if end.task_id != task_id
        || end.attempt_id != attempt_id
        || end.node != attempt.reservation.node
    {
        return Err(conflict(
            "A recorded Attempt wall end names another Task, node or Attempt",
        ));
    }
    Ok(end)
}

impl EventStore {
    /// Recover a previous writer's pending work before new dispatch. Started work is settled
    /// as abandoned by a lost writer and retains its observed usage and any committed certified
    /// repair charge. The Writer records unknown usage when no counters were reported. If it kept
    /// the wall end of an Attempt its wall
    /// ended: that one settles failed at its wall with the wall end and its partial tree
    /// (ADR-0257). Only a durable prepare with no start record may release its credit.
    pub fn recover_task_attempts(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
    ) -> Result<(), StoreError> {
        self.recover_task_attempts_at(cas, lease, now()?)
    }

    pub(super) fn recover_task_attempts_at(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        time: u64,
    ) -> Result<(), StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        state.check_lease(&TaskTransitionV1 {
            writer: lease.writer.clone(),
            epoch: lease.epoch,
            now_unix_ms: time,
            change: TaskChangeV1::Resumed {},
        })?;
        let (last_seen, expiry) = state.previous_writer_unix_ms();
        let Some(execution) = state.execution else {
            return Ok(());
        };
        if execution
            .attempts
            .values()
            .any(|a| !a.released && a.settlement.is_none() && a.prepared_epoch == lease.epoch)
        {
            return Err(conflict("Current writer still owns a pending Task Attempt"));
        }
        let walls = self.task_attempt_wall(&task_run_id(&lease.task_id)?)?;
        for (id, attempt) in execution
            .attempts
            .iter()
            .filter(|(_, a)| !a.released && a.settlement.is_none())
        {
            if attempt.prepared_epoch == lease.epoch {
                return Err(conflict("Current writer still owns this Task Attempt"));
            }
            let record = if attempt.started {
                let observation =
                    self.task_attempt_usage_observation(&task_run_id(&lease.task_id)?, id)?;
                // Usage was reported when the lost writer retained counters, an observation
                // with counters or a recorded usage observation, even one of 0 tokens.
                // Otherwise usage is unknown. A committed repair charge remains in its own
                // event and does not supply a usage observation.
                let reported = walls
                    .iter()
                    .any(|w| &w.attempt_id == id && w.usage.is_some())
                    || attempt.usage_observed
                    || observation
                        .as_ref()
                        .is_some_and(|o| o.reported_usage.is_some());
                let ledger_charge = if attempt.usage_observed && !attempt.capped_reask {
                    execution
                        .ledger
                        .attempt(&AttemptId(id.clone()))
                        .map_or(0, |a| a.charged)
                } else {
                    0
                };
                let observed = walls
                    .iter()
                    .filter(|w| &w.attempt_id == id)
                    .filter_map(|w| w.usage.as_ref().map(|u| u.chargeable_tokens.get()))
                    .max()
                    .unwrap_or(0)
                    .max(ledger_charge);
                // The lost writer's last record and its lease's expiry, against the time its
                // successor observed the loss (ADR-0209).
                let diagnostic_id = cas
                    .put_json(&json!({
                        "schema": "af.task-diagnostic/1",
                        "reason": "previous Task writer disappeared",
                        "cause": TaskAbandonCause::WriterLost.as_str(),
                        "attempt_id": id,
                        "lost_writer_epoch": attempt.prepared_epoch,
                        "last_recorded_unix_ms": last_seen,
                        "lease_expiry_unix_ms": expiry,
                        "observed_unix_ms": time,
                    }))
                    .map_err(|e| StoreError::Artifact(e.to_string()))?;
                let usage_id = walls
                    .iter()
                    .find(|wall| &wall.attempt_id == id)
                    .and_then(|wall| wall.usage.as_ref())
                    .map(|usage| {
                        cas.put_artifact(
                            af_contracts::task::usage::TASK_TOKEN_USAGE_V3,
                            af_contracts::Producer::Attempt {
                                run_id: task_run_id(&lease.task_id)?,
                                node_id: attempt.reservation.node.clone(),
                                attempt_id: id.clone(),
                            },
                            attempt.context_id.iter().cloned().collect(),
                            None,
                            serde_json::to_value(usage)?,
                        )
                        .map(|(id, _)| id)
                        .map_err(|error| StoreError::Artifact(error.to_string()))
                    })
                    .transpose()?;
                // An Attempt its wall ended keeps its wall end before settlement; its successor
                // settles it failed at its wall, as its writer would have, with the wall end and
                // the partial tree it names, and spends no recovery allowance (ADR-0257).
                let wall_end = self
                    .task_attempt_wall_end(&task_run_id(&lease.task_id)?, id)?
                    .map(|wall_end_id| {
                        recorded_wall_end(cas, &lease.task_id, id, attempt, &wall_end_id)
                            .map(|end| (wall_end_id, end))
                    })
                    .transpose()?;
                let incomplete_floor = observation
                    .as_ref()
                    .is_some_and(|o| !o.charge_complete && o.reported_usage.is_some())
                    && !attempt.capped_reask;
                let raw_artifact_ids = observation
                    .map(|observation| {
                        usage_observation::capture_task_usage_observation(
                            cas,
                            af_contracts::Producer::Attempt {
                                run_id: task_run_id(&lease.task_id)?,
                                node_id: attempt.reservation.node.clone(),
                                attempt_id: id.clone(),
                            },
                            attempt
                                .context_id
                                .as_deref()
                                .ok_or_else(|| conflict("Started Task has no context"))?,
                            &observation,
                        )
                    })
                    .transpose()?
                    .into_iter()
                    .collect::<Vec<_>>();
                let unknown_usage = (!reported).then_some(task::usage::TaskUnknownUsageV1 {
                    cause: task::usage::TaskUnknownUsageCauseV1::LeaseExpired,
                });
                match wall_end {
                    Some((wall_end_id, end)) => {
                        let diagnostic_id = cas
                            .put_json(&json!({
                                "schema": "af.task-diagnostic/1",
                                "error": format!(
                                    "Attempt {id} of {} reached its Attempt wall of {} ms after \
                                     {} ms; its writer was lost before it settled the Attempt",
                                    end.node, end.wall_ms, end.elapsed_ms
                                ),
                                "cause": "attempt_wall",
                            }))
                            .map_err(|e| StoreError::Artifact(e.to_string()))?;
                        // Charged as every failed Attempt is: what was reported, and the
                        // reservation its incomplete counters keep (ADR-0143).
                        let floor = if incomplete_floor {
                            u128::from(attempt.reservation.tokens)
                        } else {
                            0
                        };
                        TaskExecutionRecordV1::Settled {
                            attempt_id: id.clone(),
                            charged_tokens: if reported { observed.max(floor) } else { 0 },
                            result: TaskAttemptResultV1::Failed {
                                diagnostic_id,
                                feedback_id: None,
                            },
                            raw_artifact_ids: end
                                .partial_candidate_id
                                .into_iter()
                                .chain([wall_end_id])
                                .chain(raw_artifact_ids)
                                .collect(),
                            usage_id,
                            unknown_usage,
                        }
                    }
                    None => TaskExecutionRecordV1::Settled {
                        attempt_id: id.clone(),
                        // What the Provider reported before the loss, never the reservation;
                        // the reservation is released by the settlement (ADR-0209).
                        charged_tokens: if reported { observed } else { 0 },
                        result: TaskAttemptResultV1::Abandoned { diagnostic_id },
                        raw_artifact_ids,
                        usage_id,
                        unknown_usage,
                    },
                }
            } else {
                TaskExecutionRecordV1::Released {
                    attempt_id: id.clone(),
                    reason: "Recovered before durable dispatch".into(),
                }
            };
            self.task_execution_record(cas, lease, record, time)?;
        }
        Ok(())
    }

    /// Record a trusted cumulative usage floor, even after approval or Attempt authority ends.
    /// The current Store writer must retain receipt identities; the observation grants no
    /// execution authority and settlement cannot refund already recorded usage.
    pub fn observe_task_usage(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        observation: TaskExecutionRecordV1,
    ) -> Result<(), StoreError> {
        if !matches!(observation, TaskExecutionRecordV1::UsageObserved { .. }) {
            return Err(conflict("Expected a Task usage observation"));
        }
        self.task_execution_record(cas, lease, observation, now()?)?;
        Ok(())
    }

    fn task_execution_record(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        record: TaskExecutionRecordV1,
        time: u64,
    ) -> Result<RunEvent, StoreError> {
        self.task_execution_record_inner(cas, lease, record, time, None, None, None)
    }

    fn task_execution_record_from_state(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        record: TaskExecutionRecordV1,
        time: u64,
        state: TaskProjection,
        review_prefix: Option<(String, u64)>,
    ) -> Result<RunEvent, StoreError> {
        self.task_execution_record_from_state_with_deadline(
            cas,
            lease,
            record,
            time,
            state,
            review_prefix,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn task_execution_record_from_state_with_deadline(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        record: TaskExecutionRecordV1,
        time: u64,
        state: TaskProjection,
        review_prefix: Option<(String, u64)>,
        valid_until_bound: Option<u64>,
    ) -> Result<RunEvent, StoreError> {
        let prefix = Some((state.next_sequence, review_prefix));
        self.task_execution_record_inner(
            cas,
            lease,
            record,
            time,
            prefix,
            Some(state),
            valid_until_bound,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn task_execution_record_inner(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        record: TaskExecutionRecordV1,
        time: u64,
        prefix: Option<(u64, Option<(String, u64)>)>,
        checked: Option<TaskProjection>,
        valid_until_bound: Option<u64>,
    ) -> Result<RunEvent, StoreError> {
        let (kind, payload) = encoding::encode_record(&record)?;
        let (id, _) = cas
            .put_artifact(
                kind,
                af_contracts::Producer::KernelOperation {
                    run_id: task_run_id(&lease.task_id)?,
                    node_id: None,
                    operation_id: "task-execution@1".into(),
                },
                record
                    .artifact_refs()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                None,
                payload,
            )
            .map_err(|e| StoreError::Artifact(e.to_string()))?;
        let state = match checked {
            Some(state) => Some(state),
            None => self.task_projection(cas, lease.task_id())?,
        };
        self.append_task_transition_from_state_with_deadline(
            cas,
            &lease.task_id,
            TaskTransitionV1 {
                writer: lease.writer.clone(),
                epoch: lease.epoch,
                now_unix_ms: time,
                change: TaskChangeV1::ExecutionRecorded { record_id: id },
            },
            prefix,
            state,
            valid_until_bound,
        )
    }

    pub fn record_task_invocation(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        invocation_id: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<(), StoreError> {
        let (state, _) = self.checked_task_dispatch(cas, lease, authority)?;
        let input = invocation(cas, invocation_id)?;
        if let Some((old, _)) = state
            .execution
            .as_ref()
            .and_then(|e| e.invocations.get(&input.node))
        {
            return if old == invocation_id {
                Ok(())
            } else {
                Err(conflict("Invocation replay changed its inputs"))
            };
        }
        self.task_execution_record_from_state(
            cas,
            lease,
            TaskExecutionRecordV1::Invocation {
                invocation_id: invocation_id.into(),
            },
            now()?,
            state,
            None,
        )?;
        Ok(())
    }

    /// Reserve before rendering, so exact context can include the real Attempt authority.
    /// This does not start work or consume an Attempt; the reservation can still be released.
    pub fn reserve_task_attempt(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        node: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<ReservedTaskAttempt, StoreError> {
        let (state, plan) = self.checked_task_dispatch(cas, lease, authority)?;
        let mut execution = state
            .execution
            .clone()
            .ok_or_else(|| conflict("Task has no recorded invocation"))?;
        execution.check_owned_open(node)?;
        let callback = execution.validate_retry(cas, &state.revision, &plan, node, authority)?;
        let (invocation_id, input) = execution
            .invocations
            .get(node)
            .ok_or_else(|| conflict("Unknown Task invocation"))?;
        let local_now = now()?;
        let time = state.lease_time(&lease.writer, lease.epoch, local_now);
        let reservation = execution.budget.prepare(node, time).map_err(conflict)?;
        let clock_floor_ms = time.saturating_sub(local_now);
        let host_deadline_unix_ms = reservation.deadline_unix_ms.saturating_sub(clock_floor_ms);
        let attempt = execution.ledger.dispatch(node);
        let reserved = ReservedTaskAttempt {
            task_id: lease.task_id.clone(),
            invocation_id: invocation_id.clone(),
            plan_id: input.plan_id.clone(),
            writer_epoch: lease.epoch,
            id: attempt.0,
            node: node.into(),
            reservation,
            host_deadline_unix_ms,
            feedback_ids: execution.retry_feedback(node),
        };
        let fresh = if callback {
            // Retry policy is a domain callback, so its historical evidence must be checked again.
            self.task_projection(cas, lease.task_id())?
                .ok_or_else(|| conflict("Unknown Task"))?
        } else {
            state
        };
        self.task_execution_record_from_state(
            cas,
            lease,
            TaskExecutionRecordV1::Reserved {
                invocation_id: reserved.invocation_id.clone(),
                attempt_id: reserved.id.clone(),
                reservation_id: reserved.reservation.id.clone(),
                reserved_tokens: reserved.reservation.tokens,
                deadline_unix_ms: reserved.reservation.deadline_unix_ms,
                feedback_ids: reserved.feedback_ids.clone(),
            },
            time,
            fresh,
            None,
        )?;
        Ok(reserved)
    }

    /// Bind only the context admitted for this exact live reservation. A second binding is
    /// rejected, including under the same writer; recovery releases unstarted reservations.
    pub fn bind_task_attempt_context(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        attempt: &ReservedTaskAttempt,
        context_id: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<PreparedTaskAttempt, StoreError> {
        let (state, plan) = self.checked_task_dispatch(cas, lease, authority)?;
        let execution = state
            .execution
            .as_ref()
            .ok_or_else(|| conflict("Task has no execution"))?;
        execution.check_owned_open(&attempt.node)?;
        let recorded = execution.check_reservation(lease, attempt)?;
        if recorded.context_id.is_some() {
            return Err(conflict("Task reservation already has a bound context"));
        }
        if now()? >= attempt.host_deadline_unix_ms {
            return Err(conflict(
                "Task Attempt deadline expired before context binding",
            ));
        }
        let input = invocation(cas, &attempt.invocation_id)?;
        authority
            .validate_context(cas, &state.revision, &plan, &input, attempt, context_id)
            .map_err(conflict)?;
        // Domain callbacks cannot leave stale plan, revocation or artifact authority admitted.
        let fresh = self.checked_task_dispatch(cas, lease, authority)?.0;
        let local_now = now()?;
        if local_now >= attempt.host_deadline_unix_ms {
            return Err(conflict(
                "Task Attempt deadline expired before context binding",
            ));
        }
        self.task_execution_record_from_state_with_deadline(
            cas,
            lease,
            TaskExecutionRecordV1::ContextBound {
                attempt_id: attempt.id.clone(),
                context_id: context_id.into(),
            },
            local_now,
            fresh,
            None,
            Some(attempt.host_deadline_unix_ms),
        )?;
        Ok(PreparedTaskAttempt {
            task_id: lease.task_id.clone(),
            writer_epoch: lease.epoch,
            id: attempt.id.clone(),
            node: attempt.node.clone(),
            reservation: attempt.reservation.clone(),
            host_deadline_unix_ms: attempt.host_deadline_unix_ms,
            context_id: context_id.into(),
        })
    }

    pub fn release_reserved_task_attempt(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        attempt: &ReservedTaskAttempt,
        reason: &str,
    ) -> Result<(), StoreError> {
        let state = self
            .task_projection(cas, lease.task_id())?
            .ok_or_else(|| conflict("Unknown Task"))?;
        state
            .execution
            .as_ref()
            .ok_or_else(|| conflict("Task has no execution"))?
            .check_reservation(lease, attempt)?;
        self.task_execution_record(
            cas,
            lease,
            TaskExecutionRecordV1::Released {
                attempt_id: attempt.id.clone(),
                reason: reason.into(),
            },
            now()?,
        )?;
        Ok(())
    }

    pub fn start_task_attempt(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        attempt: &PreparedTaskAttempt,
        authority: &dyn TaskAuthority,
    ) -> Result<(), StoreError> {
        let (state, _) = self.checked_task_dispatch(cas, lease, authority)?;
        state.check_prepared_capability(lease, attempt)?;
        let local_now = now()?;
        if local_now >= attempt.host_deadline_unix_ms {
            return Err(conflict(format!(
                "Task reservation for node {} is not dispatchable: \
                 its Attempt deadline passed: now {local_now} ms >= deadline {} ms",
                attempt.node, attempt.host_deadline_unix_ms
            )));
        }
        self.task_execution_record_from_state_with_deadline(
            cas,
            lease,
            TaskExecutionRecordV1::Started {
                attempt_id: attempt.id.clone(),
            },
            local_now,
            state,
            None,
            Some(attempt.host_deadline_unix_ms),
        )?;
        Ok(())
    }

    /// Recheck a domain-owned effect during the one common started Attempt. Domain hosts use
    /// this boundary without maintaining another Attempt ledger or accepting an ID alone.
    pub fn check_task_attempt_current(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        attempt: &PreparedTaskAttempt,
        authority: &dyn TaskAuthority,
    ) -> Result<(), StoreError> {
        let (state, _) = self.checked_task_dispatch(cas, lease, authority)?;
        state.check_prepared_capability(lease, attempt)?;
        state
            .execution
            .as_ref()
            .expect("checked execution")
            .check_owned_open(&attempt.node)?;
        if state
            .execution
            .as_ref()
            .is_some_and(|e| e.budget.breached())
        {
            return Err(conflict(
                "Task Attempt cannot authorize another effect after a budget overrun",
            ));
        }
        let recorded = &state
            .execution
            .as_ref()
            .expect("checked prepared execution")
            .attempts[attempt.id()];
        let local_now = now()?;
        if !recorded.started
            || recorded.released
            || recorded.settlement.is_some()
            || state.lease_time(&lease.writer, lease.epoch, local_now)
                >= recorded.reservation.deadline_unix_ms
            || local_now >= attempt.host_deadline_unix_ms
        {
            return Err(conflict("Task Attempt is not current started work"));
        }
        Ok(())
    }

    pub fn release_task_attempt(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        attempt: &PreparedTaskAttempt,
        reason: &str,
    ) -> Result<(), StoreError> {
        let state = self
            .task_projection(cas, lease.task_id())?
            .ok_or_else(|| conflict("Unknown Task"))?;
        state.check_prepared_capability(lease, attempt)?;
        self.task_execution_record(
            cas,
            lease,
            TaskExecutionRecordV1::Released {
                attempt_id: attempt.id.clone(),
                reason: reason.into(),
            },
            now()?,
        )?;
        Ok(())
    }

    /// The callback only captures bounded retry data; it cannot dispatch work. It runs
    /// only for domain rejection, before publishing the immutable failed settlement.
    /// Operational Store failures remain errors and never authorize another Attempt.
    pub fn settle_task_attempt_with_feedback(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        mut settlement: TaskExecutionRecordV1,
        authority: &dyn TaskAuthority,
        rejected_feedback: impl FnOnce() -> Result<Option<String>, StoreError>,
    ) -> Result<TaskSettlement, StoreError> {
        let TaskExecutionRecordV1::Settled { attempt_id, .. } = &settlement else {
            return Err(conflict("Expected a Task settlement"));
        };
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        state.check_lease(&TaskTransitionV1 {
            writer: lease.writer.clone(),
            epoch: lease.epoch,
            now_unix_ms: now()?,
            change: TaskChangeV1::Resumed {},
        })?;
        if let Some(old) = state
            .execution
            .as_ref()
            .and_then(|e| e.attempts.get(attempt_id))
            .and_then(|a| a.settlement.as_ref())
        {
            return if old == &settlement {
                Ok(TaskSettlement::Settled)
            } else {
                Err(conflict("Conflicting Task settlement"))
            };
        }
        let domain_callback = matches!(
            &settlement,
            TaskExecutionRecordV1::Settled {
                result: TaskAttemptResultV1::Succeeded { .. },
                ..
            }
        );
        let failure = match &settlement {
            TaskExecutionRecordV1::Settled {
                result: TaskAttemptResultV1::Succeeded { output_id },
                ..
            } => (|| {
                let id = state
                    .plan_id
                    .as_ref()
                    .ok_or_else(|| conflict("Task has no plan"))?;
                let plan = self.authorized_plan(cas, &state, id, authority)?;
                Self::validate_task_output(
                    cas,
                    &state,
                    &plan,
                    output_id,
                    Some(attempt_id),
                    authority,
                )
            })()
            .err(),
            _ => None,
        };
        if let Some(error) = &failure {
            let diagnostic_id = cas
                .put_json(&json!({"schema":"af.task-diagnostic/1", "error":error.to_string()}))
                .map_err(|e| StoreError::Artifact(e.to_string()))?;
            if let TaskExecutionRecordV1::Settled { result, .. } = &mut settlement {
                *result = TaskAttemptResultV1::Failed {
                    diagnostic_id,
                    feedback_id: if matches!(error, StoreError::TaskOutputRejected(_)) {
                        rejected_feedback()?
                    } else {
                        None
                    },
                };
            }
        }
        if domain_callback {
            // Successful output admission (including rejection feedback) can touch evidence.
            self.task_execution_record(cas, lease, settlement, now()?)?;
        } else {
            self.task_execution_record_from_state(cas, lease, settlement, now()?, state, None)?;
        }
        match failure {
            Some(StoreError::TaskOutputRejected(reason)) => {
                Ok(TaskSettlement::OutputRejected { reason })
            }
            Some(error) => Err(error),
            None => Ok(TaskSettlement::Settled),
        }
    }

    fn validate_task_output(
        cas: &Cas,
        state: &TaskProjection,
        plan: &ExecutionPlan,
        output_id: &str,
        attempt_id: Option<&str>,
        authority: &dyn TaskAuthority,
    ) -> Result<(TaskOutputV1, TaskInvocationV1), StoreError> {
        let out = output(cas, output_id)?;
        let input = invocation(cas, &out.invocation_id)?;
        if let Some(attempt_id) = attempt_id {
            verify_attempt_producer(
                cas,
                &state.task_id,
                &input.node,
                attempt_id,
                output_id,
                &out,
            )?;
        }
        let execution = state
            .execution
            .as_ref()
            .ok_or_else(|| conflict("Task has no admitted execution"))?;
        execution.verify_output(cas, &out)?;
        let definition = execution.resolve_node(&input.node)?.definition;
        let mut refs = BTreeSet::new();
        // `verify_output` has held a root inputs receipt equal to the Task's input ports, so it
        // is judged as those inputs are; every other output keeps the output rule.
        let root = matches!(definition.operator, CompiledOperator::RootInputs);
        for value in out.outputs.values() {
            if root {
                validate_bound_input_refs(cas, value, &mut refs)?;
            } else {
                validate_input_refs(cas, value, &mut refs)?;
            }
        }
        for id in refs {
            cas.verify(&id)
                .map_err(|error| artifact_read_error(&id, error))?;
        }
        authority
            .validate_output(cas, &state.revision, plan, &input, &out, &definition)
            .map_err(StoreError::TaskOutputRejected)?;
        Ok((out, input))
    }

    pub fn publish_task_output(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        output_id: &str,
        attempt_id: Option<&str>,
        authority: &dyn TaskAuthority,
    ) -> Result<(), StoreError> {
        let (state, plan) = self.checked_task_dispatch(cas, lease, authority)?;
        let (_, input) =
            Self::validate_task_output(cas, &state, &plan, output_id, attempt_id, authority)?;
        if let Some(execution) = &state.execution
            && (execution.resolve_node(&input.node)?.owned.is_some()
                || execution.graph.owned_children.contains_key(&input.node))
        {
            return Err(conflict(
                "Owned output requires its exact ownership publication API",
            ));
        }
        // New publication revalidates after the domain callback at append_task_transition.
        // Idempotent replay has no append, so retain that fresh read explicitly on this path.
        let state = if state
            .execution
            .as_ref()
            .is_some_and(|e| e.outputs.contains_key(&input.node))
        {
            self.task_projection(cas, &lease.task_id)?
                .ok_or_else(|| conflict("Unknown Task"))?
        } else {
            state
        };
        if let Some(execution) = &state.execution {
            if let Some((old, _)) = execution.outputs.get(&input.node) {
                let same_attempt = match attempt_id {
                    Some(id) => execution
                        .ledger
                        .attempt(&AttemptId(id.into()))
                        .is_some_and(|a| {
                            a.node == input.node && a.state == af_attempt::AttemptState::Selected
                        }),
                    None => execution.resolve_node(&input.node)?.allowance.is_none(),
                };
                return if old == output_id && same_attempt {
                    Ok(())
                } else {
                    Err(conflict("Conflicting Task output replay"))
                };
            }
        }
        self.task_execution_record(
            cas,
            lease,
            TaskExecutionRecordV1::Published {
                output_id: output_id.into(),
                attempt_id: attempt_id.map(str::to_owned),
            },
            now()?,
        )?;
        Ok(())
    }
}

/// The `diff_subject` port of `input` (ADR-0254): declared by the node's contract, one
/// `af/DiffSubject@1` the kernel's `diff-subject@1` operation produced for this node of this
/// Task, whose document describes the Snapshot the node's `source` names.
fn verify_diff_subject(
    cas: &Cas,
    task_id: &str,
    input: &TaskInvocationV1,
    node: &af_graph::task::CompiledNode,
    source: Option<&af_contracts::task::ArtifactInputV1>,
    subject: &af_contracts::task::ArtifactInputV1,
) -> Result<(), StoreError> {
    let refused = || conflict("Invocation carries a Diff Subject the kernel did not build for it");
    let declared = node
        .contract
        .inputs
        .get(DIFF_SUBJECT_PORT)
        .is_some_and(|port| port.artifact_type == DIFF_SUBJECT_V1);
    let snapshot = source.and_then(|source| source.snapshot_id.as_deref());
    if !declared
        || snapshot.is_none()
        || subject.validate().is_err()
        || subject.artifact_type != DIFF_SUBJECT_V1
        || subject.artifact_ids.len() != 1
        || subject.snapshot_id.as_deref() != snapshot
    {
        return Err(refused());
    }
    let value: ArtifactEnvelope = serde_json::from_value(
        cas.get_json(&subject.artifact_ids[0])
            .map_err(|_| refused())?,
    )
    .map_err(|_| refused())?;
    validate_envelope(&value).map_err(|_| refused())?;
    let built = value.producer
        == (af_contracts::Producer::KernelOperation {
            run_id: task_run_id(task_id)?,
            node_id: Some(input.node.clone()),
            operation_id: DIFF_SUBJECT_OPERATION.into(),
        });
    let document: DiffSubjectV1 = serde_json::from_value(value.payload).map_err(|_| refused())?;
    if !built
        || value.artifact_type != DIFF_SUBJECT_V1
        || value.subject_snapshot_id.as_deref() != snapshot
        || document.validate().is_err()
        || Some(document.snapshot_id.as_str()) != snapshot
    {
        return Err(refused());
    }
    Ok(())
}
