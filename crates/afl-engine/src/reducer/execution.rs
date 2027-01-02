//! Host composition for durable AFL calls. Adapter registration, live authority,
//! clock calibration and signing are supplied by the trusted embedding host.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use af_connector::{Connector, Invocation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use super::clock::{
    ClockContract, MIN_LINUX_SLEW_PPM, RetentionCheckInput, RetentionReport,
    check_retention_safety, effective_local_ppm, err_local, err_remote,
};
use super::clock::{elapsed_local, inflate_local};
use super::{Error, Program, Result, RunBinding};
pub use crate::storage::{Allowance, ClockEvidence};
use crate::{
    approval::{
        self, Admission, DecisionSpec, GitSubject, PreparedDecision, RunContext, SignedDecision,
        VerifiedTrust,
        encoding::{canonical, hash},
        requester::{check_run, read_root_run},
    },
    storage::{EffectRequest, FrameKey, RunClock, Store, SuspendWaitRecord},
    subrun::SubrunCoordinator,
};

/// One live sample from the trusted host. Only its conservative evidence
/// belongs in the signed execution policy.
#[derive(Debug, Clone)]
pub struct ClockSample {
    pub evidence: ClockEvidence,
    pub observed_utc_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchKind {
    Local,
    ReadOnlyObservation,
    RemoteMutation,
    Provider,
}

/// Host-declared adapter identity and ceiling for one attempt. Provider adapters
/// must enforce the pinned provider and token cap at their launch boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationPin {
    pub adapter_digest: String,
    pub authority_instance_id: String,
    pub kind: DispatchKind,
    pub ceiling: Allowance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub origin: ClockEvidence,
    pub max_slew_ppm: u32,
    pub run_ceiling: Allowance,
    pub operations: BTreeMap<String, OperationPin>,
    /// Keyed by provider ID. Values are admitted from the pinned environment.
    pub providers: BTreeMap<String, OperationPin>,
}

/// Bindings already authenticated by a host with its own public Pin format.
/// The host must authenticate the inputs, environment and execution policy
/// against the requester-signed context before passing them here.
#[derive(Clone, Copy, Debug)]
pub struct AdmittedExecution<'a> {
    pub run: &'a RunContext,
    pub inputs: &'a Value,
    pub policy: &'a Value,
    pub env: &'a Value,
    pub execution: &'a ExecutionPolicy,
}

pub(super) struct Execution<'a> {
    pub(super) pin: &'a ExecutionPolicy,
    pub(super) host: &'a dyn Host,
    pub(super) run: RunContext,
    pub(super) wall_ms: u64,
    pub(super) run_ceiling: Allowance,
    pub(super) subruns: Option<super::subruns::RunScope<'a>>,
}

/// Resolved durable memory binding passed to an admitted agent/provider invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMemoryBinding {
    pub name: String,
    pub scope_key: String,
    pub kind: String,
    pub min_trust: String,
    pub read_only: bool,
}

/// Captured read-only durable memory snapshot bound into a reserved invocation
/// before `reserve_operation` and replayed verbatim on crash-and-resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMemorySnapshot {
    pub name: String,
    pub scope_key: String,
    pub kind: String,
    pub min_trust: String,
    pub read_only: bool,
    pub entries: Vec<Value>,
    pub digest: String,
}

/// Canonical digest over a captured read-only memory snapshot's identity and entries.
pub fn memory_snapshot_digest(
    name: &str,
    scope_key: &str,
    kind: &str,
    min_trust: &str,
    read_only: bool,
    entries: &[Value],
) -> Result<String> {
    Ok(hash(&canonical(&json!({
        "schema": "afl/memory-snapshot@1",
        "name": name,
        "scope_key": scope_key,
        "kind": kind,
        "min_trust": min_trust,
        "read_only": read_only,
        "entries": entries,
    }))?))
}

/// Captures bounded read-only durable memory snapshots from `Store` using
/// incremental row streaming, failing closed with `storage::Error::BudgetExceeded`
/// if the cumulative serialized snapshot size exceeds `max_bytes`.
pub fn capture_memory_snapshots(
    store: &Store,
    bindings: &[AgentMemoryBinding],
    max_bytes: usize,
) -> Result<Vec<AgentMemorySnapshot>> {
    use crate::storage::MemoryScopeKey;

    if bindings.is_empty() {
        return Ok(Vec::new());
    }
    let mut remaining = max_bytes;
    let mut snapshots = Vec::with_capacity(bindings.len());
    for binding in bindings {
        if !binding.read_only {
            return Err(Error::Invalid(
                "writable agent memory snapshot is forbidden",
            ));
        }
        let scope = MemoryScopeKey::parse(&binding.scope_key)?;
        // Account for fixed envelope bytes before streaming entries so even an
        // empty snapshot cannot exceed `remaining`.
        let envelope = json!({
            "memory": binding.name,
            "kind": binding.kind,
            "min_trust": binding.min_trust,
            "read_only": true,
            "entries": [],
        });
        let header_bytes = format!(
            "Read-only memory {} ({}, min_trust={}):\n{}",
            binding.name,
            binding.kind,
            binding.min_trust,
            serde_json::to_string(&envelope)?
        )
        .len();
        let entry_budget = remaining
            .checked_sub(header_bytes)
            .ok_or(crate::storage::Error::BudgetExceeded)?;
        let entries = match binding.kind.as_str() {
            "key_value" => store
                .memory_kv_entries_bounded(&scope, &binding.name, entry_budget)?
                .into_iter()
                .map(|(key_bytes, entry)| {
                    let key: Value = serde_json::from_slice(&key_bytes)
                        .map_err(|_| Error::Invalid("stored memory kv key"))?;
                    let value: Value = serde_json::from_slice(&entry.value)
                        .map_err(|_| Error::Invalid("stored memory kv value"))?;
                    Ok(json!({
                        "key": key,
                        "value": value,
                        "version": entry.version,
                    }))
                })
                .collect::<Result<Vec<_>>>()?,
            "event_log" => store
                .memory_event_log_ordered_bounded(&scope, &binding.name, entry_budget)?
                .into_iter()
                .map(|entry| {
                    let payload: Value = serde_json::from_slice(&entry.payload)
                        .map_err(|_| Error::Invalid("stored memory event_log payload"))?;
                    Ok(json!({
                        "seq": entry.seq,
                        "payload": payload,
                    }))
                })
                .collect::<Result<Vec<_>>>()?,
            _ => return Err(Error::Invalid("agent memory binding kind")),
        };
        let rendered_payload = json!({
            "memory": binding.name,
            "kind": binding.kind,
            "min_trust": binding.min_trust,
            "read_only": true,
            "entries": entries,
        });
        let rendered_len = format!(
            "Read-only memory {} ({}, min_trust={}):\n{}",
            binding.name,
            binding.kind,
            binding.min_trust,
            serde_json::to_string(&rendered_payload)?
        )
        .len();
        remaining = remaining
            .checked_sub(rendered_len)
            .ok_or(crate::storage::Error::BudgetExceeded)?;
        let digest = memory_snapshot_digest(
            &binding.name,
            &binding.scope_key,
            &binding.kind,
            &binding.min_trust,
            true,
            &entries,
        )?;
        snapshots.push(AgentMemorySnapshot {
            name: binding.name.clone(),
            scope_key: binding.scope_key.clone(),
            kind: binding.kind.clone(),
            min_trust: binding.min_trust.clone(),
            read_only: true,
            entries,
            digest,
        });
    }
    Ok(snapshots)
}

