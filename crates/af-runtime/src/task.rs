//! One Task dispatcher over the existing graph scheduler and common Store. Domain handlers
//! supply typed operations; they do not schedule children or create their own Attempt budgets.

pub mod code;
pub(crate) mod control;
mod development;
pub mod document;
pub mod host;
pub mod human_document;
mod knowledge;
pub mod lease;
pub mod optimization;
pub mod optimization_configuration;
pub mod optimization_producers;
mod owned;
pub mod planning;
pub mod provider;
mod provider_admissions;
pub mod remote_check;
mod retry;
pub use provider_admissions::TaskProviderAdmissionReport;
pub mod report_domain;
pub mod review;
mod run_report;
pub use run_report::publish_run_report;
pub mod source;
pub mod structured;
pub mod warm_check;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, atomic::AtomicBool};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use af_contracts::task::diff_subject::{DIFF_SUBJECT_PORT, DIFF_SUBJECT_V1};
use af_contracts::task::execution::*;
use af_contracts::task::{ArtifactInputV1, TaskRevisionV1};
use af_contracts::{ArtifactEnvelope, Producer};
use af_graph::task::{CompiledOperator, CompiledTask};
use af_graph::{ArtifactMap, Dispatch, Node, NodeFailureClass, RunReport};
use af_store::store::task::execution::{PreparedTaskAttempt, ReservedTaskAttempt};
use af_store::store::task::{TaskAuthority, TaskLease, TaskProjection, task_run_id};
use af_store::{Cas, EventStore, SharedEventStore};

/// Data expansion only. The captured template supplies every child contract, operator and
/// allowance; the Store registers this complete source order before any child can reserve.
pub struct TaskOwnedChildrenInputs {
    pub source_artifact_id: String,
    pub source_item_ids: Vec<String>,
}

/// The domain prepares immutable experiment artifacts. The Store owns approval and registration;
/// returning this value grants no reservation or dispatch authority.
pub struct TaskExperimentInputs {
    pub prepared_id: String,
}

pub struct TaskWorkOutput {
    pub usage_observation: Option<af_contracts::task::usage::TaskUsageObservationV1>,
    /// Adapter-reported counters survive output/CAS failure until durable accounting.
    pub usage: Option<af_contracts::task::usage::TaskTokenUsageV3>,
    pub outputs: Result<BTreeMap<String, ArtifactInputV1>, String>,
    /// None means no usage was reported: the Attempt settles at zero with its usage unknown
    /// (ADR-0143), unless an earlier observation of the same Attempt established a charge.
    pub charged_tokens: Option<u128>,
    pub raw_artifact_ids: Vec<String>,
    pub usage_id: Option<String>,
    pub feedback_id: Option<String>,
    /// What the host knows about why usage may be missing, such as the classified native
    /// failure; None when it knows nothing better than an absent report.
    pub unknown_usage_cause: Option<af_contracts::task::usage::TaskUnknownUsageCauseV1>,
    /// The Provider refused this exact input: the bound model's safety classifier flagged it.
    /// The same input is flagged again, so a failed Attempt with it is not retried (ADR-0147).
    pub refused_input: bool,
    /// Whether the failure was transient, and what the Attempt did about its Provider, for the
    /// runtime to retry within the Attempt and to record (ADR-0208).
    pub notes: af_runner::task::CallNotes,
}

pub trait TaskOperatorHost: Sync {
    /// Installed profile policy, rederived from captured domain authority, not Worker input.
    fn model_call_policy(
        &self,
        _definition: &af_graph::task::CompiledNode,
    ) -> af_runner::task::ModelCallPolicy {
        af_runner::task::ModelCallPolicy::RecoverWithinAttempt
    }

    /// Pure bounded immutable input selection, before the invocation and any reservation.
    /// Replay uses the recorded invocation and never asks the selector again.
    fn prepare_invocation(
        &self,
        _cas: &Cas,
        _input: &mut TaskInvocationV1,
        _definition: &af_graph::task::CompiledNode,
    ) -> Result<(), String> {
        Ok(())
    }

    fn prepare_experiment(
        &self,
        _cas: &Cas,
        _parent: &TaskInvocationV1,
        _writer_epoch: u64,
    ) -> Result<TaskExperimentInputs, String> {
        Err("Task operator has no installed experiment preparation".into())
    }

    fn complete_experiment(
        &self,
        _cas: &Cas,
        _parent: &TaskInvocationV1,
        _experiment: &af_store::store::task::execution::experiment::RegisteredTaskExperiment,
        _facts: &[af_store::store::task::execution::experiment::ExperimentChildEvidence],
    ) -> Result<BTreeMap<String, ArtifactInputV1>, String> {
        Err("Task operator has no installed experiment completion".into())
    }

    fn prepare_owned_children(
        &self,
        _cas: &Cas,
        _parent: &TaskInvocationV1,
    ) -> Result<TaskOwnedChildrenInputs, String> {
        Err("Task operator has no installed child expansion".into())
    }

    /// Pure terminal fold of Store-proven facts. This cannot invoke Workers or report usage.
    fn complete_owned_children(
        &self,
        _cas: &Cas,
        _parent: &TaskInvocationV1,
        _children: &af_contracts::task::owned_children::TaskOwnedChildSetV1,
        _facts: &[af_store::store::task::execution::owned::TaskOwnedChildEvidence],
    ) -> Result<BTreeMap<String, ArtifactInputV1>, String> {
        Err("Task operator has no installed child completion".into())
    }

