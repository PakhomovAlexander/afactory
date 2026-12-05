//! Task lifecycle in the common event log. The public JSON contracts are data; the Rust
//! authority interface is implemented only by the trusted host, outside every Worker sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use af_contracts::task::event::{TaskChangeV1, TaskTransitionV1};
use af_contracts::task::input_bindings::TASK_INPUT_BINDINGS_V1;
use af_contracts::task::plan::{
    ExecutionPlan, GeneratedOriginV1, PlanDecisionKindV1, PlanDecisionV1,
};
use af_contracts::task::{
    self, TaskAcceptanceV1, TaskPhaseV1, TaskResultV1, TaskRevisionV1, TaskWaitingReasonV1,
};
use af_contracts::{ArtifactEnvelope, EventType, PortCardinality, RunEvent};
use rusqlite::OptionalExtension;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::{EventStore, NewEvent, StoreError, u64_column};
use crate::{Cas, CasError, content_id, validate_envelope};

#[cfg(test)]
mod test_clock;
#[cfg(test)]
mod tests;

pub mod collection;
mod delivery;
pub use delivery::validate_optimization_delivery;
pub mod execution;
mod gate_decision;
pub mod gate_retry;
mod lease;
pub mod planning;
mod recording;
mod report;
pub use report::read_task_run_report;
pub mod journal;
pub mod review_integration;
pub use journal::{
    is_beside_transitions, is_execution_started, is_provider_event, is_transition,
    read_execution_started, read_gate_decision, read_provider_event, read_task_transition,
};
mod source;