/// An invocation derived from verified compiler operands, before reservation.
pub struct Call<'a> {
    pub frame: &'a FrameKey,
    pub operation: &'a str,
    pub arguments: &'a Value,
    pub provider: Option<&'a str>,
    pub pin: &'a OperationPin,
    pub timeout: Duration,
    /// Compiler-declared tool allowlist and mode for an admitted provider adapter.
    pub tools: &'a [Value],
    /// Resolved durable memory bindings declared for an admitted provider adapter.
    pub memory_bindings: Vec<AgentMemoryBinding>,
    /// Bounded read-only memory snapshots captured before reservation and bound into the effect.
    pub memory_snapshots: Vec<AgentMemorySnapshot>,
    pub read_only: bool,
    /// Per-call workspace access mode (e.g. `Some("readonly")` or `None`).
    pub workspace_access: Option<&'a str>,
    pub result_type: &'a Value,
    pub cancellation: &'a AtomicBool,
    /// Optional compiled pool placement reference (e.g. `env.bench_pool`).
    pub placement: Option<&'a str>,
    /// Admitted worker pool target populated after `admit_pool_placement` succeeds.
    pub pool_target: Option<crate::pool::PoolTarget>,
    /// The live worker-volume lock for a newly launched local placement.
    pub local_launch_lock: Option<&'a crate::pool::LaunchLock>,
}

impl Call<'_> {
    pub fn with_local_worker_fence<T>(
        &self,
        invoke: impl FnOnce(Option<&af_connector::WorkerFence>) -> T,
    ) -> Result<T> {
        if let Some(lock) = self.local_launch_lock {
            Ok(lock.run_worker_call(|fence| invoke(Some(fence)))?)
        } else {
            Ok(invoke(None))
        }
    }

    pub fn with_local_worker_fence_usage(
        &self,
        invoke: impl FnOnce(Option<&af_connector::WorkerFence>) -> Result<(Value, Option<Allowance>)>,
    ) -> Result<(Value, Option<Allowance>)> {
        let Some(lock) = self.local_launch_lock else {
            return invoke(None);
        };
        match lock.run_worker_call_preserving_outcome(|fence| invoke(Some(fence))) {
            Ok(outcome) => outcome,
            Err((error, Some(outcome))) => {
                let observed = match &outcome {
                    Ok((_, Some(usage))) => Some(*usage),
                    Err(err) => super::effects::observed_failure_usage(err),
                    _ => None,
                };
                if let Some(usage) = observed {
                    return Err(Error::ObservedProviderUsage {
                        source: Box::new(error.into()),
                        usage,
                    });
                }
                Err(error.into())
            }
            Err((error, None)) => Err(error.into()),
        }
    }
}

/// Authoritative reconciliation of the exact tuple in the Store. A negative or
/// inconclusive observation alone grants no right to send.
pub enum Observation {
    Completed(Value),
    Unknown,
    /// The adapter authoritatively confirmed this read failed.
    ReadFailed,
}

pub struct WatchObservation {
    pub outcome: Observation,
    pub usage: Option<Allowance>,
    /// Original completion clock, when the adapter can attest it.
    pub completed_at: Option<ClockEvidence>,
}

/// Phase-1 result of initiating an `execution_mode = "suspend_wait"` RPC.
pub enum SuspendInitiateOutcome {
    /// Remote accepted the wait; transition `Initiating -> Suspended`.
    Suspended,
    /// Remote completed synchronously or an early callback already arrived.
    Completed(Value),
}

/// Phase-2 poll result for a `Suspended` call keyed by `host_wait_token`.
pub enum SuspendResumeOutcome {
    /// Still parked waiting for external callback or deadline.
    Pending,
    /// Callback arrived with canonical result payload.
    Completed(Value),
}

pub struct DecisionResponse {
    pub choice: String,
    pub receipt: SignedDecision,
}

/// Explicit optimization direction for an allowed benchmark metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricDirection {
    LowerIsBetter,
    HigherIsBetter,
}

impl MetricDirection {
    pub fn is_improvement(self, candidate_score: i64, best_score: i64) -> bool {
        match self {
            Self::LowerIsBetter => candidate_score < best_score,
            Self::HigherIsBetter => candidate_score > best_score,
        }
    }

    pub fn delta(self, candidate_score: i64, best_score: i64) -> i64 {
        match self {
            Self::LowerIsBetter => best_score.saturating_sub(candidate_score),
            Self::HigherIsBetter => candidate_score.saturating_sub(best_score),
        }
    }

    pub fn compare_better(self, a: i64, b: i64) -> std::cmp::Ordering {
        match self {
            Self::LowerIsBetter => b.cmp(&a),
            Self::HigherIsBetter => a.cmp(&b),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LowerIsBetter => "lower_is_better",
            Self::HigherIsBetter => "higher_is_better",
        }
    }
}

/// Host-admitted trust anchor for an isolated benchmark harness executing
/// `@af/bench@1.run_suite@1`, `@af/bench@1.run_patch@1`, and `@af/bench@1.evaluate_delta@1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchHarnessAnchor {
    pub verifying_key: [u8; 32],
    /// Captured binding of the evaluator, candidate, mounts and other adapter settings.
    pub adapter_digest: String,
    /// SHA-256 of the host-verified evaluator executable.
    pub harness_integrity_digest: String,
    /// Trusted metric catalog binding each allowed metric identifier to its
    /// explicit optimization direction. Metrics absent from this map are rejected.
    pub metric_directions: BTreeMap<String, MetricDirection>,
}

