//! Host composition for durable AFL calls. Adapter registration, live authority,
//! clock calibration and signing are supplied by the trusted embedding host.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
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
use super::{Error, Program, Result};
pub use crate::storage::Allowance;
use crate::{
    approval::{
        self, Admission, DecisionSpec, GitSubject, PreparedDecision, RunContext, SignedDecision,
        VerifiedTrust,
        encoding::{canonical, hash},
        requester::{check_run, read_run},
    },
    storage::{EffectRequest, FrameKey, RunClock, Store},
};

/// Calibrated conservative UTC bounds and a sleep-aware boot reading.
/// The host must attest that the boot clock and configured slew bound are usable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClockEvidence {
    pub boot_id: String,
    pub boot_ms: u64,
    pub utc_upper_ms: i64,
    pub utc_lower_ms: i64,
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
                    let key: Value = serde_json::from_slice(&key_bytes)?;
                    let value: Value = serde_json::from_slice(&entry.value)?;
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
                    let payload: Value = serde_json::from_slice(&entry.payload)?;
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
    pub result_type: &'a Value,
    pub cancellation: &'a AtomicBool,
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

pub struct DecisionResponse {
    pub choice: String,
    pub receipt: SignedDecision,
}

pub trait Host {
    fn trust(&self) -> &VerifiedTrust;
    fn clock(&self) -> Result<ClockEvidence>;
    fn revoked(&self) -> Result<BTreeSet<String>>;
    fn cancellation(&self) -> &AtomicBool;

    /// Return an independently admitted adapter whose declaration matches the call pin.
    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)>;

    /// Reapply live target, capability and provider checks at admission and launch.
    fn authorize(&self, run: &RunContext, call: &Call<'_>) -> Result<()>;

    /// Retrieve a signed response to this exact preimage. A host can keep the
    /// response in durable inbox storage until the reducer commits consumption.
    fn decision(&self, _prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        Ok(None)
    }

    /// A domain sink owns the reservation and recovery of its signed effects.
    fn publication(&self, _call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
        None
    }

    fn git_subject(&self, _call: &Call<'_>) -> Result<GitSubject> {
        Err(Error::Invalid("live cumulative Git subject"))
    }

    /// Maximum cumulative serialized byte budget allowed when capturing
    /// read-only memory snapshots before reserving an agent effect.
    fn memory_snapshot_limit(&self, _call: &Call<'_>) -> usize {
        1024 * 1024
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
    pub dispatched_at_ms: i64,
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

    fn publish(
        &self,
        store: &mut Store,
        call: &PublicationCall<'_>,
        approval: crate::publication::Approval<'_>,
        admission: &Admission<'_>,
    ) -> Result<Value>;
}

pub trait Adapter {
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
}

impl Adapter for Connector {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
        if !matches!(
            call.pin.kind,
            DispatchKind::Local | DispatchKind::ReadOnlyObservation
        ) || call.provider.is_some()
        {
            return Err(Error::Invalid("local connector dispatch class"));
        }
        Ok(self.invoke(Invocation {
            operation: call.operation,
            arguments: call.arguments.clone(),
            mounts: Vec::new(),
            resource: None,
            permit: None,
            timeout: call.timeout,
            cancellation: call.cancellation,
        })?)
    }
}