fn conflict(message: impl Into<String>) -> StoreError {
    StoreError::Conflict(message.into())
}
/// The Store's clock, in unix milliseconds: every Task transition's time. A Task writer's
/// heartbeat judges its lease against the same clock.
pub fn now() -> Result<u64, StoreError> {
    #[cfg(test)]
    if let Some(time) = test_clock::now() {
        return Ok(time);
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|n| u64::try_from(n.as_millis()).ok())
        .ok_or_else(|| conflict("Host clock is unavailable"))?;
    // The kernel's injected clock: a fixture that compares two runs' Store event logs byte for
    // byte holds every Store time at one instant. Production release binaries never read this
    // setting; no Worker receives it through the isolated command environment.
    #[cfg(debug_assertions)]
    if let Some(fixed) = std::env::var("AF_TEST_CLOCK_FIXED_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Ok(fixed);
    }
    // Deterministic command-path fixtures may choose a coarser observed host-clock boundary so
    // matched per-run economics remain exactly representable. Production release binaries never
    // read this setting; no Worker receives it through the isolated command environment.
    #[cfg(debug_assertions)]
    let millis = std::env::var("AF_TEST_CLOCK_QUANTUM_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (1..=1_000).contains(value))
        .map_or(millis, |quantum| millis / quantum * quantum);
    Ok(millis)
}

/// Every port's artifact identity, then the provenance records no port carries that a Task
/// revision keeps across selection and source refresh: the `af/TaskInputBindings@1` record a
/// Task file's `inputs` table produced (ADR-0117), and the `af/ProjectBriefCapture@1` and
/// `af/ProjectBriefReceipt@1` records of its Project Briefs (ADR-0160), and a continuation's
/// `af/TaskReviewFindings@1`, the `af/TaskReadFirst@2` record and a declared `af/TaskBase@1`
/// (ADR-0212, ADR-0254), or the `af/TaskAttemptWallEnd@1` of the partial tree it continues
/// (ADR-0257), and the `af/TaskAcceptance@1` record (ADR-0255). Nothing else is
/// preserved, so a revision whose adapter recorded some other observation keeps byte for byte
/// the list it had.
///
/// Both the adapter that writes a revision and the Store that validates a refreshed one derive
/// the list here, so they cannot disagree. An entry that is absent, unreadable or a raw blob is
/// not a typed binding record and never claims to be one.
pub fn revision_provenance_inputs(cas: &Cas, revision: &TaskRevisionV1) -> Vec<String> {
    let mut ids: Vec<String> = revision
        .inputs
        .values()
        .flat_map(|port| port.artifact_ids.iter().cloned())
        .collect();
    for id in &revision.provenance.input_artifact_ids {
        if ids.contains(id) {
            continue;
        }
        let found = cas.get_optional_artifact_shared(id).ok().flatten();
        let record = found.is_some_and(|e| {
            [
                TASK_INPUT_BINDINGS_V1,
                af_contracts::task::cluster_placement::CLUSTER_TASK_PLACEMENT_V1,
                af_contracts::task::project_brief::PROJECT_BRIEF_CAPTURE_V1,
                af_contracts::task::project_brief::PROJECT_BRIEF_RECEIPT_V1,
                // A continuation's findings and a Task's read-first record (ADR-0212).
                af_contracts::task::findings::TASK_REVIEW_FINDINGS_V1,
                af_contracts::task::findings::TASK_READ_FIRST_V2,
                af_contracts::task::findings::TASK_BASE_V1,
                // The Attempt wall end whose partial tree a continuation binds (ADR-0257).
                af_contracts::task::attempt_wall::TASK_ATTEMPT_WALL_END_V1,
                // A Task file's acceptance items (ADR-0255).
                af_contracts::task::acceptance::TASK_ACCEPTANCE_V1,
            ]
            .contains(&e.artifact_type.as_str())
        });
        if record {
            ids.push(id.clone());
        }
    }
    ids
}

pub fn task_run_id(task_id: &str) -> Result<String, StoreError> {
    if !task::is_name(task_id) {
        return Err(conflict("Invalid Task ID"));
    }
    content_id(&json!({"namespace":"af/task-log/1", "task_id":task_id}))
        .map(|id| format!("task:{id}"))
        .map_err(|e| conflict(e.to_string()))
}

/// A capability returned only after a successful lease transaction. It cannot be deserialized
/// from Worker output. The Store still checks its owner and epoch on every mutation.
#[derive(Debug, Clone)]
pub struct TaskLease {
    task_id: String,
    writer: String,
    epoch: u64,
}

impl TaskLease {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl TaskProjection {
    /// Ordinary resume, recording recovery and a later execution each establish an episode.
    /// Lease maintenance and late accounting do not.
    pub fn lifecycle_episode(&self) -> u64 {
        self.lifecycle_episode
    }

    pub fn lease_until_unix_ms(&self) -> u64 {
        self.lease_until
    }

    /// The writer of the Task's last lease, `cli-<pid>` for `af task run`: held while
    /// [`Self::lease_until_unix_ms`] is ahead of now, released or expired otherwise.
    pub fn lease_writer(&self) -> &str {
        &self.writer
    }

    /// The epoch of the Task's last lease: one more for every lease a writer took.
    pub fn lease_epoch(&self) -> u64 {
        self.epoch
    }

    /// The wall the Task has once it runs. Scenario plan capture uses the durable step start
    /// so an opening retried at a later time compiles the same plan and keeps its Task wall.
    pub fn wall_ms(&self) -> u64 {
        self.revision
            .limits
            .deadline_unix_ms
            .saturating_sub(self.plan_clock_origin_unix_ms)
    }

    /// When the Task's wall clock started: its first plan admission. `None` before it ran.
    pub fn clock_started_unix_ms(&self) -> Option<u64> {
        self.clock_started_unix_ms
    }

    /// The physical execution deadline is the first native admission plus the captured wall.
    /// Before admission, this gives the deadline the Task would have if admitted at `now`.
    pub fn deadline_at(&self, now: u64) -> u64 {
        self.clock_started_unix_ms
            .unwrap_or(now)
            .saturating_add(self.wall_ms())
    }

    /// The deadline once the clock started; before it, the revision's own.
    pub fn deadline_unix_ms(&self) -> u64 {
        self.clock_started_unix_ms
            .map_or(self.revision.limits.deadline_unix_ms, |started| {
                self.deadline_at(started)
            })
    }

    /// The revision's limits with the deadline [`Self::deadline_unix_ms`] states.
    pub fn limits(&self) -> task::TaskLimitsV1 {
        let mut limits = self.revision.limits.clone();
        limits.deadline_unix_ms = self.deadline_unix_ms();
        limits
    }

    /// Whether the lease is still held at `now_unix_ms`: not released, and not yet expired.
    /// A held lease may belong to a run that is still working, or to one that died and has
    /// not expired yet; only expiry tells them apart, so no successor may take it before.
    pub fn lease_held_at(&self, now_unix_ms: u64) -> bool {
        now_unix_ms.max(self.last_time) < self.lease_until
    }

    /// The last time anything was recorded on the Task.
    pub fn last_recorded_unix_ms(&self) -> u64 {
        self.last_time
    }

    /// When the writer before the current lease last recorded anything, and when its lease
    /// expired or was released.
    pub fn previous_writer_unix_ms(&self) -> (u64, u64) {
        self.previous_writer
    }
}

#[derive(Debug, Clone)]
pub struct DeveloperGrant {
    pub developer: String,
    pub authorization_id: String,
    pub valid_until_unix_ms: u64,
}

/// Trusted application boundary, never constructed from a Task, Pipeline, or Worker result.
/// The implementation authenticates the developer through the host and resolves exact captured
/// package authority. Possession of actor strings or serialized PlanDecision does not implement
/// this interface. Every execution adapter must use this same boundary on resume and dispatch.
pub trait TaskAuthority: Sync {
    /// Recompile and validate the complete experimental closure against the captured slot.
    fn validate_experiment_preparation(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _prepared: &task::optimization_experiment::ExperimentPreparedV1,
    ) -> Result<(), String> {
        Err("Experimental preparation is not configured".into())
    }

    /// Authenticate the detached signature and recheck current key policy and revocation.
    fn experiment_authorization_current(
        &self,
        _decision: &task::optimization_experiment::ExperimentPlanDecisionV1,
    ) -> Result<(), String> {
        Err("Experimental developer authority is not configured".into())
    }

    fn validate_owned_children(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _parent: &task::execution::TaskInvocationV1,
        _children: &task::owned_children::TaskOwnedChildSetV1,
    ) -> Result<(), String> {
        Err("Owned Task child admission is not configured".into())
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_owned_completion(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _parent: &task::execution::TaskInvocationV1,
        _children: &task::owned_children::TaskOwnedChildSetV1,
        _facts: &[execution::owned::TaskOwnedChildEvidence],
        _output: &task::execution::TaskOutputV1,
    ) -> Result<(), String> {
        Err("Owned Task completion is not configured".into())
    }
    /// Validate the compiled graph, bindings and exact dependency closure, returning the
    /// generated origins derived from trusted package provenance, including nested Pipelines.
    fn validate_plan(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        plan: &ExecutionPlan,
    ) -> Result<Vec<GeneratedOriginV1>, String>;
    /// Trusted retry eligibility over durable failures of this exact invocation. Attempt
    /// count and token capacity alone do not authorize retrying every failure class.
    fn validate_retry(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _invocation: &af_contracts::task::execution::TaskInvocationV1,
        _previous: &BTreeMap<String, af_contracts::task::execution::TaskAttemptResultV1>,
    ) -> Result<(), String> {
        Ok(())
    }
    fn authorize_decision(
        &self,
        task: &TaskRevisionV1,
        plan_id: &str,
        decision: PlanDecisionKindV1,
    ) -> Result<DeveloperGrant, String>;
    fn authorization_current(&self, decision: &PlanDecisionV1) -> Result<(), String>;
    /// Recompute only admitted root input constructors at the preparation/execution barrier.
    fn validate_planning_inputs(
        &self,
        _cas: &Cas,
        _previous: &TaskRevisionV1,
        _next: &TaskRevisionV1,
        _plan: &ExecutionPlan,
    ) -> Result<(), String> {
        Err("Planning input normalization is not configured".into())
    }
    /// Match the exact rendered context to captured schemas, instructions, invocation and
    /// admitted retry feedback before any Attempt reservation can become executable.
    fn validate_context(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _invocation: &af_contracts::task::execution::TaskInvocationV1,
        _attempt: &execution::ReservedTaskAttempt,
        _context_id: &str,
    ) -> Result<(), String> {
        Err("Task context admission is not configured".into())
    }
    /// Recompute acceptance from exact durable output/verification receipts, not result prose.
    fn validate_result(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        result: &TaskResultV1,
    ) -> Result<(), String>;
    /// Domain checks supplement the Store's exact graph-port/provenance checks. The host
    /// verifies typed Worker schemas, seal ancestry and retained verifier receipts here,
    /// against the exact static or registered dynamic node the Store resolved: an experimental
    /// child reapplies its captured Worker contract without admitting node-controlled authority.
    fn validate_output(
        &self,
        _cas: &Cas,
        _task: &TaskRevisionV1,
        _plan: &ExecutionPlan,
        _invocation: &af_contracts::task::execution::TaskInvocationV1,
        _output: &af_contracts::task::execution::TaskOutputV1,
        _definition: &af_graph::task::CompiledNode,
    ) -> Result<(), String> {
        Err("Task output domain admission is not configured".into())
    }
}

#[derive(Debug, Clone)]
struct Decision {
    artifact_id: String,
    value: PlanDecisionV1,
    valid_until: u64,
    revocation: Option<(PlanDecisionV1, RunEvent)>,
    event: RunEvent,
}

#[derive(Debug, Clone)]
pub struct TaskProjection {
    pub task_id: String,
    /// Derived only from checked authorized restart boundaries; never persisted separately.
    lifecycle_episode: u64,
    pub revision_id: String,
    pub revision: TaskRevisionV1,
    pub plan_id: Option<String>,
    pub prepared_plan_id: Option<String>,
    pub phase: TaskPhaseV1,
    pub admitted: bool,
    pub next_sequence: u64,
    writer: String,
    epoch: u64,
    lease_until: u64,
    last_time: u64,
    /// The last time the writer before the current lease recorded anything, when a lost writer
    /// was last seen alive, and the expiry of its lease (ADR-0209).
    previous_writer: (u64, u64),
    resume_phase: Option<TaskPhaseV1>,
    pub gate_decision: Option<task::gate_decision::TaskGateDecidedV1>,
    recording_recovery: Option<recording::RecordingRecovery>,
    recording_report: Option<recording::RecordingRecovery>,
    decisions: BTreeMap<String, Decision>,
    // Exact reference closure of the parsed prefix, including superseded execution evidence.
    // This memo saves parsing only: every object is verified again on the next access.
    artifact_refs: BTreeSet<String>,
    /// Complete successful CAS read closure of this validated projection, including reads
    /// reached through domain validation rather than directly spelled event references.
    observed_artifacts: BTreeSet<String>,
    /// Exact prefixes replayed while validating this projection, including nested reads.
    observed_runs: BTreeMap<String, u64>,
    pub execution: Option<execution::TaskExecutionProjection>,
    pub planning: Option<planning::TaskPlanningProof>,
    pub deliveries: Vec<(String, task::delivery::TaskDeliveryRecordV1)>,
    pub adoption_observations: Vec<(
        String,
        task::optimization_light::OptimizationAdoptionObservationV1,
    )>,
    pub run_reports: Vec<String>,
    /// Every attempt to remove the Task's gate pull requests and branches, in log order
    /// (ADR-0144).
    pub gate_cleanups: Vec<task::remote_check::TaskGateCleanupV1>,
    /// What every Storage Budget sweep that ended a run of this Task removed, in log order
    /// (ADR-0144).
    pub storage_sweeps: Vec<task::storage_sweep::TaskStorageSweepV2>,
    /// The epoch of every lease that began kernel execution of the Task: one execution marker
    /// (`TaskExecutionStarted@1`) each (ADR-0153).
    pub execution_epochs: BTreeSet<u64>,
    /// Every `af task run --retry-gate` that reopened the Task at its failed gates, in log order.
    pub gate_retries: Vec<task::gate_retry::TaskGateRetriedV1>,
    /// Policy time of the Task's genesis (`Opened`).
    plan_clock_origin_unix_ms: u64,
    /// Policy time of the Task's first plan admission, when its wall clock started; never reset
    /// by a refresh, a re-admission or a resume.
    clock_started_unix_ms: Option<u64>,
    /// What started Attempts did about their Provider without failing, in log order: retry
    /// waits, re-asks, identity re-probes and refreshes, alternate admission probes
    /// (`TaskProviderEvent@2`, ADR-0208).
    pub provider_events: Vec<task::provider_event::TaskProviderEventV2>,
}

/// The light optimizer's final DAG node can only know trial accounting. After every Attempt has
/// settled, the domain replaces that one public value with a kernel-produced result that cites
/// the admitted preliminary value and includes the exact common-ledger prefix. All other public
/// outputs remain byte-for-byte identical to the graph projection.
fn valid_exact_optimization_result_refinement(
    cas: &Cas,
    task_id: &str,
    expected: &BTreeMap<String, task::ArtifactInputV1>,
    actual: &BTreeMap<String, task::ArtifactInputV1>,
) -> Result<bool, StoreError> {
    use af_contracts::task::optimization_light::{OPTIMIZATION_RESULT_V1, OptimizationResultV1};

    if expected.keys().collect::<Vec<_>>() != actual.keys().collect::<Vec<_>>() {
        return Ok(false);
    }
    for (name, expected_port) in expected {
        if name != "result" && actual.get(name) != Some(expected_port) {
            return Ok(false);
        }
    }
    let Some(expected_port) = expected.get("result") else {
        return Ok(false);
    };
    let Some(actual_port) = actual.get("result") else {
        return Ok(false);
    };
    if expected_port.artifact_type != OPTIMIZATION_RESULT_V1
        || actual_port.artifact_type != OPTIMIZATION_RESULT_V1
        || expected_port.artifact_ids.len() != 1
        || actual_port.artifact_ids.len() != 1
        || expected_port.cardinality != actual_port.cardinality
        || expected_port.snapshot_id != actual_port.snapshot_id
    {
        return Ok(false);
    }
    let artifact = cas
        .get_artifact(&actual_port.artifact_ids[0])
        .map_err(|error| artifact_read_error(&actual_port.artifact_ids[0], error))?;
    let value: OptimizationResultV1 = serde_json::from_value(artifact.payload)?;
    value.validate().map_err(conflict)?;
    Ok(artifact.artifact_type == OPTIMIZATION_RESULT_V1
        && artifact
            .input_artifacts
            .iter()
            .any(|id| id == &expected_port.artifact_ids[0])
        && matches!(
            artifact.producer,
            af_contracts::Producer::KernelOperation { ref run_id, ref operation_id, .. }
                if run_id == &task_run_id(task_id)?
                    && operation_id == "optimization-exact-economics-v1"
        ))
}

#[cfg(test)]
thread_local! {
    static PROJECTION_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Created after replay/transition validation; the shared transaction then compares sequence
/// before append. A racing lease takeover or another writer invalidates the complete batch.
pub(super) struct WritePermit {
    run_id: String,
    first: u64,
    payloads: Vec<serde_json::Value>,
    event_type: EventType,
    valid_until: Option<u64>,
    review_prefix: Option<(String, u64)>,
    /// The Tasks an opening Task's bindings name: none may have been collected by the time the
    /// opening is written, and the check runs under the writer lock collection uses (ADR-0135).
    bound_tasks: Vec<String>,
}

impl WritePermit {
    pub(super) fn validate(
        &self,
        connection: &rusqlite::Connection,
        run_id: &str,
        first: i64,
        events: &[NewEvent],
    ) -> Result<(), StoreError> {
        if self.run_id != run_id
            || u64::try_from(first).ok() != Some(self.first)
            || events.len() != self.payloads.len()
            || events
                .iter()
                .zip(&self.payloads)
                .any(|(e, p)| e.event_type != self.event_type || &e.payload != p)
            || self
                .valid_until
                .is_some_and(|until| now().map_or(true, |time| time >= until))
        {
            return Err(conflict("Task write lost its sequence/lease comparison"));
        }
        if let Some((run_id, expected)) = &self.review_prefix {
            let actual: u64 = connection.query_row(
                "SELECT COALESCE(MAX(sequence)+1,0) FROM events WHERE run_id=?1",
                [run_id],
                |row| u64_column(row, 0),
            )?;
            if actual != *expected {
                return Err(conflict(
                    "Owned completion lost its canonical Review prefix",
                ));
            }
        }
        for task_id in &self.bound_tasks {
            let run_id = task_run_id(task_id)?;
            if collection::tombstone_in(connection, &run_id)?.is_some() {
                return Err(conflict(format!(
                    "Task input binding names Task `{task_id}`, which was collected after the \
                     binding was resolved"
                )));
            }
        }
        Ok(())
    }
}

fn artifact_read_error(id: &str, error: CasError) -> StoreError {
    match error {
        CasError::Io(source) => StoreError::ArtifactIo {
            artifact_id: id.into(),
            source,
        },
        error => StoreError::Artifact(error.to_string()),
    }
}

fn envelope_shared(
    cas: &Cas,
    id: &str,
    expected: &str,
) -> Result<std::sync::Arc<ArtifactEnvelope>, StoreError> {
    let envelope = cas
        .get_artifact_shared(id)
        .map_err(|error| artifact_read_error(id, error))?;
    if envelope.artifact_id != id || envelope.artifact_type != expected {
        return Err(conflict(format!("Expected exact {expected} artifact {id}")));
    }
    Ok(envelope)
}

fn envelope(cas: &Cas, id: &str, expected: &str) -> Result<ArtifactEnvelope, StoreError> {
    envelope_shared(cas, id, expected).map(|envelope| (*envelope).clone())
}

fn payload<T: DeserializeOwned>(cas: &Cas, id: &str, expected: &str) -> Result<T, StoreError> {
    Ok(T::deserialize(
        &envelope_shared(cas, id, expected)?.payload,
    )?)
}

fn revision(cas: &Cas, id: &str) -> Result<TaskRevisionV1, StoreError> {
    let revision: TaskRevisionV1 = payload(cas, id, task::TASK_REVISION_V1)?;
    revision.validate().map_err(conflict)?;
    Ok(revision)
}

fn plan(cas: &Cas, id: &str, state: &TaskProjection) -> Result<ExecutionPlan, StoreError> {
    plan_for_revision(cas, id, &state.revision_id, &state.revision)
}

fn plan_for_revision(
    cas: &Cas,
    id: &str,
    revision_id: &str,
    revision: &TaskRevisionV1,
) -> Result<ExecutionPlan, StoreError> {
    let plan: ExecutionPlan = payload(cas, id, task::EXECUTION_PLAN_V6)?;
    plan.validate().map_err(conflict)?;
    for binding in plan.bindings.values() {
        if matches!(
            binding.execution,
            task::plan::WorkerExecutionV4::Model { .. }
        ) {
            binding
                .execution
                .validate_provider(
                    cas.provider_catalog()
                        .ok_or_else(|| conflict("Task Store lacks compiled Provider authority"))?,
                )
                .map_err(conflict)?;
        }
    }
    if cas.provider_catalog().is_some() {
        let engine: af_graph::task::TaskEngineV5 = serde_json::from_value(
            cas.get_json(&plan.engine_id)
                .map_err(|error| artifact_read_error(&plan.engine_id, error))?,
        )?;
        engine.validate().map_err(conflict)?;
        let recorded = envelope(
            cas,
            &plan.compiled_graph_id,
            af_graph::task::COMPILED_TASK_V5,
        )?;
        if recorded.input_artifacts != [revision_id.to_owned(), plan.engine_id.clone()]
            || recorded.subject_snapshot_id.is_some()
            || recorded.producer != af_graph::task::compiled_task_producer()
        {
            return Err(conflict(
                "Compiled Task graph has incorrect engine or revision lineage",
            ));
        }
        let graph: af_graph::task::CompiledTask = serde_json::from_value(recorded.payload)?;
        graph.validate_schema().map_err(conflict)?;
    }
    if plan.task_revision_id != revision_id
        || plan.authority != revision.authority
        || plan.limits != revision.limits
        || plan.inputs != revision.inputs
        || (plan.preparation.is_none() && !plan.acceptance.keys().eq(revision.acceptance.keys()))
    {
        return Err(conflict(
            "Plan does not bind the exact Task revision, inputs, authority and limits",
        ));
    }
    Ok(plan)
}

fn validate_input_refs(
    cas: &Cas,
    input: &task::ArtifactInputV1,
    refs: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    validate_port_refs(cas, input, refs, false)
}

/// An input port of a Task revision, plan or invocation. Beside every rule an output port
/// keeps, a `many` input that names no Snapshot claims none for its artifacts: that is how a
/// port bound from several recorded outputs of different Snapshots is recorded (ADR-0134),
/// and each artifact keeps its own subject Snapshot in its envelope. Outputs never do this.
pub(super) fn validate_bound_input_refs(
    cas: &Cas,
    input: &task::ArtifactInputV1,
    refs: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let unclaimed = input.cardinality == PortCardinality::Many && input.snapshot_id.is_none();
    validate_port_refs(cas, input, refs, unclaimed)
}

/// Every artifact of a port names the port's Snapshot, or none when the port names none —
/// unless the port is `unclaimed`, whose artifacts each keep their own.
fn validate_port_refs(
    cas: &Cas,
    input: &task::ArtifactInputV1,
    refs: &mut BTreeSet<String>,
    unclaimed: bool,
) -> Result<(), StoreError> {
    input.validate().map_err(conflict)?;
    for id in &input.artifact_ids {
        let value = envelope_shared(cas, id, &input.artifact_type)?;
        if !unclaimed && value.subject_snapshot_id != input.snapshot_id {
            return Err(conflict(
                "Task port Snapshot identity contradicts its artifact envelope",
            ));
        }
        refs.insert(id.clone());
        refs.extend(value.input_artifacts.iter().cloned());
    }
    refs.extend(input.snapshot_id.iter().cloned());
    Ok(())
}

fn revision_references(
    cas: &Cas,
    revision_id: &str,
    refs: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let value = revision(cas, revision_id)?;
    refs.insert(revision_id.into());
    refs.insert(value.authority.policy_id);
    refs.insert(value.provenance.adapter_id);
    refs.extend(value.provenance.input_artifact_ids);
    refs.extend(value.previous_revision_id);
    refs.extend(value.acceptance.values().map(|o| o.verifier_policy.clone()));
    for input in value.inputs.values() {
        validate_bound_input_refs(cas, input, refs)?;
    }
    Ok(())
}

fn decision_references(
    cas: &Cas,
    decision_id: &str,
    refs: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let value: PlanDecisionV1 = payload(cas, decision_id, task::PLAN_DECISION_V1)?;
    value.validate().map_err(conflict)?;
    refs.extend([
        decision_id.into(),
        value.task_revision_id,
        value.plan_id,
        value.policy_id,
        value.authorization_id,
    ]);
    Ok(())
}

fn plan_references(
    cas: &Cas,
    plan_id: &str,
    value: ExecutionPlan,
    refs: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    refs.extend([
        plan_id.to_owned(),
        value.task_revision_id,
        value.engine_id,
        value.pipeline_id,
        value.compiled_graph_id,
        value.authority.policy_id,
    ]);
    for dep in value.dependencies.values() {
        let dep_envelope = match cas.get_artifact_shared(&dep.artifact_id) {
            Ok(envelope) => envelope,
            Err(_) => {
                // Preserve the original errors for raw content-addressed JSON,
                // including malformed or oversized envelopes.
                let raw = cas
                    .get_json(&dep.artifact_id)
                    .map_err(|error| artifact_read_error(&dep.artifact_id, error))?;
                let envelope: ArtifactEnvelope = serde_json::from_value(raw)?;
                validate_envelope(&envelope).map_err(conflict)?;
                std::sync::Arc::new(envelope)
            }
        };
        if dep_envelope.artifact_id != dep.artifact_id
            || dep_envelope.content_id != dep.content_digest
        {
            return Err(conflict("Plan dependency content disagrees with its lock"));
        }
        refs.insert(dep.artifact_id.clone());
        refs.extend(dep_envelope.input_artifacts.iter().cloned());
    }
    for binding in value.bindings.values() {
        refs.extend([
            binding.package_artifact_id.clone(),
            binding.invocation_policy_id.clone(),
        ]);
    }
    for origin in value.generated_origins {
        refs.extend([
            origin.pipeline_id,
            origin.proposal_id,
            origin.bootstrap_plan_id,
        ]);
    }
    for input in value.inputs.values() {
        validate_bound_input_refs(cas, input, refs)?;
    }
    Ok(())
}

fn references(
    cas: &Cas,
    change: &TaskChangeV1,
    state: Option<&TaskProjection>,
) -> Result<Vec<String>, StoreError> {
    let mut refs = BTreeSet::new();
    match change {
        TaskChangeV1::RecordingResumed { report_id, .. } => {
            refs.extend(report::references(cas, report_id)?);
            let state = state.ok_or_else(|| conflict("Recording recovery precedes Task"))?;
            let execution = state
                .execution
                .as_ref()
                .ok_or_else(|| conflict("Recording recovery has no execution"))?;
            for (id, _) in execution.outputs.values() {
                envelope(cas, id, task::execution::TASK_OUTPUT_V1)?;
                refs.insert(id.clone());
            }
        }
        TaskChangeV1::SourceRefreshed {
            revision_id,
            plan_id,
            ..
        } => {
            let mut next = state
                .ok_or_else(|| conflict("Source refresh precedes Task"))?
                .clone();
            next.revision = revision(cas, revision_id)?;
            next.revision_id = revision_id.clone();
            revision_references(cas, revision_id, &mut refs)?;
            if let Some(plan_id) = plan_id {
                refs.extend(references(
                    cas,
                    &TaskChangeV1::PlanProposed {
                        plan_id: plan_id.clone(),
                    },
                    Some(&next),
                )?);
            }
        }

        TaskChangeV1::PlanningCompleted {
            bootstrap_plan_id,
            proposal_id,
            revision_id,
            plan_id,
        } => {
            let mut next = state
                .ok_or_else(|| conflict("Planning precedes Task"))?
                .clone();
            next.revision = revision(cas, revision_id)?;
            next.revision_id = revision_id.clone();
            revision_references(cas, revision_id, &mut refs)?;
            refs.extend(references(
                cas,
                &TaskChangeV1::PlanProposed {
                    plan_id: plan_id.clone(),
                },
                Some(&next),
            )?);
            refs.extend([bootstrap_plan_id.clone(), proposal_id.clone()]);
        }
        TaskChangeV1::DeliveryRecorded { record_id } => {
            let value: task::delivery::TaskDeliveryRecordV1 =
                payload(cas, record_id, task::delivery::TASK_DELIVERY_RECORD_V1)?;
            value.validate().map_err(conflict)?;
            let envelope = cas
                .get_artifact(record_id)
                .map_err(|error| artifact_read_error(record_id, error))?;
            refs.insert(record_id.clone());
            refs.extend(value.references().into_iter().map(str::to_owned));
            refs.extend(envelope.input_artifacts);
        }
        TaskChangeV1::AdoptionObservationRecorded { observation_id } => {
            let value: task::optimization_light::OptimizationAdoptionObservationV1 = payload(
                cas,
                observation_id,
                task::optimization_light::OPTIMIZATION_ADOPTION_OBSERVATION_V1,
            )?;
            value.validate().map_err(conflict)?;
            let state = state.ok_or_else(|| conflict("Adoption observation precedes Task"))?;
            let receipt_is_delivered = state.deliveries.iter().any(|(id, record)| {
                if record.status != task::delivery::TaskDeliveryStatusV1::Delivered {
                    return false;
                }
                cas.get_artifact(id).is_ok_and(|envelope| {
                    envelope
                        .input_artifacts
                        .contains(&value.adoption_receipt_id)
                })
            });
            if state.revision.kind != "optimize" || !receipt_is_delivered {
                return Err(conflict(
                    "Adoption observation does not name this Task's delivered receipt",
                ));
            }
            refs.insert(observation_id.clone());
            let envelope = cas
                .get_artifact(observation_id)
                .map_err(|error| artifact_read_error(observation_id, error))?;
            refs.extend(envelope.input_artifacts);
            refs.extend(
                [
                    &value.adoption_receipt_id,
                    &value.commit_snapshot_id,
                    &value.workload_id,
                    &value.model_id,
                    &value.engine_id,
                    &value.environment_id,
                ]
                .into_iter()
                .cloned(),
            );
        }
        TaskChangeV1::ExecutionRecorded { record_id } => {
            refs.extend(execution::references(cas, record_id)?);
        }
        TaskChangeV1::RunReported { report_id } => {
            refs.extend(report::references(cas, report_id)?);
        }
        TaskChangeV1::Opened {
            revision_id,
            prepared_plan,
            ..
        } => {
            revision_references(cas, revision_id, &mut refs)?;
            if let Some(prepared) = prepared_plan {
                let revision = revision(cas, revision_id)?;
                if prepared.planned_unix_ms >= revision.limits.deadline_unix_ms {
                    return Err(conflict("Prepared Task plan has no wall time"));
                }
                let id = &prepared.plan_id;
                let value = plan_for_revision(cas, id, revision_id, &revision)?;
                plan_references(cas, id, value, &mut refs)?;
            }
        }
        TaskChangeV1::PlanProposed { plan_id } | TaskChangeV1::PlanAdmitted { plan_id } => {
            let value = plan(
                cas,
                plan_id,
                state.ok_or_else(|| conflict("Plan precedes Task"))?,
            )?;
            plan_references(cas, plan_id, value, &mut refs)?;
        }
        TaskChangeV1::PlanDecided { decision_id, .. } => {
            decision_references(cas, decision_id, &mut refs)?;
        }
        TaskChangeV1::ApprovalRevoked {
            decision_id,
            revocation_id,
            ..
        } => {
            decision_references(cas, revocation_id, &mut refs)?;
            decision_references(cas, decision_id, &mut refs)?;
        }
        TaskChangeV1::Finished { result_id } => {
            refs.extend(envelope(cas, result_id, task::TASK_RESULT_V1)?.input_artifacts);
            let result: TaskResultV1 = payload(cas, result_id, task::TASK_RESULT_V1)?;
            result.validate().map_err(conflict)?;
            refs.extend([result_id.clone(), result.task_revision_id]);
            refs.extend(result.evidence);
            for output in result.outputs.values() {
                validate_input_refs(cas, output, &mut refs)?;
            }
        }
        _ => (),
    }
    Ok(refs.into_iter().collect())
}

impl TaskProjection {
    pub fn plan_decision(&self, plan_id: &str) -> Option<PlanDecisionKindV1> {
        self.decisions.get(plan_id).map(|d| d.value.decision)
    }
    fn check_lease(&self, transition: &TaskTransitionV1) -> Result<(), StoreError> {
        self.check_lease_of(&transition.writer, transition.epoch, transition.now_unix_ms)
    }

    /// [`Self::check_lease`] of the lease `writer` at `epoch` acting at `now_unix_ms`: a
    /// transition's, or an execution marker's.
    fn check_lease_of(&self, writer: &str, epoch: u64, now_unix_ms: u64) -> Result<(), StoreError> {
        if writer != self.writer || epoch != self.epoch {
            return Err(conflict(format!(
                "Task writer lease is expired or fenced: writer {} epoch {} is not the current \
                 writer {} epoch {}",
                writer, epoch, self.writer, self.epoch
            )));
        }
        // The current writer's operation may have read its clock before its own heartbeat
        // appended a later renewal: that is the same writer, not a clock moving backwards. It
        // is judged, and stamped (`writer_time`), at the last recorded time (ADR-0128).
        let time = self.lease_time(writer, epoch, now_unix_ms);
        if time >= self.lease_until {
            return Err(conflict(format!(
                "Task writer lease is expired or fenced: time {time} is not before the lease's \
                 expiry {} (last recorded {})",
                self.lease_until, self.last_time
            )));
        }
        Ok(())
    }

    /// The time a transition is recorded at: the current writer's own transition is never
    /// earlier than the last recorded event, which may be that writer's heartbeat renewal made
    /// through its other connection while this operation was in flight. Another writer's time
    /// is its own, so a premature takeover is still refused.
    fn writer_time(&self, transition: &TaskTransitionV1) -> u64 {
        self.lease_time(&transition.writer, transition.epoch, transition.now_unix_ms)
    }

    /// [`Self::writer_time`] of the lease `writer` at `epoch` acting at `now_unix_ms`.
    fn lease_time(&self, writer: &str, epoch: u64, now_unix_ms: u64) -> u64 {
        if writer == self.writer && epoch == self.epoch {
            now_unix_ms.max(self.last_time)
        } else {
            now_unix_ms
        }
    }

    /// Apply a lease's execution marker (`TaskExecutionStarted@1`, ADR-0153): the next event of
    /// the log, by the current lease, at a time not before the last recorded, never on a
    /// finished Task and once per lease. It changes nothing of the Task's result; it is folded
    /// into the projection as the epochs that began execution.
    fn apply_execution_started(
        &mut self,
        event: &RunEvent,
        marker: &task::execution_started::TaskExecutionStartedV1,
    ) -> Result<(), StoreError> {
        if event.sequence != self.next_sequence {
            return Err(conflict("Task event sequence has a gap or duplicate"));
        }
        if !event.artifact_refs.is_empty() {
            return Err(conflict("An execution marker references no artifact"));
        }
        let time = self.lease_time(&marker.writer, marker.epoch, marker.now_unix_ms);
        if time < self.last_time {
            return Err(conflict(
                "Task is finished or its policy clock moved backwards",
            ));
        }
        if matches!(self.phase, TaskPhaseV1::Finished { .. }) {
            return Err(conflict(
                "A finished Task begins no execution: its execution marker is refused",
            ));
        }
        self.check_lease_of(&marker.writer, marker.epoch, marker.now_unix_ms)?;
        let later_execution = !self.execution_epochs.is_empty();
        if !self.execution_epochs.insert(marker.epoch) {
            return Err(conflict("A lease begins its execution once"));
        }
        if later_execution {
            self.lifecycle_episode += 1;
        }
        self.last_time = time;
        self.next_sequence = event.sequence + 1;
        Ok(())
    }

    /// Apply what a started Attempt did about its Provider (`TaskProviderEvent@2`, ADR-0208):
    /// the next event of the log, by the current lease, at a time not before the last recorded,
    /// for an Attempt of that node that has started and has not settled. Capped re-ask
    /// admission also commits the verified ceilings within the existing reservation.
    fn apply_provider_event(
        &mut self,
        event: &RunEvent,
        value: &task::provider_event::TaskProviderEventV2,
    ) -> Result<(), StoreError> {
        if event.sequence != self.next_sequence {
            return Err(conflict("Task event sequence has a gap or duplicate"));
        }
        if !event.artifact_refs.is_empty() {
            return Err(conflict("A Provider event references no artifact"));
        }
        let time = self.lease_time(&value.writer, value.epoch, value.now_unix_ms);
        if time < self.last_time || matches!(self.phase, TaskPhaseV1::Finished { .. }) {
            return Err(conflict(
                "Task is finished or its policy clock moved backwards",
            ));
        }
        self.check_lease_of(&value.writer, value.epoch, value.now_unix_ms)?;
        let running = self
            .execution
            .as_ref()
            .and_then(|execution| {
                execution
                    .attempt_accounting()
                    .into_iter()
                    .find(|attempt| attempt.attempt_id == value.attempt_id)
            })
            .is_some_and(|attempt| {
                attempt.started
                    && attempt.settled_unix_ms.is_none()
                    && !attempt.released
                    && attempt.reservation.node == value.node
            });
        if !running {
            return Err(conflict(
                "A Provider event names a started, unsettled Attempt of its node",
            ));
        }
        use task::provider_event::ProviderEventV2;
        if let ProviderEventV2::CappedReplyReask { ceiling_tokens, .. } = &value.event {
            if self.provider_events.iter().any(|previous| {
                previous.attempt_id == value.attempt_id
                    && matches!(
                        previous.event,
                        ProviderEventV2::RetryWait { .. }
                            | ProviderEventV2::ReplyReasked { .. }
                            | ProviderEventV2::CappedReplyReask { .. }
                    )
            }) {
                return Err(conflict(
                    "Capped format repair requires the first call of its Attempt",
                ));
            }
            self.execution
                .as_mut()
                .expect("running Attempt")
                .charge_capped_reask(&value.attempt_id, value.epoch, time, *ceiling_tokens)?;
        } else if matches!(
            value.event,
            ProviderEventV2::RetryWait { .. } | ProviderEventV2::ReplyReasked { .. }
        ) && self.provider_events.iter().any(|previous| {
            previous.attempt_id == value.attempt_id
                && matches!(previous.event, ProviderEventV2::CappedReplyReask { .. })
        }) {
            return Err(conflict(
                "Capped format repair already spent its one re-ask",
            ));
        }
        self.provider_events.push(value.clone());
        self.last_time = time;
        self.next_sequence = event.sequence + 1;
        Ok(())
    }

    fn apply(
        &mut self,
        cas: &Cas,
        event: &RunEvent,
        transition: &TaskTransitionV1,
    ) -> Result<(), StoreError> {
        if event.sequence != self.next_sequence {
            return Err(conflict("Task event sequence has a gap or duplicate"));
        }
        let accounting_after_finish = match &transition.change {
            TaskChangeV1::LeaseTaken { .. }
            | TaskChangeV1::LeaseRenewed { .. }
            | TaskChangeV1::LeaseReleased {}
            | TaskChangeV1::DeliveryRecorded { .. }
            | TaskChangeV1::AdoptionObservationRecorded { .. }
            | TaskChangeV1::GateCleanup { .. }
            | TaskChangeV1::StorageSweep { .. }
            | TaskChangeV1::SourceRefreshed { .. } => true,
            TaskChangeV1::ExecutionRecorded { record_id } => matches!(
                execution::read_execution_record(cas, record_id)?.record,
                af_contracts::task::execution::TaskExecutionRecordV1::UsageObserved { .. }
            ),
            _ => false,
        };
        // The same writer's transition is judged and recorded at `writer_time`, never before
        // the last recorded event (ADR-0128). Another writer, or a stale epoch, keeps its own
        // time, so its earlier clock is still refused here.
        let time = self.writer_time(transition);
        if time < self.last_time
            || (matches!(self.phase, TaskPhaseV1::Finished { .. }) && !accounting_after_finish)
        {
            return Err(conflict(
                "Task is finished or its policy clock moved backwards",
            ));
        }
        if let TaskChangeV1::LeaseTaken {
            lease_until_unix_ms,
        } = transition.change
        {
            if transition.now_unix_ms < self.lease_until
                || self.epoch.checked_add(1) != Some(transition.epoch)
            {
                return Err(conflict(
                    "Task lease takeover is premature or has a stale epoch",
                ));
            }
            self.previous_writer = (self.last_time, self.lease_until);
            self.writer = transition.writer.clone();
            self.epoch = transition.epoch;
            self.lease_until = lease_until_unix_ms;
        } else {
            self.check_lease(transition)?;
            match &transition.change {
                TaskChangeV1::SourceRefreshed {
                    revision_id,
                    plan_id,
                    waiting,
                } => {
                    if self.prepared_plan_id.is_some() {
                        return Err(conflict("Cannot refresh a Task with a prepared opening"));
                    }
                    self.apply_source_refreshed(
                        cas,
                        revision_id,
                        plan_id.as_deref(),
                        *waiting,
                        time,
                    )?;
                }
                TaskChangeV1::DeliveryRecorded { record_id } => {
                    self.apply_delivery(cas, record_id)?;
                }
                TaskChangeV1::AdoptionObservationRecorded { observation_id } => {
                    let value: task::optimization_light::OptimizationAdoptionObservationV1 =
                        payload(
                            cas,
                            observation_id,
                            task::optimization_light::OPTIMIZATION_ADOPTION_OBSERVATION_V1,
                        )?;
                    value.validate().map_err(conflict)?;
                    if self
                        .adoption_observations
                        .iter()
                        .any(|(id, existing)| id == observation_id || existing == &value)
                    {
                        return Err(conflict("Duplicate adoption observation"));
                    }
                    self.adoption_observations
                        .push((observation_id.clone(), value));
                }
                TaskChangeV1::ExecutionRecorded { record_id } => {
                    self.apply_execution(cas, record_id, time)?;
                }
                TaskChangeV1::RunReported { report_id } => {
                    self.apply_run_report(cas, report_id)?;
                }
                TaskChangeV1::Opened { .. } | TaskChangeV1::LeaseTaken { .. } => {
                    return Err(conflict("Task already exists"));
                }
                // Housekeeping (ADR-0144): recorded, never part of the result. A Task cancelled
                // or abandoned after its gate published is cleaned up too, in whatever phase
                // it stopped.
                TaskChangeV1::GateCleanup { cleanup } => {
                    cleanup.validate(&self.task_id).map_err(conflict)?;
                    self.gate_cleanups.push(cleanup.clone());
                }
                // An observation of the run that ended with the sweep, in whatever phase that
                // run left the Task (ADR-0144); never part of its result.
                TaskChangeV1::StorageSweep { sweep } => {
                    sweep.validate().map_err(conflict)?;
                    self.storage_sweeps.push(sweep.clone());
                }
                // A projection stops at the tombstone (ADR-0135); no transition ever applies it.
                TaskChangeV1::TaskCollected { collected } => {
                    return Err(StoreError::Collected {
                        task_id: collected.task_id.clone(),
                        collected_unix_ms: collected.collected_unix_ms,
                    });
                }
                TaskChangeV1::LeaseRenewed {
                    lease_until_unix_ms,
                } => {
                    if *lease_until_unix_ms <= self.lease_until {
                        return Err(conflict("Task lease renewal must advance expiry"));
                    }
                    self.lease_until = *lease_until_unix_ms;
                }
                TaskChangeV1::LeaseReleased {} => {
                    if self
                        .execution
                        .as_ref()
                        .is_some_and(|e| !e.pending_attempts().is_empty())
                    {
                        return Err(conflict(
                            "Cannot release a Task lease with pending Attempts",
                        ));
                    }
                    self.lease_until = time;
                }
                TaskChangeV1::PlanProposed { plan_id } => {
                    if self.admitted || self.execution.is_some() {
                        return Err(conflict("Cannot replace an executing Task plan"));
                    }
                    if self
                        .prepared_plan_id
                        .as_ref()
                        .is_some_and(|id| id != plan_id)
                    {
                        return Err(conflict("Plan proposal differs from the prepared opening"));
                    }
                    let plan = plan(cas, plan_id, self)?;
                    self.prepared_plan_id = None;
                    self.phase = if plan.requires_developer_approval() {
                        TaskPhaseV1::Waiting {
                            reason: TaskWaitingReasonV1::NeedsPlanReview,
                        }
                    } else {
                        TaskPhaseV1::Ready {}
                    };
                    self.plan_id = Some(plan_id.clone());
                    self.resume_phase = None;
                }
                TaskChangeV1::PlanningCompleted {
                    bootstrap_plan_id,
                    proposal_id,
                    revision_id,
                    plan_id,
                } => {
                    self.apply_planning_completed(
                        cas,
                        bootstrap_plan_id,
                        proposal_id,
                        revision_id,
                        plan_id,
                        time,
                    )?;
                }
                TaskChangeV1::PlanDecided {
                    decision_id,
                    valid_until_unix_ms,
                } => {
                    let decision: PlanDecisionV1 =
                        payload(cas, decision_id, task::PLAN_DECISION_V1)?;
                    decision.validate().map_err(conflict)?;
                    if self.admitted
                        || self.plan_id.as_ref() != Some(&decision.plan_id)
                        || decision.task_revision_id != self.revision_id
                        || decision.policy_id != self.revision.authority.policy_id
                        || self.decisions.contains_key(&decision.plan_id)
                    {
                        return Err(conflict(
                            "Developer decision is stale, duplicated or mismatched",
                        ));
                    }
                    self.decisions.insert(
                        decision.plan_id.clone(),
                        Decision {
                            artifact_id: decision_id.clone(),
                            value: decision,
                            valid_until: *valid_until_unix_ms,
                            revocation: None,
                            event: event.clone(),
                        },
                    );
                }
                TaskChangeV1::ApprovalRevoked {
                    decision_id,
                    reason,
                    revocation_id,
                } => {
                    let decision = self
                        .decisions
                        .values_mut()
                        .find(|d| &d.artifact_id == decision_id)
                        .ok_or_else(|| conflict("Unknown Task approval"))?;
                    let revocation: PlanDecisionV1 =
                        payload(cas, revocation_id, task::PLAN_DECISION_V1)?;
                    revocation.validate().map_err(conflict)?;
                    if revocation.decision != PlanDecisionKindV1::Rejected
                        || revocation.task_revision_id != self.revision_id
                        || revocation.plan_id != decision.value.plan_id
                        || revocation.policy_id != self.revision.authority.policy_id
                        || revocation.reason != *reason
                    {
                        return Err(conflict(
                            "Revocation proof changed its exact plan, Task, authority or reason",
                        ));
                    }
                    decision.revocation = Some((revocation, event.clone()));
                    if self.plan_id.as_ref() == Some(&decision.value.plan_id) {
                        self.admitted = false;
                        self.phase = TaskPhaseV1::Waiting {
                            reason: TaskWaitingReasonV1::NeedsPlanReview,
                        };
                        self.resume_phase = None;
                    }
                }
                TaskChangeV1::PlanAdmitted { plan_id } => {
                    if !matches!(
                        self.phase,
                        TaskPhaseV1::Ready {}
                            | TaskPhaseV1::Waiting {
                                reason: TaskWaitingReasonV1::NeedsPlanReview
                            }
                    ) {
                        return Err(conflict(
                            "Task plan admission cannot bypass another pause or restart running work",
                        ));
                    }
                    if self.plan_id.as_ref() != Some(plan_id) {
                        return Err(conflict("Task plan admission is stale"));
                    }
                    self.check_approval(cas, time)?;
                    self.admitted = true;
                    // The wall clock starts at the first admission and never again.
                    self.clock_started_unix_ms.get_or_insert(time);
                    self.phase = TaskPhaseV1::Running {};
                    self.resume_phase = None;
                }
                TaskChangeV1::Waiting { reason } => {
                    if self.resume_phase.is_some() {
                        return Err(conflict("Task is already waiting"));
                    }
                    if *reason == TaskWaitingReasonV1::NeedsPlanReview {
                        return Err(conflict(
                            "Plan waiting is derived from a persisted proposal",
                        ));
                    }
                    self.resume_phase = Some(self.phase.clone());
                    self.phase = TaskPhaseV1::Waiting { reason: *reason };
                }
                TaskChangeV1::Resumed {} => {
                    if self.gate_rejected() {
                        return Err(conflict("A rejected Gate Decision cannot resume execution"));
                    }
                    let prior = self
                        .resume_phase
                        .take()
                        .ok_or_else(|| conflict("Task has no resumable pause"))?;
                    if self.admitted {
                        self.check_approval(cas, time)?;
                    }
                    self.phase = prior;
                    self.lifecycle_episode += 1;
                }
                TaskChangeV1::RecordingResumed {
                    task_revision_id,
                    plan_id,
                    report_id,
                } => {
                    let recovery = self.validate_recording_resume(
                        cas,
                        task_revision_id,
                        plan_id,
                        report_id,
                        time,
                    )?;
                    self.check_plan_decision(cas, time)?;
                    self.lifecycle_episode += 1;
                    self.recording_recovery = Some(recovery);
                    self.resume_phase = None;
                    self.phase = TaskPhaseV1::Running {};
                }
                TaskChangeV1::Finished { result_id } => {
                    if self
                        .execution
                        .as_ref()
                        .is_some_and(|execution| !execution.pending_attempts().is_empty())
                    {
                        return Err(conflict(
                            "Task must settle or release every pending Attempt before finishing",
                        ));
                    }
                    let result: TaskResultV1 = payload(cas, result_id, task::TASK_RESULT_V1)?;
                    result.validate().map_err(conflict)?;
                    if self.gate_rejected() != (result.domain_conclusion == "gate_rejected")
                        || (self.gate_rejected()
                            && (result.acceptance != TaskAcceptanceV1::Unsatisfied
                                || result.execution == task::TaskExecutionV1::Completed
                                || self.run_reports.is_empty()))
                    {
                        return Err(conflict(
                            "Task result differs from the native Gate Decision",
                        ));
                    }
                    if result.acceptance == TaskAcceptanceV1::Satisfied
                        && matches!(self.phase, TaskPhaseV1::Waiting { .. })
                    {
                        return Err(conflict("A waiting Task cannot claim satisfied acceptance"));
                    }
                    if result.acceptance == TaskAcceptanceV1::Satisfied
                        && self.has_recording_recovery()
                    {
                        return Err(conflict(
                            "A recording-only Task cannot claim satisfied acceptance",
                        ));
                    }
                    if let Some(execution) = &self.execution {
                        if execution.budget.breached()
                            && (result.execution != task::TaskExecutionV1::Exhausted
                                || result.acceptance == TaskAcceptanceV1::Satisfied)
                        {
                            return Err(conflict(
                                "Task result predates its committed resource exhaustion",
                            ));
                        }
                        let expected_outputs: BTreeMap<_, _> = execution
                            .graph
                            .outputs
                            .iter()
                            .filter_map(|(name, address)| {
                                execution
                                    .outputs
                                    .get(&address.node)
                                    .and_then(|(_, receipt)| receipt.outputs.get(&address.port))
                                    .map(|value| (name.clone(), value.clone()))
                            })
                            .collect();
                        let mut expected_evidence: BTreeSet<_> = execution
                            .graph
                            .coverage
                            .values()
                            .filter_map(|address| {
                                execution
                                    .outputs
                                    .get(&address.node)
                                    .and_then(|(_, receipt)| receipt.outputs.get(&address.port))
                            })
                            .flat_map(|port| port.artifact_ids.iter().cloned())
                            .collect();
                        review_integration::require_native_successors(cas, self, &result)?;
                        if let Some(id) =
                            review_integration::native_review_conclusion(cas, self, &result)?
                        {
                            expected_evidence.insert(id);
                        }
                        let outputs_match = result.outputs == expected_outputs
                            || valid_exact_optimization_result_refinement(
                                cas,
                                &self.task_id,
                                &expected_outputs,
                                &result.outputs,
                            )?;
                        if !outputs_match || result.evidence != expected_evidence {
                            return Err(conflict(
                                "Task result does not retain its exact admitted public outputs and evidence",
                            ));
                        }
                    }
                    if result.task_revision_id != self.revision_id {
                        return Err(conflict("Task result is stale"));
                    }
                    if result.acceptance == TaskAcceptanceV1::Satisfied {
                        let current = plan(
                            cas,
                            self.plan_id
                                .as_deref()
                                .ok_or_else(|| conflict("Task has no plan"))?,
                            self,
                        )?;
                        if current.preparation.is_some() {
                            return Err(conflict(
                                "Planning cannot satisfy business Task acceptance",
                            ));
                        }
                        if !self.admitted {
                            return Err(conflict("Unadmitted Task cannot satisfy acceptance"));
                        }
                        for (name, required) in &self.revision.required_outputs {
                            let output = result.outputs.get(name).ok_or_else(|| {
                                conflict(format!("Task result is missing {name}"))
                            })?;
                            if output.artifact_type != required.artifact_type
                                || output.cardinality != required.cardinality
                                || output.artifact_ids.is_empty()
                            {
                                return Err(conflict(format!(
                                    "Task result has incompatible output {name}"
                                )));
                            }
                        }
                    }
                    self.phase = TaskPhaseV1::Finished {
                        result_id: result_id.clone(),
                    };
                }
            }
        }
        self.last_time = time;
        self.next_sequence = event.sequence + 1;
        Ok(())
    }

    fn check_approval(&self, cas: &Cas, time: u64) -> Result<(), StoreError> {
        self.check_plan_decision(cas, time)?;
        let deadline = self.deadline_at(time);
        if deadline > af_contracts::json::SAFE_INTEGER_MAX as u64 {
            return Err(conflict(
                "Task execution deadline exceeds the supported range",
            ));
        }
        if time >= deadline {
            return Err(conflict("Task plan deadline expired"));
        }
        Ok(())
    }

    // Recording a conclusion still requires a current developer decision, but cannot grant
    // another execution effect by extending the plan deadline.
    fn check_plan_decision(&self, cas: &Cas, time: u64) -> Result<ExecutionPlan, StoreError> {
        let id = self
            .plan_id
            .as_ref()
            .ok_or_else(|| conflict("Task has no plan"))?;
        let plan = plan(cas, id, self)?;
        if let Some(decision) = self.decisions.get(id) {
            if decision.revocation.is_some()
                || time >= decision.valid_until
                || !decision.value.approves(id, &plan)
            {
                return Err(conflict(
                    "Task plan approval is rejected, revoked, expired or stale",
                ));
            }
        } else if plan.requires_developer_approval() {
            return Err(conflict("Generated Task plan needs developer review"));
        }
        Ok(plan)
    }
}

/// The canonical fold shared by archived-prefix and bounded wake replay. A caller may
/// continue only a previously checked projection; no serialized TaskProjection is admitted.
fn fold_task_event(
    cas: &Cas,
    task_id: &str,
    state: &mut Option<TaskProjection>,
    event: &RunEvent,
    verified: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    if event.run_id != task_run_id(task_id)? {
        return Err(conflict("Foreign Task event"));
    }
    // A lease's execution marker, the log's one event kind beside its transitions.
    if event.event_type == EventType::TaskExecutionStartedV1 {
        let marker = read_execution_started(event)?;
        state
            .as_mut()
            .ok_or_else(|| conflict("Task execution marker precedes genesis"))?
            .apply_execution_started(event, &marker)?;
        return Ok(());
    }
    // A gate retry reopens a finished Task at its failed gates (`TaskGateRetried@1`).
    if gate_retry::is_gate_retried(event) {
        let retry = gate_retry::read_gate_retried(event)?;
        for id in retry.artifact_refs() {
            if verified.insert(id.clone()) {
                cas.verify(&id)
                    .map_err(|error| artifact_read_error(&id, error))?;
            }
        }
        state
            .as_mut()
            .ok_or_else(|| conflict("Task gate retry precedes genesis"))?
            .apply_gate_retried(cas, event, &retry)?;
        return Ok(());
    }
    if event.event_type == EventType::TaskGateDecidedV1 {
        let value = journal::read_gate_decision(event)?;
        state
            .as_mut()
            .ok_or_else(|| conflict("Task Gate Decision precedes genesis"))?
            .apply_gate_decision(cas, event, &value)?;
        return Ok(());
    }
    if event.event_type == EventType::TaskProviderEventV2 {
        let value = read_provider_event(event)?;
        state
            .as_mut()
            .ok_or_else(|| conflict("Task Provider event precedes genesis"))?
            .apply_provider_event(event, &value)?;
        return Ok(());
    }
    if !matches!(event.event_type, EventType::TaskTransitionV7) {
        return Err(conflict("Task log contains a foreign event"));
    }
    let transition = read_task_transition(event)?;
    let expected = references(cas, &transition.change, state.as_ref())?;
    if expected != event.artifact_refs {
        return Err(conflict(
            "Task event references disagree with its typed payload",
        ));
    }
    for id in &expected {
        if verified.insert(id.clone()) {
            cas.verify(id)
                .map_err(|error| artifact_read_error(id, error))?;
        }
    }
    if let Some(state) = state {
        state.apply(cas, event, &transition)?;
    } else if let TaskChangeV1::Opened {
        revision_id,
        lease_until_unix_ms,
        prepared_plan,
    } = &transition.change
    {
        let revision = revision(cas, revision_id)?;
        if revision.task_id != task_id
            || revision.revision != 1
            || event.sequence != 0
            || transition.epoch != 1
        {
            return Err(conflict("Invalid Task genesis"));
        }
        *state = Some(TaskProjection {
            task_id: task_id.into(),
            lifecycle_episode: 1,
            revision_id: revision_id.clone(),
            revision,
            plan_id: None,
            prepared_plan_id: prepared_plan.as_ref().map(|plan| plan.plan_id.clone()),
            phase: TaskPhaseV1::Submitted {},
            admitted: false,
            next_sequence: 1,
            writer: transition.writer,
            epoch: 1,
            lease_until: *lease_until_unix_ms,
            last_time: transition.now_unix_ms,
            previous_writer: (transition.now_unix_ms, *lease_until_unix_ms),
            resume_phase: None,
            gate_decision: None,
            recording_recovery: None,
            recording_report: None,
            decisions: BTreeMap::new(),
            artifact_refs: BTreeSet::new(),
            observed_artifacts: BTreeSet::new(),
            observed_runs: BTreeMap::new(),
            execution: None,
            planning: None,
            deliveries: Vec::new(),
            adoption_observations: Vec::new(),
            run_reports: Vec::new(),
            gate_cleanups: Vec::new(),
            storage_sweeps: Vec::new(),
            execution_epochs: BTreeSet::new(),
            gate_retries: Vec::new(),
            plan_clock_origin_unix_ms: prepared_plan
                .as_ref()
                .map_or(transition.now_unix_ms, |plan| plan.planned_unix_ms),
            clock_started_unix_ms: None,
            provider_events: Vec::new(),
        });
    } else {
        return Err(conflict("Task transition precedes genesis"));
    }
    Ok(())
}

impl EventStore {
    /// Enumerate only validated common Task streams; Review run IDs are not Task labels.
    pub fn task_ids(&self, cas: &Cas) -> Result<Vec<String>, StoreError> {
        self.map_tasks(cas, |task| task.task_id)
    }

    /// Visit only recorded execution transitions, through SQLite's partial event index.
    /// This is a discovery path, not a projection or admission: consumers must validate the
    /// selected Task before using a record. Lease-only history is never replayed here.
    /// A checked display must capture `database_observation` before calling this method and
    /// compare after all dependent reads: returned rows alone cannot fence new matching rows.
    /// The statement and its read snapshot are dropped before this method returns.
    pub fn visit_task_execution_history(
        &self,
        cas: &Cas,
        mut visit: impl FnMut(&str, af_contracts::task::execution::TaskExecutionRecordV1),
    ) -> Result<(), StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT run_id, event_id, sequence, type, occurred_at, node_id, attempt_id,
                    causation_id, correlation_id, artifact_refs, payload
             FROM events WHERE type = 'TaskTransition@7'
               AND json_extract(payload, '$.change.kind') = 'execution_recorded'
             ORDER BY run_id, sequence",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                super::StoredEventRow {
                    event_id: row.get(1)?,
                    sequence: row.get(2)?,
                    event_type: row.get(3)?,
                    occurred_at: row.get(4)?,
                    node_id: row.get(5)?,
                    attempt_id: row.get(6)?,
                    causation_id: row.get(7)?,
                    correlation_id: row.get(8)?,
                    artifact_refs: row.get(9)?,
                    payload: row.get(10)?,
                },
            ))
        })?;
        for row in rows {
            let (run_id, row) = row?;
            if !run_id.starts_with("task:") || self.run_tombstone(&run_id)?.is_some() {
                continue;
            }
            let event = super::decode_stored_event(&run_id, row)?;
            let transition = read_task_transition(&event)?;
            let TaskChangeV1::ExecutionRecorded { record_id } = transition.change else {
                return Err(conflict("Execution history index returned another change"));
            };
            let record: af_contracts::task::execution::TaskExecutionRecordV1 = payload(
                cas,
                &record_id,
                af_contracts::task::execution::TASK_EXECUTION_RECORD_V5,
            )?;
            record.validate().map_err(conflict)?;
            visit(&run_id, record);
        }
        Ok(())
    }

    /// A Task label from its immutable opening, with exact run/revision identity checks.
    /// It does not claim the rest of the Task is validated.
    pub fn task_label_for_run(&self, cas: &Cas, run_id: &str) -> Result<String, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT event_id,sequence,type,occurred_at,node_id,attempt_id,
                    causation_id,correlation_id,artifact_refs,payload
             FROM events WHERE run_id=?1 AND sequence=0",
                [run_id],
                |row| {
                    Ok(super::StoredEventRow {
                        event_id: row.get(0)?,
                        sequence: row.get(1)?,
                        event_type: row.get(2)?,
                        occurred_at: row.get(3)?,
                        node_id: row.get(4)?,
                        attempt_id: row.get(5)?,
                        causation_id: row.get(6)?,
                        correlation_id: row.get(7)?,
                        artifact_refs: row.get(8)?,
                        payload: row.get(9)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| conflict("Empty Task stream"))?;
        let event = super::decode_stored_event(run_id, row)?;
        let TaskChangeV1::Opened { revision_id, .. } = read_task_transition(&event)?.change else {
            return Err(conflict("Task stream does not begin with Opened"));
        };
        let task = revision(cas, &revision_id)?;
        if event.sequence != 0 || task_run_id(&task.task_id)? != run_id {
            return Err(conflict("Task stream identity differs from its revision"));
        }
        Ok(task.task_id)
    }

    /// Project each Task once, in label order, and retain only the caller's mapped value.
    /// Every stream still passes full replay and fresh artifact validation. A listing can
    /// consume that checked projection without retaining all Tasks or projecting them again.
    pub fn map_tasks<T>(
        &self,
        cas: &Cas,
        mut map: impl FnMut(TaskProjection) -> T,
    ) -> Result<Vec<T>, StoreError> {
        let mut ids = BTreeSet::new();
        for run_id in self.run_ids()? {
            // A collected Task is listed by `collected_tasks`; its projection stops at the
            // tombstone and its artifacts may be gone (ADR-0135).
            if !run_id.starts_with("task:") || self.run_tombstone(&run_id)?.is_some() {
                continue;
            }
            let events = self.replay(&run_id)?;
            let first = events
                .first()
                .ok_or_else(|| conflict("Empty Task stream"))?;
            let transition: TaskTransitionV1 = serde_json::from_value(first.payload.clone())
                .map_err(|e| conflict(e.to_string()))?;
            let TaskChangeV1::Opened { revision_id, .. } = transition.change else {
                return Err(conflict("Task stream does not begin with Opened"));
            };
            // A revision the sweep removed between the tombstone check and this read belongs
            // to a Task collected meanwhile: skipped here, listed from its tombstone.
            let task = match revision(cas, &revision_id) {
                Err(StoreError::Artifact(_) | StoreError::ArtifactIo { .. })
                    if self.run_tombstone(&run_id)?.is_some() =>
                {
                    continue;
                }
                other => other?,
            };
            if task_run_id(&task.task_id)? != run_id {
                return Err(conflict("Task stream identity differs from its revision"));
            }
            ids.insert(task.task_id);
        }
        let mut mapped = Vec::with_capacity(ids.len());
        for id in ids {
            match self.task_projection(cas, &id) {
                // Collected between the walk above and this projection: it is a tombstone's
                // now, and `collected_tasks` read after this call lists it (ADR-0135).
                Err(StoreError::Collected { .. }) => continue,
                Err(error) => return Err(error),
                Ok(task) => {
                    let task = task.ok_or_else(|| conflict("Task disappeared"))?;
                    mapped.push(map(task));
                }
            }
        }
        Ok(mapped)
    }

    pub fn task_projection(
        &self,
        cas: &Cas,
        task_id: &str,
    ) -> Result<Option<TaskProjection>, StoreError> {
        let _span = af_contracts::perf_trace::span(af_contracts::perf_trace::Phase::TaskProjection);
        let ((projected, runs), reads) = cas
            .track_reads(|| self.track_replays(|| self.task_projection_uncollected(cas, task_id)));
        let projected = projected.map(|state| {
            state.map(|mut state| {
                state.observed_artifacts.extend(reads);
                state.observed_runs.extend(
                    runs.into_iter()
                        .filter(|(run, _)| task_run_id(task_id).ok().as_ref() != Some(run)),
                );
                *self.task_cache.borrow_mut() = Some(state.clone());
                state
            })
        });
        match projected {
            // A sweep may have removed this Task's artifacts between the tombstone check and
            // the reads: a Task collected meanwhile is reported as collected, never as corrupt
            // (ADR-0135). Any other missing artifact stays the error it is.
            Err(error @ (StoreError::Artifact(_) | StoreError::ArtifactIo { .. })) => {
                match self.task_tombstone(task_id)? {
                    Some(collected) => Err(StoreError::Collected {
                        task_id: collected.task_id,
                        collected_unix_ms: collected.collected_unix_ms,
                    }),
                    None => Err(error),
                }
            }
            other => other,
        }
    }

    /// Whether a previously validated projection still observes the same Task prefix.
    /// Every observed artifact is read and verified anew, even with no SQLite notification.
    /// The second watermark read catches a writer committing while those checks ran. This
    /// is an observation only: it grants no lease, admission or publication capability.
    pub fn task_observation_unchanged(
        &self,
        cas: &Cas,
        task: &TaskProjection,
    ) -> Result<bool, StoreError> {
        self.task_observation_unchanged_with(cas, task, &BTreeMap::new(), || Ok(()))
    }

    /// Verify additional display reads inside the same watermark bracket as the projection.
    /// The callback must verify every artifact contributing to the reused display. The
    /// additional display stream prefixes are checked on both sides. The final check runs
    /// after all of those reads, so a concurrent completion cannot preserve stale status.
    pub fn task_observation_unchanged_with(
        &self,
        cas: &Cas,
        task: &TaskProjection,
        display_runs: &BTreeMap<String, u64>,
        verify_display: impl FnOnce() -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        let run_id = task_run_id(&task.task_id)?;
        let expected = task.next_sequence.checked_sub(1);
        if self.latest_run_sequence(&run_id)? != expected
            || !self.observed_runs_unchanged(task)?
            || !self.replayed_prefixes_unchanged(display_runs)?
            || self.task_tombstone(&task.task_id)?.is_some()
        {
            return Ok(false);
        }
        for id in task.observed_artifacts.union(&task.artifact_refs) {
            if let Err(error) = cas.verify(id) {
                if self.task_tombstone(&task.task_id)?.is_some() {
                    return Ok(false);
                }
                return Err(artifact_read_error(id, error));
            }
        }
        verify_display()?;
        Ok(self.latest_run_sequence(&run_id)? == expected
            && self.observed_runs_unchanged(task)?
            && self.replayed_prefixes_unchanged(display_runs)?)
    }

    fn observed_runs_unchanged(&self, task: &TaskProjection) -> Result<bool, StoreError> {
        self.replayed_prefixes_unchanged(&task.observed_runs)
    }

    fn replayed_prefixes_unchanged(
        &self,
        runs: &BTreeMap<String, u64>,
    ) -> Result<bool, StoreError> {
        for (run, count) in runs {
            if self.latest_run_sequence(run)? != count.checked_sub(1) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn task_projection_uncollected(
        &self,
        cas: &Cas,
        task_id: &str,
    ) -> Result<Option<TaskProjection>, StoreError> {
        self.task_projection_through(cas, task_id, None)
    }

    /// Rebuild a checked current-format log prefix for read-only archived-plan inspection.
    /// The inclusive sequence is evidence selection, never execution or lease authority.
    /// Continue a checked prefix by exactly one checked event, using the canonical fold.
    /// This grants no mutation authority. The caller must revalidate source/CAS before commit.
    pub fn advance_task_projection(
        &self,
        cas: &Cas,
        task_id: &str,
        mut previous: Option<TaskProjection>,
        event: &RunEvent,
    ) -> Result<TaskProjection, StoreError> {
        if previous.as_ref().is_some_and(|s| s.task_id != task_id) {
            return Err(conflict("Foreign Task prefix"));
        }
        let mut verified = BTreeSet::new();
        fold_task_event(cas, task_id, &mut previous, event, &mut verified)?;
        let mut state = previous.ok_or_else(|| conflict("Missing Task genesis"))?;
        state.artifact_refs.extend(verified);
        Ok(state)
    }

    pub fn task_projection_at_sequence(
        &self,
        cas: &Cas,
        task_id: &str,
        sequence: u64,
    ) -> Result<Option<TaskProjection>, StoreError> {
        self.task_projection_through(cas, task_id, Some(sequence))
    }

    fn task_projection_through(
        &self,
        cas: &Cas,
        task_id: &str,
        through: Option<u64>,
    ) -> Result<Option<TaskProjection>, StoreError> {
        #[cfg(test)]
        PROJECTION_CALLS.with(|calls| calls.set(calls.get() + 1));
        // A collected Task's projection stops at its tombstone: none of its artifacts is read,
        // so one a sweep removed is never reported as corruption (ADR-0135).
        if let Some(collected) = self.task_tombstone(task_id)? {
            return Err(StoreError::Collected {
                task_id: collected.task_id,
                collected_unix_ms: collected.collected_unix_ms,
            });
        }
        let mut state = self
            .task_cache
            .borrow()
            .as_ref()
            .filter(|state| through.is_none() && state.task_id == task_id)
            .cloned();
        if let Some(cached) = &state
            && !self.observed_runs_unchanged(cached)?
        {
            state = None;
        }
        let mut verified = BTreeSet::new();
        // Cached prefix is only a parse memo. Revalidate current revision/plan bytes on every
        // access; a removed or corrupted active artifact must never inherit cached authority.
        if let Some(state) = &state {
            execution::owned::validate_cached(cas, state)?;
            if state.planning.is_some() {
                state.planning_proof(cas)?;
            }
            let mut active_refs = BTreeSet::new();
            revision_references(cas, &state.revision_id, &mut active_refs)?;
            if revision(cas, &state.revision_id)? != state.revision {
                return Err(conflict("Cached Task revision changed identity"));
            }
            if let Some(id) = state.plan_id.as_ref().or(state.prepared_plan_id.as_ref()) {
                plan(cas, id, state)?;
                active_refs.extend(references(
                    cas,
                    &TaskChangeV1::PlanProposed {
                        plan_id: id.clone(),
                    },
                    Some(state),
                )?);
                if let Some(decision) = state.decisions.get(id) {
                    let current: PlanDecisionV1 =
                        payload(cas, &decision.artifact_id, task::PLAN_DECISION_V1)?;
                    if current != decision.value {
                        return Err(conflict("Cached approval changed identity"));
                    }
                    active_refs.extend(references(
                        cas,
                        &TaskChangeV1::PlanDecided {
                            decision_id: decision.artifact_id.clone(),
                            valid_until_unix_ms: decision.valid_until,
                        },
                        Some(state),
                    )?);
                }
            }
            if let TaskPhaseV1::Finished { result_id } = &state.phase {
                active_refs.extend(references(
                    cas,
                    &TaskChangeV1::Finished {
                        result_id: result_id.clone(),
                    },
                    Some(state),
                )?);
            }
            for (id, recorded) in &state.deliveries {
                let value: task::delivery::TaskDeliveryRecordV1 =
                    payload(cas, id, task::delivery::TASK_DELIVERY_RECORD_V1)?;
                if &value != recorded {
                    return Err(conflict("Cached Task delivery changed identity"));
                }
                active_refs.extend(references(
                    cas,
                    &TaskChangeV1::DeliveryRecorded {
                        record_id: id.clone(),
                    },
                    Some(state),
                )?);
            }
            for (id, recorded) in &state.adoption_observations {
                let value: task::optimization_light::OptimizationAdoptionObservationV1 = payload(
                    cas,
                    id,
                    task::optimization_light::OPTIMIZATION_ADOPTION_OBSERVATION_V1,
                )?;
                if &value != recorded {
                    return Err(conflict("Cached adoption observation changed identity"));
                }
                active_refs.extend(references(
                    cas,
                    &TaskChangeV1::AdoptionObservationRecorded {
                        observation_id: id.clone(),
                    },
                    Some(state),
                )?);
            }
            active_refs.extend(state.recording_recovery_refs(cas)?);
            active_refs.extend(state.artifact_refs.iter().cloned());
            active_refs.extend(state.observed_artifacts.iter().cloned());
            for id in active_refs {
                cas.verify(&id)
                    .map_err(|error| artifact_read_error(&id, error))?;
                verified.insert(id);
            }
        }
        let first = state.as_ref().map_or(0, |state| state.next_sequence);
        for event in self
            .replay_from(&task_run_id(task_id)?, first)?
            .into_iter()
            .take_while(|event| through.is_none_or(|last| event.sequence <= last))
        {
            fold_task_event(cas, task_id, &mut state, &event, &mut verified)?;
        }
        if let Some(state) = &mut state {
            state.artifact_refs = verified;
        }
        Ok(state)
    }

    fn append_task_transition(
        &mut self,
        cas: &Cas,
        task_id: &str,
        transition: TaskTransitionV1,
    ) -> Result<RunEvent, StoreError> {
        self.append_task_transition_with_owned_prefix(cas, task_id, transition, None)
    }

    fn append_task_transition_with_owned_prefix(
        &mut self,
        cas: &Cas,
        task_id: &str,
        transition: TaskTransitionV1,
        owned_prefix: Option<(u64, Option<(String, u64)>)>,
    ) -> Result<RunEvent, StoreError> {
        let state = self.task_projection(cas, task_id)?;
        self.append_task_transition_from_state(cas, task_id, transition, owned_prefix, state)
    }

    // The caller supplies only a projection checked in this operation, after its last domain
    // callback. Publication still verifies new references and fences the exact SQL prefix.
    fn append_task_transition_from_state(
        &mut self,
        cas: &Cas,
        task_id: &str,
        transition: TaskTransitionV1,
        owned_prefix: Option<(u64, Option<(String, u64)>)>,
        state: Option<TaskProjection>,
    ) -> Result<RunEvent, StoreError> {
        self.append_task_transition_from_state_with_deadline(
            cas,
            task_id,
            transition,
            owned_prefix,
            state,
            None,
        )
    }

    fn append_task_transition_from_state_with_deadline(
        &mut self,
        cas: &Cas,
        task_id: &str,
        transition: TaskTransitionV1,
        owned_prefix: Option<(u64, Option<(String, u64)>)>,
        state: Option<TaskProjection>,
        valid_until_bound: Option<u64>,
    ) -> Result<RunEvent, StoreError> {
        self.append_task_transition_once(
            cas,
            task_id,
            transition,
            owned_prefix,
            state,
            true,
            valid_until_bound,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_task_transition_once(
        &mut self,
        cas: &Cas,
        task_id: &str,
        transition: TaskTransitionV1,
        owned_prefix: Option<(u64, Option<(String, u64)>)>,
        state: Option<TaskProjection>,
        retry_renewal: bool,
        valid_until_bound: Option<u64>,
    ) -> Result<RunEvent, StoreError> {
        // Retain only the identity/prefix needed to prove a renewal-only race. Domain
        // callbacks are never repeated and owned cross-log transactions keep their fence.
        let retry_from = state
            .as_ref()
            .filter(|_| {
                retry_renewal
                    && matches!(transition.change, TaskChangeV1::ExecutionRecorded { .. })
                    && owned_prefix
                        .as_ref()
                        .is_none_or(|(_, review)| review.is_none())
            })
            .map(|s| (s.writer.clone(), s.epoch, s.next_sequence));
        let mut transition = transition;
        if let Some(state) = &state {
            // Stamped before it is persisted, so the log stays monotonic and replays unchanged.
            transition.now_unix_ms = state.writer_time(&transition);
        }
        let (event_type, value) = journal::encode_transition(&transition)?;
        let first = state.as_ref().map_or(0, |s| s.next_sequence);
        if owned_prefix
            .as_ref()
            .is_some_and(|(expected, _)| *expected != first)
        {
            return Err(conflict("Owned completion lost its Task prefix"));
        }
        let owned_record = if let TaskChangeV1::ExecutionRecorded { record_id } = &transition.change
        {
            execution::owned::is_owned_record(
                &execution::read_execution_record(cas, record_id)?.record,
            )
        } else {
            false
        };
        let valid_until = if let TaskChangeV1::LeaseRenewed { .. } = &transition.change {
            // Recheck expiry inside the write transaction: a renewal that waited for the
            // database's write lock must not extend a lease that expired meanwhile (ADR-0128).
            state.as_ref().map(|state| state.lease_until)
        } else if owned_record || matches!(transition.change, TaskChangeV1::RecordingResumed { .. })
        {
            state.as_ref().map(|state| {
                state.lease_until.min(
                    state
                        .plan_id
                        .as_ref()
                        .and_then(|id| state.decisions.get(id))
                        .map_or(u64::MAX, |decision| decision.valid_until),
                )
            })
        } else {
            None
        };
        let valid_until = match (valid_until, valid_until_bound) {
            (Some(existing), Some(bound)) => Some(existing.min(bound)),
            (existing, bound) => existing.or(bound),
        };
        let refs = references(cas, &transition.change, state.as_ref())?;
        let run_id = task_run_id(task_id)?;
        let event = NewEvent::new(event_type, value.clone()).referencing(refs);
        // The projection this transition leaves: what the commit observer is told beside it.
        let mut applied = None;
        if let Some(mut state) = state {
            state.apply(
                cas,
                &RunEvent {
                    run_id: run_id.clone(),
                    event_id: super::derive_event_id(&run_id, first as i64),
                    sequence: first,
                    event_type: event.event_type,
                    occurred_at: event.occurred_at.clone(),
                    node_id: None,
                    attempt_id: None,
                    causation_id: None,
                    correlation_id: None,
                    artifact_refs: event.artifact_refs.clone(),
                    payload: value.clone(),
                },
                &transition,
            )?;
            applied = Some(state);
        } else {
            let TaskChangeV1::Opened { revision_id, .. } = &transition.change else {
                return Err(conflict("Task has not been opened"));
            };
            let initial = revision(cas, revision_id)?;
            if initial.task_id != task_id || initial.revision != 1 || transition.epoch != 1 {
                return Err(conflict("Invalid Task genesis"));
            }
        }
        // An opening names the Tasks its bindings resolved against; the permit re-checks them
        // for tombstones inside the writer transaction.
        let bound_tasks = match &transition.change {
            TaskChangeV1::Opened { revision_id, .. } => {
                Self::bound_tasks_of_revision(cas, &revision(cas, revision_id)?)?
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        };
        let permit = WritePermit {
            run_id: run_id.clone(),
            first,
            payloads: vec![value],
            event_type,
            valid_until,
            review_prefix: owned_prefix.clone().and_then(|(_, prefix)| prefix),
            bound_tasks,
        };
        let appended =
            self.append_batch_observed(&run_id, cas, &[event], Some(&permit), applied.as_ref());
        if matches!(&appended, Err(StoreError::Conflict(message))
            if message == "Task write lost its sequence/lease comparison")
            && !owned_record
            && let Some((writer, epoch, first)) = retry_from
        {
            let fresh = self
                .task_projection(cas, task_id)?
                .ok_or_else(|| conflict("Unknown Task"))?;
            // A bounded suffix of renewals by exactly this live owner changes no execution
            // fact. Anything else (including takeover, release, usage or settlement) refuses.
            if fresh.writer == writer
                && fresh.epoch == epoch
                && fresh.next_sequence > first
                && fresh.next_sequence - first <= 64
                && self
                    .replay_bounded(
                        &run_id,
                        first,
                        None,
                        Some(&mut super::ReplayBudget::new(64, 65_536, 1_048_576)),
                        &mut 0,
                    )
                    .ok()
                    .is_some_and(|events| {
                        events.len() as u64 == fresh.next_sequence - first
                            && events.iter().all(|event| {
                                read_task_transition(event).is_ok_and(|t| {
                                    t.writer == writer
                                        && t.epoch == epoch
                                        && matches!(t.change, TaskChangeV1::LeaseRenewed { .. })
                                })
                            })
                    })
            {
                transition.now_unix_ms = now()?;
                fresh.check_lease(&transition)?;
                let prefix = owned_prefix.map(|(_, review)| (fresh.next_sequence, review));
                return self.append_task_transition_once(
                    cas,
                    task_id,
                    transition,
                    prefix,
                    Some(fresh),
                    false,
                    valid_until_bound,
                );
            }
        }
        appended?
            .pop()
            .ok_or_else(|| conflict("Task transition appended no event"))
    }

    pub fn open_task(
        &mut self,
        cas: &Cas,
        revision_id: &str,
        writer: &str,
        lease_ms: u64,
    ) -> Result<TaskLease, StoreError> {
        self.open_task_with_prepared_plan(cas, revision_id, None, writer, lease_ms)
    }

    pub fn open_task_with_prepared_plan(
        &mut self,
        cas: &Cas,
        revision_id: &str,
        prepared_plan: Option<task::event::PreparedPlan>,
        writer: &str,
        lease_ms: u64,
    ) -> Result<TaskLease, StoreError> {
        let revision = revision(cas, revision_id)?;
        let time = now()?;
        let until = time
            .checked_add(lease_ms)
            .ok_or_else(|| conflict("Task lease overflow"))?;
        self.append_task_transition(
            cas,
            &revision.task_id,
            TaskTransitionV1 {
                writer: writer.into(),
                epoch: 1,
                now_unix_ms: time,
                change: TaskChangeV1::Opened {
                    revision_id: revision_id.into(),
                    prepared_plan,
                    lease_until_unix_ms: until,
                },
            },
        )?;
        Ok(TaskLease {
            task_id: revision.task_id,
            writer: writer.into(),
            epoch: 1,
        })
    }

    /// How many of the Task's committed leases before `epoch` began kernel execution: the
    /// execution markers (`TaskExecutionStarted@1`) of earlier epochs. The Task runtime commits one per lease
    /// before anything else it does under it, so an execution refused or interrupted before
    /// its first Attempt is counted too; a lease that only planned (`af task start` without
    /// `--execute`), decided, refreshed, recorded a storage sweep or cleaned up a gate began
    /// none. Telemetry numbers its executions from this (design §5); the lease epoch counts
    /// every lease. A read; it changes nothing.
    pub fn task_run_executions_before(
        &self,
        cas: &Cas,
        task_id: &str,
        epoch: u64,
    ) -> Result<u64, StoreError> {
        Ok(self
            .task_projection(cas, task_id)?
            .map_or(0, |state| state.execution_epochs.range(..epoch).count()) as u64)
    }

    /// Record that `lease` begins kernel execution of its Task: the one execution marker of the
    /// lease (`TaskExecutionStarted@1`, ADR-0153), its own event of the Task's log, committed
    /// before anything else the Task runtime does under it and refused on a finished Task. A
    /// lease that already recorded its marker (a second runtime of the same execution) records
    /// nothing more. Identical at every telemetry level: the Store never learns the level.
    pub fn begin_task_execution(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
    ) -> Result<Option<RunEvent>, StoreError> {
        let mut state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        if state.execution_epochs.contains(&lease.epoch) {
            return Ok(None);
        }
        let mut marker = task::execution_started::TaskExecutionStartedV1::new(
            &lease.writer,
            lease.epoch,
            now()?,
        );
        // Stamped before it is persisted, so the log stays monotonic and replays unchanged.
        marker.now_unix_ms = state.lease_time(&marker.writer, marker.epoch, marker.now_unix_ms);
        let (event_type, value) = journal::encode_execution_started(&marker)?;
        let run_id = task_run_id(&lease.task_id)?;
        let first = state.next_sequence;
        let event = NewEvent::new(event_type, value.clone());
        state.apply_execution_started(
            &RunEvent {
                run_id: run_id.clone(),
                event_id: super::derive_event_id(&run_id, first as i64),
                sequence: first,
                event_type,
                occurred_at: event.occurred_at.clone(),
                node_id: None,
                attempt_id: None,
                causation_id: None,
                correlation_id: None,
                artifact_refs: Vec::new(),
                payload: value.clone(),
            },
            &marker,
        )?;
        let permit = WritePermit {
            run_id: run_id.clone(),
            first,
            payloads: vec![value],
            event_type,
            valid_until: None,
            review_prefix: None,
            bound_tasks: Vec::new(),
        };
        self.append_batch_observed(&run_id, cas, &[event], Some(&permit), Some(&state))?
            .pop()
            .ok_or_else(|| conflict("Task execution marker appended no event"))
            .map(Some)
    }

    /// Record what the started Attempt `attempt_id` of `node` did about its Provider
    /// (`TaskProviderEvent@2`, ADR-0208): its own event of the Task's log, by `lease`, stamped at
    /// the lease's time. It is refused for an Attempt that has not started, has
    /// settled or belongs to another node, and on a finished Task.
    pub fn record_task_provider_event(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        attempt_id: &str,
        node: &str,
        event: task::provider_event::ProviderEventV2,
    ) -> Result<RunEvent, StoreError> {
        let mut state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        // Stamped before it is persisted, so the log stays monotonic and replays unchanged.
        let value = task::provider_event::TaskProviderEventV2::new(
            &lease.writer,
            lease.epoch,
            state.lease_time(&lease.writer, lease.epoch, now()?),
            attempt_id,
            node,
            event,
        );
        let (event_type, payload) = journal::encode_provider_event(&value)?;
        let run_id = task_run_id(&lease.task_id)?;
        let first = state.next_sequence;
        let event = NewEvent::new(event_type, payload.clone());
        state.apply_provider_event(
            &RunEvent {
                run_id: run_id.clone(),
                event_id: super::derive_event_id(&run_id, first as i64),
                sequence: first,
                event_type,
                occurred_at: event.occurred_at.clone(),
                node_id: None,
                attempt_id: None,
                causation_id: None,
                correlation_id: None,
                artifact_refs: Vec::new(),
                payload: payload.clone(),
            },
            &value,
        )?;
        let permit = WritePermit {
            run_id: run_id.clone(),
            first,
            payloads: vec![payload],
            event_type,
            valid_until: None,
            review_prefix: None,
            bound_tasks: Vec::new(),
        };
        self.append_batch_observed(&run_id, cas, &[event], Some(&permit), Some(&state))?
            .pop()
            .ok_or_else(|| conflict("Task Provider event appended no event"))
    }

    /// Hard upper bound on wall-clock lag tolerated when a remote cluster host takes a cleanly
    /// released Task lease across machines (ADR-0128 2026-12-04 revision). Enforced unconditionally
    /// inside `af-store` so no caller can widen the bound.
    pub const MAX_CLUSTER_CLOCK_SKEW_MS: u64 = 30_000;

    pub fn take_task_lease(
        &mut self,
        cas: &Cas,
        task_id: &str,
        writer: &str,
        lease_ms: u64,
    ) -> Result<TaskLease, StoreError> {
        self.take_task_lease_at(cas, task_id, writer, lease_ms, false)
    }

    /// Acquire a Task lease across hosts for an unfinished Task after the previous writer cleanly
    /// released its lease. When the remote worker's wall clock lags the journal's last recorded
    /// timestamp by at most [`Self::MAX_CLUSTER_CLOCK_SKEW_MS`] (30 s), the takeover is stamped at
    /// `state.last_time` to preserve monotonic policy time without weakening active-lease takeover
    /// fencing or finished-Task strict host-clock rules.
    pub fn take_cluster_task_lease(
        &mut self,
        cas: &Cas,
        task_id: &str,
        writer: &str,
        lease_ms: u64,
    ) -> Result<TaskLease, StoreError> {
        self.take_task_lease_at(cas, task_id, writer, lease_ms, true)
    }

    fn take_task_lease_at(
        &mut self,
        cas: &Cas,
        task_id: &str,
        writer: &str,
        lease_ms: u64,
        allow_clean_release_skew: bool,
    ) -> Result<TaskLease, StoreError> {
        let state = self
            .task_projection(cas, task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let epoch = state
            .epoch
            .checked_add(1)
            .ok_or_else(|| conflict("Task epoch overflow"))?;
        let local_now = now()?;
        let time = if allow_clean_release_skew
            && !matches!(state.phase, TaskPhaseV1::Finished { .. })
            && local_now < state.last_time
            && state.lease_until <= state.last_time
        {
            let limit = Self::MAX_CLUSTER_CLOCK_SKEW_MS;
            let skew = state.last_time - local_now;
            if skew > limit {
                return Err(conflict(format!(
                    "Cluster host clock lags the Task journal by {skew} ms (limit {limit} ms); \
                     synchronize host clocks"
                )));
            }
            state.last_time
        } else {
            local_now
        };
        self.append_task_transition(
            cas,
            task_id,
            TaskTransitionV1 {
                writer: writer.into(),
                epoch,
                now_unix_ms: time,
                change: TaskChangeV1::LeaseTaken {
                    lease_until_unix_ms: time
                        .checked_add(lease_ms)
                        .ok_or_else(|| conflict("Task lease overflow"))?,
                },
            },
        )?;
        Ok(TaskLease {
            task_id: task_id.into(),
            writer: writer.into(),
            epoch,
        })
    }

    pub fn renew_task_lease(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        lease_ms: u64,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let local_now = now()?;
        let time = state.lease_time(&lease.writer, lease.epoch, local_now);
        let mut lease_until_unix_ms = time
            .checked_add(lease_ms)
            .ok_or_else(|| conflict("Task lease overflow"))?;
        if local_now < state.last_time && lease_until_unix_ms <= state.lease_until {
            lease_until_unix_ms = state
                .lease_until
                .checked_add(1)
                .ok_or_else(|| conflict("Task lease overflow"))?;
        }
        self.task_change(
            cas,
            lease,
            TaskChangeV1::LeaseRenewed {
                lease_until_unix_ms,
            },
            time,
        )
    }

    pub fn release_task_lease(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
    ) -> Result<RunEvent, StoreError> {
        self.task_change(cas, lease, TaskChangeV1::LeaseReleased {}, now()?)
    }

    fn task_change(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        change: TaskChangeV1,
        time: u64,
    ) -> Result<RunEvent, StoreError> {
        self.append_task_transition(
            cas,
            &lease.task_id,
            TaskTransitionV1 {
                writer: lease.writer.clone(),
                epoch: lease.epoch,
                now_unix_ms: time,
                change,
            },
        )
    }

    fn authorized_plan(
        &self,
        cas: &Cas,
        state: &TaskProjection,
        id: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<ExecutionPlan, StoreError> {
        let value = plan(cas, id, state)?;
        let expected = authority
            .validate_plan(cas, &state.revision, &value)
            .map_err(conflict)?;
        if expected != value.generated_origins {
            return Err(conflict(
                "Plan omitted or changed generated dependency provenance",
            ));
        }
        Ok(value)
    }

    pub fn propose_task_plan(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        plan_id: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        self.authorized_plan(cas, &state, plan_id, authority)?;
        self.task_change(
            cas,
            lease,
            TaskChangeV1::PlanProposed {
                plan_id: plan_id.into(),
            },
            now()?,
        )
    }

    pub fn decide_task_plan(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        plan_id: &str,
        decision: PlanDecisionKindV1,
        reason: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        self.authorized_plan(cas, &state, plan_id, authority)?;
        if state.plan_id.as_deref() != Some(plan_id) {
            return Err(conflict("Developer decision names a stale proposal"));
        }
        let grant = authority
            .authorize_decision(&state.revision, plan_id, decision)
            .map_err(conflict)?;
        let time = now()?;
        let value = PlanDecisionV1 {
            task_revision_id: state.revision_id.clone(),
            plan_id: plan_id.into(),
            policy_id: state.revision.authority.policy_id.clone(),
            developer: grant.developer,
            authorization_id: grant.authorization_id,
            decision,
            reason: reason.into(),
        };
        value.validate().map_err(conflict)?;
        authority.authorization_current(&value).map_err(conflict)?;
        if let Some(old) = state.decisions.get(plan_id) {
            state.check_lease(&TaskTransitionV1 {
                writer: lease.writer.clone(),
                epoch: lease.epoch,
                now_unix_ms: time,
                change: TaskChangeV1::Resumed {},
            })?;
            if old.value == value && old.revocation.is_none() && time < old.valid_until {
                return Ok(old.event.clone());
            }
            return Err(conflict(
                "Plan already has a different or expired developer decision",
            ));
        }
        let (decision_id, _) = cas
            .put_artifact(
                task::PLAN_DECISION_V1,
                af_contracts::Producer::KernelOperation {
                    run_id: task_run_id(&state.task_id)?,
                    node_id: None,
                    operation_id: "task-plan-decision@1".into(),
                },
                vec![
                    value.task_revision_id.clone(),
                    value.plan_id.clone(),
                    value.policy_id.clone(),
                    value.authorization_id.clone(),
                ],
                None,
                serde_json::to_value(value)?,
            )
            .map_err(|e| StoreError::Artifact(e.to_string()))?;
        self.task_change(
            cas,
            lease,
            TaskChangeV1::PlanDecided {
                decision_id,
                valid_until_unix_ms: grant.valid_until_unix_ms,
            },
            time,
        )
    }

    pub fn admit_task_plan(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let id = state
            .plan_id
            .as_ref()
            .ok_or_else(|| conflict("Task has no proposal"))?;
        self.authorized_plan(cas, &state, id, authority)?;
        state.check_approval(cas, now()?)?;
        if let Some(decision) = state.decisions.get(id) {
            authority
                .authorization_current(&decision.value)
                .map_err(conflict)?;
        }
        self.task_change(
            cas,
            lease,
            TaskChangeV1::PlanAdmitted {
                plan_id: id.clone(),
            },
            now()?,
        )
    }

    pub fn finish_task(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        result_id: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let result = payload(cas, result_id, task::TASK_RESULT_V1)?;
        authority
            .validate_result(cas, &state.revision, &result)
            .map_err(conflict)?;
        self.task_change(
            cas,
            lease,
            TaskChangeV1::Finished {
                result_id: result_id.into(),
            },
            now()?,
        )
    }

    pub fn wait_task(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        reason: TaskWaitingReasonV1,
    ) -> Result<RunEvent, StoreError> {
        self.task_change(cas, lease, TaskChangeV1::Waiting { reason }, now()?)
    }

    pub fn resume_task(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        if state.admitted {
            self.current_task_plan(cas, &state, authority, now()?)?;
        }
        self.task_change(cas, lease, TaskChangeV1::Resumed {}, now()?)
    }

    pub fn revoke_task_approval(
        &mut self,
        cas: &Cas,
        lease: &TaskLease,
        plan_id: &str,
        reason: &str,
        authority: &dyn TaskAuthority,
    ) -> Result<RunEvent, StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let decision = state
            .decisions
            .get(plan_id)
            .ok_or_else(|| conflict("Unknown Task approval"))?;
        if decision.value.decision != PlanDecisionKindV1::Approved {
            return Err(conflict("Only an approved Task plan can be revoked"));
        }
        // The host authenticates revocation too. Knowing a recorded decision ID is not authority.
        let grant = authority
            .authorize_decision(&state.revision, plan_id, PlanDecisionKindV1::Rejected)
            .map_err(conflict)?;
        let time = now()?;
        if time >= grant.valid_until_unix_ms {
            return Err(conflict("Developer revocation authorization has expired"));
        }
        let revocation = PlanDecisionV1 {
            task_revision_id: state.revision_id.clone(),
            plan_id: plan_id.into(),
            policy_id: state.revision.authority.policy_id.clone(),
            developer: grant.developer,
            authorization_id: grant.authorization_id,
            decision: PlanDecisionKindV1::Rejected,
            reason: reason.into(),
        };
        revocation.validate().map_err(conflict)?;
        authority
            .authorization_current(&revocation)
            .map_err(conflict)?;
        state.check_lease(&TaskTransitionV1 {
            writer: lease.writer.clone(),
            epoch: lease.epoch,
            now_unix_ms: time,
            change: TaskChangeV1::Resumed {},
        })?;
        if let Some((previous, event)) = &decision.revocation {
            if previous == &revocation {
                return Ok(event.clone());
            }
            return Err(conflict("Task approval already has a different revocation"));
        }
        let (revocation_id, _) = cas
            .put_artifact(
                task::PLAN_DECISION_V1,
                af_contracts::Producer::KernelOperation {
                    run_id: task_run_id(&state.task_id)?,
                    node_id: None,
                    operation_id: "task-plan-revocation@1".into(),
                },
                vec![
                    revocation.task_revision_id.clone(),
                    revocation.plan_id.clone(),
                    revocation.policy_id.clone(),
                    revocation.authorization_id.clone(),
                ],
                None,
                serde_json::to_value(revocation)?,
            )
            .map_err(|e| StoreError::Artifact(e.to_string()))?;
        self.task_change(
            cas,
            lease,
            TaskChangeV1::ApprovalRevoked {
                decision_id: decision.artifact_id.clone(),
                reason: reason.into(),
                revocation_id,
            },
            now()?,
        )
    }

    fn current_task_plan(
        &self,
        cas: &Cas,
        state: &TaskProjection,
        authority: &dyn TaskAuthority,
        time: u64,
    ) -> Result<ExecutionPlan, StoreError> {
        let id = state
            .plan_id
            .as_ref()
            .ok_or_else(|| conflict("Task has no proposal"))?;
        let plan = self.authorized_plan(cas, state, id, authority)?;
        state.check_approval(cas, time)?;
        if let Some(decision) = state.decisions.get(id) {
            authority
                .authorization_current(&decision.value)
                .map_err(conflict)?;
        }
        Ok(plan)
    }

    /// Shared admission guard for Provider preparation and every initial/retry dispatch.
    /// A runtime must perform this under the same owner lock as its durable Attempt append;
    /// merely possessing a previously returned plan does not grant future dispatch authority.
    pub fn check_task_dispatch(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<ExecutionPlan, StoreError> {
        self.checked_task_dispatch(cas, lease, authority)
            .map(|(_, plan)| plan)
    }

    /// Reuse one freshly validated projection within a Store operation. Publication still
    /// re-reads authority and the log through append_task_transition, including after any
    /// domain callback; this does not create a reusable dispatch capability.
    fn checked_task_dispatch(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<(TaskProjection, ExecutionPlan), StoreError> {
        self.checked_task_current(cas, lease, authority, true)
    }

    /// Current recording authority does not permit another execution effect. It retains
    /// writer, exact admitted plan, developer approval and Review Round fences at expiry.
    pub fn check_current_task_plan_for_recording(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<ExecutionPlan, StoreError> {
        let _span =
            af_contracts::perf_trace::span(af_contracts::perf_trace::Phase::AuthorityPlanCheck);
        self.checked_task_recording(cas, lease, authority)
            .map(|(_, plan)| plan)
    }

    fn checked_task_recording(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
    ) -> Result<(TaskProjection, ExecutionPlan), StoreError> {
        self.checked_task_current(cas, lease, authority, false)
    }

    fn checked_task_current(
        &self,
        cas: &Cas,
        lease: &TaskLease,
        authority: &dyn TaskAuthority,
        dispatching: bool,
    ) -> Result<(TaskProjection, ExecutionPlan), StoreError> {
        let state = self
            .task_projection(cas, &lease.task_id)?
            .ok_or_else(|| conflict("Unknown Task"))?;
        let time = now()?;
        state.check_lease(&TaskTransitionV1 {
            writer: lease.writer.clone(),
            epoch: lease.epoch,
            now_unix_ms: time,
            change: TaskChangeV1::Resumed {},
        })?;
        if !state.admitted || state.phase != (TaskPhaseV1::Running {}) {
            return Err(conflict("Task is not admitted and running"));
        }
        let plan = if dispatching {
            self.current_task_plan(cas, &state, authority, time)?
        } else {
            let id = state
                .plan_id
                .as_deref()
                .ok_or_else(|| conflict("Task has no plan"))?;
            let plan = self.authorized_plan(cas, &state, id, authority)?;
            state.check_plan_decision(cas, time)?;
            if let Some(decision) = state.decisions.get(id) {
                authority
                    .authorization_current(&decision.value)
                    .map_err(conflict)?;
            }
            plan
        };
        Ok((state, plan))
    }
}