impl BenchHarnessAnchor {
    pub fn metric_direction(&self, metric: &str) -> Result<MetricDirection> {
        self.metric_directions
            .get(metric)
            .copied()
            .ok_or(Error::Invalid("undeclared benchmark metric direction"))
    }
}

/// A child loaded by the embedding host through its content-addressed Pin reader.
pub struct PinnedSubrun {
    pub program: Program,
    pub policy: Value,
    pub env: Value,
}

pub trait Host: Sync {
    fn trust(&self) -> &VerifiedTrust;
    fn clock(&self) -> Result<ClockSample>;
    fn revoked(&self) -> Result<BTreeSet<String>>;
    fn cancellation(&self) -> &AtomicBool;

    /// Resolve the exact child Pin under the same authenticated trust.
    fn subrun(&self, _pin_digest: &str) -> Result<PinnedSubrun> {
        Err(Error::AdapterUnavailable(
            crate::subrun::SUBRUN_OP_ID.into(),
        ))
    }

    /// Persist host-side run-scoped artifact delegations (such as `RepoTree` origin
    /// attestations) when an authorized parent run admits a child subrun with explicit `inputs`.
    fn delegate_subrun_inputs(
        &self,
        _parent_run_id: &str,
        _child_run_id: &str,
        _repository: &str,
        _inputs: &Value,
    ) -> Result<()> {
        Ok(())
    }

    /// Return an independently admitted adapter whose declaration matches the call pin.
    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)>;

    /// Reapply live target, capability and provider checks at admission and launch.
    fn authorize(&self, run: &RunContext, call: &Call<'_>) -> Result<()>;

    /// Admit a pinned pool placement against `afl-env/1` before launching the call/agent.
    /// The returned `PoolLease` (including `launch.lock`) is held for the dispatch lifecycle.
    fn admit_placement(
        &self,
        _run: &RunContext,
        call: &Call<'_>,
        placement: &str,
    ) -> Result<crate::pool::PoolLease> {
        Err(Error::AdapterUnavailable(format!(
            "{} (pool placement `{placement}` requires an afl-env/1 pool admission host)",
            call.operation
        )))
    }

    /// Retrieve a signed response to this exact preimage. A host can keep the
    /// response in durable inbox storage until the reducer commits consumption.
    fn decision(&self, _prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        Ok(None)
    }

    /// A domain sink owns the reservation and recovery of its signed effects.
    fn publication(&self, _call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
        None
    }

    /// Validate the run's access to this exact captured RepoTree.
    fn report_source(&self, _source_tree: &str) -> Result<()> {
        Err(Error::AdapterUnavailable("@af/report@1 RepoTree".into()))
    }

    /// Resolve repository citations against the Manifest of the admitted tree.
    fn report_citations(
        &self,
        call: &Call<'_>,
        _source_tree: &str,
        _citations: &[af_contracts::task::document::RepositoryCitationV1],
    ) -> Result<(
        String,
        Vec<af_contracts::task::report_domain::ReportCitationFailureV1>,
    )> {
        Err(Error::AdapterUnavailable(call.operation.into()))
    }

    /// Persist or open report artifacts in the host-owned repository namespace.
    fn put_report_artifact(&self, _media: &str, _bytes: &[u8]) -> Result<String> {
        Err(Error::AdapterUnavailable(
            "@af/report@1 artifact storage".into(),
        ))
    }

    fn read_report_artifact(&self, _media: &str, _reference: &str) -> Result<Vec<u8>> {
        Err(Error::AdapterUnavailable(
            "@af/report@1 artifact storage".into(),
        ))
    }

    fn git_subject(&self, _call: &Call<'_>) -> Result<GitSubject> {
        Err(Error::Invalid("live cumulative Git subject"))
    }

    /// Maximum cumulative serialized byte budget allowed when capturing
    /// read-only memory snapshots before reserving an agent effect.
    fn memory_snapshot_limit(&self, _call: &Call<'_>) -> usize {
        1024 * 1024
    }

    /// Return the admitted isolated benchmark harness trust anchor (Ed25519
    /// verifying key and pinned harness integrity digest). Fails closed unless
    /// explicitly supplied by the embedding host.
    fn bench_harness_anchor(&self, _call: &Call<'_>) -> Result<BenchHarnessAnchor> {
        Err(Error::Invalid(
            "missing admitted benchmark harness trust anchor",
        ))
    }

    /// Optional per-operation remote clock contract for NTP slew + `err_remote` retention bounds.
    fn clock_contract(&self, _operation: &str) -> Option<ClockContract> {
        None
    }

    /// Optional durable external `settled(...)` / `<name>.settled` observation for monitor `until:` predicates.
    fn settled_observation(&self, name: &str) -> Result<bool> {
        Err(Error::SettlementUnavailable(name.into()))
    }
}

pub struct PublicationCall<'a> {
    pub call: &'a Call<'a>,
    pub gate: Option<&'a FrameKey>,
    pub deadline: Instant,
    pub timing: &'a crate::publication::PublicationTiming<'a>,
}

pub trait PublicationAdapter {
    fn prepare(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        spec: DecisionSpec,
        admission: &Admission<'_>,
        ttl_ms: i64,
        record: bool,
    ) -> Result<PreparedDecision>;

    /// Look up the exact reserved mutation through the host's read path.
    fn lookup(
        &self,
        call: &Call<'_>,
        _lookup: &crate::publication::PublicationLookup<'_>,
    ) -> Result<Option<crate::publication::Receipt>> {
        Err(Error::AdapterUnavailable(call.operation.into()))
    }

    /// Check the live consumer of a decision that still waits for its answer.
    /// This reads only; a changed consumer is `approval::Error::Binding`.
    fn check_pending_consumer(
        &self,
        pending: &crate::publication::PendingConsumer<'_>,
    ) -> Result<()>;

    fn publish(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        approval: crate::publication::Approval<'_>,
        admission: &Admission<'_>,
    ) -> Result<Value>;
}

pub trait Adapter: Sync {
    /// An independently admitted subscription adapter can reserve tokens without
    /// allocating metered provider dollars. Ordinary provider adapters need both ceilings.
    fn uses_token_only_budget(&self) -> bool {
        false
    }

    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value>;