/// Declaration of the shipped, deterministic review operations.
pub fn builtin_review(operation: &str) -> Option<OperationPin> {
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

impl Program {
    /// Derive the exact identity to authenticate through the requester API.
    pub fn execution_context(
        &self,
        mut run: RunContext,
        inputs: &Value,
        policy: &Value,
        execution: &ExecutionPolicy,
    ) -> Result<RunContext> {
        self.bind(inputs, policy)?;
        run.workflow.clone_from(&self.ir.workflow_id);
        run.inputs_digest = hash(&canonical(inputs)?);
        run.pin_digest = hash(&canonical(&json!({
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
        }))?);
        Ok(run)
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
        let run = read_run(store, run_id, host.trust())?;
        if run != self.execution_context(run.clone(), inputs, policy, pin)? {
            return Err(Error::PinMismatch);
        }
        let env = serde_json::to_value(
            pin.providers
                .keys()
                .map(|provider| (provider, provider))
                .collect::<BTreeMap<_, _>>(),
        )?;
        let mut state = self.bind(inputs, policy)?;
        state.values.insert("env".into(), env);
        self.execute_bound(store, run, state, pin, host)
    }

    /// Execute with an embedding host's verified Pin while retaining the exact
    /// signed requester context in the effect and decision journals.
    pub fn execute_admitted(
        &self,
        store: &mut Store,
        binding: AdmittedExecution<'_>,
        host: &dyn Host,
    ) -> Result<super::Outcome> {
        let run = read_run(store, &binding.run.run_id, host.trust())?;
        if &run != binding.run || run.workflow != self.ir.workflow_id {
            return Err(Error::PinMismatch);
        }
        let state = self.bind_with_env(binding.inputs, binding.policy, binding.env)?;
        self.execute_bound(store, run, state, binding.execution, host)
    }

    fn execute_bound(
        &self,
        store: &mut Store,
        run: RunContext,
        mut state: super::State,
        pin: &ExecutionPolicy,
        host: &dyn Host,
    ) -> Result<super::Outcome> {
        let limits = self
            .ir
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
        let run_id = run.run_id.clone();
        let execution = Execution {
            pin,
            host,
            run,
            wall_ms,
            run_ceiling,
        };
        execution.with_admission(store, |_, _, _| Ok(()))?;
        state.values.insert(
            "run".into(),
            json!({
                "started_by": execution.run.started_by,
                "requested_by": execution.run.on_behalf_of
            }),
        );
        state.values.insert(
            "$owners".into(),
            serde_json::to_value(host.trust().groups())?,
        );
        self.reduce(store, &run_id, state, None, Some(execution))
    }
}

impl Execution<'_> {
    fn observe_clock(&self, saved: Option<&RunClock>) -> Result<(RunClock, i64)> {
        let now = self.host.clock()?;
        let origin = &self.pin.origin;
        if origin.boot_id.is_empty()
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
            let utc_hi = projected_hi.max(now.utc_upper_ms);
            let raw_projected = i64::try_from(elapsed)
                .ok()
                .and_then(|elapsed| origin.utc_upper_ms.checked_add(elapsed))
                .ok_or(Error::Deadline)?;
            let utc = raw_projected.max(now.utc_upper_ms);
            (utc, utc_hi, elapsed)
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
        let boot_ms = i64::try_from(now.boot_ms).map_err(|_| Error::Deadline)?;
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
        } else if !on_origin_boot {
            elapsed_ms = elapsed_ms.max(boot_ms);
        }
        Ok((
            RunClock {
                boot_id: now.boot_id,
                boot_ms,
                elapsed_ms,
                utc_upper_ms,
            },
            utc,
        ))
    }

    fn clock_bounds(&self, store: &mut Store) -> Result<(i64, i64, Duration)> {
        // Commit the evidence before applying either deadline so a refusal also
        // survives reopen.
        let (clock, utc) =
            store.update_run_clock(&self.run.run_id, |saved| self.observe_clock(saved))?;
        let elapsed = u64::try_from(clock.elapsed_ms).map_err(|_| Error::Deadline)?;
        let remaining = self
            .wall_ms
            .checked_sub(elapsed)
            .filter(|ms| *ms > 0)
            .ok_or(Error::Deadline)?;
        Ok((utc, clock.utc_upper_ms, Duration::from_millis(remaining)))
    }

    pub(super) fn time(&self, store: &mut Store) -> Result<(i64, Duration)> {
        let (utc, _, remaining) = self.clock_bounds(store)?;
        Ok((utc, remaining))
    }

    pub(super) fn with_admission<T>(
        &self,
        store: &mut Store,
        action: impl FnOnce(&mut Store, &Admission<'_>, Duration) -> Result<T>,
    ) -> Result<T> {
        let (_, utc_hi, remaining) = self.clock_bounds(store)?;
        let revoked = self.host.revoked()?;
        let trust = self.host.trust();
        check_run(&self.run, trust, &revoked, utc_hi)?;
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
        if call
            .arguments
            .get("repo")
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