    /// Publish domain input identity after the common invocation is durable, before context
    /// capture or Attempt reservation. Replays call this again; publication must be idempotent
    /// and must not invoke Workers, checks or Providers. Pure context capture can then reference
    /// an actual canonical domain invocation event instead of predicting its identity.
    fn commit_domain_invocation(
        &self,
        _cas: &Cas,
        _invocation_id: &str,
        _input: &TaskInvocationV1,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Called after the common output is durably published, before downstream dispatch, and
    /// again on replay. Domain publication must be idempotent. This host hook cannot run paid
    /// work: the Attempt is already settled. Its failure preserves the output for recovery.
    fn commit_domain_output(
        &self,
        _cas: &Cas,
        _input: &TaskInvocationV1,
        _output_id: &str,
        _output: &TaskOutputV1,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Bounded, typed feedback for output rejected by the Store's domain admission.
    /// This captures data only and must not dispatch work or include diagnostic prose.
    fn output_rejection_feedback(
        &self,
        _cas: &Cas,
        _input: &TaskInvocationV1,
        _attempt: &PreparedTaskAttempt,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Pure rendering/capture only: no Provider operation or subprocess may start here. The
    /// exact static or registered dynamic node the Store resolved, and the persisted
    /// reservation, are both available to adapters whose invocation protocol names them.
    fn prepare_context(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        definition: &af_graph::task::CompiledNode,
        attempt: &ReservedTaskAttempt,
    ) -> Result<String, String>;

    /// Admit external input before starting a native Attempt. A refusal leaves the
    /// invocation resumable and the unstarted reservation is released.
    fn admit_execution(&self, _input: &TaskInvocationV1) -> Result<(), String> {
        Ok(())
    }

    /// A paid operation receives its durably started Attempt capability. Implementations must
    /// report failed usage too. Pure installed operators receive None and cannot launch Workers.
    /// An optional host interruption must be consumed explicitly: an operator either honors it
    /// with [`control::check`] or refuses, never ignores it.
    fn execute(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        definition: &af_graph::task::CompiledNode,
        attempt: Option<&PreparedTaskAttempt>,
        cancellation: Option<&AtomicBool>,
    ) -> TaskWorkOutput;

    /// Pass a retry's remaining tokens and allow durable repair admission on the initial call.
    #[allow(clippy::too_many_arguments)]
    fn execute_with_reask_accounting(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        definition: &af_graph::task::CompiledNode,
        attempt: Option<&PreparedTaskAttempt>,
        cancellation: Option<&AtomicBool>,
        _retry_tokens: Option<u64>,
        _commit_capped_reask: Option<af_runner::task::CommitCappedReask<'_>>,
    ) -> TaskWorkOutput {
        self.execute(cas, input, definition, attempt, cancellation)
    }
}

/// A cluster assignment dispatches one side of the native Gate boundary.
#[derive(Clone, Copy)]
pub enum DirectTaskStage<'a> {
    ComputeBefore(&'a str),
    GateOnly(&'a str),
    /// Authorize the first provider dispatch, or fence a later one with accounted predecessors.
    Finish(&'a (dyn Fn(bool) -> Result<(), String> + Sync)),
}

/// Recheck remote authority at each external node dispatch.
pub type EffectFence<'a> = &'a (dyn Fn() -> Result<(), String> + Sync);

#[derive(Default, PartialEq, Eq)]
enum DirectProvider {
    #[default]
    Unstarted,
    Started,
    Reconciliation,
}

impl DirectProvider {
    fn dispatch(
        &mut self,
        fence: impl FnOnce(bool) -> Result<(), String>,
        call: impl FnOnce() -> TaskWorkOutput,
    ) -> Result<TaskWorkOutput, String> {
        if *self == Self::Reconciliation {
            return Err("Provider usage requires reconciliation".into());
        }
        fence(*self == Self::Unstarted)?;
        *self = Self::Started;
        let output = call();
        if output
            .usage_observation
            .as_ref()
            .is_some_and(|usage| !usage.charge_complete)
            || (output.charged_tokens.is_none() && output.usage.is_none())
        {
            *self = Self::Reconciliation;
        }
        Ok(output)
    }
}

pub struct TaskRuntime<'store, 'host> {
    store: SharedEventStore<'store>,
    cas: &'store Cas,
    lease: TaskLease,
    plan_id: String,
    graph: CompiledTask,
    authority: &'host dyn TaskAuthority,
    host: &'host dyn TaskOperatorHost,
    dispatch_authority: Option<&'host (dyn Fn() -> Result<(), String> + Sync)>,
    cancellation: Option<&'host AtomicBool>,
    direct_stage: Option<DirectTaskStage<'host>>,
    effect_fence: Option<EffectFence<'host>>,
    direct_provider: Mutex<DirectProvider>,
    model_slots: BTreeSet<String>,
    /// Set by the heartbeat when this writer lost its lease (ADR-0209): the run records nothing
    /// more, so the successor settles its work as abandoned by a lost writer.
    writer_lost: AtomicBool,
    lease_timing: lease::LeaseTiming,
    prepared: Mutex<BTreeMap<String, PreparedTaskAttempt>>,
    pending_outputs: Mutex<BTreeMap<String, (String, Option<String>)>>,
    failures: Mutex<BTreeMap<String, NodeFailureClass>>,
    publication_failures: Mutex<BTreeSet<String>>,
    /// Set when the free-disk floor refused a Worker Attempt (ADR-0144): the run stops like an
    /// interrupted one, nothing is assembled or finished, and the Task stays resumable.
    disk_refusal: Mutex<Option<String>>,
    input_refusal: Mutex<Option<String>>,
    /// The run's telemetry spans; recorded only, never read (ADR-0153).
    telemetry: crate::telemetry::RunTelemetry,
}

/// Deterministic fixtures stop an execution after its marker is committed and its `af.run`
/// span opened, before any Attempt, as an interrupt there would:
/// `AF_TEST_TASK_PAUSE_AFTER_RUN_OPENS=DIR` writes `DIR/<pid>.paused` and waits, at most a
/// minute, for `DIR/<pid>.resume`. Production release binaries never read this setting; no
/// Worker receives it through the isolated command environment.
fn pause_after_the_run_opens() {
    #[cfg(debug_assertions)]
    {
        let Some(directory) = std::env::var_os("AF_TEST_TASK_PAUSE_AFTER_RUN_OPENS") else {
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let pid = std::process::id();
        let _ = std::fs::write(directory.join(format!("{pid}.paused")), b"");
        let resume = directory.join(format!("{pid}.resume"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !resume.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

fn envelope(cas: &Cas, id: &str) -> Result<ArtifactEnvelope, String> {
    cas.get_artifact(id).map_err(|e| e.to_string())
}

const INCOMPLETE_BILLING: &str = "Native billing usage is incomplete";

/// A native billing refusal replaces the Attempt's output. A reason the Worker already failed
/// with, such as the adapter's own usage refusal, stays in the diagnostic behind the refusal.
fn refuse_billing<T>(outputs: &mut Result<T, String>, refusal: &str) {
    let error = match outputs {
        Err(reason) if reason.starts_with(refusal) => return,
        Err(reason) => format!("{refusal}: {reason}"),
        Ok(_) => refusal.into(),
    };
    *outputs = Err(error);
}

/// Whether the Attempt wall ended a failed Worker (ADR-0257): its runner killed it at the
/// deadline it was given, which is the remaining Attempt wall, or that wall has passed on the
/// Store's clock, the clock that stamped the reservation's deadline. A wall end is not a
/// malformed reply or a Provider failure, whatever words the Worker's failure carries.
pub(crate) fn attempt_wall_reached(attempt: &PreparedTaskAttempt, error: &str) -> bool {
    let now = af_store::store::task::now().unwrap_or(0);
    af_runner::model::names_timed_out(error) || now >= attempt.host_deadline_unix_ms()
}

fn artifact_map(values: &BTreeMap<String, ArtifactInputV1>) -> ArtifactMap {
    values
        .iter()
        .map(|(name, value)| (name.clone(), value.artifact_ids.clone()))
        .collect()
}

impl<'store, 'host> TaskRuntime<'store, 'host> {
    pub fn new(
        store: &'store mut EventStore,
        cas: &'store Cas,
        lease: TaskLease,
        authority: &'host dyn TaskAuthority,
        host: &'host dyn TaskOperatorHost,
    ) -> Result<Self, String> {
        let _span = af_contracts::perf_trace::span(af_contracts::perf_trace::Phase::TaskRuntimeNew);
        Self::with_store(SharedEventStore::new(store), cas, lease, authority, host)
    }

    /// Domain handlers may retain a clone for durable evidence checks. Locks must be released
    /// before calling a handler or starting an external operation.
    pub fn with_store(
        store: SharedEventStore<'store>,
        cas: &'store Cas,
        lease: TaskLease,
        authority: &'host dyn TaskAuthority,
        host: &'host dyn TaskOperatorHost,
    ) -> Result<Self, String> {
        let telemetry = Self::begin_execution(&store, cas, &lease)?;
        let load = telemetry.authority_load();
        let (plan, projection) = {
            let _loading = load.enter();
            let locked = store.lock().expect("Task Store");
            let plan = locked
                .check_current_task_plan_for_recording(cas, &lease, authority)
                .map_err(|e| e.to_string())?;
            let projection = locked
                .task_projection(cas, lease.task_id())
                .map_err(|e| e.to_string())?
                .ok_or("Unknown Task")?;
            (plan, projection)
        };
        Self::from_captured(
            store,
            cas,
            lease,
            authority,
            host,
            plan,
            projection,
            (telemetry, load),
        )
    }

    /// The lease begins kernel execution: its one execution marker (`TaskExecutionStarted@1`,
    /// its own event of the Task log) is committed before anything else, at every telemetry level alike (ADR-0153), then the run's
    /// `af.run` span opens, numbered by the markers before it, with the configuration record's
    /// sections the command knows.
    fn begin_execution(
        store: &SharedEventStore<'store>,
        cas: &'store Cas,
        lease: &TaskLease,
    ) -> Result<crate::telemetry::RunTelemetry, String> {
        let mut locked = store.lock().expect("Task Store");
        locked
            .begin_task_execution(cas, lease)
            .map_err(|e| e.to_string())?;
        let telemetry = crate::telemetry::RunTelemetry::open(&locked, cas, lease);
        drop(locked);
        telemetry.record_opening_config();
        pause_after_the_run_opens();
        Ok(telemetry)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_captured(
        store: SharedEventStore<'store>,
        cas: &'store Cas,
        lease: TaskLease,
        authority: &'host dyn TaskAuthority,
        host: &'host dyn TaskOperatorHost,
        plan: af_contracts::task::plan::ExecutionPlan,
        projection: TaskProjection,
        (mut telemetry, load): (crate::telemetry::RunTelemetry, tracing::Span),
    ) -> Result<Self, String> {
        let value = envelope(cas, &plan.compiled_graph_id)?;
        if value.artifact_type != af_graph::task::COMPILED_TASK_V5 {
            return Err("Task plan has no compiled Task graph".into());
        }
        let graph: CompiledTask =
            serde_json::from_value(value.payload).map_err(|e| e.to_string())?;
        graph
            .validate_schema()
            .map_err(|error| format!("Unsupported compiled Task version: {error}"))?;
        if let Some(plan_id) = &projection.plan_id {
            telemetry.plan(
                &load,
                cas,
                plan_id,
                &plan,
                &graph,
                &projection.revision.kind,
            );
        }
        drop(load);
        Ok(Self {
            store,
            cas,
            lease,
            plan_id: projection.plan_id.ok_or("Task has no plan")?,
            graph,
            authority,
            host,
            dispatch_authority: None,
            cancellation: None,
            direct_stage: None,
            effect_fence: None,
            direct_provider: Mutex::default(),
            model_slots: plan
                .bindings
                .iter()
                .filter_map(|(slot, binding)| {
                    matches!(
                        binding.execution,
                        af_contracts::task::plan::WorkerExecutionV4::Model { .. }
                    )
                    .then_some(slot.clone())
                })
                .collect(),
            writer_lost: AtomicBool::new(false),
            lease_timing: lease::LeaseTiming::PRODUCTION,
            prepared: Mutex::new(BTreeMap::new()),
            pending_outputs: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(BTreeMap::new()),
            publication_failures: Mutex::new(BTreeSet::new()),
            disk_refusal: Mutex::new(None),
            input_refusal: Mutex::new(None),
            telemetry,
        })
    }

    /// A host prerequisite refused dispatch. The caller leaves the Task resumable.
    pub fn execution_refusal(&self) -> Option<String> {
        self.disk_refusal().or_else(|| {
            self.input_refusal
                .lock()
                .expect("Task input refusal")
                .clone()
        })
    }

    pub fn disk_refusal(&self) -> Option<String> {
        self.disk_refusal.lock().expect("Task disk refusal").clone()
    }

    pub fn with_cancellation(mut self, cancellation: &'host AtomicBool) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    pub fn with_effect_fence(mut self, fence: EffectFence<'host>) -> Self {
        self.effect_fence = Some(fence);
        self
    }

    pub fn with_direct_stage(mut self, stage: DirectTaskStage<'host>) -> Self {
        self.direct_stage = Some(stage);
        self
    }

    pub fn with_dispatch_authority(
        mut self,
        check: &'host (dyn Fn() -> Result<(), String> + Sync),
    ) -> Self {
        self.dispatch_authority = Some(check);
        self
    }

    fn refuse_execution(&self, refusal: &str) {
        self.input_refusal
            .lock()
            .expect("Task input refusal")
            .get_or_insert_with(|| refusal.to_owned());
        if let Some(flag) = self.cancellation {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn check_dispatch_authority(&self) -> Result<(), String> {
        if let Some(check) = self.dispatch_authority
            && let Err(refusal) = check()
        {
            self.refuse_execution(&refusal);
            return Err(refusal);
        }
        Ok(())
    }

    /// Renew the lease on the cadence of `timing` instead of the production 60 s lease's: for a
    /// caller that took its lease for another length.
    pub fn with_lease_timing(mut self, timing: lease::LeaseTiming) -> Self {
        self.lease_timing = timing;
        self
    }

    /// What this run's heartbeats signal: its cancellation, its writer loss, its lease cadence.
    fn heartbeat_control(&self) -> lease::HeartbeatControl<'_> {
        lease::HeartbeatControl {
            cancellation: self.cancellation,
            writer_lost: Some(&self.writer_lost),
            timing: self.lease_timing,
        }
    }

    /// Whether this run's heartbeat lost the writer lease.
    pub fn writer_lost(&self) -> bool {
        self.writer_lost.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The one dispatch entry for every Task node: a cancelled or unresolvable node is
    /// refused before the host runs, charging nothing.
    /// One Attempt's work: the host's call, called again after a transient Provider failure
    /// within the Attempt's own wall and reservation (ADR-0208). Each wait is recorded as a
    /// `TaskProviderEvent@2` before it begins, so `af task show` names it while it lasts; it is
    /// cut short by cancellation, and it never extends a deadline or resets the reservation.
    fn execute_attempt(
        &self,
        input: &TaskInvocationV1,
        attempt: Option<&PreparedTaskAttempt>,
    ) -> TaskWorkOutput {
        let call = |retry_tokens| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.execute_host(input, attempt, retry_tokens)
            }))
            .unwrap_or_else(|_| TaskWorkOutput {
                notes: Default::default(),
                usage_observation: None,
                usage: None,
                outputs: Err("Task operator panicked".into()),
                charged_tokens: None,
                raw_artifact_ids: vec![],
                usage_id: None,
                feedback_id: None,
                unknown_usage_cause: None,
                refused_input: false,
            })
        };
        let mut result = call(None);
        let Some(attempt) = attempt else {
            return result;
        };
        self.record_provider_events(input, attempt, &mut result);
        // Only a transient failure can reach the in-Attempt retry path. Ordinary successful
        // work and invalid replies need no extra domain lookup here.
        if result.outputs.is_err() && result.notes.transient.is_some() {
            let definition = match self.resolve_node(&input.node) {
                Ok(resolved) => resolved.definition,
                Err(error) => {
                    result.outputs = Err(error);
                    return result;
                }
            };
            if self.host.model_call_policy(&definition)
                == af_runner::task::ModelCallPolicy::SingleCall
            {
                return result;
            }
        }
        let mut retries = retry::Retries::default();
        while let Some(transient) = result.notes.transient.filter(|_| result.outputs.is_err()) {
            let reconciliation = matches!(self.direct_stage, Some(DirectTaskStage::Finish(_)))
                && self
                    .direct_provider
                    .lock()
                    .map_or(true, |state| *state == DirectProvider::Reconciliation);
            let (wait, remaining_tokens) =
                match retries.next_wait(transient, &result, attempt, reconciliation) {
                    Ok(wait) => wait,
                    Err(why) => {
                        retries.stopped(why);
                        break;
                    }
                };
            let recorded = self
                .store
                .lock()
                .expect("Task Store")
                .record_task_provider_event(
                    self.cas,
                    &self.lease,
                    attempt.id(),
                    &input.node,
                    retries.event(transient, wait),
                );
            if let Err(error) = recorded {
                retries.stopped(format!("its wait could not be recorded: {error}"));
                break;
            }
            if !retry::sleep(wait, self.cancellation) {
                retries.waited(transient, wait);
                retries.stopped("the Task was interrupted while it waited".into());
                break;
            }
            retries.waited(transient, wait);
            if let Err(error) = self.check_dispatch_authority() {
                result.outputs = Err(error);
                break;
            }
            let mut next = call(Some(remaining_tokens));
            self.record_provider_events(input, attempt, &mut next);
            result = retry::merge(result, next);
        }
        retries.annotate(&mut result);
        result
    }

    /// Record what the host's call did about its Provider, as typed events of the Task's log.
    /// A record that cannot be written is the Attempt's failure, never a silent loss.
    fn record_provider_events(
        &self,
        input: &TaskInvocationV1,
        attempt: &PreparedTaskAttempt,
        result: &mut TaskWorkOutput,
    ) {
        for event in std::mem::take(&mut result.notes.events) {
            if matches!(
                event,
                af_contracts::task::provider_event::ProviderEventV2::CappedReplyReask { .. }
            ) {
                result.outputs =
                    Err("Capped format repair must be recorded before dispatch".into());
                continue;
            }
            let recorded = self
                .store
                .lock()
                .expect("Task Store")
                .record_task_provider_event(
                    self.cas,
                    &self.lease,
                    attempt.id(),
                    &input.node,
                    event,
                );
            if let Err(error) = recorded {
                result.outputs = Err(format!(
                    "The Attempt's Provider event could not be recorded: {error}"
                ));
            }
        }
    }

    fn calls_model_provider(&self, node: &af_graph::task::CompiledNode) -> bool {
        let (_, slot) = crate::telemetry::operator_kind(node);
        matches!(node.operator, CompiledOperator::ProviderAdmission { .. })
            || slot
                .as_ref()
                .is_some_and(|slot| self.model_slots.contains(slot))
    }

    fn execute_host(
        &self,
        input: &TaskInvocationV1,
        attempt: Option<&PreparedTaskAttempt>,
        retry_tokens: Option<u64>,
    ) -> TaskWorkOutput {
        if let Err(error) = control::check(self.cancellation) {
            return control::refused(error);
        }
        let resolved = match self.resolve_node(&input.node) {
            Ok(value) => value,
            Err(error) => return control::refused(error),
        };
        let commit = |event| {
            control::check(self.cancellation)?;
            if let Some(fence) = self.effect_fence {
                fence()?;
            }
            self.check_dispatch_authority()?;
            self.store
                .lock()
                .expect("Task Store")
                .record_task_provider_event(
                    self.cas,
                    &self.lease,
                    attempt.ok_or("Missing repair Attempt")?.id(),
                    &input.node,
                    event,
                )
                .map_err(|error| error.to_string())?;
            Ok(())
        };
        let commit = (retry_tokens.is_none() && attempt.is_some() && self.direct_stage.is_none())
            .then_some(&commit as af_runner::task::CommitCappedReask<'_>);
        let execute = || {
            self.host.execute_with_reask_accounting(
                self.cas,
                input,
                &resolved.definition,
                attempt,
                self.cancellation,
                retry_tokens,
                commit,
            )
        };
        if let Some(fence) = self.effect_fence
            && let Err(error) = fence()
        {
            self.input_refusal
                .lock()
                .expect("Task input refusal")
                .get_or_insert_with(|| error.clone());
            if let Some(flag) = self.cancellation {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
            return control::refused(error);
        }
        if let Some(DirectTaskStage::Finish(fence)) = self.direct_stage
            && self.calls_model_provider(&resolved.definition)
        {
            let result = self
                .direct_provider
                .lock()
                .map_err(|_| {
                    "Provider usage requires reconciliation after a dispatch panic".to_owned()
                })
                .and_then(|mut provider| {
                    // Cancellation can arrive while another model invocation holds the lock.
                    control::check(self.cancellation)?;
                    let output = provider.dispatch(fence, execute)?;
                    if *provider == DirectProvider::Reconciliation {
                        self.input_refusal
                            .lock()
                            .expect("Task input refusal")
                            .get_or_insert_with(|| "Provider usage requires reconciliation".into());
                    }
                    Ok(output)
                });
            return result.unwrap_or_else(|error| {
                self.input_refusal
                    .lock()
                    .expect("Task input refusal")
                    .get_or_insert_with(|| error.clone());
                if let Some(flag) = self.cancellation {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
                control::refused(error)
            });
        }
        execute()
    }

    pub fn execute(&self) -> Result<RunReport, String> {
        // The run's phases outside any node (invocations, outputs, the run report) are its
        // own spans' children.
        let executed = self.telemetry.span().in_scope(|| self.execute_graph());
        if let Ok(projection) = self.projection() {
            self.telemetry
                .finish(&projection, executed.as_ref().err().map(String::as_str));
        }
        executed
    }

    fn execute_graph(&self) -> Result<RunReport, String> {
        let report = lease::with_heartbeat_supervised(
            &self.store,
            self.cas,
            &self.lease,
            self.heartbeat_control(),
            || self.graph.run(self),
        )?;
        if matches!(
            self.direct_stage,
            Some(DirectTaskStage::ComputeBefore(_) | DirectTaskStage::GateOnly(_))
        ) {
            return Ok(report);
        }
        self.record_run_report(&report)?;
        if !self
            .publication_failures
            .lock()
            .expect("Task publication failures")
            .is_empty()
        {
            self.store
                .lock()
                .expect("Task Store")
                .wait_task(
                    self.cas,
                    &self.lease,
                    af_contracts::task::TaskWaitingReasonV1::NeedsHuman,
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(report)
    }

    pub fn projection(&self) -> Result<TaskProjection, String> {
        self.store
            .lock()
            .expect("Task Store")
            .task_projection(self.cas, self.lease.task_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Unknown Task".into())
    }

    pub fn finish(&self, result_id: &str) -> Result<(), String> {
        let mut store = self.store.lock().expect("Task Store");
        store
            .finish_task(self.cas, &self.lease, result_id, self.authority)
            .map_err(|e| e.to_string())?;
        crate::telemetry::finished(&store, &self.lease);
        Ok(())
    }

    fn commit_domain_output(&self, id: &str) -> Result<(), String> {
        let output: TaskOutputV1 =
            serde_json::from_value(envelope(self.cas, id)?.payload).map_err(|e| e.to_string())?;
        let input: TaskInvocationV1 =
            serde_json::from_value(envelope(self.cas, &output.invocation_id)?.payload)
                .map_err(|e| e.to_string())?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host
                .commit_domain_output(self.cas, &input, id, &output)
        }))
        .unwrap_or_else(|_| Err("Task domain publication panicked".into()));
        self.record_domain_publication(&input.node, result)
    }

    fn record_domain_publication(
        &self,
        node: &str,
        result: Result<(), String>,
    ) -> Result<(), String> {
        let mut failures = self
            .publication_failures
            .lock()
            .expect("Task publication failures");
        if result.is_err() {
            failures.insert(node.into());
        } else {
            failures.remove(node);
        }
        result
    }

    fn typed_inputs(
        &self,
        node: &Node,
        inputs: &ArtifactMap,
    ) -> Result<BTreeMap<String, ArtifactInputV1>, String> {
        let resolved = self.resolve_node(&node.id)?;
        let mut typed = BTreeMap::new();
        for port in &node.inputs {
            let Some(declared) = resolved.definition.contract.inputs.get(&port.name) else {
                continue; // Scheduler guards are control authority, not declared Worker data.
            };
            // A `many` port the operator declares `unbound` may gather artifacts of different
            // Snapshots — a Task-file binding of several recorded outputs (ADR-0134). It then
            // names no Snapshot and each artifact keeps its own in its envelope; every other
            // port still spans exactly one.
            let spans = port.cardinality == af_contracts::PortCardinality::Many
                && declared.affinity == af_contracts::task::pipeline::PortAffinityV1::Unbound {};
            let values = inputs.get(&port.name).map(Vec::as_slice).unwrap_or(&[]);
            if values.is_empty() {
                if port.optional {
                    continue;
                } else {
                    return Err(format!("Required input {} is absent", port.name));
                }
            }
            let mut snapshot = None;
            let mut several = false;
            for (index, id) in values.iter().enumerate() {
                let value = envelope(self.cas, id)?;
                if value.artifact_type != port.artifact_type {
                    return Err(format!("Input {} has a different type", port.name));
                }
                if index == 0 {
                    snapshot = value.subject_snapshot_id;
                } else if snapshot != value.subject_snapshot_id {
                    if !spans {
                        return Err("One Task port spans different Snapshots".into());
                    }
                    several = true;
                }
            }
            if several {
                snapshot = None;
            }
            let value = ArtifactInputV1 {
                artifact_ids: values.to_vec(),
                artifact_type: port.artifact_type.clone(),
                cardinality: port.cardinality,
                snapshot_id: snapshot,
            };
            value.validate()?;
            typed.insert(port.name.clone(), value);
        }
        // A judging Worker's Diff Subject is the kernel's to supply, never a Pipeline's: the
        // change between the base it reads at `../base` and its source (ADR-0254).
        let declares = resolved
            .definition
            .contract
            .inputs
            .get(DIFF_SUBJECT_PORT)
            .is_some_and(|port| port.artifact_type == DIFF_SUBJECT_V1);
        if declares
            && let Some(source) = typed.get("source")
            && let Some(subject) =
                source::kernel_diff_subject(self.cas, &self.plan_id, &node.id, source)?
        {
            typed.insert(DIFF_SUBJECT_PORT.into(), subject);
        }
        Ok(typed)
    }

    fn prepare(&self, input: &TaskInvocationV1) -> Result<PreparedTaskAttempt, String> {
        let attempt = self
            .store
            .lock()
            .expect("Task Store")
            .reserve_task_attempt(self.cas, &self.lease, &input.node, self.authority)
            .map_err(|e| e.to_string())?;
        // Release the Store lock before pure host capture; it may read shared domain evidence.
        let context = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host.prepare_context(
                self.cas,
                input,
                &self.resolve_node(&input.node)?.definition,
                &attempt,
            )
        }))
        .unwrap_or_else(|_| Err("Task context capture panicked".into()));
        let result = context.and_then(|context_id| {
            self.store
                .lock()
                .expect("Task Store")
                .bind_task_attempt_context(
                    self.cas,
                    &self.lease,
                    &attempt,
                    &context_id,
                    self.authority,
                )
                .map_err(|e| e.to_string())
        });
        if result.is_err() {
            // Failure is recorded in the RunReport. Release uses a bounded stable reason,
            // never arbitrary host error text; old-writer recovery covers a lost lease.
            self.store
                .lock()
                .expect("Task Store")
                .release_reserved_task_attempt(
                    self.cas,
                    &self.lease,
                    &attempt,
                    "Task context was not admitted",
                )
                .map_err(|e| {
                    format!(
                        "{}; reservation release failed: {e}",
                        result.as_ref().unwrap_err()
                    )
                })?;
        }
        result
    }

    fn record_output(
        &self,
        input_id: &str,
        input: &TaskInvocationV1,
        values: BTreeMap<String, ArtifactInputV1>,
        attempt: Option<&PreparedTaskAttempt>,
    ) -> Result<String, String> {
        let producer = match attempt {
            Some(attempt) => Producer::Attempt {
                run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                node_id: input.node.clone(),
                attempt_id: attempt.id().into(),
            },
            None => Producer::KernelOperation {
                run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                node_id: Some(input.node.clone()),
                operation_id: "task-node-output@1".into(),
            },
        };
        let mut refs = BTreeSet::from([input_id.to_owned()]);
        refs.extend(values.values().flat_map(|p| p.artifact_ids.iter().cloned()));
        let out = TaskOutputV1 {
            invocation_id: input_id.into(),
            outputs: values,
        };
        out.validate()?;
        self.cas
            .put_artifact(
                TASK_OUTPUT_V1,
                producer,
                refs.into_iter().collect(),
                None,
                serde_json::to_value(out).map_err(|e| e.to_string())?,
            )
            .map(|(id, _)| id)
            .map_err(|e| e.to_string())
    }
}

/// Whether an Attempt of `operator` starts a model Worker or a Provider probe: the Attempts the
/// free-disk floor refuses before they start. Checks meet the floor inside their own operator,
/// where a refusal is the check's result.
fn starts_a_worker(operator: &CompiledOperator) -> bool {
    use af_contracts::task::pipeline::TaskOperatorV1;
    match operator {
        CompiledOperator::ProviderAdmission { .. } => true,
        CompiledOperator::Primitive { operator, .. } => matches!(
            operator,
            TaskOperatorV1::Worker { .. }
                | TaskOperatorV1::Verify { .. }
                | TaskOperatorV1::FixVerify { .. }
                | TaskOperatorV1::OptimizationExperiment { .. }
        ),
        _ => false,
    }
}

impl TaskRuntime<'_, '_> {
    /// Record the end of an Attempt its wall stopped (ADR-0257): one
    /// `af/TaskAttemptWallEnd@1` among the Attempt's raw evidence, naming the partial tree the
    /// host kept, and the Attempt's error led by what happened in those words. Returns the
    /// record's ID.
    fn record_wall_end(
        &self,
        input: &TaskInvocationV1,
        attempt: &PreparedTaskAttempt,
        wall_ms: u64,
        elapsed_ms: u64,
        worker: Option<&str>,
        result: &mut TaskWorkOutput,
    ) -> Result<String, String> {
        use af_contracts::task::attempt_wall::*;
        let mut partial = None;
        for id in &result.raw_artifact_ids {
            // Raw captures share this list with typed records and need not be envelopes.
            let Ok(Some(envelope)) = self.cas.get_optional_artifact(id) else {
                continue;
            };
            if envelope.artifact_type == TASK_PARTIAL_CANDIDATE_V1 {
                let record: TaskPartialCandidateV1 =
                    serde_json::from_value(envelope.payload).map_err(|e| e.to_string())?;
                record.validate()?;
                partial = Some((id.clone(), record));
            }
        }
        let end = TaskAttemptWallEndV1 {
            schema: TASK_ATTEMPT_WALL_END_SCHEMA.into(),
            task_id: self.lease.task_id().into(),
            node: input.node.clone(),
            attempt_id: attempt.id().into(),
            wall_ms,
            elapsed_ms,
            partial_candidate_id: partial.as_ref().map(|(id, _)| id.clone()),
        };
        end.validate()?;
        let (id, _) = self
            .cas
            .put_artifact(
                TASK_ATTEMPT_WALL_END_V1,
                Producer::Attempt {
                    run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                    node_id: input.node.clone(),
                    attempt_id: attempt.id().into(),
                },
                end.partial_candidate_id.iter().cloned().collect(),
                None,
                serde_json::to_value(&end).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        // Durable before the rest of the Attempt is published: a writer lost from here on
        // leaves its successor this record to settle the Attempt from (ADR-0257).
        self.cas.flush().map_err(|e| e.to_string())?;
        self.store
            .lock()
            .expect("Task Store")
            .record_task_attempt_wall_end(
                &task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                attempt.id(),
                &id,
            )
            .map_err(|error| format!("Cannot keep the Attempt wall end: {error}"))?;
        result.raw_artifact_ids.push(id.clone());
        if let Err(error) = &mut result.outputs {
            let kept = match &partial {
                Some((partial_id, record)) => format!(
                    "; its edits ({} path{}) are kept as partial candidate {partial_id}, never \
                     accepted, verified or delivered on its own; a continuation starts from them",
                    record.changed_paths,
                    if record.changed_paths == 1 { "" } else { "s" }
                ),
                None => String::new(),
            };
            *error = format!("{}{kept}; {error}", end.describe(worker));
        }
        Ok(id)
    }

    fn capture_invocation(&self, input: &TaskInvocationV1) -> Result<String, String> {
        input.validate()?;
        if input.plan_id != self.plan_id {
            return Err("Task invocation changed its captured plan".into());
        }
        let refs: BTreeSet<_> = input
            .inputs
            .values()
            .flat_map(|p| p.artifact_ids.iter().cloned())
            .chain([input.plan_id.clone()])
            .collect();
        let (id, _) = self
            .cas
            .put_artifact(
                TASK_INVOCATION_V1,
                Producer::KernelOperation {
                    run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                    node_id: Some(input.node.clone()),
                    operation_id: "task-node-invocation@1".into(),
                },
                refs.into_iter().collect(),
                None,
                serde_json::to_value(input).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn execute_node(&self, node: &Node, inputs: &ArtifactMap) -> Result<ArtifactMap, String> {
        let state = self
            .projection()?
            .execution
            .ok_or("Task has no invocation")?;
        if let Some((_, output)) = state.outputs.get(&node.id) {
            return Ok(artifact_map(&output.outputs));
        }
        if let Some((id, attempt)) = state.reusable_output(&node.id) {
            let output: TaskOutputV1 = serde_json::from_value(envelope(self.cas, &id)?.payload)
                .map_err(|e| e.to_string())?;
            self.pending_outputs
                .lock()
                .expect("Task outputs")
                .insert(node.id.clone(), (id, Some(attempt)));
            return Ok(artifact_map(&output.outputs));
        }
        let (input_id, input) = state
            .invocations
            .get(&node.id)
            .ok_or("Task invocation is not recorded")?;
        // Replaying an already selected result above is factual recovery. Every new operation,
        // including a pure installed operation, still requires current dispatch authority.
        control::check(self.cancellation)?;
        self.check_node_authority(&node.id, true)?;
        let resolved = state.resolve_node(&node.id).map_err(|e| e.to_string())?;
        let compiled = &resolved.definition;
        if matches!(
            compiled.operator,
            CompiledOperator::RootInputs | CompiledOperator::Select
        ) {
            self.check_dispatch_authority()?;
            let values = if matches!(compiled.operator, CompiledOperator::RootInputs) {
                self.graph.inputs.clone()
            } else {
                let selected = self.graph.select_output(&node.id, inputs, |id| {
                    serde_json::from_value(
                        envelope(self.cas, id)?
                            .payload
                            .get("outcome")
                            .cloned()
                            .ok_or("Missing outcome")?,
                    )
                    .map_err(|e| e.to_string())
                })?;
                let ids = &selected["output"];
                let value = input
                    .inputs
                    .iter()
                    .find(|(name, value)| {
                        name.as_str() != "condition" && &value.artifact_ids == ids
                    })
                    .map(|(_, value)| value.clone())
                    .ok_or("Selected value is not a declared arm")?;
                BTreeMap::from([("output".into(), value)])
            };
            control::check(self.cancellation)?;
            let out = self.record_output(input_id, input, values.clone(), None)?;
            self.pending_outputs
                .lock()
                .expect("Task outputs")
                .insert(node.id.clone(), (out, None));
            return Ok(artifact_map(&values));
        }
        let allowance = resolved.allowance.as_ref();
        let (_, slot) = crate::telemetry::operator_kind(compiled);
        let node_span = tracing::Span::current();
        let mut last_error = String::new();
        for index in 0..allowance.map_or(1, |a| a.max_attempts) {
            control::check(self.cancellation)?;
            let attempt = if allowance.is_some() {
                Some(if index == 0 {
                    self.prepared
                        .lock()
                        .expect("prepared Tasks")
                        .remove(&node.id)
                        .ok_or("Task Attempt was not prepared")?
                } else {
                    self.prepare(input)?
                })
            } else {
                None
            };
            let attempt_span = match &attempt {
                Some(attempt) => {
                    self.telemetry
                        .attempt(&node_span, &node.id, attempt.id(), slot.as_deref())
                }
                None => tracing::Span::none(),
            };
            let _attempting = attempt_span.enter();
            if let Some(attempt) = &attempt {
                let admission = crate::telemetry::admission(
                    attempt.reservation().tokens,
                    self.telemetry.provider(slot.as_deref()).as_deref(),
                );
                let admitting = Instant::now();
                let admitted = admission.in_scope(|| -> Result<(), String> {
                    // Below the machine's free-disk floor a Worker Attempt never starts: it is
                    // released before any Provider is contacted, charged nothing, and the Task
                    // stays resumable once space is freed (ADR-0144).
                    if starts_a_worker(&compiled.operator)
                        && let Err(refusal) = crate::storage::ensure_free_disk()
                    {
                        let _ = self.store.lock().expect("Task Store").release_task_attempt(
                            self.cas,
                            &self.lease,
                            attempt,
                            &refusal,
                        );
                        // Every other node stops as on an interrupt; the caller sees why.
                        *self.disk_refusal.lock().expect("Task disk refusal") =
                            Some(refusal.clone());
                        if let Some(flag) = self.cancellation {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        return Err(refusal);
                    }
                    if let Err(refusal) = self
                        .host
                        .admit_execution(input)
                        .and_then(|()| self.dispatch_authority.map_or(Ok(()), |check| check()))
                        .and_then(|()| control::check(self.cancellation))
                    {
                        let released = self.store.lock().expect("Task Store").release_task_attempt(
                            self.cas,
                            &self.lease,
                            attempt,
                            &refusal,
                        );
                        let refusal = match released {
                            Ok(_) => refusal,
                            Err(error) => format!("{refusal}; reservation release failed: {error}"),
                        };
                        self.refuse_execution(&refusal);
                        return Err(refusal);
                    }
                    let start = self.store.lock().expect("Task Store").start_task_attempt(
                        self.cas,
                        &self.lease,
                        attempt,
                        self.authority,
                    );
                    if let Err(error) = start {
                        let _ = self.store.lock().expect("Task Store").release_task_attempt(
                            self.cas,
                            &self.lease,
                            attempt,
                            &error.to_string(),
                        );
                        return Err(error.to_string());
                    }
                    Ok(())
                });
                crate::telemetry::admission_end(
                    &admission,
                    admitting.elapsed(),
                    admitted.as_ref().err().map(String::as_str),
                );
                if let Err(refusal) = admitted {
                    crate::telemetry::outcome(&attempt_span, Some(("refused", &refusal)));
                    return Err(refusal);
                }
            } else {
                self.check_dispatch_authority()?;
            }
            let started = SystemTime::now();
            let timer = Instant::now();
            let mut result = self.execute_attempt(input, attempt.as_ref());
            // A Worker that missed its wall is named by its slot, not as Review's reviewer.
            if let (Err(error), Some(slot)) = (&mut result.outputs, slot.as_deref()) {
                *error = af_runner::model::name_timed_out_worker(error, slot);
            }
            // A Worker Attempt its wall ended says so first, with the wall and the time it took,
            // and records it as typed raw evidence beside the partial tree a writer left
            // (ADR-0257). The Attempt is still a failed one: charged and counted as every
            // failed Attempt is.
            // The record is written once the Attempt's usage is retained, so a CAS failure
            // while it is written cannot lose the counters the Worker reported (ADR-0068).
            let wall_reached = match (&attempt, &result.outputs, allowance) {
                (Some(attempt), Err(error), Some(allowance))
                    if slot.is_some()
                        && attempt_wall_reached(attempt, error)
                        && control::check(self.cancellation).is_ok() =>
                {
                    Some((
                        allowance.wall_ms_per_attempt,
                        timer.elapsed().as_millis() as u64,
                    ))
                }
                _ => None,
            };
            let mut wall_ended = None;
            let refused_input = result.refused_input;
            // The kernel's accounting of the Attempt's usage, one `af.usage.account` span.
            let usage_span = if attempt.is_some() {
                crate::telemetry::usage_account()
            } else {
                tracing::Span::none()
            };
            let accounting = usage_span.enter();
            let mut charge_incomplete = false;
            let mut charge_floor: Option<u128> = None;
            if let Some(attempt) = &attempt {
                // Capture known charge before output CAS admission: a crash during output or
                // diagnostic publication must not hide an already reported Provider overrun.
                // The event ledger remains authoritative; recovery only raises its charge.
                let usage_result = match result.usage.take() {
                    Some(usage) => Ok(Some(usage)),
                    None => result
                        .usage_id
                        .as_deref()
                        .map(|id| af_runner::task::usage::read_task_usage_exact(self.cas, id))
                        .transpose(),
                };
                let usage = usage_result.as_ref().ok().and_then(Option::as_ref);
                let observation = result.usage_observation.take();
                if let Some(observation) = &observation {
                    observation.validate()?;
                    if observation.reported_usage.as_ref() != usage {
                        refuse_billing(
                            &mut result.outputs,
                            "Native usage observation differs from the returned counters",
                        );
                    }
                    if !observation.charge_complete {
                        charge_incomplete = true;
                        if result.notes.capped_format_charge == 0 {
                            refuse_billing(&mut result.outputs, INCOMPLETE_BILLING);
                        }
                    }
                }
                let charge = result
                    .charged_tokens
                    .into_iter()
                    .chain(usage.as_ref().map(|usage| usage.chargeable_tokens.get()))
                    .chain(
                        observation
                            .as_ref()
                            .and_then(|o| o.reported_usage.as_ref())
                            .map(|u| u.chargeable_tokens.get()),
                    )
                    .max();
                // Reported but incomplete counters keep the reservation floor at settlement; an
                // observation without any counter is no report (ADR-0143). The floor is not
                // usage: the wall record and the usage observation below keep what was
                // observed, so an Attempt abandoned meanwhile is charged only that (ADR-0209).
                if observation
                    .as_ref()
                    .is_some_and(|o| !o.charge_complete && o.reported_usage.is_some())
                    && result.notes.capped_format_charge == 0
                {
                    charge_floor = Some(u128::from(attempt.reservation().tokens));
                }
                result.charged_tokens = charge;
                let wall = af_store::TaskAttemptWall {
                    run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                    attempt_id: attempt.id().into(),
                    node_id: node.id.clone(),
                    round: 0,
                    epoch: u32::try_from(self.lease.epoch()).unwrap_or(u32::MAX),
                    started_unix_ms: started
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64),
                    elapsed_ms: timer.elapsed().as_millis() as u64,
                    usage: charge.map(|chargeable_tokens| {
                        af_contracts::task::usage::TaskTokenUsageV3 {
                            input_tokens: usage.as_ref().and_then(|u| u.input_tokens),
                            output_tokens: usage.as_ref().and_then(|u| u.output_tokens),
                            cache_read_tokens: usage.as_ref().and_then(|u| u.cache_read_tokens),
                            cache_write_tokens: usage.as_ref().and_then(|u| u.cache_write_tokens),
                            reasoning_tokens: usage.as_ref().and_then(|u| u.reasoning_tokens),
                            chargeable_tokens: chargeable_tokens.into(),
                        }
                    }),
                };
                let store = self.store.lock().expect("Task Store");
                match &observation {
                    Some(observation) => {
                        store.record_task_attempt_wall_with_observation(&wall, observation)
                    }
                    None => store.record_task_attempt_wall(&wall),
                }
                .map_err(|error| format!("Cannot retain Task usage before publication: {error}"))?;
                drop(store);
                if let Some((wall_ms, elapsed_ms)) = wall_reached {
                    wall_ended = Some(self.record_wall_end(
                        input,
                        attempt,
                        wall_ms,
                        elapsed_ms,
                        slot.as_deref(),
                        &mut result,
                    )?);
                }
                let store = self.store.lock().expect("Task Store");
                // SQL-only reads remain available through CAS failure. A repeated measurement
                // cannot erase earlier incompleteness or lower the effective sidecar floor.
                let observation = store
                    .task_attempt_usage_observation(&wall.run_id, attempt.id())
                    .map_err(|e| e.to_string())?;
                let prior_charge = store
                    .task_attempt_wall(&wall.run_id)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|w| w.attempt_id == attempt.id())
                    .and_then(|w| w.usage)
                    .map(|u| u.chargeable_tokens.get());
                drop(store);
                let charge = charge.into_iter().chain(prior_charge).max();
                result.charged_tokens = charge;
                if let Some(observation) = &observation {
                    if !observation.charge_complete {
                        charge_incomplete = true;
                        if result.notes.capped_format_charge == 0 {
                            refuse_billing(&mut result.outputs, INCOMPLETE_BILLING);
                        }
                        if observation.reported_usage.is_some()
                            && result.notes.capped_format_charge == 0
                        {
                            charge_floor = Some(u128::from(attempt.reservation().tokens));
                        }
                    }
                    let id = af_store::store::task::execution::usage_observation::capture_task_usage_observation(
                        self.cas, Producer::Attempt { run_id: wall.run_id.clone(), node_id: input.node.clone(), attempt_id: attempt.id().into() },
                        attempt.context_id(), observation,
                    ).map_err(|error| error.to_string())?;
                    result.raw_artifact_ids.push(id);
                }
                let usage = usage_result?;
                if let Some(charge) = charge
                    && (result.usage_id.is_none()
                        || usage
                            .as_ref()
                            .is_none_or(|u| u.chargeable_tokens.get() != charge))
                {
                    let mut usage = usage.unwrap_or_default();
                    usage.chargeable_tokens = charge.into();
                    result.usage_id = Some(af_runner::task::usage::persist_task_usage_exact(
                        self.cas,
                        Producer::Attempt {
                            run_id: wall.run_id,
                            node_id: input.node.clone(),
                            attempt_id: attempt.id().into(),
                        },
                        attempt.context_id(),
                        &usage,
                    )?);
                }
                if let (Some(charged_tokens), Some(usage_id)) = (charge, &result.usage_id) {
                    self.store
                        .lock()
                        .expect("Task Store")
                        .observe_task_usage(
                            self.cas,
                            &self.lease,
                            TaskExecutionRecordV1::UsageObserved {
                                attempt_id: attempt.id().into(),
                                charged_tokens,
                                usage_id: usage_id.clone(),
                                raw_artifact_ids: result.raw_artifact_ids.clone(),
                            },
                        )
                        .map_err(|error| error.to_string())?;
                }
            }
            let known = result
                .charged_tokens
                .into_iter()
                .chain(
                    result
                        .usage
                        .as_ref()
                        .map(|usage| usage.chargeable_tokens.get()),
                )
                .max();
            // No usage was reported: the Attempt is charged zero and its usage is recorded as
            // unknown with what af knows of its cause, never estimated and never the reservation
            // (ADR-0143). The reservation bounded it while it ran; settlement releases it.
            let unknown_usage = (attempt.is_some() && known.is_none()).then(|| {
                use af_contracts::task::usage::{
                    TaskUnknownUsageCauseV1 as Cause, TaskUnknownUsageV1,
                };
                let interrupted = control::check(self.cancellation).is_err();
                TaskUnknownUsageV1 {
                    cause: result
                        .unknown_usage_cause
                        .filter(|cause| *cause != Cause::Unreported)
                        .or(interrupted.then_some(Cause::Interrupted))
                        .unwrap_or(Cause::Unreported),
                }
            });
            let mut charged = known.unwrap_or(0);
            drop(accounting);
            crate::telemetry::usage_account_end(
                &usage_span,
                match (&unknown_usage, charge_incomplete) {
                    (Some(_), _) => "unknown",
                    (None, true) => "incomplete",
                    (None, false) => "complete",
                },
                unknown_usage.as_ref(),
                charged.max(u128::from(result.notes.capped_format_charge)),
            );
            let reported = result.usage.clone();
            if attempt.is_none() && (charged != 0 || result.usage_observation.is_some()) {
                return Err("Pure Task operator reported a paid operation".into());
            }
            let cancelled = control::check(self.cancellation).is_err();
            if let Err(error) = control::check(self.cancellation) {
                result.outputs = Err(error);
            }
            // The admission of the Attempt's outputs against its node contract.
            let parse_span = if attempt.is_some() {
                crate::telemetry::output_parse(
                    compiled
                        .contract
                        .outputs
                        .values()
                        .map(|port| port.artifact_type.clone())
                        .collect(),
                )
            } else {
                tracing::Span::none()
            };
            let worker_failure = result.outputs.as_ref().err().cloned();
            let mut produced = parse_span.in_scope(|| {
                result.outputs.and_then(|values| {
                    self.record_output(input_id, input, values.clone(), attempt.as_ref())
                        .map(|id| (id, values))
                })
            });
            if let Some(attempt) = &attempt {
                // A writer that lost its lease records nothing more: its successor settles this
                // Attempt as abandoned by a lost writer, from the usage retained above
                // (ADR-0209).
                if self.writer_lost() {
                    return Err(format!(
                        "{}: Attempt {} of {} is left for the next writer to settle",
                        lease::WRITER_LOST,
                        attempt.id(),
                        input.node
                    ));
                }
                let conclusion = match &produced {
                    Ok((output_id, _)) => TaskAttemptResultV1::Succeeded {
                        output_id: output_id.clone(),
                    },
                    // Its host stopped it (SIGINT or SIGTERM): no answer of the Attempt, so it
                    // is abandoned and counts against the node's recovery allowance, not its
                    // Attempt limit (ADR-0209).
                    Err(error) if cancelled => {
                        let diagnostic_id = self.cas.put_json(&serde_json::json!({"schema":"af.task-diagnostic/1", "error":error, "cause":"host_cancelled"})).map_err(|e| e.to_string())?;
                        TaskAttemptResultV1::Abandoned { diagnostic_id }
                    }
                    Err(error) => {
                        if let Some(kind) = result.notes.native_failure {
                            let evidence =
                                af_runner::native_failure::NativeFailureEvidenceV1::new(kind);
                            let (id, _) = self
                                .cas
                                .put_artifact(
                                    af_runner::native_failure::NATIVE_FAILURE_EVIDENCE_V1,
                                    Producer::Attempt {
                                        run_id: task_run_id(self.lease.task_id())
                                            .map_err(|e| e.to_string())?,
                                        node_id: input.node.clone(),
                                        attempt_id: attempt.id().into(),
                                    },
                                    vec![attempt.context_id().into()],
                                    None,
                                    serde_json::to_value(evidence).map_err(|e| e.to_string())?,
                                )
                                .map_err(|e| e.to_string())?;
                            result.raw_artifact_ids.push(id);
                        }
                        // The closed class of a failure af knows better than its words: the
                        // Attempt wall, or the Provider's environment (ADR-0257).
                        let mut diagnostic =
                            serde_json::json!({"schema":"af.task-diagnostic/1", "error":error});
                        if wall_ended.is_some() {
                            diagnostic["cause"] = "attempt_wall".into();
                        } else if result.notes.environment {
                            diagnostic["cause"] = "environment".into();
                        }
                        let diagnostic_id =
                            self.cas.put_json(&diagnostic).map_err(|e| e.to_string())?;
                        TaskAttemptResultV1::Failed {
                            diagnostic_id,
                            feedback_id: result.feedback_id,
                        }
                    }
                };
                // An Attempt that answered, or failed on its own, is charged at least the
                // reservation its incomplete counters keep; an abandoned one only what it was
                // observed to use, and its reservation returns to the Task (ADR-0209).
                let abandoned = matches!(conclusion, TaskAttemptResultV1::Abandoned { .. });
                if !abandoned
                    && unknown_usage.is_none()
                    && let Some(floor) = charge_floor.filter(|floor| *floor > charged)
                {
                    let mut usage = result
                        .usage_id
                        .as_deref()
                        .map(|id| af_runner::task::usage::read_task_usage_exact(self.cas, id))
                        .transpose()?
                        .unwrap_or_default();
                    usage.chargeable_tokens = floor.into();
                    result.usage_id = Some(af_runner::task::usage::persist_task_usage_exact(
                        self.cas,
                        Producer::Attempt {
                            run_id: task_run_id(self.lease.task_id()).map_err(|e| e.to_string())?,
                            node_id: input.node.clone(),
                            attempt_id: attempt.id().into(),
                        },
                        attempt.context_id(),
                        &usage,
                    )?);
                    charged = floor;
                }
                let settlement = self
                    .store
                    .lock()
                    .expect("Task Store")
                    .settle_task_attempt_with_feedback(
                        self.cas,
                        &self.lease,
                        TaskExecutionRecordV1::Settled {
                            attempt_id: attempt.id().into(),
                            charged_tokens: charged,
                            result: conclusion,
                            raw_artifact_ids: result.raw_artifact_ids,
                            usage_id: result.usage_id,
                            unknown_usage,
                        },
                        self.authority,
                        || {
                            self.host
                                .output_rejection_feedback(self.cas, input, attempt)
                                .map_err(af_store::StoreError::Artifact)
                        },
                    )
                    .map_err(|e| e.to_string())?;
                if let af_store::store::task::execution::TaskSettlement::OutputRejected { reason } =
                    settlement
                {
                    produced = Err(reason);
                }
                match (&worker_failure, produced.as_ref().err()) {
                    // The Worker produced nothing to admit: the parse saw its failure.
                    (Some(failure), _) => {
                        crate::telemetry::outcome(&parse_span, Some(("failed", failure.as_str())))
                    }
                    (None, refusal) => {
                        crate::telemetry::output_parse_end(&parse_span, refusal.map(String::as_str))
                    }
                }
                let class = if refused_input {
                    "model_refused"
                } else {
                    "failed"
                };
                crate::telemetry::attempt_end(
                    &attempt_span,
                    charged.max(u128::from(result.notes.capped_format_charge)),
                    reported.as_ref(),
                    unknown_usage.as_ref(),
                    produced
                        .as_ref()
                        .err()
                        .map(|reason| (class, reason.as_str())),
                );
            }
            match produced {
                Ok((id, values)) => {
                    self.pending_outputs.lock().expect("Task outputs").insert(
                        node.id.clone(),
                        (id, attempt.as_ref().map(|a| a.id().to_owned())),
                    );
                    return Ok(artifact_map(&values));
                }
                // A refused input is flagged again: the node fails now, with its Attempts left
                // unspent and nothing exhausted (ADR-0147).
                Err(error) if refused_input => return Err(error),
                Err(error)
                    if matches!(
                        self.direct_stage,
                        Some(DirectTaskStage::ComputeBefore(_) | DirectTaskStage::Finish(_))
                    ) && self.calls_model_provider(compiled)
                        && (unknown_usage.is_some() || charge_incomplete) =>
                {
                    let reason = format!("Provider usage requires reconciliation: {error}");
                    if matches!(self.direct_stage, Some(DirectTaskStage::Finish(_))) {
                        self.input_refusal
                            .lock()
                            .expect("Task input refusal")
                            .get_or_insert_with(|| reason.clone());
                        if let Some(flag) = self.cancellation {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    return Err(reason);
                }
                Err(error) if result.notes.unbounded_format_failure => return Err(error),
                Err(error) => last_error = error,
            }
        }
        if allowance.is_some() {
            self.failures
                .lock()
                .expect("Task failures")
                .insert(node.id.clone(), NodeFailureClass::RunBudgetExhausted);
        }
        Err(last_error)
    }
}

/// True when `candidate` is strictly downstream of `gate` in `graph` (reachable forward from
/// `gate` through node inputs or conditions). Refused throughout `ComputeBefore(gate)` even if
/// `gate` is suppressed or fails before recording an invocation.
fn is_downstream_of_gate(graph: &CompiledTask, gate: &str, candidate: &str) -> bool {
    if candidate == gate {
        return false;
    }
    let mut visited = BTreeSet::new();
    let mut stack = vec![gate];
    while let Some(current) = stack.pop() {
        for (id, node) in &graph.nodes {
            let depends = node.inputs.values().any(|address| address.node == current)
                || node
                    .conditions
                    .iter()
                    .any(|cond| cond.source.node == current);
            if depends && visited.insert(id.as_str()) {
                if id == candidate {
                    return true;
                }
                stack.push(id.as_str());
            }
        }
    }
    false
}

impl Dispatch for TaskRuntime<'_, '_> {
    fn coordinates_owned_children(&self, node: &Node) -> bool {
        self.graph.owned_children.contains_key(&node.id)
            || self.graph.experimental_slots.contains_key(&node.id)
    }

    fn owned_child_parallelism(&self, node: &Node) -> Option<usize> {
        self.graph
            .experimental_slots
            .get(&node.id)
            .map(|slot| slot.max_concurrency as usize)
    }

    fn expand_owned_children(
        &self,
        node: &Node,
        _inputs: &ArtifactMap,
    ) -> Result<Vec<af_graph::OwnedChildDispatch>, String> {
        self.check_dispatch_authority()?;
        if self.graph.experimental_slots.contains_key(&node.id) {
            self.expand_experiment(node)
        } else {
            self.expand_children(node)
        }
    }

    fn complete_owned_children(
        &self,
        node: &Node,
        _inputs: &ArtifactMap,
        children: &[(String, af_graph::NodeOutcome)],
    ) -> Result<ArtifactMap, String> {
        self.check_dispatch_authority()?;
        if self.graph.experimental_slots.contains_key(&node.id) {
            self.complete_experiment(node, children)
        } else {
            self.complete_children(node, children)
        }
    }

    fn task_node_selected(&self, node: &Node, inputs: &ArtifactMap) -> Result<bool, String> {
        if self.resolve_node(&node.id)?.owned.is_some() || !self.graph.nodes.contains_key(&node.id)
        {
            return Ok(true); // The captured Provider/condition barriers admit the owner.
        }
        self.graph.node_selected(&node.id, inputs, |id| {
            let value = envelope(self.cas, id)?;
            serde_json::from_value(
                value
                    .payload
                    .get("outcome")
                    .cloned()
                    .ok_or("Typed receipt has no outcome")?,
            )
            .map_err(|e| e.to_string())
        })
    }

    fn failure_class(&self, node_id: &str) -> Option<NodeFailureClass> {
        self.failures
            .lock()
            .expect("Task failures")
            .get(node_id)
            .copied()
    }

    fn record_invocation(&self, node: &Node, inputs: &ArtifactMap) -> Result<(), String> {
        let mut input = TaskInvocationV1 {
            plan_id: self.plan_id.clone(),
            node: node.id.clone(),
            inputs: self.typed_inputs(node, inputs)?,
        };
        let state = self.projection()?.execution;
        let replayed = state.as_ref().is_some_and(|e| {
            e.outputs.contains_key(&node.id) || e.reusable_output(&node.id).is_some()
        });
        if !replayed
            && matches!(self.direct_stage, Some(DirectTaskStage::GateOnly(gate)) if gate != node.id)
        {
            return Err("Node is outside the assigned Gate".into());
        }
        if !replayed
            && matches!(
                self.direct_stage,
                Some(DirectTaskStage::ComputeBefore(gate))
                    if is_downstream_of_gate(&self.graph, gate, &node.id)
            )
        {
            return Err("Gate awaits an independent build worker".into());
        }
        let existing = state
            .as_ref()
            .and_then(|state| state.invocations.get(&node.id));
        if let Some((_, prior)) = existing {
            for port in [
                af_contracts::task::development::DEVELOPMENT_WARM_PORT,
                af_contracts::task::knowledge::KNOWLEDGE_PORT,
            ] {
                if let Some(value) = prior.inputs.get(port) {
                    input.inputs.insert(port.into(), value.clone());
                }
            }
        } else {
            let definition = state
                .as_ref()
                .map(|state| state.resolve_node(&node.id))
                .transpose()
                .map_err(|error| error.to_string())?;
            let definition = definition
                .as_ref()
                .map(|node| &node.definition)
                .or_else(|| self.graph.nodes.get(&node.id))
                .ok_or("Unknown invocation node")?;
            self.host
                .prepare_invocation(self.cas, &mut input, definition)?;
        }
        let id = self.capture_invocation(&input)?;
        if let Some((recorded, prior)) = existing {
            if recorded != &id || prior != &input {
                return Err("Invocation replay changed its exact inputs".into());
            }
            self.check_node_authority(&node.id, false)?;
        } else {
            control::check(self.cancellation)?;
            self.store
                .lock()
                .expect("Task Store")
                .record_task_invocation(self.cas, &self.lease, &id, self.authority)
                .map_err(|e| e.to_string())?;
        }
        if !replayed
            && matches!(self.direct_stage, Some(DirectTaskStage::ComputeBefore(gate)) if gate == node.id)
        {
            return Err("Gate awaits an independent build worker".into());
        }
        let published = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host.commit_domain_invocation(self.cas, &id, &input)
        }))
        .unwrap_or_else(|_| Err("Task domain invocation publication panicked".into()));
        self.record_domain_publication(&node.id, published)?;
        // The callback runs without the Store lock. A concurrent authority change must stop
        // this invocation even when it is an installed operation with no paid Attempt.
        let replayed = self.projection()?.execution.as_ref().is_some_and(|e| {
            e.outputs.contains_key(&node.id) || e.reusable_output(&node.id).is_some()
        });
        if !replayed {
            control::check(self.cancellation)?;
        }
        self.check_node_authority(
            &node.id,
            !replayed
                && !self.graph.owned_children.contains_key(&node.id)
                && !self.graph.experimental_slots.contains_key(&node.id),
        )?;
        if self.resolve_node(&node.id)?.allowance.is_some() && !replayed {
            let attempt = self.prepare(&input)?;
            self.prepared
                .lock()
                .expect("prepared Tasks")
                .insert(node.id.clone(), attempt);
        }
        Ok(())
    }

    fn run(&self, node: &Node, inputs: &ArtifactMap) -> Result<ArtifactMap, String> {
        let span = self
            .telemetry
            .node(&node.id, self.graph.nodes.get(&node.id));
        let mut ran = span.in_scope(|| self.execute_node(node, inputs));
        let unstarted = if ran.is_err() {
            self.prepared
                .lock()
                .expect("prepared Tasks")
                .remove(&node.id)
        } else {
            None
        };
        if let Some(attempt) = unstarted {
            // record_invocation admitted this context before the scheduler's worker thread
            // began. Cancellation/currentness can stop execute_node before it takes the
            // capability. No work started: release the exact reservation through the Store,
            // under the current lease. Started or fenced work is never released here.
            if let Err(error) = self.store.lock().expect("Task Store").release_task_attempt(
                self.cas,
                &self.lease,
                &attempt,
                "Task stopped before durable dispatch",
            ) {
                ran = Err(format!(
                    "{}; reservation release failed: {error}",
                    ran.unwrap_err()
                ));
            }
        }
        let refused =
            self.execution_refusal().is_some() || control::check(self.cancellation).is_err();
        crate::telemetry::outcome(
            &span,
            ran.as_ref()
                .err()
                .map(|reason| (if refused { "refused" } else { "failed" }, reason.as_str())),
        );
        ran
    }

    fn record_outputs(&self, node: &Node, outputs: &ArtifactMap) -> Result<(), String> {
        if let Some((id, recorded)) = self
            .projection()?
            .execution
            .as_ref()
            .and_then(|e| e.outputs.get(&node.id))
        {
            return if artifact_map(&recorded.outputs) == *outputs {
                self.commit_domain_output(id)
            } else {
                Err("Replayed Task outputs changed".into())
            };
        }
        let (id, attempt) = self
            .pending_outputs
            .lock()
            .expect("Task outputs")
            .remove(&node.id)
            .ok_or("Task output has no durable settlement")?;
        if self.publish_owned_output(&node.id, &id, attempt.as_deref())? {
            return self.commit_domain_output(&id);
        }
        self.store
            .lock()
            .expect("Task Store")
            .publish_task_output(
                self.cas,
                &self.lease,
                &id,
                attempt.as_deref(),
                self.authority,
            )
            .map_err(|e| e.to_string())?;
        self.commit_domain_output(&id)
    }
}

impl TaskRuntime<'_, '_> {
    fn check_node_authority(&self, _node: &str, dispatching: bool) -> Result<(), String> {
        let locked = self.store.lock().expect("Task Store");
        if dispatching {
            locked.check_task_dispatch(self.cas, &self.lease, self.authority)
        } else {
            locked.check_current_task_plan_for_recording(self.cas, &self.lease, self.authority)
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod direct_stage_tests {
    use super::*;
    use af_contracts::task::pipeline::{
        PipelineContractV1, PipelinePortV1, PortAffinityV1, ReceiptOutcomeV1, TaskOperatorV1,
    };
    use af_graph::task::{Address, CompiledCondition, CompiledNode, CompiledOperator};

    fn empty_node(
        operator: CompiledOperator,
        inputs: &[(&str, &str)],
        conditions: &[&str],
    ) -> CompiledNode {
        CompiledNode {
            operator,
            contract: PipelineContractV1 {
                inputs: BTreeMap::new(),
                outputs: BTreeMap::from([(
                    "out".into(),
                    PipelinePortV1 {
                        artifact_type: "af/Test@1".into(),
                        cardinality: af_contracts::PortCardinality::One,
                        optional: false,
                        affinity: PortAffinityV1::Unbound {},
                        root_default: None,
                        brief: None,
                        covers: BTreeSet::new(),
                    },
                )]),
            },
            inputs: inputs
                .iter()
                .map(|(port, node)| {
                    (
                        (*port).into(),
                        Address {
                            node: (*node).into(),
                            port: "out".into(),
                        },
                    )
                })
                .collect(),
            conditions: conditions
                .iter()
                .map(|node| CompiledCondition {
                    source: Address {
                        node: (*node).into(),
                        port: "out".into(),
                    },
                    outcome: ReceiptOutcomeV1::Passed,
                })
                .collect(),
        }
    }

    #[test]
    fn compute_before_identifies_all_downstream_nodes_including_optional_and_conditional() {
        let primitive = |operator| CompiledOperator::Primitive {
            operator,
            signature: "operator/test".into(),
        };
        let nodes = BTreeMap::from([
            (
                "root.inputs".into(),
                empty_node(CompiledOperator::RootInputs, &[], &[]),
            ),
            (
                "root.providers.admit0".into(),
                empty_node(
                    CompiledOperator::ProviderAdmission {
                        bindings: BTreeSet::from(["implementer".into()]),
                    },
                    &[],
                    &[],
                ),
            ),
            (
                "root.providers.admit1".into(),
                empty_node(
                    CompiledOperator::ProviderAdmission {
                        bindings: BTreeSet::from(["evaluator".into()]),
                    },
                    &[],
                    &[],
                ),
            ),
            (
                "root.nodes.implement".into(),
                empty_node(
                    primitive(TaskOperatorV1::Worker {
                        slot: "implementer".into(),
                    }),
                    &[("source", "root.inputs")],
                    &["root.providers.admit0"],
                ),
            ),
            (
                "root.nodes.seal".into(),
                empty_node(
                    primitive(TaskOperatorV1::Seal {}),
                    &[("candidate", "root.nodes.implement")],
                    &[],
                ),
            ),
            (
                "root.nodes.review.nodes.bind".into(),
                empty_node(
                    primitive(TaskOperatorV1::ReviewBind {}),
                    &[("source", "root.nodes.seal")],
                    &[],
                ),
            ),
            (
                "root.nodes.review.nodes.checks".into(),
                empty_node(
                    primitive(TaskOperatorV1::Check {
                        checks: BTreeSet::from(["check".into()]),
                        remote_checks: BTreeSet::new(),
                    }),
                    &[("source", "root.nodes.seal")],
                    &[],
                ),
            ),
            (
                "root.nodes.review.nodes.bugs".into(),
                empty_node(
                    primitive(TaskOperatorV1::Verify {
                        slot: "bugs".into(),
                    }),
                    &[("subject", "root.nodes.review.nodes.bind")],
                    &["root.nodes.review.nodes.checks"],
                ),
            ),
            (
                "root.nodes.review.nodes.reduce".into(),
                empty_node(
                    primitive(TaskOperatorV1::ReviewReduce {}),
                    &[
                        ("subject", "root.nodes.review.nodes.bind"),
                        ("checks", "root.nodes.review.nodes.checks"),
                        ("bugs", "root.nodes.review.nodes.bugs"),
                    ],
                    &[],
                ),
            ),
            (
                "root.nodes.accept".into(),
                empty_node(
                    primitive(TaskOperatorV1::ReviewAccept {}),
                    &[("review", "root.nodes.review.nodes.reduce")],
                    &[],
                ),
            ),
            (
                "root.nodes.evaluate_goal".into(),
                empty_node(
                    primitive(TaskOperatorV1::Verify {
                        slot: "evaluator".into(),
                    }),
                    &[("source", "root.nodes.accept")],
                    &["root.providers.admit1"],
                ),
            ),
        ]);
        let graph = CompiledTask {
            schema: af_graph::task::COMPILED_TASK_SCHEMA_V7.into(),
            nodes,
            order: vec![],
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            coverage: BTreeMap::new(),
            calls: BTreeMap::new(),
            slots: BTreeMap::new(),
            replaced_workers: BTreeMap::new(),
            max_parallel: 2,
            allowances: BTreeMap::new(),
            owned_children: BTreeMap::new(),
            experimental_slots: BTreeMap::new(),
            token_scopes: BTreeMap::new(),
        };
        let gate = "root.nodes.review.nodes.checks";
        for pre_or_gate in [
            "root.inputs",
            "root.providers.admit0",
            "root.providers.admit1",
            "root.nodes.implement",
            "root.nodes.seal",
            "root.nodes.review.nodes.bind",
            gate,
        ] {
            assert!(
                !is_downstream_of_gate(&graph, gate, pre_or_gate),
                "{pre_or_gate} must not be blocked as downstream of {gate}"
            );
        }
        for downstream in [
            "root.nodes.review.nodes.bugs",
            "root.nodes.review.nodes.reduce",
            "root.nodes.accept",
            "root.nodes.evaluate_goal",
        ] {
            assert!(
                is_downstream_of_gate(&graph, gate, downstream),
                "{downstream} must be blocked as downstream of {gate} even if {gate} is suppressed"
            );
        }
    }
}