    /// A trusted adapter may return actual usage with its confirmed result.
    /// Without a usage receipt, the Store keeps the full reservation.
    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Value, Option<Allowance>)> {
        self.dispatch(call, effect).map(|value| (value, None))
    }

    /// Monitor watches have a separate dispatch path from ordinary calls.
    fn dispatch_watch(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        _started_utc_ms: i64,
    ) -> Result<WatchObservation> {
        self.dispatch_with_usage(call, effect)
            .map(|(value, usage)| WatchObservation {
                outcome: Observation::Completed(value),
                usage,
                completed_at: None,
            })
    }

    fn watch_prepared(&self) {}

    fn watch_receipt_recorded(&self, _effect: &EffectRequest) {}

    fn discard_watch_evidence(&self, _effect: &EffectRequest) {}

    /// Reconcile an already dispatched watch without authorizing another send.
    fn reconcile_watch(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
        _started_utc_ms: i64,
    ) -> Result<WatchObservation> {
        self.reconcile(call, effect)
            .map(|outcome| WatchObservation {
                outcome,
                usage: None,
                completed_at: None,
            })
    }

    fn reconcile(&self, _call: &Call<'_>, _effect: &EffectRequest) -> Result<Observation> {
        Ok(Observation::Unknown)
    }

    /// Register callback retention before the connector can expose the wait token.
    fn prepare_suspend_wait(&self, _call: &Call<'_>, _wait: &SuspendWaitRecord) -> Result<()> {
        Ok(())
    }

    /// Phase 1 of an `execution_mode = "suspend_wait"` RPC handshake.
    fn initiate_suspend_wait(
        &self,
        call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &SuspendWaitRecord,
    ) -> Result<SuspendInitiateOutcome> {
        Err(Error::AdapterUnavailable(call.operation.into()))
    }

    /// Inspect buffered/arrived callbacks for `host_wait_token`.
    fn poll_suspend_wait(
        &self,
        _call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &SuspendWaitRecord,
    ) -> Result<SuspendResumeOutcome> {
        Ok(SuspendResumeOutcome::Pending)
    }

    fn reconcile_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Observation, Option<Allowance>)> {
        self.reconcile(call, effect).map(|obs| (obs, None))
    }
}

impl Adapter for Connector {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Value> {
        self.dispatch_with_usage(call, effect)
            .map(|(value, _)| value)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Value, Option<Allowance>)> {
        if !matches!(
            call.pin.kind,
            DispatchKind::Local | DispatchKind::ReadOnlyObservation
        ) || call.provider.is_some()
        {
            return Err(Error::Invalid("local connector dispatch class"));
        }
        if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == crate::pool::PoolDispatchMode::Remote
        {
            let (value, usage) =
                crate::pool::dispatch_remote_pool_call_with_usage(target, call, effect, None)?;
            return Ok((value, usage.map(Into::into)));
        }
        let invocation = Invocation {
            operation: call.operation,
            arguments: call.arguments.clone(),
            mounts: Vec::new(),
            resource: None,
            permit: None,
            timeout: call.timeout,
            cancellation: call.cancellation,
        };
        let value = call.with_local_worker_fence(|fence| {
            if fence.is_some() {
                self.invoke_pooled(invocation, None, fence)
                    .map(|(value, _)| value)
            } else {
                self.invoke(invocation)
            }
        })??;
        Ok((value, None))
    }

    fn reconcile(&self, call: &Call<'_>, effect: &EffectRequest) -> Result<Observation> {
        self.reconcile_with_usage(call, effect).map(|(obs, _)| obs)
    }

    fn reconcile_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> Result<(Observation, Option<Allowance>)> {
        if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == crate::pool::PoolDispatchMode::Remote
        {
            return match crate::pool::reconcile_remote_pool_call(target, call, effect)? {
                Some((value, usage)) => Ok((Observation::Completed(value), usage.map(Into::into))),
                None => Ok((Observation::Unknown, None)),
            };
        }
        Ok((Observation::Unknown, None))
    }
}

/// Pin for the reducer-owned host effect.
pub fn builtin_subrun(operation: &str) -> Option<OperationPin> {
    (operation == crate::subrun::SUBRUN_OP_ID).then(|| OperationPin {
        adapter_digest: hash(b"afl/local-subrun@1"),
        authority_instance_id: "afl/local-subrun@1".into(),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    })
}

/// Declaration of the shipped, deterministic review operations.
pub fn builtin_review(operation: &str) -> Option<OperationPin> {
    if super::report::registered(operation) {
        return Some(OperationPin {
            adapter_digest: hash(format!("afl/native-report@1\0read_only\0{operation}").as_bytes()),
            authority_instance_id: "afl-native-report".into(),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        });
    }
    super::review::registered(operation).then(|| OperationPin {
        adapter_digest: hash(format!("afl/native-review@2\0read_only\0{operation}").as_bytes()),
        authority_instance_id: "afl-native-review".into(),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    })
}

/// Declaration of the shipped, deterministic benchmark evaluation operation.
pub fn builtin_bench(operation: &str) -> Option<OperationPin> {
    super::bench::registered(operation).then(|| OperationPin {
        adapter_digest: hash(format!("afl/native-bench@1\0sandbox_exec\0{operation}").as_bytes()),
        authority_instance_id: "afl-native-bench".into(),
        kind: DispatchKind::Local,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    })
}

/// Sign a canonical Stage 4B benchmark harness attestation receipt for
/// `@af/bench@1.run_suite@1` or `@af/bench@1.run_patch@1`.
pub fn sign_bench_attestation(
    signing_key: &[u8; 32],
    run_id: &str,
    frame: &str,
    operation: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<String> {
    super::bench::sign_attestation(
        signing_key,
        run_id,
        frame,
        operation,
        arguments,
        output,
        metric_direction,
    )
}

/// Verify a canonical Stage 4B benchmark harness attestation receipt for
/// `@af/bench@1.run_suite@1` or `@af/bench@1.run_patch@1`.
pub fn verify_bench_attestation(
    anchor: &BenchHarnessAnchor,
    run_id: &str,
    frame: &str,
    operation: &str,
    arguments: &Value,
    output: &Value,
    metric_direction: MetricDirection,
) -> Result<()> {
    super::bench::verify_attestation(
        anchor,
        run_id,
        frame,
        operation,
        arguments,
        output,
        metric_direction,
    )
}

impl Program {
    /// Derive the exact identity to authenticate through the requester API.
    pub fn execution_context(
        &self,
        mut run: RunContext,
        inputs: &Value,
        policy: &Value,
        execution: &ExecutionPolicy,
    ) -> Result<RunContext> {
        self.bind_with_run(inputs, policy, &json!({}), RunBinding::Admitted(&run))?;
        run.workflow.clone_from(&self.ir.workflow_id);
        run.inputs_digest = hash(&canonical(inputs)?);
        run.pin_digest = hash(&self.execution_pin_bytes(&run, inputs, policy, execution)?);
        Ok(run)
    }

    /// Return the existing execution pin preimage for migration verification.
    pub fn execution_pin_bytes(
        &self,
        run: &RunContext,
        inputs: &Value,
        policy: &Value,
        execution: &ExecutionPolicy,
    ) -> Result<Vec<u8>> {
        Ok(canonical(&json!({
            "schema": "afl/execution-pin@1",
            "ir": self.ir.ir_digest,
            "closure": self.closure_digest,
            "inputs": inputs,
            "policy": policy,
            "execution": execution,
            "run": run.run_id,
            "repository": run.repository,
            "trust": run.trust_digest,
            "serial": run.trust_serial,
            "requester": run.on_behalf_of,
            "starter": run.started_by,
        }))?)
    }

    /// Execute or resume the same authenticated run. Structural-only callers
    /// can continue using `start` and `resume`, which have no effect authority.
    pub fn execute(
        &self,
        store: &mut Store,
        run_id: &str,
        inputs: &Value,
        policy: &Value,
        pin: &ExecutionPolicy,
        host: &dyn Host,
    ) -> Result<super::Outcome> {
        self.execute_with_owner(store, run_id, inputs, policy, pin, host, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_with_owner(
        &self,
        store: &mut Store,
        run_id: &str,
        inputs: &Value,
        policy: &Value,
        pin: &ExecutionPolicy,
        host: &dyn Host,
        owner: Option<&Mutex<SubrunCoordinator>>,
    ) -> Result<super::Outcome> {
        let run = read_root_run(store, run_id, host.trust())?;
        if run != self.execution_context(run.clone(), inputs, policy, pin)? {
            return Err(Error::PinMismatch);
        }
        let env = serde_json::to_value(
            pin.providers
                .keys()
                .map(|provider| (provider, provider))
                .collect::<BTreeMap<_, _>>(),
        )?;
        let mut state =
            self.bind_with_run(inputs, policy, &json!({}), RunBinding::Admitted(&run))?;
        state.values.insert("env".into(), env);
        self.execute_bound(store, run, state, pin, host, owner)
    }

    /// Execute with an embedding host's verified Pin while retaining the exact
    /// signed requester context in the effect and decision journals.
    pub fn execute_admitted(
        &self,
        store: &mut Store,
        binding: AdmittedExecution<'_>,
        host: &dyn Host,
    ) -> Result<super::Outcome> {
        let run = read_root_run(store, &binding.run.run_id, host.trust())?;
        if &run != binding.run || run.workflow != self.ir.workflow_id {
            return Err(Error::PinMismatch);
        }
        let state = self.bind_with_run(
            binding.inputs,
            binding.policy,
            binding.env,
            RunBinding::Admitted(&run),
        )?;
        self.execute_bound(store, run, state, binding.execution, host, None)
    }

    pub(super) fn execution_limits(&self) -> Option<&Value> {
        self.ir
            .opcodes
            .iter()
            .find(|op| op.path == "$limits" && op.op == "limits")
            .map(|op| &op.operands)
    }

    fn execute_bound(
        &self,
        store: &mut Store,
        run: RunContext,
        mut state: super::State,
        pin: &ExecutionPolicy,
        host: &dyn Host,
        owner: Option<&Mutex<SubrunCoordinator>>,
    ) -> Result<super::Outcome> {
        let limits = self
            .execution_limits()
            .ok_or(Error::Invalid("compiled execution limits"))?;
        let run_id = run.run_id.clone();
        let mut execution = Execution::new(&self.ir, run, pin, host)?;
        if let Some(usd) = resolve_max_cost_usd(limits, &state)? {
            execution.run_ceiling.cost_microusd = execution
                .run_ceiling
                .cost_microusd
                .min(usd.saturating_mul(1_000_000));
        }
        let has_subruns = pin.operations.contains_key(crate::subrun::SUBRUN_OP_ID);
        let local_owner = (has_subruns && owner.is_none())
            .then(super::subruns::coordinator)
            .transpose()?;
        let coordinator = owner.or(local_owner.as_ref()).filter(|_| has_subruns);
        let _lease;
        if let Some(coordinator) = coordinator {
            _lease = store
                .subrun_execution_lease()?
                .ok_or(Error::SubrunCapacity)?;
            execution.subruns = Some(super::subruns::RunScope::root(
                coordinator,
                store,
                &execution,
                limits,
            )?);
        } else {
            execution.with_admission(store, |_, _, _| Ok(()))?;
        }
        state.bind_owners(host.trust().owners())?;
        let result = self.reduce(store, &run_id, state, None, Some(&execution));
        if let Some(coordinator) = coordinator
            && let Err(error) = &result
        {
            execution.settle_root_error(store, coordinator, error)?;
        }
        result
    }
}

impl<'a> Execution<'a> {
    pub(super) fn new(
        ir: &afl_ir::Ir,
        run: RunContext,
        pin: &'a ExecutionPolicy,
        host: &'a dyn Host,
    ) -> Result<Self> {
        let limits = ir
            .opcodes
            .iter()
            .find(|op| op.path == "$limits" && op.op == "limits")
            .map(|op| &op.operands)
            .ok_or(Error::Invalid("compiled execution limits"))?;
        let wall_ms = limits["max_wall_ms"]
            .as_u64()
            .ok_or(Error::Invalid("compiled execution deadline"))?;
        let mut run_ceiling = pin.run_ceiling;
        if let Some(usd) = limits["max_cost_usd"].as_u64() {
            run_ceiling.cost_microusd =
                run_ceiling.cost_microusd.min(usd.saturating_mul(1_000_000));
        }
        Ok(Execution {
            pin,
            host,
            run,
            wall_ms,
            run_ceiling,
            subruns: None,
        })
    }
}

fn project_utc(now: &ClockEvidence, origin: &ClockEvidence, max_slew_ppm: u32) -> Result<i64> {
    let elapsed = now
        .boot_ms
        .checked_sub(origin.boot_ms)
        .ok_or(Error::Deadline)?;
    if origin.boot_id.is_empty() || origin.boot_id != now.boot_id || origin.utc_upper_ms < 0 {
        return Err(Error::Deadline);
    }
    let adjustment = (u128::from(elapsed) * u128::from(max_slew_ppm)).div_ceil(1_000_000);
    let projected = i64::try_from(u128::from(elapsed) + adjustment)
        .ok()
        .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
        .ok_or(Error::Deadline)?;
    Ok(projected.max(now.utc_upper_ms))
}

fn settlement_time(now: ClockEvidence, origin: &ClockEvidence, max_slew_ppm: u32) -> Result<i64> {
    // The absolute host sample can date terminal cleanup across a boot change.
    // Execution still requires continuity with the admitted origin.
    if now.utc_upper_ms < 0 {
        return Err(Error::Deadline);
    }
    Ok(project_utc(&now, origin, max_slew_ppm).unwrap_or(now.utc_upper_ms))
}

/// Settle descendants of a revoked, signed execution without granting dispatch authority.
/// The trust is used solely for historical requester-proof verification.
pub fn reconcile_revoked_subruns(
    store: &mut Store,
    run: &RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    pin: &ExecutionPolicy,
    clock: ClockEvidence,
) -> Result<()> {
    reconcile_revoked_subruns_with_owner(store, run, trust, revoked, pin, clock, None)
}

pub(crate) fn reconcile_revoked_subruns_with_owner(
    store: &mut Store,
    run: &RunContext,
    trust: &VerifiedTrust,
    revoked: &BTreeSet<String>,
    pin: &ExecutionPolicy,
    clock: ClockEvidence,
    owner: Option<&Mutex<SubrunCoordinator>>,
) -> Result<()> {
    let operation = crate::subrun::SUBRUN_OP_ID;
    if !(revoked.contains(&run.started_by) || revoked.contains(&run.on_behalf_of))
        || pin.operations.get(operation) != builtin_subrun(operation).as_ref()
        || read_root_run(store, &run.run_id, trust)? != *run
    {
        return Err(Error::PinMismatch);
    }
    let settled_at_ms = settlement_time(clock, &pin.origin, pin.max_slew_ppm)?;
    let _lease = store
        .subrun_execution_lease()?
        .ok_or(Error::SubrunCapacity)?;
    let mut guard = owner.map(|m| m.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    crate::subrun::local::cancel_root(
        store,
        &run.run_id,
        "parent requester revoked",
        settled_at_ms,
        guard.as_deref_mut(),
    )?;
    Ok(())
}

fn utc_upper_bound(pin: &ExecutionPolicy, sample: &ClockSample) -> Result<i64> {
    let now = &sample.evidence;
    let origin = &pin.origin;
    if sample.observed_utc_ms < 0
        || sample.observed_utc_ms > now.utc_upper_ms
        || origin.boot_id.is_empty()
        || origin.boot_id != now.boot_id
        || origin.utc_upper_ms < 0
    {
        return Err(Error::Deadline);
    }
    let elapsed = now
        .boot_ms
        .checked_sub(origin.boot_ms)
        .ok_or(Error::Deadline)?;
    let adjustment = (u128::from(elapsed) * u128::from(pin.max_slew_ppm)).div_ceil(1_000_000);
    let projected = i64::try_from(u128::from(elapsed) + adjustment)
        .ok()
        .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
        .ok_or(Error::Deadline)?;
    Ok(projected.max(now.utc_upper_ms))
}

#[cfg(test)]
#[test]
fn calibrated_clock_keeps_observed_time_distinct_from_expiry_bound() {
    let origin = ClockEvidence {
        boot_id: "boot-1".into(),
        boot_ms: 100_000,
        utc_upper_ms: 1_796_000_000_020,
        utc_lower_ms: 1_795_999_999_980,
    };
    let pin = ExecutionPolicy {
        origin: origin.clone(),
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
        operations: BTreeMap::new(),
        providers: BTreeMap::new(),
    };
    let mut sample = ClockSample {
        evidence: ClockEvidence {
            boot_ms: origin.boot_ms + 30_000,
            utc_upper_ms: origin.utc_upper_ms + 30_000,
            ..origin
        },
        observed_utc_ms: 1_796_000_030_000,
    };
    assert_eq!(utc_upper_bound(&pin, &sample).unwrap(), 1_796_000_033_035);
    let mut preflight = sample.clone();
    preflight.evidence.boot_ms = pin.origin.boot_ms + 950;
    preflight.evidence.utc_upper_ms = pin.origin.utc_upper_ms + 950;
    preflight.observed_utc_ms = preflight.evidence.utc_upper_ms - 20;
    assert_eq!(
        utc_upper_bound(&pin, &preflight).unwrap() - pin.origin.utc_upper_ms,
        1046,
    );
    sample.evidence.boot_ms = pin.origin.boot_ms - 1;
    assert!(matches!(
        utc_upper_bound(&pin, &sample),
        Err(Error::Deadline)
    ));
    sample.evidence.boot_ms = pin.origin.boot_ms + 30_000;
    sample.observed_utc_ms = sample.evidence.utc_upper_ms + 1;
    assert!(matches!(
        utc_upper_bound(&pin, &sample),
        Err(Error::Deadline)
    ));
}

pub(super) fn resolve_max_cost_usd(limits: &Value, state: &super::State) -> Result<Option<u64>> {
    if let Some(expr) = limits.get("max_cost_usd_expr").filter(|v| !v.is_null()) {
        let value = super::Reducer::default().eval(expr, state)?;
        let Some(usd) = value
            .as_i64()
            .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten())
        else {
            return Err(Error::Invalid(
                "evaluated max_cost_usd_expr must be a positive integer",
            ));
        };
        if let Some(static_max) = limits["max_cost_usd"].as_u64()
            && usd > static_max
        {
            return Err(Error::Invalid(
                "evaluated max_cost_usd_expr exceeds compiled static ceiling",
            ));
        }
        return Ok(Some(usd));
    }
    Ok(limits["max_cost_usd"].as_u64())
}

impl Execution<'_> {
    /// Settle the children of a root that is cancelled or past its deadline. After a lost or
    /// regressing clock reading the root can still resume, so its children stay as they are.
    pub(super) fn settle_root_error(
        &self,
        store: &mut Store,
        coordinator: &Mutex<SubrunCoordinator>,
        error: &Error,
    ) -> Result<()> {
        let ended = match error {
            Error::Approval(_) => true,
            Error::Deadline => {
                self.host
                    .cancellation()
                    .load(std::sync::atomic::Ordering::Acquire)
                    || self
                        .record_clock(store)
                        .is_ok_and(|(clock, _)| self.clock_remaining(&clock).is_err())
            }
            _ => false,
        };
        if ended {
            let mut guard = coordinator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::subrun::local::cancel_root(
                store,
                &self.run.run_id,
                "parent deadline or cancellation",
                self.settlement_time()?,
                Some(&mut *guard),
            )?;
        }
        Ok(())
    }

    pub(super) fn settlement_time(&self) -> Result<i64> {
        settlement_time(
            self.host.clock()?.evidence,
            &self.pin.origin,
            self.pin.max_slew_ppm,
        )
    }

    fn observe_clock(
        &self,
        saved: Option<&RunClock>,
        sampled: ClockSample,
        has_wait: bool,
        has_monitor: bool,
    ) -> Result<(RunClock, (i64, ClockEvidence))> {
        let mut now = sampled.evidence.clone();
        let origin = &self.pin.origin;
        if sampled.observed_utc_ms < now.utc_lower_ms
            || sampled.observed_utc_ms > now.utc_upper_ms
            || origin.boot_id.is_empty()
            || now.boot_id.is_empty()
            || origin.utc_lower_ms < 0
            || origin.utc_upper_ms < origin.utc_lower_ms
            || now.utc_lower_ms < 0
            || now.utc_upper_ms < now.utc_lower_ms
        {
            return Err(Error::Deadline);
        }
        let rho_local = effective_local_ppm(self.pin.max_slew_ppm, 0)?;
        let on_origin_boot = origin.boot_id == now.boot_id;
        let boot_ms = i64::try_from(now.boot_ms).map_err(|_| Error::Deadline)?;
        let last_raw_utc_ms = now.utc_upper_ms;
        if let Some(previous) = saved.filter(|row| row.boot_id == now.boot_id) {
            if last_raw_utc_ms < previous.last_raw_utc_ms {
                return Err(Error::Deadline);
            }
        } else if saved.is_none() && on_origin_boot && last_raw_utc_ms < origin.utc_upper_ms {
            return Err(Error::Deadline);
        }
        let (anchor_boot_ms, anchor_utc_ms) = if on_origin_boot {
            (
                i64::try_from(origin.boot_ms).map_err(|_| Error::Deadline)?,
                origin.utc_upper_ms,
            )
        } else if let Some(prev) = saved.filter(|p| p.boot_id == now.boot_id) {
            (prev.anchor_boot_ms, prev.anchor_utc_ms)
        } else {
            let prev = saved.ok_or(Error::Deadline)?;
            if (!has_monitor && !has_wait) || (has_wait && now.utc_upper_ms < prev.utc_upper_ms) {
                return Err(Error::Deadline);
            }
            (boot_ms, now.utc_upper_ms)
        };
        let (utc, utc_hi, elapsed) = if on_origin_boot {
            let elapsed = now
                .boot_ms
                .checked_sub(origin.boot_ms)
                .ok_or(Error::Deadline)?;
            let adjustment = err_local(elapsed, rho_local)?;
            let projected_hi = i64::try_from(u128::from(elapsed) + u128::from(adjustment))
                .ok()
                .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
                .ok_or(Error::Deadline)?;
            let utc_hi = projected_hi.max(utc_upper_bound(self.pin, &sampled)?);
            let raw_projected = i64::try_from(elapsed)
                .ok()
                .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
                .ok_or(Error::Deadline)?;
            let utc = raw_projected.max(now.utc_upper_ms);
            (utc, utc_hi, elapsed)
        } else if has_wait {
            let elapsed = u64::try_from(boot_ms - anchor_boot_ms).map_err(|_| Error::Deadline)?;
            let adjustment = err_local(elapsed, rho_local)?;
            let projected_hi = i64::try_from(u128::from(elapsed) + u128::from(adjustment))
                .ok()
                .and_then(|step| anchor_utc_ms.checked_add(step))
                .ok_or(Error::Deadline)?;
            let hi = now.utc_upper_ms.max(projected_hi);
            (now.utc_upper_ms, hi, hi.abs_diff(origin.utc_upper_ms))
        } else {
            // Keep the upper projection for admission even when UTC moved backwards.
            let utc_upper_elapsed = (now.utc_upper_ms - origin.utc_upper_ms).max(0) as u64;
            let projected_hi = i64::try_from(inflate_local(utc_upper_elapsed, rho_local)?)
                .ok()
                .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
                .ok_or(Error::Deadline)?;
            let utc_hi = projected_hi.max(now.utc_upper_ms);

            // Invert the slow-clock UTC projection of the original boot deadline.
            // Only the current lower bound can prove that this much time elapsed.
            let utc_lower_elapsed = (now.utc_lower_ms - origin.utc_upper_ms).max(0) as u64;
            (
                now.utc_upper_ms,
                utc_hi,
                elapsed_local(utc_lower_elapsed, rho_local),
            )
        };
        let mut elapsed_ms = i64::try_from(elapsed).map_err(|_| Error::Deadline)?;
        let mut utc_upper_ms = utc_hi;
        if let Some(saved) = saved {
            let boot_elapsed = if saved.boot_id == now.boot_id {
                boot_ms
                    .checked_sub(saved.boot_ms)
                    .filter(|elapsed| *elapsed >= 0)
                    .ok_or(Error::Deadline)?
            } else if on_origin_boot {
                return Err(Error::Deadline);
            } else {
                // The new boot's uptime occurred after the saved observation.
                boot_ms
            };
            elapsed_ms = elapsed_ms.max(
                saved
                    .elapsed_ms
                    .checked_add(boot_elapsed)
                    .ok_or(Error::Deadline)?,
            );
            utc_upper_ms = utc_upper_ms.max(saved.utc_upper_ms);
        }
        // A parked call must keep the tighter signed UTC wall budget on reboot.
        if has_wait {
            let wall = i64::try_from(utc_upper_ms.abs_diff(origin.utc_upper_ms))
                .map_err(|_| Error::Deadline)?;
            elapsed_ms = elapsed_ms.max(wall);
        }
        now.utc_upper_ms = utc_upper_ms;
        Ok((
            RunClock {
                boot_id: now.boot_id.clone(),
                anchor_boot_ms,
                anchor_utc_ms,
                last_raw_utc_ms,
                boot_ms,
                elapsed_ms,
                utc_upper_ms,
            },
            (utc, now),
        ))
    }

    pub(super) fn record_clock(
        &self,
        store: &mut Store,
    ) -> Result<(RunClock, (i64, ClockEvidence))> {
        // Persist the observation before any refusal, including a wall deadline.
        store.update_run_clock(
            &self
                .subruns
                .as_ref()
                .and_then(|s| s.requester)
                .unwrap_or(&self.run)
                .run_id,
            |saved, wait, monitor| self.observe_clock(saved, self.host.clock()?, wait, monitor),
        )
    }

    fn clock_remaining(&self, clock: &RunClock) -> Result<Duration> {
        let elapsed = u64::try_from(clock.elapsed_ms).map_err(|_| Error::Deadline)?;
        let remaining = self
            .wall_ms
            .checked_sub(elapsed)
            .filter(|ms| *ms > 0)
            .ok_or(Error::Deadline)?;
        let remaining = if let Some(scope) = &self.subruns {
            let deadline = scope.wall_deadline_ms.min(
                scope
                    .coordinator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .local_active_deadline(&self.run.run_id)
                    .unwrap_or(i64::MAX),
            );
            (clock.utc_upper_ms < deadline)
                .then(|| remaining.min(clock.utc_upper_ms.abs_diff(deadline)))
        } else {
            Some(remaining)
        }
        .ok_or(Error::Deadline)?;
        Ok(Duration::from_millis(remaining))
    }

    fn clock_bounds(&self, store: &mut Store) -> Result<(i64, ClockEvidence, Duration)> {
        let (clock, (utc, now)) = self.record_clock(store)?;
        Ok((utc, now, self.clock_remaining(&clock)?))
    }

    pub(super) fn time(&self, store: &mut Store) -> Result<(i64, Duration)> {
        let (utc, _, remaining) = self.clock_bounds(store)?;
        Ok((utc, remaining))
    }

    pub(super) fn clock(&self, store: &mut Store) -> Result<(ClockEvidence, Duration)> {
        let (_, now, remaining) = self.clock_bounds(store)?;
        Ok((now, remaining))
    }

    pub(super) fn with_admission<T>(
        &self,
        store: &mut Store,
        action: impl FnOnce(&mut Store, &Admission<'_>, Duration) -> Result<T>,
    ) -> Result<T> {
        let (now, remaining) = self.clock(store)?;
        let utc_hi = now.utc_upper_ms;
        let revoked = self.host.revoked()?;
        let trust = self.host.trust();
        let requester = self
            .subruns
            .as_ref()
            .and_then(|scope| scope.requester)
            .unwrap_or(&self.run);
        check_run(requester, trust, &revoked, utc_hi)?;
        if self
            .host
            .cancellation()
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::Deadline);
        }
        action(
            store,
            &Admission {
                trust,
                revoked: &revoked,
                now_ms: utc_hi,
            },
            remaining,
        )
    }

    // Pin the persisted bounds before the publication transaction borrows the store.
    // The timing callback performs the first live read and tracks later samples.
    pub(super) fn publication_clock(&self, store: &mut Store) -> Result<RunClock> {
        let (clock, ()) = store.update_run_clock(&self.run.run_id, |saved, _, _| {
            saved
                .cloned()
                .map(|clock| (clock, ()))
                .ok_or(Error::Deadline)
        })?;
        Ok(clock)
    }

    fn publication_remaining(&self, clock: &RunClock) -> Result<Duration> {
        let elapsed = u64::try_from(clock.elapsed_ms).map_err(|_| Error::Deadline)?;
        let remaining = self
            .wall_ms
            .checked_sub(elapsed)
            .filter(|ms| *ms > 0)
            .ok_or(Error::Deadline)?;
        Ok(Duration::from_millis(remaining).min(self.remaining_wall(clock.utc_upper_ms)?))
    }

    pub(super) fn remaining_wall(&self, utc: i64) -> Result<Duration> {
        self.wall_ms
            .checked_sub(utc.abs_diff(self.pin.origin.utc_upper_ms))
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .ok_or(Error::Deadline)
    }

    fn sample_admission(&self, saved: &RunClock) -> Result<crate::publication::LiveAdmission<'_>> {
        let revoked = self.host.revoked()?;
        let trust = self.host.trust();
        let sampled = self.host.clock()?;
        let observed_utc_ms = sampled.observed_utc_ms;
        let (clock, _) = self.observe_clock(Some(saved), sampled, false, false)?;
        self.publication_remaining(&clock)?;
        let now_ms = clock.utc_upper_ms;
        check_run(&self.run, trust, &revoked, now_ms)?;
        if self
            .host
            .cancellation()
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::Deadline);
        }
        Ok(crate::publication::LiveAdmission {
            trust,
            revoked,
            now_ms,
            observed_utc_ms,
        })
    }

    pub(super) fn publication_sample(
        &self,
        call: &Call<'_>,
        saved: Option<&RunClock>,
    ) -> std::result::Result<crate::publication::LiveAdmission<'_>, crate::publication::Error> {
        use crate::publication::Error as PublicationError;

        let publication_error = |error: Error, context| match error {
            Error::Approval(error) => PublicationError::Approval(error),
            Error::Store(error) => PublicationError::Store(error),
            Error::Deadline => PublicationError::Deadline,
            error if error.stops_teardown() => PublicationError::Host(Box::new(error)),
            _ => PublicationError::Invalid(context),
        };
        self.authorize(call)
            .map_err(|error| publication_error(error, "live operation authority"))?;
        let saved = saved.ok_or(PublicationError::Invalid("publication clock"))?;
        self.sample_admission(saved)
            .map_err(|error| publication_error(error, "live admission"))
    }

    pub(super) fn authorize(&self, call: &Call<'_>) -> Result<()> {
        let trust = self.host.trust();
        if !trust.allows_workflow_operation(
            &self.run.workflow,
            &self.run.repository,
            call.operation,
        )? {
            return Err(Error::Invalid("operation outside signed workflow"));
        }
        trust.check_execution_operation(call.operation)?;
        if call.pin.kind == DispatchKind::Provider && call.pin.ceiling.cost_microusd == 0 {
            let (adapter, live) = self.host.adapter(call)?;
            if live != call.pin || !adapter.uses_token_only_budget() {
                return Err(Error::Invalid("pinned provider monetary ceiling"));
            }
        }
        if call
            .arguments
            .get("repo")
            .or_else(|| call.arguments.get("repo_ref"))
            .is_some_and(|repo| repo.as_str() != Some(&self.run.repository))
        {
            return Err(Error::Invalid(
                "operation repository differs from signed scope",
            ));
        }
        if let Some(builtin) = builtin_review(call.operation)
            && (&builtin != call.pin || call.provider.is_some())
        {
            return Err(Error::Invalid("pinned native review declaration"));
        }
        if let Some(builtin) = builtin_bench(call.operation)
            && (&builtin != call.pin || call.provider.is_some())
        {
            return Err(Error::Invalid("pinned native bench declaration"));
        }
        self.host.authorize(&self.run, call)
    }
}

pub(super) fn recorded_response(
    store: &Store,
    key: &crate::storage::DecisionKey,
) -> Result<Option<DecisionResponse>> {
    let Some(receipt) = approval::inspect_receipt(store, key)? else {
        return Ok(None);
    };
    let preimage: Value = serde_json::from_str(&receipt.canonical_preimage_jcs)?;
    let choice = super::string(&preimage["choice"])?.to_owned();
    Ok(Some(DecisionResponse { choice, receipt }))
}
