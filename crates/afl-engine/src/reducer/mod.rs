//! Synchronous structural evaluation of verified compiler IR.
//!
//! Effectful frames require an authenticated run and an independently admitted host.

mod bench;
pub mod clock;
mod decision;
mod effects;
pub mod execution;
mod expression;
mod grant;
mod memory;
mod monitor;
mod replay;
pub mod report;
mod review;
pub(crate) mod subruns;

pub use effects::reconcile_cutover_effects;
pub(crate) use effects::{
    call_checkpoint, check_call_checkpoint, completed_call_value, read_call_checkpoint,
};
pub use monitor::MonitorWait;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use afl_ir::{Ir, package::LoadedSource};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    approval,
    storage::{self, BarrierOutbox, DecisionKey, FrameKey, RunHeader, Store, SuspendWaitKey},
};
use expression::{array, boolean};
pub use replay::SourceExecution;
pub(crate) use replay::VERIFY_GOAL;

pub(crate) fn decision_request_trigger(opcode: &str, operands: &Value) -> bool {
    opcode == "decide" || opcode == "grant" && operands["authority"]["kind"] == "all_of"
}

pub(crate) const RECORDED_SHAPE: &str = "recorded effect shape";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid {0} in AFL execution")]
    Invalid(&'static str),
    #[error("unresolved AFL reference: {0}")]
    Reference(String),
    #[error("required AFL adapter unavailable for {0}")]
    AdapterUnavailable(String),
    #[error("AFL host state is unavailable: {0}")]
    HostUnavailable(String),
    #[error("AFL signed decision required at {0}")]
    DecisionRequired(String),
    #[error("AFL run awaits a signed decision")]
    Waiting(DecisionKey),
    #[error("AFL run awaits the next monitor poll deadline")]
    WaitingMonitor(MonitorWait),
    #[error("AFL run is suspended awaiting external callback")]
    Suspended(Box<SuspendWaitKey>),
    #[error("required AFL obligation `{0}` did not settle")]
    ObligationUnsettled(String),
    #[error(transparent)]
    Approval(#[from] approval::Error),
    #[error("E0901: AFL opcode {0} is unavailable in this reducer")]
    Unavailable(String),
    #[error("AFL program, closure or input differs from the stored run pin")]
    PinMismatch,
    #[error("AFL settlement observation unavailable for {0}")]
    SettlementUnavailable(String),
    #[error("AFL monitor watch failed at {0}")]
    WatchReadFailed(String),
    #[error("AFL call outcome is unresolved at {0}")]
    UnknownOutcome(String),
    /// The adapter verified that dispatch started no external work.
    #[error("AFL adapter refused before dispatch: {0}")]
    NotDispatched(#[source] Box<Error>),
    #[error("AFL dispatch at {frame} has no confirmed outcome: {source}")]
    UncertainDispatch { frame: String, source: Box<Error> },
    #[error("{message}")]
    TeardownFailure { frame: FrameKey, message: String },
    #[error("AFL subrun capacity is temporarily unavailable")]
    SubrunCapacity,
    #[error("{source}")]
    ObservedProviderUsage {
        source: Box<Error>,
        usage: storage::Allowance,
    },
    #[error("AFL deadline, cancellation or boot continuity check failed")]
    Deadline,
    #[error(transparent)]
    Connector(#[from] af_connector::Error),
    #[error("AFL compiler refused the source: {0}")]
    Compile(String),
    #[error(transparent)]
    Subrun(#[from] crate::subrun::Error),
    #[error(transparent)]
    Store(#[from] storage::Error),
    #[error(transparent)]
    Pool(#[from] crate::pool::PoolError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Classifies a failure at an adapter call that can have an unresolved outcome.
    /// Pass `fresh_dispatch` only when this attempt invoked dispatch.
    pub fn into_dispatch_error(self, frame: &FrameKey, fresh_dispatch: bool) -> Self {
        match self {
            Self::NotDispatched(source) if fresh_dispatch && !source.stops_teardown() => *source,
            source => Self::UncertainDispatch {
                frame: frame.as_str().into(),
                source: Box::new(source),
            },
        }
    }

    /// Returns whether this error prevents teardown from proceeding.
    pub fn stops_teardown(&self) -> bool {
        if let Self::ObservedProviderUsage { source, .. } = self {
            return source.stops_teardown();
        }
        // An immutable Memory binding or receipt, or a worker's identity, cannot change on resume.
        if matches!(
            self,
            Self::Pool(crate::pool::PoolError::WorkerFingerprintMismatch { .. })
                | Self::Store(
                    storage::Error::Invalid(
                        "memory contract"
                            | "memory name"
                            | "memory run scope"
                            | "memory entity scope"
                            | "memory scope key"
                            | "memory version overflow"
                            | "memory cas_put run_id"
                            | "memory cas_put idempotency key"
                            | "memory kv_put run_id"
                            | "memory kv_put idempotency key"
                            | "memory event_log run_id"
                            | "memory event_log idempotency key"
                            | "barrier epoch run_id"
                            | "barrier epoch overflow"
                            | "join_barrier_epoch"
                            | "local_seq",
                    ) | storage::Error::Conflict(
                        "memory cas_put idempotency key"
                            | "memory kv_put idempotency key"
                            | "memory event_log idempotency key"
                            | "memory contract mismatch",
                    ) | storage::Error::BudgetExceeded,
                )
        ) {
            return false;
        }
        matches!(
            self,
            Self::Waiting(_)
                | Self::WaitingMonitor(_)
                | Self::Suspended(_)
                | Self::DecisionRequired(_)
                | Self::NotDispatched(_)
                | Self::HostUnavailable(_)
                | Self::Store(_)
                | Self::Json(_)
                | Self::Invalid(
                    "checkpoint schema" | RECORDED_SHAPE | "checkpoint object encoding"
                )
                | Self::Approval(_)
                | Self::UnknownOutcome(_)
                | Self::UncertainDispatch { .. }
                | Self::Deadline
                | Self::SubrunCapacity
                | Self::Subrun(
                    crate::subrun::Error::Store(_)
                        | crate::subrun::Error::Json(_)
                        | crate::subrun::Error::UnresolvedLaunch { .. },
                )
                | Self::Pool(_)
                | Self::PinMismatch
                | Self::SettlementUnavailable(_)
        )
    }
}

/// Returns the producer that an expression reads directly, also through a union coercion.
fn reference_root(mut expression: &Value) -> Option<&str> {
    while let Some(inner) = expression.pointer("/coerce/expression") {
        expression = inner;
    }
    let reference = expression.get("ref")?.as_str()?;
    reference.split('.').next()
}

fn terminal_kind(terminal: &Result<Control>) -> &'static str {
    match terminal {
        Ok(Control::Cancelled(_)) => "cancel",
        Ok(Control::Escalated(_)) => "escalate",
        Err(_) => "error",
        Ok(_) => "succeeded",
    }
}

fn record_teardown_failure(first: &mut Option<Error>, result: Result<()>) -> Result<()> {
    if let Err(error) = result {
        if error.stops_teardown() {
            return Err(error);
        }
        first.get_or_insert(error);
    }
    Ok(())
}

/// Compiler-produced IR and the verified package closure digest used to build it.
pub struct Program {
    ir: Ir,
    closure_digest: String,
}

impl Program {
    pub fn compile(source: &LoadedSource, file: &str) -> Result<Self> {
        Self::compile_with_owners(source, file, None)
    }

    fn compile_with_owners(
        source: &LoadedSource,
        file: &str,
        owners: Option<&afl_ir::OwnerGroups>,
    ) -> Result<Self> {
        let compilation = source.compile(file, owners).map_err(|error| {
            Error::Compile(
                error
                    .diagnostics
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })?;
        // A branch or match used as an expression is a pure block, which the parser keeps free
        // of cleanups, so every cleanup is a top-level opcode.
        check_cleanup_placement(&compilation.ir)
            .map_err(|_| Error::Unavailable("cleanup".to_owned()))?;
        Ok(Self {
            ir: compilation.ir,
            closure_digest: source.closure_digest().into(),
        })
    }

    /// Compile against the owner groups already authenticated by the host.
    pub fn compile_pinned(
        source: &LoadedSource,
        file: &str,
        owners: &afl_ir::OwnerGroups,
    ) -> Result<Self> {
        Self::compile_with_owners(source, file, Some(owners))
    }

    pub fn ir(&self) -> &Ir {
        &self.ir
    }

    pub fn into_ir(self) -> Ir {
        self.ir
    }

    #[cfg(test)]
    pub(crate) fn ir_mut(&mut self) -> &mut Ir {
        &mut self.ir
    }

    pub fn validate_bindings(&self, inputs: &Value, policy: &Value, env: &Value) -> Result<()> {
        self.bind_with_env(inputs, policy, env).map(drop)
    }

    /// Evaluate using the same journal as the structural reducer, in an admitted run.
    pub fn replay_admitted(
        &self,
        store: &mut Store,
        run_id: &str,
        inputs: &Value,
        policy: &Value,
        env: &Value,
        admission: &approval::Admission<'_>,
    ) -> Result<Outcome> {
        let run = approval::requester::read_root_run(store, run_id, admission.trust)?;
        approval::check_run(&run, admission.trust, admission.revoked, admission.now_ms)?;
        let mut state = self.bind_with_run(inputs, policy, env, RunBinding::Admitted(&run))?;
        state.values.insert(
            "$owners".into(),
            serde_json::to_value(admission.trust.groups())?,
        );
        self.reduce(store, run_id, state, Some(admission), None)
    }

    /// Persist the exact program and bindings identity before evaluating frames.
    pub fn start(
        &self,
        store: &mut Store,
        run_id: &str,
        inputs: &Value,
        policy: &Value,
    ) -> Result<Outcome> {
        let header = self.header(inputs, policy)?;
        let state =
            self.bind_with_run(inputs, policy, &json!({}), RunBinding::Structural(run_id))?;
        store.record_run(run_id, &header)?;
        self.reduce(store, run_id, state, None, None)
    }

    /// Replay the recorded values against the same compiler-produced program.
    pub fn resume(&self, store: &mut Store, run_id: &str) -> Result<Outcome> {
        let recorded = store.run(run_id)?.ok_or(Error::PinMismatch)?;
        let bindings: RunBindings = serde_json::from_slice(&recorded.bytes)?;
        if recorded != self.header(&bindings.inputs, &bindings.policy)? {
            return Err(Error::PinMismatch);
        }
        self.reduce(
            store,
            run_id,
            self.bind_with_run(
                &bindings.inputs,
                &bindings.policy,
                &json!({}),
                RunBinding::Structural(run_id),
            )?,
            None,
            None,
        )
    }

    fn header(&self, inputs: &Value, policy: &Value) -> Result<RunHeader> {
        let bytes = serde_json::to_vec(&RunBindings {
            schema: "afl/structural-run@1".into(),
            ir_digest: self.ir.ir_digest.clone(),
            closure_digest: self.closure_digest.clone(),
            inputs: inputs.clone(),
            policy: policy.clone(),
        })?;
        Ok(RunHeader {
            pin_digest: format!(
                "sha256:{}",
                af_contracts::hex::encode(&Sha256::digest(&bytes))
            ),
            bytes,
        })
    }

    /// Validate that concrete config supplies the symbolic bindings referenced by the IR.
    pub fn validate_config(
        &self,
        policy: &Value,
        env: &Value,
        policy_supplied: bool,
    ) -> Result<()> {
        fn visit(value: &Value, policy: &Value, env: &Value) -> Result<()> {
            match value {
                Value::Array(values) => {
                    for value in values {
                        visit(value, policy, env)?;
                    }
                }
                Value::Object(fields) => {
                    for (key, value) in fields {
                        if matches!(key.as_str(), "ref" | "within")
                            && let Some(path) = value.as_str()
                            && let Some((root, field)) = path.split_once('.')
                        {
                            let config = match root {
                                "policy" => Some(policy),
                                "env" => Some(env),
                                _ => None,
                            };
                            if let Some(config) = config
                                && field
                                    .split('.')
                                    .try_fold(config, |value, part| value.get(part))
                                    .is_none()
                            {
                                return Err(Error::Reference(path.into()));
                            }
                        }
                        visit(value, policy, env)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        for opcode in &self.ir.opcodes {
            if opcode.op == "decide" && !policy_supplied {
                return Err(Error::Invalid("--policy required for policy owner groups"));
            }
            visit(&opcode.operands, policy, env)?;
            if opcode.op == "memory"
                && opcode.operands["scope"]["kind"].as_str() == Some("entity")
                && policy
                    .get("org_ns")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return Err(Error::Invalid(
                    "entity-scoped memory requires non-empty policy.org_ns tenant identity",
                ));
            }
        }
        for input in &self.ir.inputs {
            visit(input, policy, env)?;
        }
        Ok(())
    }

    fn bind_with_env(&self, inputs: &Value, policy: &Value, env: &Value) -> Result<State> {
        Self::bind_ir(&self.ir, inputs, policy, env, None)
    }

    fn bind_with_run(
        &self,
        inputs: &Value,
        policy: &Value,
        env: &Value,
        run: RunBinding<'_>,
    ) -> Result<State> {
        Self::bind_ir(&self.ir, inputs, policy, env, Some(run))
    }

    fn bind_ir(
        ir: &Ir,
        inputs: &Value,
        policy: &Value,
        env: &Value,
        run: Option<RunBinding<'_>>,
    ) -> Result<State> {
        let mut state = State::default();
        let structural = matches!(&run, Some(RunBinding::Structural(_)));
        if let Some(run) = run {
            state.values.insert("run".into(), run.value());
        }
        state.values.insert("env".into(), env.clone());
        state
            .value_trust
            .insert("env".into(), "PolicyLiteral".into());
        let mut policy = policy
            .as_object()
            .ok_or(Error::Invalid("policy bindings"))?
            .clone();
        for field in policy_fields(ir) {
            let name = string(&field["name"])?;
            let value = policy
                .get_mut(name)
                .ok_or_else(|| Error::Reference(format!("policy.{name}")))?;
            *value = decode_input(&field["type"], value)?;
            validate_range(field, value, "policy outside range")?;
        }
        state.values.insert("policy".into(), Value::Object(policy));
        state
            .value_trust
            .insert("policy".into(), "PolicyLiteral".into());
        let mut bound = serde_json::Map::new();
        let inputs = inputs.as_object().ok_or(Error::Invalid("input bindings"))?;
        for field in &ir.inputs {
            let name = string(&field["name"])?;
            let value = match inputs.get(name) {
                Some(value) => decode_input(&field["type"], value)?,
                None if !field["default"].is_null() => {
                    let expression = &field["default"]["expression"];
                    if !state.values.contains_key("run") && reads_run(expression) {
                        continue;
                    }
                    let value = Reducer::default().eval(expression, &state)?;
                    // Structural runs have no authenticated principals to bind.
                    let missing_structural_principal = structural
                        && value.is_null()
                        && field["type"]["value"] == "Principal"
                        && matches!(
                            member_ref_path(expression).as_deref(),
                            Some("run.started_by" | "run.requested_by")
                        );
                    if missing_structural_principal {
                        continue;
                    }
                    if !afl_ir::runtime::valid_evaluated_input(
                        &value,
                        &field["type"],
                        validate_input_scalar,
                    ) {
                        return Err(Error::Invalid("input type"));
                    }
                    value
                }
                None => return Err(Error::Reference(format!("in.{name}"))),
            };
            validate_binding(ir, field, &value, &state)?;
            bound.insert(name.into(), value);
        }
        if inputs.keys().any(|key| !bound.contains_key(key)) {
            return Err(Error::Invalid("unknown input binding"));
        }
        state.values.insert("in".into(), Value::Object(bound));
        state.value_trust.insert("in".into(), "Untrusted".into());
        Ok(state)
    }

    fn reduce(
        &self,
        store: &mut Store,
        run_id: &str,
        state: State,
        admission: Option<&approval::Admission<'_>>,
        execution: Option<&execution::Execution<'_>>,
    ) -> Result<Outcome> {
        let shared = SharedStore::new(store);
        self.reduce_shared(&shared, run_id, state, admission, execution)
    }

    fn reduce_shared(
        &self,
        store: &SharedStore<'_>,
        run_id: &str,
        mut state: State,
        admission: Option<&approval::Admission<'_>>,
        execution: Option<&execution::Execution<'_>>,
    ) -> Result<Outcome> {
        check_supported_budget_threshold(&self.ir)?;
        let ops: Vec<_> = self.ir.opcodes.iter().map(Step::from).collect();
        let teardown_frame = FrameKey::new(TEARDOWN_FAILURE_FRAME)?;
        let saved_failure = store
            .with(|store| store.checkpoint(run_id, &teardown_frame))?
            .map(|bytes| serde_json::from_slice::<(FrameKey, String, Option<Vec<u8>>)>(&bytes))
            .transpose()?;
        let body_failure_key = FrameKey::new(BODY_FAILURE_FRAME)?;
        let saved_body_failure = store
            .with(|store| store.checkpoint(run_id, &body_failure_key))?
            .map(|bytes| SavedBodyFailure::decode(&bytes))
            .transpose()?;
        let mut journal = Some(Journal::new_root(
            store,
            run_id,
            admission,
            execution,
            saved_body_failure.as_ref(),
        ));
        let reducer = Reducer::default();
        let mut first_failure = None;
        let mut failures = Vec::new();
        let terminal = reducer.block(&ops, "", &mut state, &mut journal);
        let mut body_failure = None;
        let result = match terminal {
            Err(error) if error.stops_teardown() => Err(error),
            terminal => (|| {
                if saved_body_failure.is_none()
                    && let Err(error) = &terminal
                {
                    body_failure = journal
                        .as_mut()
                        .expect("run journal")
                        .body_failure
                        .take()
                        .filter(|saved| saved.message == error.to_string());
                }
                let terminal_kind = terminal_kind(&terminal);
                let drain_frame = FrameKey::new("fk1:$drain")?;
                let mut handled_failures = BTreeSet::new();
                let skip_failed = |frame: &FrameKey,
                                   entry: &mut Journal<'_, '_, '_>,
                                   handled: &mut BTreeSet<FrameKey>|
                 -> Result<bool> {
                    if handled.contains(frame) {
                        return Ok(true);
                    }
                    let Some((saved_frame, _, registrations)) = &saved_failure else {
                        return Ok(false);
                    };
                    let registrations = if saved_frame == frame {
                        registrations.clone()
                    } else {
                        let failure_key = teardown_failure_key(frame)?;
                        if let Some(bytes) = entry
                            .store
                            .with(|store| store.checkpoint(run_id, &failure_key))?
                        {
                            serde_json::from_slice(&bytes)?
                        } else {
                            return Ok(false);
                        }
                    };
                    if let Some(bytes) = registrations {
                        entry.restore_registrations(&bytes)?;
                    }
                    handled.insert(frame.clone());
                    Ok(true)
                };
                journal.as_mut().expect("run journal").in_teardown = true;
                let mut drain_hooks =
                    std::mem::take(&mut journal.as_mut().expect("run journal").drain_hooks)
                        .into_iter();
                loop {
                    let entry = journal.as_mut().expect("run journal");
                    let (frame, start, result) = if let Some(hook) = drain_hooks.next() {
                        check_teardown_registration(&ops, &hook.path, "hook")?;
                        let frame = hook.captured.frame(&hook.path)?;
                        if skip_failed(&frame, entry, &mut handled_failures)? {
                            continue;
                        }
                        let start = entry.registration_counts();
                        entry.drain_hooks.push(hook);
                        let result = reducer.fire_hooks(
                            &ops,
                            "on_drain",
                            &self.ir.workflow_id,
                            &drain_frame,
                            &state,
                            &mut journal,
                        );
                        // A hook body registers no hooks (see `block`), so only this hook is left.
                        journal.as_mut().expect("run journal").drain_hooks.clear();
                        (frame, start, result)
                    } else if !entry.drain_hooks.is_empty() {
                        drain_hooks = std::mem::take(&mut entry.drain_hooks).into_iter();
                        continue;
                    } else if let Some(obligation) = entry.obligations.pop() {
                        if obligation.on_mode != "always" && obligation.on_mode != terminal_kind {
                            continue;
                        }
                        check_teardown_registration(&ops, &obligation.path, "obligation")?;
                        let frame = obligation.frame.clone();
                        if skip_failed(&frame, entry, &mut handled_failures)? {
                            continue;
                        }
                        let start = entry.registration_counts();
                        let result =
                            reducer.settle_obligation(&ops, obligation, &mut state, &mut journal);
                        (frame, start, result)
                    } else if let Some(Cleanup { path, mut captured }) = entry.cleanups.pop() {
                        let frame = captured.frame(&path)?;
                        if skip_failed(&frame, entry, &mut handled_failures)? {
                            continue;
                        }
                        let start = entry.registration_counts();
                        captured.inherit_settlement(&state);
                        let result = reducer.cleanup(&ops, &path, &mut captured, &mut journal);
                        (frame, start, result)
                    } else {
                        break;
                    };
                    if let Err(error) = result {
                        if error.stops_teardown() {
                            return Err(error);
                        }
                        let entry = journal.as_mut().expect("run journal");
                        failures.push((
                            frame.clone(),
                            error.to_string(),
                            entry.checkpoint_registrations(start)?,
                        ));
                        handled_failures.insert(frame);
                        first_failure.get_or_insert(error);
                    }
                }
                let control = terminal?;
                if matches!(control, Control::Next) {
                    if let Some((frame, message, _)) = &saved_failure {
                        return Err(Error::TeardownFailure {
                            frame: frame.clone(),
                            message: message.clone(),
                        });
                    }
                    if let Some(error) = first_failure {
                        return Err(error);
                    }
                }
                Ok(control)
            })(),
        };
        if let Err(error) = &result
            && error.stops_teardown()
        {
            // Only an interrupted teardown needs to remember the failures.
            let entry = journal.as_mut().expect("run journal");
            entry.store.with(|store| {
                if let Some(failure) = &body_failure {
                    let bytes = failure.encode()?;
                    store.record_checkpoint(run_id, &body_failure_key, &bytes)?;
                }
                for (index, (frame, message, registrations)) in failures.iter().enumerate() {
                    let (key, bytes) = if index == 0 && saved_failure.is_none() {
                        (
                            teardown_frame.clone(),
                            serde_json::to_vec(&(frame, message, registrations))?,
                        )
                    } else {
                        (
                            teardown_failure_key(frame)?,
                            serde_json::to_vec(registrations)?,
                        )
                    };
                    store.record_checkpoint(run_id, &key, &bytes)?;
                }
                Ok::<_, Error>(())
            })?;
        }
        let control = match result {
            Err(Error::Waiting(key)) => return Ok(Outcome::Waiting(key)),
            Err(Error::WaitingMonitor(wait)) => return Ok(Outcome::WaitingMonitor(wait)),
            Err(Error::Suspended(key)) => return Ok(Outcome::Suspended(*key)),
            result => result?,
        };
        if let Some(entry) = journal.as_mut()
            && let Some(exec) = entry.execution.as_ref()
            && exec.subruns.is_some()
        {
            entry
                .store
                .with(|store| exec.with_admission(store, |_, _, _| Ok(())))?;
        }
        match control {
            Control::Next => Ok(Outcome::Succeeded(
                state.values.remove("$outputs").unwrap_or_else(|| json!({})),
            )),
            Control::Cancelled(reason) => Ok(Outcome::Cancelled(reason)),
            Control::Escalated(reason) => Ok(Outcome::Escalated(reason)),
            _ => Err(Error::Invalid("workflow terminal exit")),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBindings {
    schema: String,
    ir_digest: String,
    closure_digest: String,
    inputs: Value,
    policy: Value,
}

pub(crate) fn check_structural_cutover(
    source: &RunHeader,
    target: &RunHeader,
    input: &crate::migration::VerificationInput<'_>,
) -> Result<()> {
    let old: RunBindings = serde_json::from_slice(&source.bytes)?;
    let new: RunBindings = serde_json::from_slice(&target.bytes)?;
    if source.bytes != input.old_pin_bytes
        || target.bytes != input.new_pin_bytes
        || serde_json::to_vec(&old)? != source.bytes
        || serde_json::to_vec(&new)? != target.bytes
        || old.schema != "afl/structural-run@1"
        || new.schema != old.schema
        || !af_contracts::is_digest(&old.closure_digest)
        || !af_contracts::is_digest(&new.closure_digest)
        || old.inputs != new.inputs
        || input.old_ir.workflow_id != input.new_ir.workflow_id
    {
        return Err(Error::PinMismatch);
    }
    check_structural_bindings(input.old_ir, &old, input.new_ir, &new)
}

pub(crate) fn check_structural_inputs_equal(
    old_ir: &Ir,
    old_pin_bytes: &[u8],
    new_ir: &Ir,
    new_pin_bytes: &[u8],
) -> std::result::Result<bool, Error> {
    let Ok(old) = serde_json::from_slice::<RunBindings>(old_pin_bytes) else {
        return Ok(false);
    };
    let Ok(new) = serde_json::from_slice::<RunBindings>(new_pin_bytes) else {
        return Ok(false);
    };
    if old.schema != "afl/structural-run@1" || new.schema != "afl/structural-run@1" {
        return Ok(false);
    }
    check_structural_bindings(old_ir, &old, new_ir, &new)?;
    Ok(true)
}

fn check_structural_bindings(
    old_ir: &Ir,
    old: &RunBindings,
    new_ir: &Ir,
    new: &RunBindings,
) -> Result<()> {
    let old_state = Program::bind_ir(old_ir, &old.inputs, &old.policy, &json!({}), None)?;
    let new_state = Program::bind_ir(new_ir, &new.inputs, &new.policy, &json!({}), None)?;
    let policy_ref_changed = |path: &str| {
        let mut parts = path.split('.');
        if parts.next() != Some("policy") {
            return false;
        }
        let [old, new] = [&old_state.values["policy"], &new_state.values["policy"]]
            .map(|policy| parts.clone().try_fold(policy, Value::get));
        old != new
    };
    for field in &old_ir.inputs {
        let name = string(&field["name"])?;
        let old_value = old_state.values["in"].get(name);
        let default = &field["default"]["expression"];
        if old_value != new_state.values["in"].get(name)
            || (old_value.is_none()
                && (any_reference(default, &policy_ref_changed)
                    || !new_ir.inputs.iter().any(|new_field| {
                        new_field["name"] == name && &new_field["default"]["expression"] == default
                    })))
        {
            return Err(Error::PinMismatch);
        }
    }
    Ok(())
}

pub(crate) struct MigrationBindings<'a> {
    pub ir: &'a Ir,
    pub pin_bytes: &'a [u8],
    pub run_id: &'a str,
    pub admitted: Option<execution::AdmittedExecution<'a>>,
}

impl MigrationBindings<'_> {
    fn bind(&self) -> Result<Option<State>> {
        if let Ok(bindings) = serde_json::from_slice::<RunBindings>(self.pin_bytes)
            && bindings.schema == "afl/structural-run@1"
        {
            return Program::bind_ir(
                self.ir,
                &bindings.inputs,
                &bindings.policy,
                &json!({}),
                Some(RunBinding::Structural(self.run_id)),
            )
            .map(Some);
        }
        self.admitted
            .map(|binding| {
                Program::bind_ir(
                    self.ir,
                    binding.inputs,
                    binding.policy,
                    binding.env,
                    Some(RunBinding::Admitted(binding.run)),
                )
            })
            .transpose()
    }

    pub(crate) fn check_restart_inputs(&self, target: &Self) -> std::result::Result<(), String> {
        let has_run_default = self.ir.inputs.iter().chain(&target.ir.inputs).any(|field| {
            reads_run(&field["default"]["expression"])
                && !self.admitted.is_some_and(|binding| {
                    field["name"]
                        .as_str()
                        .is_some_and(|name| binding.inputs.get(name).is_some())
                })
        });
        if !has_run_default {
            return Ok(());
        }
        let bind = |side: &str, bindings: &Self| {
            bindings
                .bind()
                .map_err(|error| format!("could not bind {side} workflow inputs: {error}"))?
                .ok_or_else(|| format!("missing authenticated {side} workflow bindings"))
        };
        let old = bind("source", self)?;
        let new = bind("target", target)?;
        for (name, value) in old.values["in"].as_object().expect("bound inputs") {
            if new.values["in"].get(name) != Some(value) {
                return Err(format!(
                    "input `{name}` resolves to a different value under the target run"
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn resolve_cost_cap(&self) -> Result<Option<u64>> {
        let Some(limits) = self
            .ir
            .opcodes
            .iter()
            .find(|op| op.path == "$limits" && op.op == "limits")
            .map(|op| &op.operands)
        else {
            return Ok(None);
        };
        if limits.get("max_cost_usd_expr").is_none_or(Value::is_null) {
            return Ok(limits["max_cost_usd"].as_u64());
        }
        let state = self.bind()?.ok_or(Error::Invalid(
            "dynamic max_cost_usd_expr requires authenticated bindings",
        ))?;
        execution::resolve_max_cost_usd(limits, &state)
    }
}

fn reads_run(expression: &Value) -> bool {
    any_reference(expression, &|path| {
        path == "run" || path.starts_with("run.")
    })
}

pub(crate) fn reads_run_id(expression: &Value) -> bool {
    any_reference(expression, &|path| matches!(path, "run" | "run.id"))
}

fn any_reference(expression: &Value, matches: &impl Fn(&str) -> bool) -> bool {
    if let Some(path) = member_ref_path(expression) {
        return matches(&path);
    }
    match expression {
        Value::Object(fields) => fields.values().any(|value| any_reference(value, matches)),
        Value::Array(items) => items.iter().any(|value| any_reference(value, matches)),
        _ => false,
    }
}

fn policy_fields(ir: &Ir) -> impl Iterator<Item = &Value> {
    ir.opcodes
        .iter()
        .filter(|op| op.op == "policy")
        .filter_map(|op| op.operands.as_array())
        .flatten()
}

fn validate_range(field: &Value, value: &Value, outside: &'static str) -> Result<()> {
    if let Some(range) = field["range"].as_array() {
        let [min, max] = range.as_slice() else {
            return Err(Error::Invalid("input range"));
        };
        let (min, max) = min
            .as_i64()
            .zip(max.as_i64())
            .ok_or(Error::Invalid("input range"))?;
        if !value
            .as_i64()
            .is_some_and(|number| (min..=max).contains(&number))
        {
            return Err(Error::Invalid(outside));
        }
    }
    Ok(())
}

fn validate_binding(ir: &Ir, field: &Value, value: &Value, state: &State) -> Result<()> {
    validate_range(field, value, "input outside range")?;
    if let Some(path) = field["within"].as_str() {
        let allowed = Reducer::default().eval(&json!({"ref": path}), state)?;
        let invalid = || Error::Invalid("compiled allowlist");
        let key = path.strip_prefix("policy.").ok_or_else(invalid)?;
        // The allowlist's own type selects the rule: only a list of Uri is a prefix list.
        let declared = policy_fields(ir).find(|decl| decl["name"] == key);
        let allowed_type = declared
            .map(|decl| serde_json::from_value(decl["type"].clone()))
            .transpose()?
            .or_else(|| afl_ir::policy_value_type(key))
            .unwrap_or_else(|| {
                afl_ir::Type::List(Box::new(afl_ir::Type::Scalar("Principal".into())))
            });
        let ty: afl_ir::Type = serde_json::from_value(field["type"].clone())?;
        let (kind, target) = ty.within_operation(&allowed_type).ok_or_else(invalid)?;
        let normalize = |value: Value, target: &afl_ir::Type, from: &Value| {
            afl_ir::runtime::normalize(value, &json!(target), from).map_err(Error::Invalid)
        };
        let value = normalize(value.clone(), &target, &field["type"])?;
        let allowed = if declared.is_some() {
            allowed
        } else {
            normalize(allowed, &allowed_type, &Value::Null)?
        };
        if !afl_ir::runtime::within(&value, &allowed, kind) {
            return Err(Error::Invalid("input outside allowlist"));
        }
    }
    Ok(())
}

fn decode_input(ty: &Value, value: &Value) -> Result<Value> {
    afl_ir::runtime::decode_input(value, ty, validate_input_scalar).map_err(Error::Invalid)
}

fn validate_input_scalar(value: &Value, ty: &Value) -> std::result::Result<(), &'static str> {
    match ty["value"].as_str() {
        Some("Int" | "Bool" | "Text" | "Size") => afl_ir::runtime::typed(value, ty, true)
            .then_some(())
            .ok_or("input type"),
        Some("Principal") if !value.as_str().is_some_and(afl_ir::runtime::principal) => {
            Err("input type")
        }
        Some("Uri") if !value.as_str().is_some_and(afl_ir::runtime::signing_uri) => {
            Err("input type")
        }
        Some("@std/types@1.Url") if !value.as_str().is_some_and(afl_ir::runtime::signing_url) => {
            Err("input type")
        }
        _ => effects::bindable(ty, value)
            .and_then(|bound| Ok(bound.signing_bytes()?))
            .map(drop)
            .map_err(|error| match error {
                Error::Invalid(reason) => reason,
                _ => "input type",
            }),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Waiting(DecisionKey),
    WaitingMonitor(MonitorWait),
    Suspended(SuspendWaitKey),
    Succeeded(Value),
    Cancelled(String),
    Escalated(String),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    values: BTreeMap<String, Value>,
    settled: BTreeSet<String>,
    obligation_frames: BTreeMap<String, FrameKey>,
    settled_obligations: BTreeSet<FrameKey>,
    path: String,
    epochs: Vec<(String, u64)>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    hook_trigger: Option<FrameKey>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    decision_hook: Option<(String, FrameKey)>,
    /// Maps completed benchmark step paths (`run_suite`, `run_patch`, `evaluate_delta`)
    /// and derived binding/field paths (`let`, `revise` `$state`, `subflow` `$args`, etc.)
    /// to the exact producing `run_suite` `FrameKey` so independent root suites with
    /// identical report digests stay isolated.
    bench_roots: BTreeMap<String, String>,
    /// Transient benchmark roots produced by the most recent terminal block exit
    /// (`continue`, `break`, `emit`, `yield`), keyed relative to `"$exit"`.
    exit_bench_roots: BTreeMap<String, String>,
    /// Immutable Store-derived trust ceilings for bound values (`in`, `policy`, `env`,
    /// `decide` endorsements, `call` outputs, `agent.run` outputs, and derived bindings)
    /// used to authenticate filesystem provenance on live execution and replay.
    value_trust: BTreeMap<String, String>,
}

enum RunBinding<'a> {
    Structural(&'a str),
    Admitted(&'a approval::RunContext),
}

impl RunBinding<'_> {
    fn value(self) -> Value {
        let (id, started_by, requested_by) = match self {
            Self::Structural(id) => (id, None, None),
            Self::Admitted(run) => (
                run.run_id.as_str(),
                Some(run.started_by.as_str()),
                Some(run.on_behalf_of.as_str()),
            ),
        };
        json!({"id": id, "started_by": started_by, "requested_by": requested_by})
    }
}

impl State {
    fn bind_owners(&mut self, owners: &afl_ir::OwnerGroups) -> Result<()> {
        self.values
            .insert("$owners".into(), serde_json::to_value(owners)?);
        Ok(())
    }

    fn inherit_settlement(&mut self, state: &Self) {
        self.settled.extend(state.settled.iter().cloned());
        self.settled_obligations
            .extend(state.settled_obligations.iter().cloned());
    }

    fn frame(&self, path: &str) -> Result<FrameKey> {
        let mut full = match &self.decision_hook {
            Some((hook, trigger))
                if path
                    .strip_prefix(hook)
                    .is_some_and(|tail| tail.starts_with('/')) =>
            {
                format!("{}/$hook/", trigger.as_str())
            }
            _ => self.hook_trigger.as_ref().map_or_else(
                || String::from("fk1:"),
                |trigger| format!("{}/$hook/", trigger.as_str()),
            ),
        };
        let mut current = String::new();
        for (index, component) in path.split('/').enumerate() {
            if index > 0 {
                full.push('/');
                current.push('/');
            }
            full.push_str(component);
            current.push_str(component);
            if let Some((_, epoch)) = self.epochs.iter().find(|(prefix, _)| prefix == &current) {
                full.push_str(&format!("@{epoch}"));
            }
        }
        Ok(FrameKey::new(full)?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "transition",
    content = "value",
    deny_unknown_fields
)]
enum Control {
    Next,
    Bind(Value),
    Emit(Value),
    Continue(Value),
    Break(Value),
    Cancelled(String),
    Escalated(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    schema: String,
    control: Control,
    #[serde(
        default,
        deserialize_with = "deserialize_outbox",
        skip_serializing_if = "Option::is_none"
    )]
    deferred_writes: Option<crate::storage::BarrierOutbox>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    obligations: Vec<Obligation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    drain_hooks: Vec<DrainHook>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    exit_bench_roots: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cleanups: Vec<Cleanup>,
}

const CHECKPOINT_SCHEMA: &str = "afl/structural-checkpoint@7";
const CHECKPOINT_SCHEMA_WITH_CLEANUPS: &str = "afl/structural-checkpoint@8";
/// Frame that records a failure when teardown must be resumed.
pub const TEARDOWN_FAILURE_FRAME: &str = "fk1:$teardown";

/// Frame that records a main-body failure when teardown must be resumed.
pub const BODY_FAILURE_FRAME: &str = "fk1:$teardown/$body";

/// Identifies the first teardown failure checkpoint and frame-qualified follow-ups.
pub fn is_teardown_failure_frame(frame: &FrameKey) -> bool {
    frame.as_str() != BODY_FAILURE_FRAME
        && frame
            .as_str()
            .strip_prefix(TEARDOWN_FAILURE_FRAME)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

fn teardown_failure_key(frame: &FrameKey) -> Result<FrameKey> {
    let path = frame
        .as_str()
        .strip_prefix("fk1:")
        .ok_or(Error::Invalid("FrameKey@1"))?;
    Ok(FrameKey::new(format!("{TEARDOWN_FAILURE_FRAME}/{path}"))?)
}

impl Checkpoint {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let checkpoint: Self = serde_json::from_slice(bytes)?;

        // Derived Serde readers also accept positional structs. Check the original
        // record shapes separately so typed decoding still catches duplicate fields
        // and the shape check leaves opaque business values alone.
        let wire: Value = serde_json::from_slice(bytes)?;
        match checkpoint.schema.as_str() {
            CHECKPOINT_SCHEMA if wire.get("cleanups").is_none() => {}
            CHECKPOINT_SCHEMA_WITH_CLEANUPS if !checkpoint.cleanups.is_empty() => {}
            _ => return Err(Error::Invalid("checkpoint schema")),
        }
        if checkpoint.obligations.iter().any(|obligation| {
            !matches!(
                obligation.on_mode.as_str(),
                "always" | "cancel" | "escalate" | "error"
            )
        }) {
            return Err(Error::Invalid("checkpoint schema"));
        }
        let outbox = &wire["deferred_writes"];
        let writes = [&outbox["kv_puts"], &outbox["event_appends"]];
        let registrations = [
            &wire["obligations"],
            &wire["drain_hooks"],
            &wire["cleanups"],
        ];
        if !wire.is_object()
            || !wire["control"].is_object()
            || wire
                .get("deferred_writes")
                .is_some_and(|value| !value.is_object())
            || wire
                .get("exit_bench_roots")
                .is_some_and(|value| !value.is_object())
            || writes
                .into_iter()
                .flat_map(Value::as_array)
                .flatten()
                .any(|write| !write.is_object())
            || registrations
                .into_iter()
                .flat_map(Value::as_array)
                .flatten()
                .any(|drain| !drain.is_object() || !drain["captured"].is_object())
        {
            return Err(Error::Invalid("checkpoint object encoding"));
        }
        Ok(checkpoint)
    }
}

pub(crate) fn check_structural_checkpoint(
    bytes: &[u8],
) -> Result<impl Iterator<Item = (String, &'static str, Option<FrameKey>)>> {
    let checkpoint = Checkpoint::decode(bytes)?;
    let cleanups = checkpoint
        .cleanups
        .into_iter()
        .map(|cleanup| (cleanup.path, "cleanup", None));
    let obligations = checkpoint
        .obligations
        .into_iter()
        .map(|obligation| (obligation.path, "obligation", Some(obligation.frame)));
    let drain_hooks = checkpoint
        .drain_hooks
        .into_iter()
        .map(|hook| (hook.path, "hook", None));
    Ok(cleanups.chain(obligations).chain(drain_hooks))
}

fn deserialize_outbox<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<crate::storage::BarrierOutbox>, D::Error> {
    crate::storage::BarrierOutbox::deserialize(deserializer).map(Some)
}

/// Read a cancellation reason from a valid reducer checkpoint without replaying it.
pub fn checkpoint_cancellation(bytes: &[u8]) -> Result<Option<String>> {
    Ok(match Checkpoint::decode(bytes)?.control {
        Control::Cancelled(reason) => Some(reason),
        _ => None,
    })
}

/// Durable summary of one observed or committed epoch inside an AFL `revise` / `for` / `for_each` loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviseEpochState {
    pub epoch: u64,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition_frame: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_outputs: BTreeMap<String, Value>,
}

/// Durable inspection view of an epoch-bearing AFL loop extracted strictly from Store checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviseLoopState {
    pub loop_frame: String,
    pub committed_epochs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_epoch: Option<u64>,
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_committed_state: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_value: Option<Value>,
    pub epochs: Vec<ReviseEpochState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopKind {
    Revise,
    ForFold,
    ForEach,
    Unknown,
}

impl LoopKind {
    fn from_opcode(op: &str) -> Option<Self> {
        match op {
            "revise" => Some(Self::Revise),
            "for" => Some(Self::ForFold),
            "for_each" => Some(Self::ForEach),
            _ => None,
        }
    }

    fn is_accumulator_loop(self) -> bool {
        matches!(self, Self::Revise | Self::ForFold | Self::Unknown)
    }
}

struct ParsedSegment<'a> {
    name: &'a str,
    epoch: Option<u64>,
}

enum ParsedStructuralFrame<'a> {
    Hook,
    Path(Vec<ParsedSegment<'a>>),
}

fn split_step_hook_trigger(trigger: &str) -> Option<(&str, &str)> {
    let (base, event) = trigger.rsplit_once("/$")?;
    (!base.is_empty() && is_step_hook_event(event)).then_some((base, event))
}

fn validate_auxiliary_checkpoint(frame: &str, bytes: &[u8], ir: Option<&Ir>) -> Result<bool> {
    if frame == "fk1:$cli_terminal" {
        let value: Value = serde_json::from_slice(bytes)?;
        if !value.is_object()
            || value.get("schema").and_then(Value::as_str) != Some("afl/cli-terminal@1")
        {
            return Err(Error::Invalid("cli terminal checkpoint"));
        }
        return Ok(true);
    }
    if frame == BODY_FAILURE_FRAME {
        let saved = SavedBodyFailure::decode(bytes)
            .map_err(|_| Error::Invalid("body failure checkpoint"))?;
        if let Some((base, poll)) = saved.frame.as_str().split_once("#poll@") {
            if poll.is_empty()
                || !poll.bytes().all(|b| b.is_ascii_digit())
                || poll
                    .parse::<u64>()
                    .ok()
                    .is_none_or(|n| n.to_string() != poll)
            {
                return Err(Error::Invalid("body failure checkpoint"));
            }
            parse_structural_frame(base, ir)?;
        } else {
            parse_structural_frame(saved.frame.as_str(), ir)?;
        }
        if let Some(registrations) = saved.registrations.as_deref() {
            Checkpoint::decode(registrations)?;
        }
        return Ok(true);
    }
    if frame == TEARDOWN_FAILURE_FRAME {
        let (saved_frame, _message, registrations): (FrameKey, String, Option<Vec<u8>>) =
            serde_json::from_slice(bytes)
                .map_err(|_| Error::Invalid("teardown failure checkpoint"))?;
        parse_structural_frame(saved_frame.as_str(), ir)?;
        if let Some(registrations) = registrations.as_deref() {
            Checkpoint::decode(registrations)?;
        }
        return Ok(true);
    }
    if let Some(suffix) = frame.strip_prefix("fk1:$teardown/") {
        if suffix.is_empty() {
            return Err(Error::Invalid("teardown failure checkpoint frame"));
        }
        parse_structural_frame(&format!("fk1:{suffix}"), ir)?;
        let registrations: Option<Vec<u8>> = serde_json::from_slice(bytes)
            .map_err(|_| Error::Invalid("teardown failure checkpoint"))?;
        if let Some(registrations) = registrations.as_deref() {
            Checkpoint::decode(registrations)?;
        }
        return Ok(true);
    }
    if let Some(body) = frame.strip_prefix("fk1:")
        && let Some((trigger, hook_tail)) = body.split_once("/$hook/")
    {
        if let Some(declaration) = hook_tail.strip_suffix("/$filter") {
            let Some((base_trigger, event)) = split_step_hook_trigger(trigger) else {
                return Err(Error::Invalid("step hook filter checkpoint frame"));
            };
            if declaration.is_empty() || declaration.contains("/$hook/") {
                return Err(Error::Invalid("step hook filter checkpoint frame"));
            }
            let base_segs = parse_structural_segments(base_trigger, ir, false)?;
            let decl_segs = parse_structural_segments(declaration, ir, false)?;
            if let Some(ir) = ir {
                validate_step_hook_binding(
                    ir,
                    &base_segs,
                    base_trigger,
                    event,
                    &decl_segs,
                    declaration,
                    true,
                    true,
                )?;
            }
            read_step_hook_filter(bytes)?;
            return Ok(true);
        }
        if let Some(declaration) = hook_tail.strip_suffix("/$error") {
            let Some((base_trigger, event)) = split_step_hook_trigger(trigger) else {
                return Err(Error::Invalid("step hook error checkpoint frame"));
            };
            if event != "on_error" || declaration.is_empty() || declaration.contains("/$hook/") {
                return Err(Error::Invalid("step hook error checkpoint frame"));
            }
            let base_segs = parse_structural_segments(base_trigger, ir, false)?;
            let decl_segs = parse_structural_segments(declaration, ir, false)?;
            if let Some(ir) = ir {
                validate_step_hook_binding(
                    ir,
                    &base_segs,
                    base_trigger,
                    event,
                    &decl_segs,
                    declaration,
                    true,
                    false,
                )?;
            }
            if bytes != b"true" {
                return Err(Error::Invalid("step hook error checkpoint"));
            }
            return Ok(true);
        }
    }
    if let Some(suffix) = frame.strip_prefix("fk1:review-publication/") {
        if !af_contracts::is_digest(suffix) {
            return Err(Error::Invalid("publication gate checkpoint frame"));
        }
        crate::publication::GateEvidence::validate_checkpoint(bytes)
            .map_err(|_| Error::Invalid("publication gate checkpoint"))?;
        return Ok(true);
    }
    if let Some(suffix) = frame.strip_prefix("fk1:git-publication/") {
        if suffix.is_empty() || suffix.contains('/') {
            return Err(Error::Invalid("git publication checkpoint frame"));
        }
        crate::publication::validate_dispatch_checkpoint(bytes)
            .map_err(|_| Error::Invalid("git publication checkpoint"))?;
        return Ok(true);
    }
    if let Some(suffix) = frame.strip_prefix("fk1:git-merge-claim/v1/") {
        if suffix.is_empty() || suffix.contains('/') {
            return Err(Error::Invalid("git merge claim checkpoint frame"));
        }
        if !crate::publication::valid_merge_claim(bytes) {
            return Err(Error::Invalid("git merge claim checkpoint"));
        }
        return Ok(true);
    }
    if let Some(suffix) = frame.strip_prefix("fk1:~wake/") {
        if suffix.is_empty() || suffix.contains('/') {
            return Err(Error::Invalid("local subrun wake checkpoint frame"));
        }
        crate::subrun::local::validate_wake_checkpoint(bytes)
            .map_err(|_| Error::Invalid("local subrun wake checkpoint"))?;
        return Ok(true);
    }
    if let Some(suffix) = frame.strip_prefix("fk1:~child-park/") {
        let Some((idx_str, edge)) = suffix.split_once('/') else {
            return Err(Error::Invalid("local child park checkpoint frame"));
        };
        if idx_str.is_empty()
            || !idx_str.bytes().all(|b| b.is_ascii_digit())
            || idx_str
                .parse::<usize>()
                .ok()
                .is_none_or(|idx| idx.to_string() != idx_str)
            || !matches!(edge, "out" | "in")
        {
            return Err(Error::Invalid("local child park checkpoint frame"));
        }
        crate::subrun::local::validate_child_park_checkpoint(edge, bytes)
            .map_err(|_| Error::Invalid("local child park checkpoint"))?;
        return Ok(true);
    }
    Ok(false)
}

fn parse_structural_segments<'a>(
    raw: &'a str,
    ir: Option<&Ir>,
    allow_drain_root: bool,
) -> Result<Vec<ParsedSegment<'a>>> {
    let parts: Vec<&'a str> = raw.split('/').collect();
    if parts.is_empty() {
        return Err(Error::Invalid("checkpoint frame"));
    }
    let mut segments = Vec::with_capacity(parts.len());
    for (idx, segment) in parts.iter().enumerate() {
        if segment.is_empty() || segment.contains('#') {
            return Err(Error::Invalid("checkpoint frame"));
        }
        let parsed = if let Some((name, epoch_str)) = segment.split_once('@') {
            if name.is_empty()
                || epoch_str.is_empty()
                || epoch_str.contains('@')
                || matches!(name, "$hook" | "$exit" | "$outputs" | "$drain")
                || !epoch_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(Error::Invalid("checkpoint frame"));
            }
            let epoch = epoch_str
                .parse::<u64>()
                .map_err(|_| Error::Invalid("checkpoint frame"))?;
            if epoch.to_string() != epoch_str || (idx + 1 >= parts.len() && ir.is_none()) {
                return Err(Error::Invalid("checkpoint frame"));
            }
            ParsedSegment {
                name,
                epoch: Some(epoch),
            }
        } else {
            if matches!(*segment, "$hook" | "$teardown" | "$body") {
                return Err(Error::Invalid("checkpoint frame"));
            }
            ParsedSegment {
                name: segment,
                epoch: None,
            }
        };
        segments.push(parsed);
    }

    if let Some(ir) = ir {
        if allow_drain_root && parts == ["$drain"] {
            return Ok(segments);
        }
        let mut prefix = String::new();
        for (idx, segment) in segments.iter().enumerate() {
            if idx > 0 {
                prefix.push('/');
            }
            prefix.push_str(segment.name);
            let has_children = idx + 1 < segments.len();
            let owner = ir.opcodes.iter().find(|op| op.path == prefix);
            if let Some(epoch) = segment.epoch {
                let Some(owner) = owner else {
                    return Err(Error::Invalid("checkpoint frame"));
                };
                match owner.op.as_str() {
                    "revise" | "for" | "for_each" => {
                        if !has_children
                            || owner.operands["upper_bound"]
                                .as_u64()
                                .is_none_or(|max| epoch >= max)
                        {
                            return Err(Error::Invalid("checkpoint frame"));
                        }
                    }
                    "monitor" => {}
                    _ => return Err(Error::Invalid("checkpoint frame")),
                }
            } else if has_children
                && let Some(owner) = owner
                && matches!(owner.op.as_str(), "revise" | "for" | "for_each")
                && segments[idx + 1].name != "$exhaust"
            {
                return Err(Error::Invalid("checkpoint frame"));
            }
        }
        if !ir.opcodes.iter().any(|op| op.path == prefix) {
            return Err(Error::Invalid("checkpoint frame"));
        }
    }

    Ok(segments)
}

#[allow(clippy::too_many_arguments)]
fn validate_step_hook_binding(
    ir: &Ir,
    base_segs: &[ParsedSegment<'_>],
    base_trigger_raw: &str,
    event: &str,
    hook_segs: &[ParsedSegment<'_>],
    hook_raw: &str,
    require_declaration_only: bool,
    require_filter: bool,
) -> Result<()> {
    let trigger_canonical = canonical_path_through(base_segs, base_segs.len() - 1);
    let Some(trigger_op) = ir.opcodes.iter().find(|op| op.path == trigger_canonical) else {
        return Err(Error::Invalid("step hook checkpoint frame"));
    };
    if !Step::from(trigger_op).is_step() {
        return Err(Error::Invalid("step hook checkpoint frame"));
    }

    let (hook_op, decl_idx) = if require_declaration_only {
        let decl_canonical = canonical_path_through(hook_segs, hook_segs.len() - 1);
        let Some(op) = ir
            .opcodes
            .iter()
            .find(|op| op.path == decl_canonical && op.op == "hook")
        else {
            return Err(Error::Invalid("step hook checkpoint frame"));
        };
        (op, hook_segs.len() - 1)
    } else {
        let mut found = None;
        for idx in 0..hook_segs.len().saturating_sub(1) {
            let prefix = canonical_path_through(hook_segs, idx);
            if let Some(op) = ir
                .opcodes
                .iter()
                .find(|op| op.path == prefix && op.op == "hook")
            {
                found = Some((op, idx));
                break;
            }
        }
        let Some(found) = found else {
            return Err(Error::Invalid("step hook checkpoint frame"));
        };
        found
    };

    if hook_op.operands["event"].as_str() != Some(event) {
        return Err(Error::Invalid("step hook event mismatch"));
    }
    if require_filter && hook_op.operands["filter"].is_null() {
        return Err(Error::Invalid("step hook filter checkpoint frame"));
    }
    let target = base_segs
        .last()
        .map(|seg| seg.name)
        .ok_or(Error::Invalid("step hook checkpoint frame"))?;
    if !hook_op.operands["target"].is_null() && hook_op.operands["target"].as_str() != Some(target)
    {
        return Err(Error::Invalid("step hook target mismatch"));
    }
    let decl_raw: String = hook_raw
        .split('/')
        .take(decl_idx + 1)
        .collect::<Vec<_>>()
        .join("/");
    let registration_frame = FrameKey::new(format!("fk1:{decl_raw}"))?;
    let trigger_frame = FrameKey::new(format!("fk1:{base_trigger_raw}"))?;
    if !step_hook_in_scope(&registration_frame, &trigger_frame) {
        return Err(Error::Invalid("step hook scope mismatch"));
    }
    Ok(())
}

fn validate_non_step_hook_binding(
    ir: &Ir,
    trigger: &str,
    hook_segs: &[ParsedSegment<'_>],
) -> Result<()> {
    let mut found = None;
    for idx in 0..hook_segs.len() {
        let prefix = canonical_path_through(hook_segs, idx);
        if let Some(op) = ir
            .opcodes
            .iter()
            .find(|op| op.path == prefix && op.op == "hook")
        {
            found = Some((op, idx));
            break;
        }
    }
    let Some((hook_op, decl_idx)) = found else {
        return Err(Error::Invalid("checkpoint frame"));
    };
    let event = hook_op.operands["event"].as_str().unwrap_or_default();
    if trigger == "$drain" {
        if event != "on_drain" || decl_idx + 1 >= hook_segs.len() {
            return Err(Error::Invalid("checkpoint frame"));
        }
    } else if event == "on_decision_requested" {
        // Decision request hooks may record both a registration checkpoint at the hook
        // declaration frame and body step checkpoints beneath it.
    } else if matches!(event, "on_exhaust" | "on_timeout") {
        if decl_idx + 1 >= hook_segs.len() {
            return Err(Error::Invalid("checkpoint frame"));
        }
    } else {
        return Err(Error::Invalid("checkpoint frame"));
    }
    Ok(())
}

fn parse_structural_frame<'a>(
    frame: &'a str,
    ir: Option<&Ir>,
) -> Result<ParsedStructuralFrame<'a>> {
    let body = frame
        .strip_prefix("fk1:")
        .ok_or(Error::Invalid("checkpoint frame"))?;
    if body.is_empty() || body == "$hook" || body.starts_with("$hook/") || body.ends_with("/$hook")
    {
        return Err(Error::Invalid("checkpoint frame"));
    }
    if let Some((trigger, hook_body)) = body.split_once("/$hook/") {
        if trigger.is_empty() || hook_body.is_empty() || hook_body.contains("/$hook/") {
            return Err(Error::Invalid("checkpoint frame"));
        }
        if let Some((base_trigger, event)) = split_step_hook_trigger(trigger) {
            let base_segs = parse_structural_segments(base_trigger, ir, false)?;
            let hook_segs = parse_structural_segments(hook_body, ir, false)?;
            if let Some(ir) = ir {
                validate_step_hook_binding(
                    ir,
                    &base_segs,
                    base_trigger,
                    event,
                    &hook_segs,
                    hook_body,
                    false,
                    false,
                )?;
            }
        } else {
            parse_structural_segments(trigger, ir, true)?;
            let hook_segs = parse_structural_segments(hook_body, ir, false)?;
            if let Some(ir) = ir {
                validate_non_step_hook_binding(ir, trigger, &hook_segs)?;
            }
        }
        return Ok(ParsedStructuralFrame::Hook);
    }
    Ok(ParsedStructuralFrame::Path(parse_structural_segments(
        body, ir, false,
    )?))
}

fn format_loop_frame(segments: &[ParsedSegment<'_>], loop_idx: usize) -> String {
    let mut frame = String::from("fk1:");
    for (idx, seg) in segments[..=loop_idx].iter().enumerate() {
        if idx > 0 {
            frame.push('/');
        }
        frame.push_str(seg.name);
        if idx < loop_idx
            && let Some(epoch) = seg.epoch
        {
            frame.push('@');
            frame.push_str(&epoch.to_string());
        }
    }
    frame
}

fn canonical_path_through(segments: &[ParsedSegment<'_>], end_inclusive: usize) -> String {
    let mut path = String::new();
    for (idx, seg) in segments[..=end_inclusive].iter().enumerate() {
        if idx > 0 {
            path.push('/');
        }
        path.push_str(seg.name);
    }
    path
}

fn format_tail_after(segments: &[ParsedSegment<'_>], loop_idx: usize) -> String {
    let mut tail = String::new();
    for (offset, seg) in segments[loop_idx + 1..].iter().enumerate() {
        if offset > 0 {
            tail.push('/');
        }
        tail.push_str(seg.name);
    }
    tail
}

fn resolve_loop_kind(ir: Option<&Ir>, canonical_path: &str) -> Result<Option<LoopKind>> {
    match ir {
        Some(ir) => {
            let Some(op) = ir.opcodes.iter().find(|op| op.path == canonical_path) else {
                return Err(Error::Invalid("checkpoint frame"));
            };
            if op.op == "monitor" {
                Ok(None)
            } else {
                Ok(LoopKind::from_opcode(&op.op))
            }
        }
        None => Ok(Some(LoopKind::Unknown)),
    }
}

/// Inspect durable `revise` / epoch-loop states directly from committed Store checkpoints
/// without replaying the workflow or opening any write transaction.
pub fn inspect_revise_states(
    checkpoints: &[crate::storage::CheckpointRecord],
) -> Result<Vec<ReviseLoopState>> {
    inspect_revise_states_with_ir(checkpoints, None)
}

/// Inspect durable `revise` / `for` / `for_each` loop states from committed Store checkpoints,
/// optionally using the pinned workflow IR to resolve exact loop kinds, validate structural frame
/// placement, and surface completed zero-iteration loops.
pub fn inspect_revise_states_with_ir(
    checkpoints: &[crate::storage::CheckpointRecord],
    ir: Option<&Ir>,
) -> Result<Vec<ReviseLoopState>> {
    struct EpochAcc {
        exit_transition: Option<(String, String, Option<Value>)>,
        early_termination: Option<(String, String, usize)>,
        step_outputs: BTreeMap<String, Value>,
    }

    impl EpochAcc {
        fn new() -> Self {
            Self {
                exit_transition: None,
                early_termination: None,
                step_outputs: BTreeMap::new(),
            }
        }
    }

    struct LoopAcc {
        kind: LoopKind,
        epochs: BTreeMap<u64, EpochAcc>,
    }

    impl LoopAcc {
        fn new(kind: LoopKind) -> Self {
            Self {
                kind,
                epochs: BTreeMap::new(),
            }
        }
    }

    let mut seen_frames: BTreeSet<String> = BTreeSet::new();
    let mut decoded: BTreeMap<String, Control> = BTreeMap::new();
    let mut loops: BTreeMap<String, LoopAcc> = BTreeMap::new();

    for record in checkpoints {
        let frame = record.frame.as_str();
        if !seen_frames.insert(frame.to_owned()) {
            return Err(Error::Invalid("duplicate checkpoint frame"));
        }
        if validate_auxiliary_checkpoint(frame, &record.bytes, ir)? {
            continue;
        }
        let checkpoint = Checkpoint::decode(&record.bytes)?;
        let parsed = parse_structural_frame(frame, ir)?;
        let ParsedStructuralFrame::Path(segments) = parsed else {
            // Structural hook checkpoints are decoded and validated above, but excluded
            // from loop-epoch projection so hook outputs do not pollute loop epochs.
            continue;
        };

        let control = checkpoint.control;
        let epoch_indices: Vec<usize> = segments
            .iter()
            .enumerate()
            .filter_map(|(idx, seg)| seg.epoch.map(|_| idx))
            .collect();

        // Ensure every enclosing loop epoch is visible as entered/in-progress even when
        // only a nested inner loop step has checkpointed so far.
        if epoch_indices.len() > 1 {
            for &outer_idx in &epoch_indices[..epoch_indices.len() - 1] {
                let canonical = canonical_path_through(&segments, outer_idx);
                if let Some(kind) = resolve_loop_kind(ir, &canonical)? {
                    let outer_frame = format_loop_frame(&segments, outer_idx);
                    let outer_epoch = segments[outer_idx].epoch.expect("epoch index");
                    loops
                        .entry(outer_frame)
                        .or_insert_with(|| LoopAcc::new(kind))
                        .epochs
                        .entry(outer_epoch)
                        .or_insert_with(EpochAcc::new);
                }
            }
        }

        if let Some(&inner_idx) = epoch_indices.last() {
            let canonical = canonical_path_through(&segments, inner_idx);
            if let Some(kind) = resolve_loop_kind(ir, &canonical)? {
                let loop_frame = format_loop_frame(&segments, inner_idx);
                let epoch = segments[inner_idx].epoch.expect("epoch index");
                let tail = format_tail_after(&segments, inner_idx);
                let entry = loops
                    .entry(loop_frame)
                    .or_insert_with(|| LoopAcc::new(kind))
                    .epochs
                    .entry(epoch)
                    .or_insert_with(EpochAcc::new);

                if tail == "$exit" {
                    let (outcome, state) = match &control {
                        Control::Continue(val) => {
                            if kind == LoopKind::ForEach {
                                return Err(Error::Invalid("for_each exit checkpoint"));
                            }
                            ("continue".to_owned(), Some(val.clone()))
                        }
                        Control::Break(val) => {
                            if kind == LoopKind::ForEach {
                                return Err(Error::Invalid("for_each exit checkpoint"));
                            }
                            ("break".to_owned(), Some(val.clone()))
                        }
                        Control::Emit(val) => match kind {
                            LoopKind::Revise => {
                                return Err(Error::Invalid("revise exit checkpoint"));
                            }
                            LoopKind::ForFold | LoopKind::Unknown => {
                                ("emit".to_owned(), Some(val.clone()))
                            }
                            LoopKind::ForEach => ("yield".to_owned(), None),
                        },
                        Control::Cancelled(_) => ("cancelled".to_owned(), None),
                        Control::Escalated(_) => ("escalated".to_owned(), None),
                        Control::Next | Control::Bind(_) => {
                            return Err(Error::Invalid("loop exit checkpoint"));
                        }
                    };
                    if let Some((prev_outcome, _, prev_state)) = &entry.exit_transition
                        && (prev_outcome != &outcome || prev_state != &state)
                    {
                        return Err(Error::Invalid("conflicting epoch transition"));
                    }
                    if let Some((early_outcome, _, _)) = &entry.early_termination
                        && early_outcome != &outcome
                    {
                        return Err(Error::Invalid("conflicting epoch transition"));
                    }
                    entry.exit_transition = Some((outcome, frame.to_owned(), state));
                } else {
                    match &control {
                        Control::Bind(val) => {
                            entry.step_outputs.insert(tail, val.clone());
                        }
                        Control::Cancelled(_) | Control::Escalated(_)
                            if !tail.starts_with("$exit/") =>
                        {
                            let outcome = if matches!(&control, Control::Cancelled(_)) {
                                "cancelled".to_owned()
                            } else {
                                "escalated".to_owned()
                            };
                            if let Some((exit_outcome, _, _)) = &entry.exit_transition
                                && exit_outcome != &outcome
                            {
                                return Err(Error::Invalid("conflicting epoch transition"));
                            }
                            let depth = tail.split('/').count();
                            match &entry.early_termination {
                                Some((prev_outcome, _, _)) if prev_outcome != &outcome => {
                                    return Err(Error::Invalid("conflicting epoch transition"));
                                }
                                Some((_, _, prev_depth)) if *prev_depth <= depth => {}
                                _ => {
                                    entry.early_termination =
                                        Some((outcome, frame.to_owned(), depth));
                                }
                            }
                        }
                        Control::Continue(_)
                        | Control::Break(_)
                        | Control::Emit(_)
                        | Control::Cancelled(_)
                        | Control::Escalated(_)
                        | Control::Next => {}
                    }
                }
            }
        }

        // Recognize completed zero-iteration loops from the pinned workflow IR even when
        // no `@epoch` child checkpoints were produced.
        if let Some(ir) = ir {
            let full_canonical = canonical_path_through(&segments, segments.len() - 1);
            if let Some(op) = ir.opcodes.iter().find(|op| op.path == full_canonical)
                && let Some(kind) = LoopKind::from_opcode(&op.op)
            {
                loops
                    .entry(frame.to_owned())
                    .or_insert_with(|| LoopAcc::new(kind));
            }
        }

        decoded.insert(frame.to_owned(), control);
    }

    let mut out = Vec::with_capacity(loops.len());
    for (loop_frame, loop_acc) in loops {
        let mut epochs = Vec::with_capacity(loop_acc.epochs.len());
        for (epoch, acc) in loop_acc.epochs {
            let (outcome, transition_frame, state) =
                if let Some((outcome, transition_frame, state)) = acc.exit_transition {
                    (outcome, Some(transition_frame), state)
                } else if let Some((outcome, transition_frame, _)) = acc.early_termination {
                    (outcome, Some(transition_frame), None)
                } else {
                    ("in_progress".to_owned(), None, None)
                };
            epochs.push(ReviseEpochState {
                epoch,
                outcome,
                transition_frame,
                state,
                step_outputs: acc.step_outputs,
            });
        }
        let is_committed = |e: &ReviseEpochState| {
            matches!(e.outcome.as_str(), "continue" | "break" | "emit" | "yield")
        };
        let committed_epochs = epochs.iter().filter(|e| is_committed(e)).count();
        let last_epoch = epochs
            .iter()
            .rev()
            .find(|e| is_committed(e))
            .map(|e| e.epoch);
        let (completed, final_value) = match decoded.get(&loop_frame) {
            Some(Control::Bind(val)) => (true, Some(val.clone())),
            Some(Control::Cancelled(_) | Control::Escalated(_)) => (true, None),
            None => (false, None),
            Some(_) => return Err(Error::Invalid("loop completion checkpoint")),
        };
        let last_committed_state = if loop_acc.kind.is_accumulator_loop() {
            epochs
                .iter()
                .rev()
                .find_map(|e| e.state.clone())
                .or_else(|| final_value.clone())
        } else {
            None
        };
        out.push(ReviseLoopState {
            loop_frame,
            committed_epochs,
            last_epoch,
            completed,
            last_committed_state,
            final_value,
            epochs,
        });
    }
    Ok(out)
}

#[derive(Default)]
struct BarrierReads {
    kv: BarrierMemoryTargets,
    event: BarrierMemoryTargets,
    snapshot: BarrierMemoryTargets,
}

impl BarrierReads {
    fn extend(&mut self, other: Self) {
        self.kv.extend(other.kv);
        self.event.extend(other.event);
        self.snapshot.extend(other.snapshot);
    }
}

#[derive(Default)]
struct LiveBarrierWrites {
    kv_dirty: Mutex<BarrierMemoryTargets>,
    event_dirty: Mutex<BarrierMemoryTargets>,
}

impl LiveBarrierWrites {
    fn record_kv(&self, scope: &crate::storage::MemoryScopeKey, memory_name: &str) {
        self.kv_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((scope.clone(), memory_name.to_owned()));
    }

    fn record_event(&self, scope: &crate::storage::MemoryScopeKey, memory_name: &str) {
        self.event_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((scope.clone(), memory_name.to_owned()));
    }

    fn has_kv(&self, scope: &crate::storage::MemoryScopeKey, memory_name: &str) -> bool {
        self.kv_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(s, name)| s == scope && name == memory_name)
    }

    fn has_event(&self, scope: &crate::storage::MemoryScopeKey, memory_name: &str) -> bool {
        self.event_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(s, name)| s == scope && name == memory_name)
    }

    fn has_any(&self, scope_key: &str, memory_name: &str) -> bool {
        self.kv_dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(s, name)| s.as_str() == scope_key && name == memory_name)
            || self
                .event_dirty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(s, name)| s.as_str() == scope_key && name == memory_name)
    }
}

struct BarrierScope {
    epoch: u64,
    next_seq: u64,
    outbox: BarrierOutbox,
    hook_failed: Option<bool>,
    reads: BarrierReads,
}

impl BarrierScope {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            next_seq: 0,
            outbox: BarrierOutbox::default(),
            hook_failed: None,
            reads: BarrierReads::default(),
        }
    }

    fn new_nested(parent: &Self) -> Self {
        Self {
            epoch: parent.epoch,
            next_seq: parent.next_seq,
            outbox: BarrierOutbox::default(),
            hook_failed: None,
            reads: BarrierReads::default(),
        }
    }

    fn next_local_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Restores or promotes deferred writes verbatim without mutating their
    /// original `local_seq` or `join_barrier_epoch`, preserving `EntryHandle`
    /// identity across checkpoint replay and nested barrier promotion.
    fn restore_outbox(&mut self, outbox: BarrierOutbox) {
        for put in outbox.kv_puts {
            self.next_seq = self.next_seq.max(put.local_seq.saturating_add(1));
            self.outbox.kv_puts.push(put);
        }
        for append in outbox.event_appends {
            self.next_seq = self.next_seq.max(append.local_seq.saturating_add(1));
            self.outbox.event_appends.push(append);
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Obligation {
    path: String,
    name: String,
    on_mode: String,
    frame: FrameKey,
    captured: State,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DrainHook {
    path: String,
    captured: State,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cleanup {
    path: String,
    captured: State,
}

struct SharedStore<'store> {
    inner: Mutex<&'store mut Store>,
}

impl<'store> SharedStore<'store> {
    fn new(store: &'store mut Store) -> Self {
        Self {
            inner: Mutex::new(store),
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Store) -> T) -> T {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

type BarrierMemoryTargets = BTreeSet<(crate::storage::MemoryScopeKey, String)>;

#[derive(Clone)]
struct SavedBodyFailure {
    frame: FrameKey,
    message: String,
    registrations: Option<Vec<u8>>,
}

impl SavedBodyFailure {
    fn decode(bytes: &[u8]) -> Result<Self> {
        if let Ok((frame, message)) = serde_json::from_slice::<(FrameKey, String)>(bytes) {
            return Ok(Self {
                frame,
                message,
                registrations: None,
            });
        }
        let (frame, message, registrations) =
            serde_json::from_slice::<(FrameKey, String, Option<Vec<u8>>)>(bytes)?;
        Ok(Self {
            frame,
            message,
            registrations,
        })
    }

    fn encode(&self) -> Result<Vec<u8>> {
        if let Some(registrations) = &self.registrations {
            Ok(serde_json::to_vec(&(
                &self.frame,
                &self.message,
                Some(registrations),
            ))?)
        } else {
            Ok(serde_json::to_vec(&(&self.frame, &self.message))?)
        }
    }
}

struct Journal<'a, 'store, 'host> {
    store: &'a SharedStore<'store>,
    run_id: &'a str,
    admission: Option<&'a approval::Admission<'a>>,
    execution: Option<&'host execution::Execution<'host>>,
    cleanups: Vec<Cleanup>,
    obligations: Vec<Obligation>,
    decision_hooks: Vec<(String, State)>,
    event_hooks: Vec<(String, String, State)>,
    // Like obligations, terminal drain hooks outlive the block that registered them.
    drain_hooks: Vec<DrainHook>,
    barriers: Vec<BarrierScope>,
    // Enclosing barrier deferred writes visible to nested concurrent lanes for read-after-write checks.
    inherited_kv_dirty: BarrierMemoryTargets,
    inherited_event_dirty: BarrierMemoryTargets,
    // Live deferred-write trackers shared across sibling lanes of active concurrent barriers.
    live_barrier_writes: Vec<Arc<LiveBarrierWrites>>,
    pending_barrier_commit: Option<crate::storage::BarrierOutbox>,
    // Batch-scoped cancellation token for concurrent parallel / for_each siblings.
    // Never mutates the parent run's global host cancellation flag.
    pub(super) parent_batch_cancel: Option<Arc<AtomicBool>>,
    pub(super) batch_cancel: Option<Arc<AtomicBool>>,
    pub(super) batch_cancel_triggered: bool,
    pub(super) parent_batch_cancel_triggered: bool,
    pub(super) uncertain_remote_mutation: bool,
    in_teardown: bool,
    body_failure: Option<SavedBodyFailure>,
    saved_body_failure: Option<&'a SavedBodyFailure>,
}

impl Journal<'_, '_, '_> {
    fn parallel_arm_hook_failed(&mut self) -> Option<&mut bool> {
        self.barriers
            .iter_mut()
            .rev()
            .find_map(|barrier| barrier.hook_failed.as_mut())
    }

    fn replay_body_failure(&self, frame: &FrameKey) -> Result<()> {
        if !self.in_teardown
            && let Some(saved) = self.saved_body_failure
            && &saved.frame == frame
        {
            return Err(Error::TeardownFailure {
                frame: frame.clone(),
                message: saved.message.clone(),
            });
        }
        Ok(())
    }

    fn record_body_failure<T>(&mut self, frame: FrameKey, result: &Result<T>) {
        self.record_body_failure_with_registrations(frame, result, None);
    }

    fn record_body_failure_with_registrations<T>(
        &mut self,
        frame: FrameKey,
        result: &Result<T>,
        registrations: Option<Vec<u8>>,
    ) {
        if !self.in_teardown
            && self.body_failure.is_none()
            && let Err(error) = result
            && !error.stops_teardown()
        {
            self.body_failure = Some(SavedBodyFailure {
                frame,
                message: error.to_string(),
                registrations,
            });
        }
    }

    fn registration_counts(&self) -> (usize, usize, usize) {
        (
            self.obligations.len(),
            self.drain_hooks.len(),
            self.cleanups.len(),
        )
    }

    fn outbox_counts(&self) -> Option<(usize, usize)> {
        let outbox = &self.barriers.last()?.outbox;
        Some((outbox.kv_puts.len(), outbox.event_appends.len()))
    }

    /// The memory writes deferred to the enclosing barrier since `start`.
    fn deferred_writes(
        &self,
        start: Option<(usize, usize)>,
    ) -> Option<crate::storage::BarrierOutbox> {
        let ((kv_puts, event_appends), barrier) = (start?, self.barriers.last()?);
        let kv_puts = barrier.outbox.kv_puts[kv_puts..].to_vec();
        let event_appends = barrier.outbox.event_appends[event_appends..].to_vec();
        (!kv_puts.is_empty() || !event_appends.is_empty()).then_some(
            crate::storage::BarrierOutbox {
                kv_puts,
                event_appends,
            },
        )
    }

    /// The registrations made since `start`, as a checkpoint without a result.
    fn registrations(
        &self,
        (obligations, drain_hooks, cleanups): (usize, usize, usize),
    ) -> Checkpoint {
        let cleanups = &self.cleanups[cleanups..];
        Checkpoint {
            schema: if cleanups.is_empty() {
                CHECKPOINT_SCHEMA
            } else {
                CHECKPOINT_SCHEMA_WITH_CLEANUPS
            }
            .into(),
            control: Control::Next,
            deferred_writes: None,
            obligations: self.obligations[obligations..].to_vec(),
            drain_hooks: self.drain_hooks[drain_hooks..].to_vec(),
            exit_bench_roots: BTreeMap::new(),
            cleanups: cleanups.to_vec(),
        }
    }

    fn checkpoint_registrations(&self, start: (usize, usize, usize)) -> Result<Option<Vec<u8>>> {
        if self.registration_counts() == start {
            return Ok(None);
        }
        Ok(Some(serde_json::to_vec(&self.registrations(start))?))
    }

    fn restore_registrations(&mut self, bytes: &[u8]) -> Result<()> {
        let checkpoint = Checkpoint::decode(bytes)?;
        self.obligations.extend(checkpoint.obligations);
        self.drain_hooks.extend(checkpoint.drain_hooks);
        self.cleanups.extend(checkpoint.cleanups);
        Ok(())
    }
}

impl<'a, 'store, 'host> Journal<'a, 'store, 'host> {
    fn new_root(
        store: &'a SharedStore<'store>,
        run_id: &'a str,
        admission: Option<&'a approval::Admission<'a>>,
        execution: Option<&'host execution::Execution<'host>>,
        saved_body_failure: Option<&'a SavedBodyFailure>,
    ) -> Self {
        Self {
            store,
            run_id,
            admission,
            execution,
            cleanups: Vec::new(),
            obligations: Vec::new(),
            decision_hooks: Vec::new(),
            event_hooks: Vec::new(),
            drain_hooks: Vec::new(),
            barriers: Vec::new(),
            inherited_kv_dirty: BTreeSet::new(),
            inherited_event_dirty: BTreeSet::new(),
            live_barrier_writes: Vec::new(),
            pending_barrier_commit: None,
            parent_batch_cancel: None,
            batch_cancel: None,
            batch_cancel_triggered: false,
            parent_batch_cancel_triggered: false,
            uncertain_remote_mutation: false,
            in_teardown: false,
            body_failure: None,
            saved_body_failure,
        }
    }

    pub(super) fn has_deferred_kv_write(
        &self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) -> bool {
        self.inherited_kv_dirty
            .iter()
            .any(|(s, name)| s == scope && name == memory_name)
            || self.barriers.iter().any(|barrier| {
                barrier
                    .outbox
                    .kv_puts
                    .iter()
                    .any(|put| &put.scope == scope && put.memory_name == memory_name)
            })
            || self
                .live_barrier_writes
                .iter()
                .any(|live| live.has_kv(scope, memory_name))
    }

    pub(super) fn has_deferred_event_write(
        &self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) -> bool {
        self.inherited_event_dirty
            .iter()
            .any(|(s, name)| s == scope && name == memory_name)
            || self.barriers.iter().any(|barrier| {
                barrier
                    .outbox
                    .event_appends
                    .iter()
                    .any(|ev| &ev.scope == scope && ev.memory_name == memory_name)
            })
            || self
                .live_barrier_writes
                .iter()
                .any(|live| live.has_event(scope, memory_name))
    }

    pub(super) fn has_deferred_memory_write(&self, scope_key: &str, memory_name: &str) -> bool {
        self.inherited_kv_dirty
            .iter()
            .any(|(s, name)| s.as_str() == scope_key && name == memory_name)
            || self
                .inherited_event_dirty
                .iter()
                .any(|(s, name)| s.as_str() == scope_key && name == memory_name)
            || self.barriers.iter().any(|barrier| {
                barrier
                    .outbox
                    .kv_puts
                    .iter()
                    .any(|put| put.scope.as_str() == scope_key && put.memory_name == memory_name)
                    || barrier
                        .outbox
                        .event_appends
                        .iter()
                        .any(|ev| ev.scope.as_str() == scope_key && ev.memory_name == memory_name)
            })
            || self
                .live_barrier_writes
                .iter()
                .any(|live| live.has_any(scope_key, memory_name))
    }

    pub(super) fn record_live_kv_write(
        &self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) {
        for live in &self.live_barrier_writes {
            live.record_kv(scope, memory_name);
        }
    }

    pub(super) fn record_live_event_write(
        &self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) {
        for live in &self.live_barrier_writes {
            live.record_event(scope, memory_name);
        }
    }

    fn record_live_outbox(&self, outbox: &BarrierOutbox) {
        if self.live_barrier_writes.is_empty() {
            return;
        }
        for put in &outbox.kv_puts {
            self.record_live_kv_write(&put.scope, &put.memory_name);
        }
        for append in &outbox.event_appends {
            self.record_live_event_write(&append.scope, &append.memory_name);
        }
    }

    pub(super) fn record_barrier_kv_read(
        &mut self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) {
        if let Some(barrier) = self.barriers.last_mut() {
            barrier
                .reads
                .kv
                .insert((scope.clone(), memory_name.to_owned()));
        }
    }

    pub(super) fn record_barrier_event_read(
        &mut self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) {
        if let Some(barrier) = self.barriers.last_mut() {
            barrier
                .reads
                .event
                .insert((scope.clone(), memory_name.to_owned()));
        }
    }

    pub(super) fn record_barrier_snapshot_read(
        &mut self,
        scope: &crate::storage::MemoryScopeKey,
        memory_name: &str,
    ) {
        if let Some(barrier) = self.barriers.last_mut() {
            barrier
                .reads
                .snapshot
                .insert((scope.clone(), memory_name.to_owned()));
        }
    }

    fn snapshot_dirty_sets(&self) -> (BarrierMemoryTargets, BarrierMemoryTargets) {
        let mut kv = self.inherited_kv_dirty.clone();
        let mut ev = self.inherited_event_dirty.clone();
        for barrier in &self.barriers {
            for put in &barrier.outbox.kv_puts {
                kv.insert((put.scope.clone(), put.memory_name.clone()));
            }
            for append in &barrier.outbox.event_appends {
                ev.insert((append.scope.clone(), append.memory_name.clone()));
            }
        }
        (kv, ev)
    }

    fn host_cancelled(&self) -> bool {
        self.execution
            .is_some_and(|exec| exec.host.cancellation().load(Ordering::Acquire))
    }

    pub(super) fn call_cancellation(&self) -> Option<&AtomicBool> {
        self.batch_cancel
            .as_deref()
            .or_else(|| self.execution.map(|exec| exec.host.cancellation()))
    }

    pub(super) fn parent_batch_cancelled(&self) -> bool {
        self.parent_batch_cancel
            .as_deref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    fn batch_cancelled(&self) -> bool {
        self.batch_cancel
            .as_deref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    fn is_cancelled(&self) -> bool {
        self.host_cancelled() || self.batch_cancelled()
    }

    fn run_deadline_expired(&self) -> bool {
        self.execution.is_some_and(|exec| {
            matches!(
                self.store.with(|store| exec.time(store)),
                Err(Error::Deadline)
            )
        })
    }

    fn note_batch_cancel_if_applicable(&mut self) {
        if self.batch_cancelled() && !self.host_cancelled() && !self.run_deadline_expired() {
            if self.parent_batch_cancelled() {
                self.parent_batch_cancel_triggered = true;
            } else {
                self.batch_cancel_triggered = true;
            }
        }
    }

    fn has_local_subruns(&self) -> bool {
        self.execution.is_some_and(|exec| exec.subruns.is_some())
    }

    fn active_hook_paths(&self) -> Vec<&str> {
        let mut paths = Vec::with_capacity(self.decision_hooks.len() + self.event_hooks.len());
        for (path, _) in &self.decision_hooks {
            paths.push(path.as_str());
        }
        for (path, _, _) in &self.event_hooks {
            paths.push(path.as_str());
        }
        paths
    }
}

struct LaneShared<'a, 'store, 'host> {
    store: &'a SharedStore<'store>,
    run_id: &'a str,
    admission: Option<&'a approval::Admission<'a>>,
    execution: Option<&'host execution::Execution<'host>>,
    decision_hooks: &'a [(String, State)],
    event_hooks: &'a [(String, String, State)],
    inherited_kv_dirty: BarrierMemoryTargets,
    inherited_event_dirty: BarrierMemoryTargets,
    live_barrier_writes: Vec<Arc<LiveBarrierWrites>>,
    parent_batch_cancel: Option<Arc<AtomicBool>>,
    batch_cancel: Arc<AtomicBool>,
    barrier_epoch: u64,
    in_teardown: bool,
    saved_body_failure: Option<&'a SavedBodyFailure>,
}

impl<'a, 'store, 'host> LaneShared<'a, 'store, 'host> {
    fn from_journal(parent: &'a Journal<'a, 'store, 'host>, barrier_epoch: u64) -> Self {
        let (inherited_kv_dirty, inherited_event_dirty) = parent.snapshot_dirty_sets();
        let mut live_barrier_writes = parent.live_barrier_writes.clone();
        live_barrier_writes.push(Arc::new(LiveBarrierWrites::default()));
        let batch_cancel = Arc::new(AtomicBool::new(parent.is_cancelled()));
        Self {
            store: parent.store,
            run_id: parent.run_id,
            admission: parent.admission,
            execution: parent.execution,
            decision_hooks: &parent.decision_hooks,
            event_hooks: &parent.event_hooks,
            inherited_kv_dirty,
            inherited_event_dirty,
            live_barrier_writes,
            parent_batch_cancel: parent.batch_cancel.clone(),
            batch_cancel,
            barrier_epoch,
            in_teardown: parent.in_teardown,
            saved_body_failure: parent.saved_body_failure,
        }
    }

    fn make_lane_journal(&self, is_parallel: bool) -> Journal<'_, 'store, 'host> {
        let mut scope = BarrierScope::new(self.barrier_epoch);
        if is_parallel {
            scope.hook_failed = Some(false);
        }
        Journal {
            store: self.store,
            run_id: self.run_id,
            admission: self.admission,
            execution: self.execution,
            cleanups: Vec::new(),
            obligations: Vec::new(),
            decision_hooks: self.decision_hooks.to_vec(),
            event_hooks: self.event_hooks.to_vec(),
            drain_hooks: Vec::new(),
            barriers: vec![scope],
            inherited_kv_dirty: self.inherited_kv_dirty.clone(),
            inherited_event_dirty: self.inherited_event_dirty.clone(),
            live_barrier_writes: self.live_barrier_writes.clone(),
            pending_barrier_commit: None,
            parent_batch_cancel: self.parent_batch_cancel.clone(),
            batch_cancel: Some(Arc::clone(&self.batch_cancel)),
            batch_cancel_triggered: false,
            parent_batch_cancel_triggered: false,
            uncertain_remote_mutation: false,
            in_teardown: self.in_teardown,
            body_failure: None,
            saved_body_failure: self.saved_body_failure,
        }
    }

    fn host_cancelled(&self) -> bool {
        self.execution
            .is_some_and(|exec| exec.host.cancellation().load(Ordering::Acquire))
    }

    fn parent_cancelled(&self) -> bool {
        self.host_cancelled()
            || self
                .parent_batch_cancel
                .as_deref()
                .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    fn cancel_batch(&self) {
        self.batch_cancel.store(true, Ordering::Release);
    }

    fn run_deadline_expired(&self) -> bool {
        self.execution.is_some_and(|exec| {
            matches!(
                self.store.with(|store| exec.time(store)),
                Err(Error::Deadline)
            )
        })
    }
}

struct WorkerExitGuard<'a> {
    remaining: &'a AtomicUsize,
    done: &'a (Mutex<bool>, Condvar),
}

impl Drop for WorkerExitGuard<'_> {
    fn drop(&mut self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let (lock, cvar) = self.done;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cvar.notify_all();
        }
    }
}

fn ir_path_from_frame_key(frame: &str) -> String {
    let tail = frame
        .rsplit_once("/$hook/")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| frame.strip_prefix("fk1:").unwrap_or(frame));
    tail.split('/')
        .map(|seg| seg.split_once('@').map_or(seg, |(base, _)| base))
        .collect::<Vec<_>>()
        .join("/")
}

fn lookup_checkpointed_memory(
    call_frame: &str,
    memory_path: &str,
    state: &State,
    memory_checkpoints: &BTreeMap<String, Vec<(String, Value)>>,
) -> Result<(crate::storage::MemoryScopeKey, String)> {
    let binding = memory_checkpoints
        .get(memory_path)
        .and_then(|entries| {
            entries
                .iter()
                .filter_map(|(mem_frame, val)| {
                    let prefix = mem_frame.rsplit_once('/').map_or("fk1:", |(dir, _)| dir);
                    let matches = prefix == "fk1:"
                        || call_frame
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('@'));
                    matches.then_some((prefix.len(), val))
                })
                .max_by_key(|(len, _)| *len)
                .map(|(_, val)| val)
        })
        .or_else(|| state.values.get(memory_path))
        .ok_or_else(|| Error::Reference(memory_path.into()))?;
    let name = string(&binding["name"])?.to_owned();
    let scope = crate::storage::MemoryScopeKey::parse(string(&binding["scope_key"])?)?;
    Ok((scope, name))
}

fn record_step_memory_reads(
    call_frame: &str,
    step: Step<'_>,
    state: &State,
    memory_checkpoints: &BTreeMap<String, Vec<(String, Value)>>,
    journal: &mut Journal<'_, '_, '_>,
) -> Result<()> {
    if step.opcode != "call" {
        return Ok(());
    }
    let operation = string(&step.operands["operation"])?;
    match operation {
        "@std/memory@1.kv.get@1" => {
            let memory_path = string(&step.operands["memory"])?;
            let (scope, name) =
                lookup_checkpointed_memory(call_frame, memory_path, state, memory_checkpoints)?;
            if journal.has_deferred_kv_write(&scope, &name) {
                return Err(Error::Invalid(
                    "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                ));
            }
            journal.record_barrier_kv_read(&scope, &name);
        }
        "@std/memory@1.event_log.recent@1" => {
            let memory_path = string(&step.operands["memory"])?;
            let (scope, name) =
                lookup_checkpointed_memory(call_frame, memory_path, state, memory_checkpoints)?;
            if journal.has_deferred_event_write(&scope, &name) {
                return Err(Error::Invalid(
                    "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                ));
            }
            journal.record_barrier_event_read(&scope, &name);
        }
        op if op.starts_with("@std/memory@1.") => {}
        _ => {
            if let Some(raw) = step.operands.get("memory").filter(|v| !v.is_null()) {
                for entry in array(raw)? {
                    let path = string(&entry["path"])?;
                    let (scope, name) =
                        lookup_checkpointed_memory(call_frame, path, state, memory_checkpoints)?;
                    if journal.has_deferred_memory_write(scope.as_str(), &name) {
                        return Err(Error::Invalid(
                            "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
                        ));
                    }
                    journal.record_barrier_snapshot_read(&scope, &name);
                }
            }
        }
    }
    Ok(())
}

fn restore_checkpointed_barrier_reads(
    ops: &[Step<'_>],
    step: Step<'_>,
    state: &State,
    key: &FrameKey,
    journal: &mut Journal<'_, '_, '_>,
) -> Result<()> {
    if step.opcode == "call" {
        return record_step_memory_reads(key.as_str(), step, state, &BTreeMap::new(), journal);
    }
    if !matches!(
        step.opcode,
        "subflow" | "branch" | "match" | "parallel" | "for" | "for_each" | "revise"
    ) {
        return Ok(());
    }
    let checkpoints = journal
        .store
        .with(|store| store.list_checkpoints(journal.run_id))?;
    let slash_prefix = format!("{}/", key.as_str());
    let at_prefix = format!("{}@", key.as_str());
    let descendants: Vec<(FrameKey, Vec<u8>)> = checkpoints
        .into_iter()
        .filter(|(frame, _)| {
            let s = frame.as_str();
            s.starts_with(&slash_prefix) || s.starts_with(&at_prefix)
        })
        .collect();
    if descendants.is_empty() {
        return Ok(());
    }
    let mut memory_checkpoints: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for (frame, bytes) in &descendants {
        let ir_path = ir_path_from_frame_key(frame.as_str());
        if let Some(op) = ops
            .iter()
            .copied()
            .find(|op| op.path == ir_path && op.opcode == "memory")
        {
            let cp = Checkpoint::decode(bytes)?;
            if let Control::Bind(val) = cp.control {
                memory_checkpoints
                    .entry(op.path.to_owned())
                    .or_default()
                    .push((frame.as_str().to_owned(), val));
            }
        }
    }
    for (frame, _) in &descendants {
        let ir_path = ir_path_from_frame_key(frame.as_str());
        if let Some(op) = ops
            .iter()
            .copied()
            .find(|op| op.path == ir_path && op.opcode == "call")
        {
            record_step_memory_reads(frame.as_str(), op, state, &memory_checkpoints, journal)?;
        }
    }
    Ok(())
}

fn check_cross_lane_barrier_conflicts(lanes: &[(&BarrierReads, &BarrierOutbox)]) -> Result<()> {
    let mut kv_writers: BTreeMap<(crate::storage::MemoryScopeKey, String), usize> = BTreeMap::new();
    let mut ev_writers: BTreeMap<(crate::storage::MemoryScopeKey, String), usize> = BTreeMap::new();
    let mut lane_kv_sets: Vec<BarrierMemoryTargets> = Vec::with_capacity(lanes.len());
    let mut lane_ev_sets: Vec<BarrierMemoryTargets> = Vec::with_capacity(lanes.len());

    for (_, outbox) in lanes {
        let mut kv_set = BarrierMemoryTargets::new();
        for put in &outbox.kv_puts {
            kv_set.insert((put.scope.clone(), put.memory_name.clone()));
        }
        for key in &kv_set {
            *kv_writers.entry(key.clone()).or_insert(0) += 1;
        }
        lane_kv_sets.push(kv_set);

        let mut ev_set = BarrierMemoryTargets::new();
        for append in &outbox.event_appends {
            ev_set.insert((append.scope.clone(), append.memory_name.clone()));
        }
        for key in &ev_set {
            *ev_writers.entry(key.clone()).or_insert(0) += 1;
        }
        lane_ev_sets.push(ev_set);
    }

    for (idx, (reads, _)) in lanes.iter().enumerate() {
        let own_kv = &lane_kv_sets[idx];
        let own_ev = &lane_ev_sets[idx];
        for target in &reads.kv {
            let sibling_writes = kv_writers
                .get(target)
                .copied()
                .unwrap_or(0)
                .saturating_sub(usize::from(own_kv.contains(target)));
            if sibling_writes > 0 {
                return Err(Error::Invalid(
                    "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                ));
            }
        }
        for target in &reads.event {
            let sibling_writes = ev_writers
                .get(target)
                .copied()
                .unwrap_or(0)
                .saturating_sub(usize::from(own_ev.contains(target)));
            if sibling_writes > 0 {
                return Err(Error::Invalid(
                    "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                ));
            }
        }
        for target in &reads.snapshot {
            let sibling_kv = kv_writers
                .get(target)
                .copied()
                .unwrap_or(0)
                .saturating_sub(usize::from(own_kv.contains(target)));
            let sibling_ev = ev_writers
                .get(target)
                .copied()
                .unwrap_or(0)
                .saturating_sub(usize::from(own_ev.contains(target)));
            if sibling_kv > 0 || sibling_ev > 0 {
                return Err(Error::Invalid(
                    "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
                ));
            }
        }
    }
    Ok(())
}

fn subtree_contains_subrun(ops: &[Step<'_>], roots: &[&str]) -> bool {
    let mut pending: Vec<&str> = roots.to_vec();
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    while let Some(root) = pending.pop() {
        if !visited.insert(root) {
            continue;
        }
        let prefix = format!("{root}/");
        for op in ops {
            if op.path != root && !op.path.starts_with(&prefix) {
                continue;
            }
            if op.opcode == "call"
                && op.operands["operation"].as_str() == Some(crate::subrun::SUBRUN_OP_ID)
            {
                return true;
            }
            if matches!(op.opcode, "branch" | "match")
                && let Some(arms) = op.operands["arms"].as_array()
            {
                for arm in arms {
                    if let Some(body) = arm["body"].as_str()
                        && !visited.contains(body)
                    {
                        pending.push(body);
                    }
                }
            } else if op.opcode == "parallel"
                && let Some(arms) = op.operands["arms"].as_array()
            {
                for arm in arms {
                    if let Some(arm_path) = arm["path"].as_str()
                        && !visited.contains(arm_path)
                    {
                        pending.push(arm_path);
                    }
                }
            }
        }
    }
    false
}

enum LaneStop {
    Err(Error),
    Exit(Control),
}

fn error_stop_priority(error: &Error) -> u8 {
    match error {
        Error::UnknownOutcome(_) | Error::UncertainDispatch { .. } => 5,
        Error::Store(
            crate::storage::Error::Budget
            | crate::storage::Error::BudgetExceeded
            | crate::storage::Error::PaidKeyDoubleSpend
            | crate::storage::Error::RunFenced
            | crate::storage::Error::JournalFence,
        )
        | Error::Deadline
        | Error::Approval(_)
        | Error::PinMismatch => 4,
        Error::Store(_)
        | Error::Json(_)
        | Error::Subrun(_)
        | Error::SubrunCapacity
        | Error::DecisionRequired(_)
        | Error::ObligationUnsettled(_) => 3,
        Error::Waiting(_) | Error::WaitingMonitor(_) | Error::Suspended(_) => 1,
        error if error.stops_teardown() => 3,
        _ => 2,
    }
}

fn lane_stop_priority(stop: &LaneStop) -> u8 {
    match stop {
        LaneStop::Err(error) => error_stop_priority(error),
        LaneStop::Exit(_) => 2,
    }
}

fn is_run_fatal_stop(stop: &LaneStop) -> bool {
    matches!(
        stop,
        LaneStop::Err(
            Error::Deadline
                | Error::Approval(_)
                | Error::PinMismatch
                | Error::AdapterUnavailable(_)
                | Error::HostUnavailable(_)
                | Error::Store(
                    crate::storage::Error::Budget
                        | crate::storage::Error::BudgetExceeded
                        | crate::storage::Error::PaidKeyDoubleSpend
                        | crate::storage::Error::RunFenced
                        | crate::storage::Error::JournalFence
                )
        )
    )
}

/// Adapter-returned error variants that explicitly report observing
/// `call.cancellation` (never `Error::Deadline`, `Connector::TimedOut`, or
/// free-form `AgentDiagnostic` prose).
pub(super) fn is_adapter_cancel_error(err: &Error) -> bool {
    match err {
        Error::Connector(af_connector::Error::Cancelled)
        | Error::Pool(crate::pool::PoolError::Cancelled { .. }) => true,
        Error::NotDispatched(inner)
        | Error::UncertainDispatch { source: inner, .. }
        | Error::ObservedProviderUsage { source: inner, .. } => is_adapter_cancel_error(inner),
        _ => false,
    }
}

pub(super) fn is_consequential_cancel_error(err: &Error) -> bool {
    match err {
        Error::Deadline => true,
        Error::NotDispatched(inner)
        | Error::UncertainDispatch { source: inner, .. }
        | Error::ObservedProviderUsage { source: inner, .. } => {
            is_consequential_cancel_error(inner)
        }
        _ => is_adapter_cancel_error(err),
    }
}

fn is_consequential_cancel_stop(stop: &LaneStop) -> bool {
    matches!(stop, LaneStop::Err(err) if is_consequential_cancel_error(err))
}

fn should_abort_parallel_queue(stop: &LaneStop, fail_fast: bool) -> bool {
    fail_fast || is_run_fatal_stop(stop)
}

fn pick_higher_priority_stop(best: &mut Option<LaneStop>, candidate: LaneStop) -> bool {
    let replace = best
        .as_ref()
        .is_none_or(|current| lane_stop_priority(&candidate) > lane_stop_priority(current));
    if replace {
        *best = Some(candidate);
    }
    replace
}

type EventHookRegistration = (String, String, State);
type LaneTimeoutHooks = (String, Vec<EventHookRegistration>);

#[derive(Default)]
struct PreflightBarrierPlan {
    reconcile: Vec<crate::storage::EffectRequest>,
    timeout_hooks: Vec<LaneTimeoutHooks>,
}

struct ParallelArmSpec<'a> {
    name: &'a str,
    step: Step<'a>,
    optional: bool,
}

const MAX_PREFLIGHT_SUBFLOW_DEPTH: usize = 64;

#[derive(Default)]
struct PreflightRegistrations {
    cleanups: Vec<Cleanup>,
    obligations: Vec<Obligation>,
    decision_hooks: Vec<(String, State)>,
    event_hooks: Vec<(String, String, State)>,
    drain_hooks: Vec<DrainHook>,
    memory_contracts: Vec<(crate::storage::MemoryScopeKey, String, Vec<u8>)>,
}

impl PreflightRegistrations {
    fn extend(&mut self, other: Self) {
        self.cleanups.extend(other.cleanups);
        self.obligations.extend(other.obligations);
        self.decision_hooks.extend(other.decision_hooks);
        self.event_hooks.extend(other.event_hooks);
        self.drain_hooks.extend(other.drain_hooks);
        self.memory_contracts.extend(other.memory_contracts);
    }
}

enum PreflightBlockExit {
    Emit(Option<Value>),
    Continue(Option<Value>),
    Break,
}

enum PreflightCheckpointHit {
    NotFound,
    Next,
    ExitBlock,
    Terminated,
}

enum PreflightHookOutcome {
    Continue,
    ExitBlock,
    Incomplete,
}

enum PreflightInlineApproval {
    None,
    Approved,
    Pending,
    Exit,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreflightOpcode {
    Policy,
    Limits,
    Memory,
    Outputs,
    Context,
    Monitor,
    Let,
    Require,
    Escalate,
    Decide,
    Call,
    Subflow,
    Branch,
    Match,
    Cleanup,
    Hook,
    Parallel,
    Revise,
    For,
    ForEach,
    Emit,
    Yield,
    Continue,
    Break,
    Abort,
    Grant,
    Obligation,
}

impl PreflightOpcode {
    fn parse(opcode: &str) -> Option<Self> {
        match opcode {
            "policy" => Some(Self::Policy),
            "limits" => Some(Self::Limits),
            "memory" => Some(Self::Memory),
            "outputs" => Some(Self::Outputs),
            "context" => Some(Self::Context),
            "monitor" => Some(Self::Monitor),
            "let" => Some(Self::Let),
            "require" => Some(Self::Require),
            "escalate" => Some(Self::Escalate),
            "decide" => Some(Self::Decide),
            "call" => Some(Self::Call),
            "subflow" => Some(Self::Subflow),
            "branch" => Some(Self::Branch),
            "match" => Some(Self::Match),
            "cleanup" => Some(Self::Cleanup),
            "hook" => Some(Self::Hook),
            "parallel" => Some(Self::Parallel),
            "revise" => Some(Self::Revise),
            "for" => Some(Self::For),
            "for_each" => Some(Self::ForEach),
            "emit" => Some(Self::Emit),
            "yield" => Some(Self::Yield),
            "continue" => Some(Self::Continue),
            "break" => Some(Self::Break),
            "abort" => Some(Self::Abort),
            "grant" => Some(Self::Grant),
            "obligation" => Some(Self::Obligation),
            _ => None,
        }
    }
}

#[derive(Default)]
struct PreflightCollector {
    executed: PreflightRegistrations,
    pending: PreflightRegistrations,
    has_executed_evidence: bool,
    seen_unexecuted_call: bool,
    has_unbound_step: bool,
    terminated: bool,
    unresolved_remote_launch: Option<FrameKey>,
    block_exit: Option<PreflightBlockExit>,
    last_step_value: Option<Value>,
}

impl PreflightCollector {
    fn should_propagate_eval_error(&self, err: &Error) -> bool {
        !self.seen_unexecuted_call
            && (!self.has_unbound_step || !matches!(err, Error::Reference(_)))
    }

    fn promote_pending(&mut self) {
        self.has_executed_evidence = true;
        let pending = std::mem::take(&mut self.pending);
        self.executed.extend(pending);
    }

    fn record_checkpoint(&mut self, cp: &Checkpoint) {
        if !self.seen_unexecuted_call {
            self.promote_pending();
            self.executed.cleanups.extend(cp.cleanups.clone());
            self.executed.obligations.extend(cp.obligations.clone());
            self.executed.drain_hooks.extend(cp.drain_hooks.clone());
        }
    }

    fn merge_child_ok(&mut self, child: Self) {
        if child.has_executed_evidence {
            self.promote_pending();
            self.executed.extend(child.executed);
        }
        self.pending.extend(child.pending);
        self.seen_unexecuted_call |= child.seen_unexecuted_call;
        self.has_unbound_step |= child.has_unbound_step;
        if self.unresolved_remote_launch.is_none() {
            self.unresolved_remote_launch = child.unresolved_remote_launch;
        }
    }

    fn prepend_to_failure(&mut self, failure: &mut PreflightFailure) {
        let mut combined_executed = std::mem::take(&mut self.executed);
        let pending = std::mem::take(&mut self.pending);
        let mut combined_all = PreflightRegistrations::default();
        if failure.has_executed_evidence {
            combined_executed.extend(pending);
            combined_executed.extend(std::mem::take(&mut failure.executed_registrations));
            combined_all.extend(std::mem::take(&mut failure.registrations));
        } else {
            combined_all.extend(pending);
            combined_all.extend(std::mem::take(&mut failure.registrations));
        }
        failure.has_executed_evidence |= self.has_executed_evidence;
        failure.executed_registrations = combined_executed;
        failure.registrations = combined_all;
        if failure.unresolved_remote_launch.is_none() {
            failure.unresolved_remote_launch = self.unresolved_remote_launch.take();
        }
    }
}

struct PreflightFailure {
    frame: FrameKey,
    target: String,
    state: State,
    /// Registrations proven executed in a previous run (carried even if another
    /// earlier lane owns the primary preflight failure).
    executed_registrations: PreflightRegistrations,
    /// Additional registrations preceding the failing call in this lane.
    registrations: PreflightRegistrations,
    has_executed_evidence: bool,
    unresolved_remote_launch: Option<FrameKey>,
    error: Error,
}

impl PreflightFailure {
    fn take_all_registrations(&mut self) -> PreflightRegistrations {
        let mut all = std::mem::take(&mut self.executed_registrations);
        all.extend(std::mem::take(&mut self.registrations));
        all
    }
}

struct ParallelLaneOutcome {
    outcome: std::result::Result<Value, LaneStop>,
    exit_bench_roots: BTreeMap<String, String>,
    cleanups: Vec<Cleanup>,
    obligations: Vec<Obligation>,
    drain_hooks: Vec<DrainHook>,
    body_failure: Option<SavedBodyFailure>,
    from_hook: bool,
    consequential_cancel: bool,
    parent_batch_cancel_triggered: bool,
    uncertain_remote_mutation: bool,
    outbox: BarrierOutbox,
    reads: BarrierReads,
}

struct ForEachLaneOutcome {
    outcome: std::result::Result<Option<Value>, LaneStop>,
    cleanups: Vec<Cleanup>,
    obligations: Vec<Obligation>,
    drain_hooks: Vec<DrainHook>,
    body_failure: Option<SavedBodyFailure>,
    consequential_cancel: bool,
    parent_batch_cancel_triggered: bool,
    uncertain_remote_mutation: bool,
    outbox: BarrierOutbox,
    reads: BarrierReads,
}

#[derive(Clone, Copy)]
pub(crate) struct Step<'a> {
    path: &'a str,
    opcode: &'a str,
    operands: &'a Value,
}

impl<'a> From<&'a afl_ir::Opcode> for Step<'a> {
    fn from(op: &'a afl_ir::Opcode) -> Self {
        Self {
            path: &op.path,
            opcode: &op.op,
            operands: &op.operands,
        }
    }
}

pub(crate) fn check_cleanup_placement(ir: &afl_ir::Ir) -> Result<()> {
    for cleanup in ir.opcodes.iter().filter(|op| op.op == "cleanup") {
        check_cleanup_ancestry(&cleanup.path, ir.opcodes.iter().map(Step::from))
            .map_err(|_| Error::Unavailable(format!("cleanup at {}", cleanup.path)))?;
    }
    Ok(())
}

pub(crate) fn check_supported_budget_threshold(ir: &afl_ir::Ir) -> Result<()> {
    if ir.opcodes.iter().any(|op| {
        (op.op == "hook" && op.operands["event"] == "on_budget_threshold")
            || (op.op == "decide" && op.path.rsplit('/').next() == Some("$budget_pause"))
    }) {
        return Err(Error::Unavailable("on_budget_threshold".into()));
    }
    Ok(())
}

impl Step<'_> {
    pub(crate) fn is_step(&self) -> bool {
        !self
            .path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with('$'))
            && matches!(
                self.opcode,
                "call"
                    | "decide"
                    | "grant"
                    | "parallel"
                    | "branch"
                    | "match"
                    | "revise"
                    | "for"
                    | "for_each"
                    | "subflow"
            )
    }
}

pub(crate) fn is_step_hook_event(event: &str) -> bool {
    matches!(event, "on_step_start" | "on_step_complete" | "on_error")
}

pub(crate) fn read_step_hook_filter(bytes: &[u8]) -> Result<bool> {
    match bytes {
        b"true" => Ok(true),
        b"false" => Ok(false),
        _ => Err(Error::Invalid("step hook filter checkpoint")),
    }
}

fn step_hook_in_scope(registration: &FrameKey, trigger: &FrameKey) -> bool {
    registration
        .as_str()
        .rsplit_once('/')
        .is_none_or(|(scope, _)| {
            trigger
                .as_str()
                .strip_prefix(scope)
                .is_some_and(|tail| tail.starts_with('/'))
        })
}

fn check_cleanup_ancestry<'a>(path: &str, mut ops: impl Iterator<Item = Step<'a>>) -> Result<()> {
    if ops.any(|op| {
        !matches!(op.opcode, "branch" | "match" | "parallel")
            && path
                .strip_prefix(op.path)
                .is_some_and(|tail| tail.starts_with('/'))
    }) {
        return Err(Error::Unavailable("cleanup".into()));
    }
    Ok(())
}

fn check_teardown_registration(ops: &[Step<'_>], path: &str, expected_op: &str) -> Result<()> {
    if !ops
        .iter()
        .any(|op| op.path == path && op.opcode == expected_op)
    {
        return Err(Error::Reference(path.into()));
    }
    Ok(())
}

#[derive(Default)]
struct Reducer<'a> {
    replay: Option<replay::BindingReplay<'a>>,
}

impl Reducer<'_> {
    fn settle_obligation(
        &self,
        ops: &[Step<'_>],
        obligation: Obligation,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        let Obligation {
            path,
            name,
            frame,
            mut captured,
            ..
        } = obligation;
        let entry = journal.as_mut().expect("run journal");
        let run_id = entry.run_id;
        let (settled, saved_checkpoint) = entry.store.with(|store| {
            let settled = store
                .obligation_settled(run_id, &frame)?
                .ok_or(storage::Error::Missing("obligation"))?;
            let saved = store.checkpoint(run_id, &frame)?;
            Ok::<_, Error>((settled, saved))
        })?;
        if let Some(bytes) = saved_checkpoint {
            entry.restore_registrations(&bytes)?;
        } else if !settled {
            let registrations = entry.registration_counts();
            captured.inherit_settlement(state);
            match self.block(ops, &path, &mut captured, journal) {
                Ok(Control::Next) => {}
                Err(error) if error.stops_teardown() => return Err(error),
                _ => return Err(Error::ObligationUnsettled(name)),
            }
            let entry = journal.as_mut().expect("run journal");
            if let Some(bytes) = entry.checkpoint_registrations(registrations)? {
                let run_id = entry.run_id;
                entry
                    .store
                    .with(|store| store.record_checkpoint(run_id, &frame, &bytes))?;
            }
        }
        if !settled {
            let entry = journal.as_mut().expect("run journal");
            let run_id = entry.run_id;
            entry
                .store
                .with(|store| store.mark_obligation_settled(run_id, &frame))?;
        }
        state.settled_obligations.insert(frame);
        Ok(())
    }

    fn cleanup(
        &self,
        ops: &[Step<'_>],
        path: &str,
        captured: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        check_teardown_registration(ops, path, "cleanup")?;
        match self.block(ops, path, captured, journal)? {
            Control::Next => Ok(()),
            _ => Err(Error::Invalid("workflow cleanup exit")),
        }
    }

    fn block(
        &self,
        ops: &[Step<'_>],
        prefix: &str,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let hook_count = journal
            .as_ref()
            .map_or(0, |entry| entry.decision_hooks.len());
        let replay_hook_count = self
            .replay
            .as_ref()
            .map(|replay| replay.hooks.borrow().len());
        let event_hook_count = journal.as_ref().map_or(0, |entry| entry.event_hooks.len());
        let result = self.block_steps(ops, prefix, state, journal);
        if let (Some(replay), Some(count)) = (&self.replay, replay_hook_count) {
            replay.hooks.borrow_mut().truncate(count);
        }
        if let Some(entry) = journal {
            entry.decision_hooks.truncate(hook_count);
            if !prefix.is_empty() {
                entry.event_hooks.truncate(event_hook_count);
            } else {
                entry
                    .event_hooks
                    .retain(|(_, event, _)| !is_step_hook_event(event));
            }
        }
        result
    }

    fn block_steps(
        &self,
        ops: &[Step<'_>],
        prefix: &str,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let nested = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        for step in ops {
            let Some(local) = step.path.strip_prefix(&nested) else {
                continue;
            };
            if local.contains('/') {
                continue;
            }
            if step.opcode == "hook" {
                let event = string(&step.operands["event"])?;
                if state.hook_trigger.is_some() || state.decision_hook.is_some() {
                    continue;
                }
                let step_event = is_step_hook_event(event);
                if let Some(replay) = &self.replay {
                    if matches!(event, "on_decision_requested" | "on_exhaust") || step_event {
                        replay.hooks.borrow_mut().push((
                            step.path.into(),
                            event.into(),
                            state.clone(),
                        ));
                    } else if event == "on_drain" {
                        replay.drain_hooks.borrow_mut().push(DrainHook {
                            path: step.path.into(),
                            captured: state.clone(),
                        });
                    }
                }
                if let Some(journal) = journal.as_mut() {
                    if event == "on_decision_requested" {
                        journal
                            .decision_hooks
                            .push((step.path.into(), state.clone()));
                    } else if event == "on_drain" {
                        journal.drain_hooks.push(DrainHook {
                            path: step.path.into(),
                            captured: state.clone(),
                        });
                    } else if step_event || matches!(event, "on_exhaust" | "on_timeout") {
                        journal.event_hooks.push((
                            step.path.into(),
                            event.to_owned(),
                            state.clone(),
                        ));
                    }
                }
                continue;
            }
            if step.opcode == "obligation" {
                let name = string(&step.operands["name"])?;
                let on_mode = string(&step.operands["on"])?;
                if let Some(journal) = journal.as_mut() {
                    let frame = state.frame(step.path)?;
                    let run_id = journal.run_id;
                    let settled = journal.store.with(|store| {
                        store.register_obligation(run_id, name, &frame, on_mode)?;
                        store.obligation_settled(run_id, &frame)
                    })?;
                    if settled.unwrap_or(false) {
                        state.settled_obligations.insert(frame.clone());
                    }
                    let captured = state.clone();
                    state
                        .obligation_frames
                        .insert(name.to_owned(), frame.clone());
                    journal.obligations.push(Obligation {
                        path: step.path.to_owned(),
                        name: name.to_owned(),
                        on_mode: on_mode.to_owned(),
                        frame,
                        captured,
                    });
                } else if let Some(replay) = &self.replay {
                    let frame = state.frame(step.path)?;
                    let captured = state.clone();
                    state
                        .obligation_frames
                        .insert(name.to_owned(), frame.clone());
                    replay.obligations.borrow_mut().push(Obligation {
                        path: step.path.into(),
                        name: name.into(),
                        on_mode: on_mode.into(),
                        frame,
                        captured,
                    });
                }
                continue;
            }
            if step.opcode == "cleanup" {
                // Binding replay can evaluate IR supplied outside Program compilation.
                if self.replay.is_some() {
                    check_cleanup_ancestry(step.path, ops.iter().copied())?;
                }
                if step.operands["on"] != "always" {
                    return Err(Error::Invalid("workflow cleanup mode"));
                }
                let cleanup = Cleanup {
                    path: step.path.into(),
                    captured: state.clone(),
                };
                if let Some(replay) = &self.replay {
                    replay.cleanups.borrow_mut().push(cleanup);
                } else if let Some(journal) = journal.as_mut() {
                    journal.cleanups.push(cleanup);
                } else {
                    return Err(Error::Unavailable(step.opcode.into()));
                }
                continue;
            }
            state.exit_bench_roots.clear();
            match self.frame(ops, *step, state, journal)? {
                Control::Next => {}
                Control::Bind(value) => {
                    let parent_roots = state.bench_roots.clone();
                    match step.opcode {
                        "call" => {
                            if let Some(op) = step.operands["operation"].as_str() {
                                if op == bench::RUN_SUITE {
                                    let frame = state.frame(step.path)?;
                                    state
                                        .bench_roots
                                        .insert(step.path.into(), frame.as_str().into());
                                } else if (op == bench::RUN_PATCH || op == bench::EVALUATE_DELTA)
                                    && let Some(root) =
                                        bench_root_from_args(&step.operands["args"], &parent_roots)
                                {
                                    state.bench_roots.insert(step.path.into(), root);
                                }
                            }
                        }
                        "let" => {
                            record_expr_bench_roots(
                                step.path,
                                &step.operands["expression"],
                                &parent_roots,
                                &mut state.bench_roots,
                            );
                        }
                        "outputs" => {
                            if let Ok(items) = array(step.operands) {
                                for arg in items {
                                    if let Ok(name) = string(&arg["name"]) {
                                        record_expr_bench_roots(
                                            &format!("{}.{name}", step.path),
                                            &arg["value"]["expression"],
                                            &parent_roots,
                                            &mut state.bench_roots,
                                        );
                                    }
                                }
                            }
                        }
                        "revise" | "for" | "branch" | "match" | "subflow" | "parallel" => {
                            if !state.exit_bench_roots.is_empty() {
                                let exit = std::mem::take(&mut state.exit_bench_roots);
                                rekey_bench_roots(
                                    &exit,
                                    "$exit",
                                    step.path,
                                    &mut state.bench_roots,
                                );
                            }
                        }
                        _ => {}
                    }
                    let step_trust: String = match step.opcode {
                        "decide" => "HumanSigned".into(),
                        "call" => effects::call_result_trust(*step, state)?,
                        "let" | "context" => {
                            if let Some(eff) = step.operands["effective_trust"].as_str() {
                                eff.to_owned()
                            } else if let Some(eff) = value
                                .get("filesystem")
                                .and_then(|f| f.get("effective_trust"))
                                .and_then(Value::as_str)
                            {
                                eff.to_owned()
                            } else if let Some(root) = reference_root(&step.operands["expression"])
                                .and_then(|k| state.value_trust.get(k))
                            {
                                root.clone()
                            } else {
                                "PolicyLiteral".into()
                            }
                        }
                        _ => "TaskOutput".into(),
                    };
                    state.value_trust.insert(step.path.into(), step_trust);
                    state.values.insert(step.path.into(), value);
                    let short = step.path.rsplit('/').next().unwrap_or(step.path);
                    state.settled.insert(short.to_owned());
                }
                terminal => {
                    if matches!(step.opcode, "continue" | "break" | "emit" | "yield") {
                        state.exit_bench_roots.clear();
                        record_expr_bench_roots(
                            "$exit",
                            &step.operands["expression"],
                            &state.bench_roots,
                            &mut state.exit_bench_roots,
                        );
                    }
                    return Ok(terminal);
                }
            }
        }
        Ok(Control::Next)
    }

    fn frame(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let key = state.frame(step.path)?;
        if !step.is_step() || state.hook_trigger.is_some() || state.decision_hook.is_some() {
            return self.checkpointed_frame(ops, step, state, journal, &key, None);
        }

        let target = step.path.rsplit('/').next().unwrap_or(step.path);
        let fire = |event: &str, state: &State, journal: &mut Option<Journal<'_, '_, '_>>| {
            let result = self.fire_step_hooks(ops, event, &key, target, state, journal);
            if event != "on_error"
                && !matches!(&result, Ok(Control::Next))
                && let Some(failed) = journal.as_mut().and_then(Journal::parallel_arm_hook_failed)
            {
                *failed = true;
            }
            result
        };

        let approval = if step.opcode == "call"
            && journal.as_ref().is_some_and(|entry| {
                entry
                    .event_hooks
                    .iter()
                    .any(|(_, event, _)| is_step_hook_event(event))
            })
            && effects::inline_approval(ops, step).is_some()
        {
            let mut nested = state.clone();
            nested.path = step.path.into();
            nested.exit_bench_roots.clear();
            match self.call_state(ops, step, &mut nested, journal) {
                Ok(None) => Some(Ok(nested)),
                Ok(Some(exit)) => Some(Err(exit)),
                Err(error) => Some(Err(cancel_pending_expiry(Err(error))?)),
            }
        } else {
            None
        };
        if matches!(&approval, Some(Err(_))) {
            return self.checkpointed_frame(ops, step, state, journal, &key, approval);
        }
        // Hook bodies replay their own checkpoints even when the step is stored.
        let start = fire("on_step_start", state, journal)?;
        if !matches!(start, Control::Next) {
            return Ok(start);
        }
        let result = self.checkpointed_frame(ops, step, state, journal, &key, approval);
        match &result {
            Ok(Control::Cancelled(_) | Control::Escalated(_)) => {}
            Ok(_) => {
                let complete = fire("on_step_complete", state, journal)?;
                if !matches!(complete, Control::Next) {
                    return Ok(complete);
                }
            }
            Err(error) if !error.stops_teardown() => {
                if let Err(hook_error) = fire("on_error", state, journal)
                    && hook_error.stops_teardown()
                {
                    return Err(hook_error);
                }
            }
            _ => {}
        }
        result
    }

    fn fire_step_hooks(
        &self,
        ops: &[Step<'_>],
        event: &str,
        frame: &FrameKey,
        target: &str,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let Some(entry) = journal
            .as_ref()
            .filter(|entry| entry.event_hooks.iter().any(|(_, kind, _)| kind == event))
        else {
            return Ok(Control::Next);
        };
        let hooks = entry.event_hooks.clone();
        let trigger = FrameKey::new(format!("{}/${event}", frame.as_str()))?;
        for (path, kind, mut captured) in hooks {
            if kind != event {
                continue;
            }
            let registration = captured.frame(&path)?;
            if !step_hook_in_scope(&registration, frame) {
                continue;
            }
            let hook = ops
                .iter()
                .find(|op| op.path == path && op.opcode == "hook")
                .ok_or(Error::Invalid("registered step hook"))?;
            if !hook.operands["target"].is_null() && hook.operands["target"] != target {
                continue;
            }
            let entry = journal.as_mut().expect("step hook journal");
            let run_id = entry.run_id;
            captured.path.clone_from(&path);
            if !hook.operands["filter"].is_null() {
                let declaration = registration
                    .as_str()
                    .strip_prefix("fk1:")
                    .expect("frame key");
                let filter =
                    FrameKey::new(format!("{}/$hook/{declaration}/$filter", trigger.as_str()))?;
                let saved = entry
                    .store
                    .with(|store| store.checkpoint(run_id, &filter))?;
                let matched = if let Some(bytes) = saved {
                    read_step_hook_filter(&bytes)?
                } else {
                    let matched = self.hook_matches(ops, &path, &captured, target)?;
                    let bytes = if matched {
                        b"true".as_slice()
                    } else {
                        b"false".as_slice()
                    };
                    entry
                        .store
                        .with(|store| store.record_checkpoint(run_id, &filter, bytes))?;
                    matched
                };
                if !matched {
                    continue;
                }
            }
            captured.hook_trigger = Some(trigger.clone());
            if event == "on_error" {
                let evidence = captured.frame(&format!("{path}/$error"))?;
                entry
                    .store
                    .with(|store| store.record_checkpoint(run_id, &evidence, b"true"))?;
            }
            captured.inherit_settlement(state);
            match self.block(ops, &path, &mut captured, journal)? {
                Control::Next => {}
                exit @ (Control::Cancelled(_) | Control::Escalated(_)) => return Ok(exit),
                _ => return Err(Error::Invalid("step hook exit")),
            }
        }
        Ok(Control::Next)
    }

    fn checkpointed_frame(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
        key: &FrameKey,
        approval: Option<std::result::Result<State, Control>>,
    ) -> Result<Control> {
        if let Some(replay) = &self.replay
            && let Some(control) = self.replay_frame(replay, ops, step, state, key)?
        {
            return Ok(control);
        }
        if let Some(journal) = journal.as_mut()
            && let Some(bytes) = journal
                .store
                .with(|store| store.checkpoint(journal.run_id, key))?
        {
            let checkpoint = Checkpoint::decode(&bytes)?;
            if let Some(Err(exit)) = approval {
                return Ok(exit);
            }
            if journal.barriers.last().is_some() {
                restore_checkpointed_barrier_reads(ops, step, state, key, journal)?;
            }
            if let Some(outbox) = checkpoint.deferred_writes
                && journal.barriers.last().is_some()
            {
                journal.record_live_outbox(&outbox);
                if let Some(barrier) = journal.barriers.last_mut() {
                    barrier.restore_outbox(outbox);
                }
            }
            journal.obligations.extend(checkpoint.obligations);
            journal.drain_hooks.extend(checkpoint.drain_hooks);
            journal.cleanups.extend(checkpoint.cleanups);
            state.exit_bench_roots = checkpoint.exit_bench_roots;
            return Ok(checkpoint.control);
        }
        if let Some(entry) = journal.as_mut()
            && let Some(exec) = entry.execution.as_ref()
            && exec.subruns.is_some()
        {
            entry
                .store
                .with(|store| exec.with_admission(store, |_, _, _| Ok(())))?;
        }
        let barrier_snapshot = journal.as_ref().and_then(|j| j.barriers.last()).map(|b| {
            (
                b.outbox.kv_puts.len(),
                b.outbox.event_appends.len(),
                b.next_seq,
            )
        });
        let obligation_start = journal.as_ref().map_or(0, |entry| entry.obligations.len());
        let drain_hook_start = journal.as_ref().map_or(0, |entry| entry.drain_hooks.len());
        let cleanup_start = journal.as_ref().map_or(0, |entry| entry.cleanups.len());
        // The checkpoint of another process restores its own registrations and writes.
        let undo_attempt = |entry: &mut Journal<'_, '_, '_>| {
            entry.obligations.truncate(obligation_start);
            entry.drain_hooks.truncate(drain_hook_start);
            entry.cleanups.truncate(cleanup_start);
            if let (Some((kv_before, ev_before, seq_before)), Some(barrier)) =
                (barrier_snapshot, entry.barriers.last_mut())
            {
                barrier.outbox.kv_puts.truncate(kv_before);
                barrier.outbox.event_appends.truncate(ev_before);
                barrier.next_seq = seq_before;
            }
        };
        let mut child = state.clone();
        child.path = step.path.into();
        child.exit_bench_roots.clear();
        let result = match approval.clone() {
            Some(Ok(approved)) => self.effect(ops, step, &child, journal, Some(approved)),
            Some(Err(exit)) => Ok(exit),
            None => self.step(ops, step, &mut child, journal),
        };
        let (control, expiry) = match result {
            Err(Error::Approval(approval::Error::PendingExpiry(decision, now_ms))) => (
                Ok(Control::Cancelled("decide_expired".into())),
                Some((*decision, now_ms)),
            ),
            Err(
                error @ (Error::Waiting(_)
                | Error::DecisionRequired(_)
                | Error::Store(storage::Error::StaleDecision)
                | Error::Approval(
                    approval::Error::Expired
                    | approval::Error::Store(
                        storage::Error::StaleDecision
                        | storage::Error::Conflict("decision checkpoint"),
                    ),
                )),
            ) => {
                if let Some(entry) = journal.as_mut()
                    && entry
                        .store
                        .with(|store| store.checkpoint(entry.run_id, key))?
                        .is_some()
                {
                    undo_attempt(entry);
                    return self.checkpointed_frame(ops, step, state, journal, key, approval);
                }
                (Err(error), None)
            }
            result => (result, None),
        };
        let control = control?;
        if matches!(control, Control::Cancelled(_) | Control::Escalated(_))
            && state.hook_trigger.is_none()
            && state.decision_hook.is_none()
            && journal
                .as_mut()
                .and_then(Journal::parallel_arm_hook_failed)
                .is_some_and(|failed| *failed)
        {
            // Replay the hook body to recover the exit's origin if the join is interrupted.
            return Ok(control);
        }
        if let Some(entry) = journal {
            let deferred_writes =
                entry.deferred_writes(barrier_snapshot.map(|(kv, events, _)| (kv, events)));
            let cleanups = entry.cleanups[cleanup_start..].to_vec();
            let checkpoint = Checkpoint {
                schema: if cleanups.is_empty() {
                    CHECKPOINT_SCHEMA
                } else {
                    CHECKPOINT_SCHEMA_WITH_CLEANUPS
                }
                .into(),
                control,
                deferred_writes,
                obligations: entry.obligations[obligation_start..].to_vec(),
                drain_hooks: entry.drain_hooks[drain_hook_start..].to_vec(),
                exit_bench_roots: child.exit_bench_roots,
                cleanups,
            };
            let bytes = serde_json::to_vec(&checkpoint)?;
            let run_id = entry.run_id;
            if let Some((decision, now_ms)) = expiry {
                if !entry.store.with(|store| {
                    store.expire_decision_with_checkpoint(&decision, now_ms, key, &bytes)
                })? {
                    // Replay the checkpoint or the vote that won the transaction.
                    undo_attempt(entry);
                    return self.checkpointed_frame(ops, step, state, journal, key, approval);
                }
            } else if let Some(outbox) = entry.pending_barrier_commit.take() {
                entry.store.with(|store| {
                    store.commit_memory_barrier_with_checkpoint(&outbox, run_id, key, &bytes)
                })?;
            } else if let Err(error) = entry
                .store
                .with(|store| store.record_checkpoint(run_id, key, &bytes))
            {
                if matches!(error, storage::Error::Conflict("checkpoint"))
                    && let Some(saved) = entry.store.with(|store| store.checkpoint(run_id, key))?
                    && let Ok(Some(reason)) = checkpoint_cancellation(&saved)
                    && reason == "decide_expired"
                {
                    undo_attempt(entry);
                    return self.checkpointed_frame(ops, step, state, journal, key, approval);
                }
                return Err(error.into());
            }
            state.exit_bench_roots = checkpoint.exit_bench_roots;
            return Ok(checkpoint.control);
        }
        state.exit_bench_roots = child.exit_bench_roots;
        Ok(control)
    }

    fn step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let Step {
            path,
            opcode,
            operands: args,
        } = step;
        let expression = || self.eval(&args["expression"], state);
        Ok(match opcode {
            "policy" | "limits" => Control::Next,
            "memory" => self.memory_decl(args, state, journal)?,
            "monitor" => self.monitor(ops, step, state, journal)?,
            "let" => Control::Bind(expression()?),
            "context"
                if self.replay.is_some()
                    || journal.as_ref().is_some_and(|j| j.execution.is_some()) =>
            {
                Control::Bind(self.context(args, state)?)
            }
            "emit" | "yield" => Control::Emit(expression()?),
            "continue" => Control::Continue(expression()?),
            "break" => Control::Break(expression()?),
            "abort" => Control::Cancelled(string(&expression()?)?.into()),
            "escalate" => Control::Escalated(string(&expression()?)?.into()),
            "require" if boolean(&self.eval(&args["condition"], state)?)? => Control::Next,
            "require" => {
                let failure = &args["failure"];
                failure_exit(
                    string(&failure["action"])?,
                    string(&self.eval(&failure["reason"], state)?)?,
                )?
            }
            "outputs" => {
                let mut output = serde_json::Map::new();
                for arg in array(args)? {
                    output.insert(
                        string(&arg["name"])?.into(),
                        self.eval(&arg["value"]["expression"], state)?,
                    );
                }
                Control::Bind(Value::Object(output))
            }
            "subflow" => {
                let parent_roots = state.bench_roots.clone();
                if let Some(arg_map) = args["args"].as_object() {
                    for (name, entry) in arg_map {
                        record_expr_bench_roots(
                            &format!("{path}/$args.{name}"),
                            &entry["expression"],
                            &parent_roots,
                            &mut state.bench_roots,
                        );
                    }
                }
                let values = self.values(&args["args"], state)?;
                state.values.insert(format!("{path}/$args"), values);
                bind_emit(self.block(ops, path, state, journal)?)
            }
            "branch" | "match" => bind_emit(self.dispatch(ops, args, state, journal)?),
            "parallel" => self.parallel_step(ops, path, args, state, journal)?,
            "for" => self.for_fold(ops, path, args, state, journal)?,
            "for_each" => self.for_each(ops, path, args, state, journal)?,
            "revise" => self.revise(ops, path, args, state, journal)?,
            "call"
                if args["operation"]
                    .as_str()
                    .is_some_and(|op| op.starts_with("@std/memory@1.")) =>
            {
                let Some(entry) = journal.as_ref() else {
                    return self.memory_op(step, state, journal);
                };
                let frame = state.frame(step.path)?;
                entry.replay_body_failure(&frame)?;
                let result = self.memory_op(step, state, journal);
                if let Some(entry) = journal.as_mut() {
                    entry.record_body_failure(frame, &result);
                }
                return result;
            }
            "grant" | "call" | "decide" => match opcode {
                "grant" => self.grant_step(ops, step, state, journal),
                "call" => self.effect(ops, step, state, journal, None),
                _ if args["consumer_binding"].is_null() => {
                    self.structural_decision(ops, step, state, journal)
                }
                _ => self.decision(ops, step, state, journal),
            }?,
            _ => return Err(Error::Unavailable(opcode.into())),
        })
    }

    fn preflight_unconditional_block(
        &self,
        ops: &[Step<'_>],
        prefix: &str,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let mut nested = state.clone();
        let nested_prefix = format!("{prefix}/");
        for step in ops {
            let Some(local) = step.path.strip_prefix(&nested_prefix) else {
                continue;
            };
            if local.contains('/') {
                continue;
            }
            match step.opcode {
                "hook" => {
                    if !collector.seen_unexecuted_call {
                        let event = string(&step.operands["event"]).map_err(|err| {
                            let frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            Self::preflight_error(*step, frame, &nested, collector, err)
                        })?;
                        if nested.hook_trigger.is_none() && nested.decision_hook.is_none() {
                            if event == "on_decision_requested" {
                                collector
                                    .pending
                                    .decision_hooks
                                    .push((step.path.into(), nested.clone()));
                            } else if event == "on_drain" {
                                collector.pending.drain_hooks.push(DrainHook {
                                    path: step.path.into(),
                                    captured: nested.clone(),
                                });
                            } else if is_step_hook_event(event)
                                || matches!(event, "on_exhaust" | "on_timeout")
                            {
                                collector.pending.event_hooks.push((
                                    step.path.into(),
                                    event.to_owned(),
                                    nested.clone(),
                                ));
                            }
                        }
                    }
                    continue;
                }
                "obligation" => {
                    if !collector.seen_unexecuted_call {
                        let (name, on_mode, frame) = (|| -> Result<(&str, &str, FrameKey)> {
                            let name = string(&step.operands["name"])?;
                            let on_mode = string(&step.operands["on"])?;
                            let frame = nested.frame(step.path)?;
                            Ok((name, on_mode, frame))
                        })()
                        .map_err(|err| {
                            let frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            Self::preflight_error(*step, frame, &nested, collector, err)
                        })?;
                        let existing = journal
                            .store
                            .with(|store| store.obligation_settled(journal.run_id, &frame))
                            .map_err(|err| {
                                Self::preflight_error(
                                    *step,
                                    frame.clone(),
                                    &nested,
                                    collector,
                                    err.into(),
                                )
                            })?;
                        if existing.unwrap_or(false) {
                            nested.settled_obligations.insert(frame.clone());
                        }
                        let captured = nested.clone();
                        nested
                            .obligation_frames
                            .insert(name.to_owned(), frame.clone());
                        collector.pending.obligations.push(Obligation {
                            path: step.path.to_owned(),
                            name: name.to_owned(),
                            on_mode: on_mode.to_owned(),
                            frame,
                            captured,
                        });
                        if existing.is_some() {
                            collector.promote_pending();
                        }
                    }
                    continue;
                }
                "cleanup" => {
                    if !collector.seen_unexecuted_call {
                        if step.operands["on"] != "always" {
                            let frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            return Err(Self::preflight_error(
                                *step,
                                frame,
                                &nested,
                                collector,
                                Error::Invalid("workflow cleanup mode"),
                            ));
                        }
                        collector.pending.cleanups.push(Cleanup {
                            path: step.path.into(),
                            captured: nested.clone(),
                        });
                    }
                    continue;
                }
                _ => {}
            }

            // Every other statement enters `frame()` -> `checkpointed_frame()`
            // in `block_steps`. Check any inline-approval child (including its
            // step hooks and stored checkpoint), then `on_step_start` hooks and
            // any stored checkpoint for `step` fail-closed BEFORE evaluating or
            // re-running the step.
            let inline_approval =
                self.preflight_inline_approval(ops, *step, &nested, journal, depth, collector)?;
            let hook_start = if matches!(
                inline_approval,
                PreflightInlineApproval::Exit | PreflightInlineApproval::Pending
            ) {
                PreflightHookOutcome::Continue
            } else {
                self.preflight_step_hooks(
                    ops,
                    "on_step_start",
                    *step,
                    &nested,
                    journal,
                    depth,
                    collector,
                )?
            };
            if matches!(hook_start, PreflightHookOutcome::ExitBlock) {
                return Ok(true);
            }
            match Self::try_preflight_checkpoint(ops, *step, &mut nested, journal, collector)? {
                PreflightCheckpointHit::Terminated => return Ok(true),
                PreflightCheckpointHit::ExitBlock => {
                    if matches!(inline_approval, PreflightInlineApproval::Exit) {
                        collector.block_exit = None;
                        collector.terminated = true;
                        return Ok(true);
                    }
                    match self.preflight_step_hooks(
                        ops,
                        "on_step_complete",
                        *step,
                        &nested,
                        journal,
                        depth,
                        collector,
                    )? {
                        PreflightHookOutcome::Continue => return Ok(true),
                        PreflightHookOutcome::ExitBlock => {
                            collector.block_exit = None;
                            collector.terminated = true;
                            return Ok(true);
                        }
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                }
                PreflightCheckpointHit::Next => {
                    if matches!(inline_approval, PreflightInlineApproval::Exit) {
                        collector.terminated = true;
                        return Ok(true);
                    }
                    match self.preflight_step_hooks(
                        ops,
                        "on_step_complete",
                        *step,
                        &nested,
                        journal,
                        depth,
                        collector,
                    )? {
                        PreflightHookOutcome::Continue => continue,
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                }
                PreflightCheckpointHit::NotFound => {
                    if matches!(inline_approval, PreflightInlineApproval::Exit) {
                        collector.terminated = true;
                        return Ok(true);
                    }
                    if matches!(inline_approval, PreflightInlineApproval::Incomplete)
                        || matches!(hook_start, PreflightHookOutcome::Incomplete)
                    {
                        return Ok(false);
                    }
                }
            }

            match PreflightOpcode::parse(step.opcode) {
                Some(PreflightOpcode::Policy | PreflightOpcode::Limits) => {}
                Some(PreflightOpcode::Memory) => {
                    self.preflight_memory_step(*step, &mut nested, journal, collector)?;
                }
                Some(PreflightOpcode::Let) => {
                    self.preflight_let_step(*step, &mut nested, collector)?;
                }
                Some(PreflightOpcode::Context) => {
                    self.preflight_context_step(*step, &mut nested, journal, collector)?;
                }
                Some(PreflightOpcode::Outputs) => {
                    self.preflight_outputs_step(*step, &mut nested, collector)?;
                }
                Some(PreflightOpcode::Call) => {
                    match self.preflight_call_adapter(
                        ops,
                        *step,
                        &nested,
                        journal,
                        !collector.seen_unexecuted_call,
                        collector.has_unbound_step,
                        &mut collector.unresolved_remote_launch,
                    ) {
                        Ok(true) => {
                            collector.seen_unexecuted_call = true;
                            collector.has_unbound_step = true;
                        }
                        Ok(false) => return Ok(false),
                        Err(error) => {
                            let frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            return Err(Self::preflight_error(
                                *step, frame, &nested, collector, error,
                            ));
                        }
                    }
                }
                Some(PreflightOpcode::Decide) => {
                    let outcome =
                        self.preflight_decide_step(ops, *step, &nested, journal, depth, collector)?;
                    if matches!(outcome, decision::PreflightDecideOutcome::Unsatisfiable) {
                        collector.terminated = true;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Some(PreflightOpcode::Grant) => {
                    let outcome =
                        self.preflight_grant_step(ops, *step, &nested, journal, depth, collector)?;
                    if matches!(outcome, decision::PreflightDecideOutcome::Unsatisfiable) {
                        collector.terminated = true;
                        return Ok(true);
                    }
                    if step.operands["authority"]["kind"] == "owner_group" {
                        match self.preflight_uncheckpointed_step_complete(
                            ops, *step, &nested, journal, depth, collector,
                        )? {
                            PreflightHookOutcome::Continue => {
                                collector.has_unbound_step = true;
                            }
                            PreflightHookOutcome::ExitBlock => return Ok(true),
                            PreflightHookOutcome::Incomplete => return Ok(false),
                        }
                    } else {
                        return Ok(false);
                    }
                }
                Some(PreflightOpcode::Subflow) => {
                    if !self
                        .preflight_subflow_step(ops, *step, &nested, journal, depth, collector)?
                    {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    if matches!(
                        collector.block_exit,
                        Some(PreflightBlockExit::Continue(_) | PreflightBlockExit::Break)
                    ) {
                        return Ok(true);
                    }
                    if let Some(val) = collector.last_step_value.take() {
                        nested.values.insert(step.path.into(), val);
                        let short = step.path.rsplit('/').next().unwrap_or(step.path);
                        nested.settled.insert(short.to_owned());
                    } else if step.is_step() {
                        collector.has_unbound_step = true;
                    }
                }
                Some(PreflightOpcode::Parallel) => {
                    if !self.preflight_nested_parallel_step(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    if collector.block_exit.is_some() {
                        return Ok(true);
                    }
                    collector.has_unbound_step = true;
                }
                Some(PreflightOpcode::ForEach) => {
                    if !self.preflight_nested_for_each_step(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    collector.has_unbound_step = true;
                }
                Some(PreflightOpcode::Revise) => {
                    if !self
                        .preflight_revise_step(ops, *step, &nested, journal, depth, collector)?
                    {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    collector.has_unbound_step = true;
                }
                Some(PreflightOpcode::For) => {
                    if !self
                        .preflight_for_fold_step(ops, *step, &nested, journal, depth, collector)?
                    {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    collector.has_unbound_step = true;
                }
                Some(PreflightOpcode::Monitor) => {
                    if !self
                        .preflight_monitor_step(ops, *step, &nested, journal, depth, collector)?
                    {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    collector.has_unbound_step = true;
                }
                Some(PreflightOpcode::Branch | PreflightOpcode::Match) => {
                    if !self.preflight_branch_or_match_step(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        return Ok(false);
                    }
                    if collector.terminated {
                        return Ok(true);
                    }
                    match self.preflight_uncheckpointed_step_complete(
                        ops, *step, &nested, journal, depth, collector,
                    )? {
                        PreflightHookOutcome::Continue => {}
                        PreflightHookOutcome::ExitBlock => return Ok(true),
                        PreflightHookOutcome::Incomplete => return Ok(false),
                    }
                    if matches!(
                        collector.block_exit,
                        Some(PreflightBlockExit::Continue(_) | PreflightBlockExit::Break)
                    ) {
                        return Ok(true);
                    }
                    if let Some(val) = collector.last_step_value.take() {
                        nested.values.insert(step.path.into(), val);
                        let short = step.path.rsplit('/').next().unwrap_or(step.path);
                        nested.settled.insert(short.to_owned());
                    } else if step.is_step() {
                        collector.has_unbound_step = true;
                    }
                }
                Some(PreflightOpcode::Require) => {
                    if !self.preflight_require_step(*step, &nested, collector)? {
                        return Ok(false);
                    }
                }
                Some(PreflightOpcode::Emit | PreflightOpcode::Yield) => {
                    self.preflight_emit_or_yield_step(*step, &nested, collector)?;
                    return Ok(true);
                }
                Some(PreflightOpcode::Continue) => {
                    self.preflight_continue_step(*step, &nested, collector)?;
                    return Ok(true);
                }
                Some(PreflightOpcode::Break) => {
                    self.preflight_break_step(*step, &nested, collector)?;
                    return Ok(true);
                }
                Some(PreflightOpcode::Abort | PreflightOpcode::Escalate) => {
                    self.preflight_abort_or_escalate_step(*step, &nested, collector)?;
                    return Ok(false);
                }
                Some(
                    PreflightOpcode::Hook | PreflightOpcode::Obligation | PreflightOpcode::Cleanup,
                ) => unreachable!("declaration opcodes handled before frame preflight"),
                None => {
                    if !collector.seen_unexecuted_call {
                        let frame = nested.frame(step.path).unwrap_or_else(|_| {
                            FrameKey::new("fk1:$invalid").expect("static frame key")
                        });
                        return Err(Self::preflight_error(
                            *step,
                            frame,
                            &nested,
                            collector,
                            Error::Unavailable(step.opcode.into()),
                        ));
                    }
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn preflight_memory_step(
        &self,
        step: Step<'_>,
        state: &mut State,
        journal: &Journal<'_, '_, '_>,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        let mem_res: Result<(String, crate::storage::MemoryScopeKey)> = (|| {
            let name = string(&step.operands["name"])?;
            let scope_key = match string(&step.operands["scope"]["kind"])? {
                "run" => crate::storage::MemoryScopeKey::for_run(journal.run_id)?,
                "entity" => {
                    let kv = self.eval(&step.operands["scope"]["key"], state)?;
                    let jcs = crate::approval::encoding::canonical(&kv)
                        .map_err(|_| Error::Invalid("entity scope key"))?;
                    let tv = self.eval(&step.operands["scope"]["tenant"], state)?;
                    let tenant = tv.as_str().filter(|s| !s.is_empty()).ok_or(Error::Invalid(
                        "entity-scoped memory requires non-empty policy.org_ns tenant identity",
                    ))?;
                    crate::storage::MemoryScopeKey::for_entity(tenant, &jcs)?
                }
                _ => return Err(Error::Invalid("memory scope kind")),
            };
            Ok((name.to_owned(), scope_key))
        })();
        match mem_res {
            Ok((name, scope_key)) => {
                let contract = json!({
                    "kind": step.operands["kind"],
                    "key_type": step.operands["key_type"],
                    "value_type": step.operands["value_type"],
                    "min_trust": step.operands["min_trust"],
                });
                if !collector.seen_unexecuted_call
                    && let Ok(contract_jcs) = crate::approval::encoding::canonical(&contract)
                {
                    collector.pending.memory_contracts.push((
                        scope_key.clone(),
                        name.clone(),
                        contract_jcs,
                    ));
                }
                state.values.insert(
                    step.path.into(),
                    json!({
                        "name": name,
                        "scope_key": scope_key.as_str(),
                    }),
                );
            }
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                collector.has_unbound_step = true;
            }
        }
        Ok(())
    }

    fn preflight_let_step(
        &self,
        step: Step<'_>,
        state: &mut State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        match self.eval(&step.operands["expression"], state) {
            Ok(value) => {
                let parent_roots = state.bench_roots.clone();
                record_expr_bench_roots(
                    step.path,
                    &step.operands["expression"],
                    &parent_roots,
                    &mut state.bench_roots,
                );
                let step_trust = step.operands["effective_trust"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| {
                        value
                            .get("filesystem")
                            .and_then(|f| f.get("effective_trust"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        reference_root(&step.operands["expression"])
                            .and_then(|k| state.value_trust.get(k))
                            .cloned()
                    })
                    .unwrap_or_else(|| "PolicyLiteral".into());
                state.value_trust.insert(step.path.into(), step_trust);
                state.values.insert(step.path.into(), value);
                let short = step.path.rsplit('/').next().unwrap_or(step.path);
                state.settled.insert(short.to_owned());
            }
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                collector.has_unbound_step = true;
            }
        }
        Ok(())
    }

    fn preflight_context_step(
        &self,
        step: Step<'_>,
        state: &mut State,
        journal: &Journal<'_, '_, '_>,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if self.replay.is_none() && journal.execution.is_none() {
            if !collector.seen_unexecuted_call {
                let frame = state
                    .frame(step.path)
                    .unwrap_or_else(|_| FrameKey::new("fk1:$invalid").expect("static frame key"));
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Unavailable(step.opcode.into()),
                ));
            }
            collector.has_unbound_step = true;
            return Ok(());
        }
        match self.context(step.operands, state) {
            Ok(value) => {
                let step_trust = step.operands["effective_trust"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| {
                        value
                            .get("filesystem")
                            .and_then(|f| f.get("effective_trust"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "PolicyLiteral".into());
                state.value_trust.insert(step.path.into(), step_trust);
                state.values.insert(step.path.into(), value);
                let short = step.path.rsplit('/').next().unwrap_or(step.path);
                state.settled.insert(short.to_owned());
            }
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                collector.has_unbound_step = true;
            }
        }
        Ok(())
    }

    fn preflight_outputs_step(
        &self,
        step: Step<'_>,
        state: &mut State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        let outputs_res: Result<serde_json::Map<String, Value>> = (|| {
            let mut output = serde_json::Map::new();
            for arg in array(step.operands)? {
                output.insert(
                    string(&arg["name"])?.into(),
                    self.eval(&arg["value"]["expression"], state)?,
                );
            }
            Ok(output)
        })();
        match outputs_res {
            Ok(output) => {
                let parent_roots = state.bench_roots.clone();
                if let Ok(items) = array(step.operands) {
                    for arg in items {
                        if let Ok(name) = string(&arg["name"]) {
                            record_expr_bench_roots(
                                &format!("{}.{name}", step.path),
                                &arg["value"]["expression"],
                                &parent_roots,
                                &mut state.bench_roots,
                            );
                        }
                    }
                }
                state.values.insert(step.path.into(), Value::Object(output));
                let short = step.path.rsplit('/').next().unwrap_or(step.path);
                state.settled.insert(short.to_owned());
            }
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                collector.has_unbound_step = true;
            }
        }
        Ok(())
    }

    fn preflight_require_step(
        &self,
        step: Step<'_>,
        state: &State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        match self.eval(&step.operands["condition"], state) {
            Ok(val) => match boolean(&val) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    if !collector.seen_unexecuted_call {
                        let failure = &step.operands["failure"];
                        let fail_res: Result<()> = (|| {
                            let action = string(&failure["action"])?;
                            let reason_val = self.eval(&failure["reason"], state)?;
                            let _ = failure_exit(action, string(&reason_val)?)?;
                            Ok(())
                        })();
                        if let Err(err) = fail_res
                            && collector.should_propagate_eval_error(&err)
                        {
                            let frame = state.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            return Err(Self::preflight_error(step, frame, state, collector, err));
                        }
                    }
                    Ok(false)
                }
                Err(err) => {
                    if collector.should_propagate_eval_error(&err) {
                        let frame = state.frame(step.path).unwrap_or_else(|_| {
                            FrameKey::new("fk1:$invalid").expect("static frame key")
                        });
                        return Err(Self::preflight_error(step, frame, state, collector, err));
                    }
                    Ok(false)
                }
            },
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                Ok(false)
            }
        }
    }

    fn preflight_emit_or_yield_step(
        &self,
        step: Step<'_>,
        state: &State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if collector.has_executed_evidence && !collector.seen_unexecuted_call {
            collector.promote_pending();
        }
        let val = if !collector.seen_unexecuted_call {
            match self.eval(&step.operands["expression"], state) {
                Ok(val) => Some(val),
                Err(err) if collector.should_propagate_eval_error(&err) => {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                Err(_) => None,
            }
        } else {
            None
        };
        collector.block_exit = Some(PreflightBlockExit::Emit(val));
        Ok(())
    }

    fn preflight_continue_step(
        &self,
        step: Step<'_>,
        state: &State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if collector.has_executed_evidence && !collector.seen_unexecuted_call {
            collector.promote_pending();
        }
        let val = if !collector.seen_unexecuted_call {
            match self.eval(&step.operands["expression"], state) {
                Ok(val) => Some(val),
                Err(err) if collector.should_propagate_eval_error(&err) => {
                    let frame = state.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                Err(_) => None,
            }
        } else {
            None
        };
        collector.block_exit = Some(PreflightBlockExit::Continue(val));
        Ok(())
    }

    fn preflight_break_step(
        &self,
        step: Step<'_>,
        state: &State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if collector.has_executed_evidence && !collector.seen_unexecuted_call {
            collector.promote_pending();
        }
        if !collector.seen_unexecuted_call
            && let Err(err) = self.eval(&step.operands["expression"], state)
            && collector.should_propagate_eval_error(&err)
        {
            let frame = state
                .frame(step.path)
                .unwrap_or_else(|_| FrameKey::new("fk1:$invalid").expect("static frame key"));
            return Err(Self::preflight_error(step, frame, state, collector, err));
        }
        collector.block_exit = Some(PreflightBlockExit::Break);
        Ok(())
    }

    fn preflight_abort_or_escalate_step(
        &self,
        step: Step<'_>,
        state: &State,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if !collector.seen_unexecuted_call {
            let expr_res = self
                .eval(&step.operands["expression"], state)
                .and_then(|val| string(&val).map(|_| ()));
            if let Err(err) = expr_res
                && collector.should_propagate_eval_error(&err)
            {
                let frame = state
                    .frame(step.path)
                    .unwrap_or_else(|_| FrameKey::new("fk1:$invalid").expect("static frame key"));
                return Err(Self::preflight_error(step, frame, state, collector, err));
            }
        }
        Ok(())
    }

    fn preflight_decide_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<decision::PreflightDecideOutcome, Box<PreflightFailure>> {
        let frame = state
            .frame(step.path)
            .unwrap_or_else(|_| FrameKey::new("fk1:$invalid").expect("static frame key"));
        if step.operands["consumer_binding"].is_null() {
            let outcome = if !collector.seen_unexecuted_call {
                self.preflight_structural_decision(step, state, journal, collector.has_unbound_step)
                    .map_err(|err| Self::preflight_error(step, frame, state, collector, err))?
            } else {
                decision::PreflightDecideOutcome::Pending
            };
            self.preflight_decision_hooks(
                ops,
                step,
                state,
                journal,
                depth,
                outcome != decision::PreflightDecideOutcome::Unsatisfiable,
                collector,
            )?;
            Ok(outcome)
        } else {
            let outcome = self
                .preflight_compiled_decision(
                    ops,
                    step,
                    state,
                    journal,
                    !collector.seen_unexecuted_call,
                    collector.has_unbound_step,
                )
                .map_err(|err| Self::preflight_error(step, frame, state, collector, err))?;
            if outcome != decision::PreflightDecideOutcome::Unsatisfiable {
                self.preflight_decision_hooks(ops, step, state, journal, depth, true, collector)?;
            }
            Ok(outcome)
        }
    }

    fn preflight_grant_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<decision::PreflightDecideOutcome, Box<PreflightFailure>> {
        let frame = state
            .frame(step.path)
            .unwrap_or_else(|_| FrameKey::new("fk1:$invalid").expect("static frame key"));
        let outcome = if !collector.seen_unexecuted_call {
            self.preflight_grant_operands(step, state, journal, collector.has_unbound_step)
                .map_err(|err| Self::preflight_error(step, frame, state, collector, err))?
        } else {
            decision::PreflightDecideOutcome::Pending
        };
        if decision_request_trigger(step.opcode, step.operands) {
            self.preflight_decision_hooks(
                ops,
                step,
                state,
                journal,
                depth,
                outcome != decision::PreflightDecideOutcome::Unsatisfiable,
                collector,
            )?;
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_uncheckpointed_step_complete(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<PreflightHookOutcome, Box<PreflightFailure>> {
        if !step.is_step() || collector.seen_unexecuted_call || collector.terminated {
            return Ok(PreflightHookOutcome::Continue);
        }
        let outcome = self.preflight_step_hooks(
            ops,
            "on_step_complete",
            step,
            state,
            journal,
            depth,
            collector,
        )?;
        if matches!(outcome, PreflightHookOutcome::ExitBlock) {
            collector.block_exit = None;
            collector.terminated = true;
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_revise_exhaustion(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        frame: &FrameKey,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        if collector.seen_unexecuted_call {
            return Ok(false);
        }
        let mut all_unconditional = true;
        if state.hook_trigger.is_none() && state.decision_hook.is_none() {
            let target_id = step.path.rsplit('/').next().unwrap_or(step.path);
            let mut seen_paths = BTreeSet::new();
            let mut hooks: Vec<(String, State, bool)> = Vec::new();
            for (path, kind, captured) in journal
                .event_hooks
                .iter()
                .chain(collector.executed.event_hooks.iter())
            {
                if kind == "on_exhaust" && seen_paths.insert(path.clone()) {
                    hooks.push((path.clone(), captured.clone(), false));
                }
            }
            for (path, kind, captured) in &collector.pending.event_hooks {
                if kind == "on_exhaust" && seen_paths.insert(path.clone()) {
                    hooks.push((path.clone(), captured.clone(), collector.has_unbound_step));
                }
            }
            for (path, _, captured) in Self::forward_exhaust_hooks(ops, step.path, state) {
                if seen_paths.insert(path.clone()) {
                    hooks.push((path, captured, collector.has_unbound_step));
                }
            }
            for (path, mut captured, captured_unbound) in hooks {
                let Some(hook) = ops.iter().find(|op| {
                    op.path == path && op.opcode == "hook" && op.operands["event"] == "on_exhaust"
                }) else {
                    return Err(Self::preflight_error(
                        step,
                        frame.clone(),
                        state,
                        collector,
                        Error::Invalid("registered hook"),
                    ));
                };
                if hook.operands["target"]
                    .as_str()
                    .is_some_and(|target| target != target_id)
                {
                    continue;
                }
                if !hook.operands["filter"].is_null() {
                    let matched = match self.eval(&hook.operands["filter"], &captured) {
                        Ok(val) => val == true,
                        Err(err) => {
                            if captured_unbound && matches!(err, Error::Reference(_)) {
                                all_unconditional = false;
                                continue;
                            }
                            return Err(Self::preflight_error(
                                step,
                                frame.clone(),
                                state,
                                collector,
                                err,
                            ));
                        }
                    };
                    if !matched {
                        continue;
                    }
                }
                if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
                    all_unconditional = false;
                    continue;
                }
                captured.hook_trigger = Some(frame.clone());
                let mut hook_collector = PreflightCollector {
                    seen_unexecuted_call: collector.seen_unexecuted_call,
                    has_unbound_step: collector.has_unbound_step || captured_unbound,
                    ..Default::default()
                };
                match self.preflight_unconditional_block(
                    ops,
                    &path,
                    &captured,
                    journal,
                    depth + 1,
                    &mut hook_collector,
                ) {
                    Ok(unconditional) => {
                        let invalid_exit =
                            hook_collector.terminated || hook_collector.block_exit.is_some();
                        collector.merge_child_ok(hook_collector);
                        if invalid_exit {
                            return Err(Self::preflight_error(
                                step,
                                frame.clone(),
                                state,
                                collector,
                                Error::Invalid("event hook exit"),
                            ));
                        }
                        if !unconditional {
                            all_unconditional = false;
                        }
                    }
                    Err(mut failure) => {
                        collector.prepend_to_failure(&mut failure);
                        return Err(failure);
                    }
                }
            }
        }
        let action = match string(&step.operands["on_exhaust"]) {
            Ok(action) => action,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(
                        step,
                        frame.clone(),
                        state,
                        collector,
                        err,
                    ));
                }
                return Ok(false);
            }
        };
        if action == "emit_state" {
            return Ok(all_unconditional);
        }
        if !collector.seen_unexecuted_call {
            let exhaust = format!("{}/$exhaust", step.path);
            let reason_res: Result<()> = (|| {
                let reason = ops
                    .iter()
                    .filter(|op| {
                        op.path == exhaust
                            || op
                                .path
                                .rsplit_once('/')
                                .is_some_and(|(parent, _)| parent == exhaust)
                    })
                    .find_map(|op| op.operands.get("expression"))
                    .map(|expr| self.eval(expr, state))
                    .transpose()?;
                let _ = failure_exit(
                    action,
                    reason
                        .as_ref()
                        .map(string)
                        .transpose()?
                        .unwrap_or("revise iteration bound exhausted"),
                )?;
                Ok(())
            })();
            if let Err(err) = reason_res
                && collector.should_propagate_eval_error(&err)
            {
                return Err(Self::preflight_error(
                    step,
                    frame.clone(),
                    state,
                    collector,
                    err,
                ));
            }
            if all_unconditional {
                collector.terminated = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn preflight_error(
        step: Step<'_>,
        frame: FrameKey,
        state: &State,
        collector: &mut PreflightCollector,
        error: Error,
    ) -> Box<PreflightFailure> {
        let target = step.path.rsplit('/').next().unwrap_or(step.path).to_owned();
        Box::new(PreflightFailure {
            frame,
            target,
            state: state.clone(),
            executed_registrations: std::mem::take(&mut collector.executed),
            registrations: std::mem::take(&mut collector.pending),
            has_executed_evidence: collector.has_executed_evidence,
            unresolved_remote_launch: collector.unresolved_remote_launch.take(),
            error,
        })
    }

    fn validate_preflight_step_memory_reads(
        call_frame: &str,
        step: Step<'_>,
        state: &State,
        memory_checkpoints: &BTreeMap<String, Vec<(String, Value)>>,
        journal: &Journal<'_, '_, '_>,
    ) -> Result<()> {
        if step.opcode != "call" {
            return Ok(());
        }
        let in_barrier = journal.barriers.last().is_some();
        let operation = string(&step.operands["operation"])?;
        match operation {
            "@std/memory@1.kv.get@1" => {
                let memory_path = string(&step.operands["memory"])?;
                let (scope, name) =
                    lookup_checkpointed_memory(call_frame, memory_path, state, memory_checkpoints)?;
                if in_barrier && journal.has_deferred_kv_write(&scope, &name) {
                    return Err(Error::Invalid(
                        "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                    ));
                }
            }
            "@std/memory@1.event_log.recent@1" => {
                let memory_path = string(&step.operands["memory"])?;
                let (scope, name) =
                    lookup_checkpointed_memory(call_frame, memory_path, state, memory_checkpoints)?;
                if in_barrier && journal.has_deferred_event_write(&scope, &name) {
                    return Err(Error::Invalid(
                        "cannot read memory inside a concurrent barrier with uncommitted deferred writes",
                    ));
                }
            }
            op if op.starts_with("@std/memory@1.") => {}
            _ => {
                if let Some(raw) = step.operands.get("memory").filter(|v| !v.is_null()) {
                    for entry in array(raw)? {
                        let path = string(&entry["path"])?;
                        let (scope, name) = lookup_checkpointed_memory(
                            call_frame,
                            path,
                            state,
                            memory_checkpoints,
                        )?;
                        if in_barrier && journal.has_deferred_memory_write(scope.as_str(), &name) {
                            return Err(Error::Invalid(
                                "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_preflight_descendant_memory_checkpoints(
        ops: &[Step<'_>],
        step: Step<'_>,
        key: &FrameKey,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if step.opcode == "call" {
            return Self::validate_preflight_step_memory_reads(
                key.as_str(),
                step,
                state,
                &BTreeMap::new(),
                journal,
            )
            .map_err(|err| Self::preflight_error(step, key.clone(), state, collector, err));
        }
        if !matches!(
            step.opcode,
            "subflow" | "branch" | "match" | "parallel" | "for" | "for_each" | "revise"
        ) {
            return Ok(());
        }
        let checkpoints = journal
            .store
            .with(|store| store.list_checkpoints(journal.run_id))
            .map_err(|err| {
                Self::preflight_error(step, key.clone(), state, collector, err.into())
            })?;
        let slash_prefix = format!("{}/", key.as_str());
        let at_prefix = format!("{}@", key.as_str());
        let descendants: Vec<(FrameKey, Vec<u8>)> = checkpoints
            .into_iter()
            .filter(|(frame, _)| {
                let s = frame.as_str();
                s.starts_with(&slash_prefix) || s.starts_with(&at_prefix)
            })
            .collect();
        if descendants.is_empty() {
            return Ok(());
        }
        let mut memory_checkpoints: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
        for (desc_frame, desc_bytes) in &descendants {
            let ir_path = ir_path_from_frame_key(desc_frame.as_str());
            if let Some(op) = ops
                .iter()
                .copied()
                .find(|op| op.path == ir_path && op.opcode == "memory")
            {
                let desc_cp = Checkpoint::decode(desc_bytes).map_err(|err| {
                    Self::preflight_error(step, desc_frame.clone(), state, collector, err)
                })?;
                if let Control::Bind(val) = desc_cp.control {
                    memory_checkpoints
                        .entry(op.path.to_owned())
                        .or_default()
                        .push((desc_frame.as_str().to_owned(), val));
                }
            }
        }
        for (desc_frame, _) in &descendants {
            let ir_path = ir_path_from_frame_key(desc_frame.as_str());
            if let Some(op) = ops
                .iter()
                .copied()
                .find(|op| op.path == ir_path && op.opcode == "call")
            {
                Self::validate_preflight_step_memory_reads(
                    desc_frame.as_str(),
                    op,
                    state,
                    &memory_checkpoints,
                    journal,
                )
                .map_err(|err| {
                    Self::preflight_error(step, desc_frame.clone(), state, collector, err)
                })?;
            }
        }
        Ok(())
    }

    fn load_preflight_checkpoint(
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(FrameKey, Option<Checkpoint>), Box<PreflightFailure>> {
        let frame = state.frame(step.path).map_err(|error| {
            Self::preflight_error(
                step,
                FrameKey::new("fk1:$invalid").expect("static frame key"),
                state,
                collector,
                error,
            )
        })?;
        let bytes = journal
            .store
            .with(|store| store.checkpoint(journal.run_id, &frame))
            .map_err(|err| {
                Self::preflight_error(step, frame.clone(), state, collector, err.into())
            })?;
        let Some(bytes) = bytes else {
            return Ok((frame, None));
        };
        let cp = Checkpoint::decode(&bytes)
            .map_err(|err| Self::preflight_error(step, frame.clone(), state, collector, err))?;
        Self::validate_preflight_descendant_memory_checkpoints(
            ops, step, &frame, state, journal, collector,
        )?;
        Ok((frame, Some(cp)))
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_step_hooks(
        &self,
        ops: &[Step<'_>],
        event: &str,
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<PreflightHookOutcome, Box<PreflightFailure>> {
        if !step.is_step() || state.hook_trigger.is_some() || state.decision_hook.is_some() {
            return Ok(PreflightHookOutcome::Continue);
        }
        let hooks: Vec<(String, State, bool)> = journal
            .event_hooks
            .iter()
            .filter(|(_, kind, _)| kind == event)
            .map(|(path, _, captured)| (path.clone(), captured.clone(), false))
            .chain(
                collector
                    .executed
                    .event_hooks
                    .iter()
                    .filter(|(_, kind, _)| kind == event)
                    .map(|(path, _, captured)| (path.clone(), captured.clone(), false)),
            )
            .chain(
                collector
                    .pending
                    .event_hooks
                    .iter()
                    .filter(|(_, kind, _)| kind == event)
                    .map(|(path, _, captured)| {
                        (path.clone(), captured.clone(), collector.has_unbound_step)
                    }),
            )
            .collect();
        if hooks.is_empty() {
            return Ok(PreflightHookOutcome::Continue);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(PreflightHookOutcome::Incomplete);
        }
        let frame = state.frame(step.path).map_err(|error| {
            Self::preflight_error(
                step,
                FrameKey::new("fk1:$invalid").expect("static frame key"),
                state,
                collector,
                error,
            )
        })?;
        let target = step.path.rsplit('/').next().unwrap_or(step.path);
        let trigger = FrameKey::new(format!("{}/${event}", frame.as_str())).map_err(|error| {
            Self::preflight_error(step, frame.clone(), state, collector, error.into())
        })?;
        for (path, mut captured, captured_unbound) in hooks {
            let registration = captured.frame(&path).map_err(|error| {
                Self::preflight_error(step, frame.clone(), state, collector, error)
            })?;
            if !step_hook_in_scope(&registration, &frame) {
                continue;
            }
            let Some(hook) = ops.iter().find(|op| op.path == path && op.opcode == "hook") else {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("registered step hook"),
                ));
            };
            if !hook.operands["target"].is_null() && hook.operands["target"] != target {
                continue;
            }
            captured.path.clone_from(&path);
            if !hook.operands["filter"].is_null() {
                let declaration = registration
                    .as_str()
                    .strip_prefix("fk1:")
                    .expect("frame key");
                let filter =
                    FrameKey::new(format!("{}/$hook/{declaration}/$filter", trigger.as_str()))
                        .map_err(|error| {
                            Self::preflight_error(
                                step,
                                frame.clone(),
                                state,
                                collector,
                                error.into(),
                            )
                        })?;
                let saved = journal
                    .store
                    .with(|store| store.checkpoint(journal.run_id, &filter))
                    .map_err(|err| {
                        Self::preflight_error(step, filter.clone(), state, collector, err.into())
                    })?;
                let matched = if let Some(bytes) = saved {
                    read_step_hook_filter(&bytes).map_err(|err| {
                        Self::preflight_error(step, filter.clone(), state, collector, err)
                    })?
                } else {
                    if collector.seen_unexecuted_call {
                        return Ok(PreflightHookOutcome::Incomplete);
                    }
                    match self.hook_matches(ops, &path, &captured, target) {
                        Ok(matched) => matched,
                        Err(err) => {
                            if captured_unbound && matches!(err, Error::Reference(_)) {
                                return Ok(PreflightHookOutcome::Incomplete);
                            }
                            return Err(Self::preflight_error(step, filter, state, collector, err));
                        }
                    }
                };
                if !matched {
                    continue;
                }
            }
            captured.hook_trigger = Some(trigger.clone());
            captured.inherit_settlement(state);
            let mut hook_collector = PreflightCollector {
                seen_unexecuted_call: collector.seen_unexecuted_call,
                has_unbound_step: collector.has_unbound_step || captured_unbound,
                ..Default::default()
            };
            match self.preflight_unconditional_block(
                ops,
                &path,
                &captured,
                journal,
                depth + 1,
                &mut hook_collector,
            ) {
                Ok(unconditional) => {
                    let invalid_exit = hook_collector.block_exit.is_some();
                    let terminated = hook_collector.terminated;
                    collector.merge_child_ok(hook_collector);
                    if invalid_exit {
                        return Err(Self::preflight_error(
                            step,
                            frame,
                            state,
                            collector,
                            Error::Invalid("step hook exit"),
                        ));
                    }
                    if terminated {
                        collector.terminated = true;
                        return Ok(PreflightHookOutcome::ExitBlock);
                    }
                    if !unconditional {
                        return Ok(PreflightHookOutcome::Incomplete);
                    }
                }
                Err(mut failure) => {
                    collector.prepend_to_failure(&mut failure);
                    return Err(failure);
                }
            }
        }
        Ok(PreflightHookOutcome::Continue)
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_decision_hooks(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        run_hook_bodies: bool,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<(), Box<PreflightFailure>> {
        if !decision_request_trigger(step.opcode, step.operands)
            || state.hook_trigger.is_some()
            || state.decision_hook.is_some()
        {
            return Ok(());
        }
        let hooks: Vec<(String, State, bool)> = journal
            .decision_hooks
            .iter()
            .map(|(path, captured)| (path.clone(), captured.clone(), false))
            .chain(
                collector
                    .executed
                    .decision_hooks
                    .iter()
                    .map(|(path, captured)| (path.clone(), captured.clone(), false)),
            )
            .chain(
                collector
                    .pending
                    .decision_hooks
                    .iter()
                    .map(|(path, captured)| {
                        (path.clone(), captured.clone(), collector.has_unbound_step)
                    }),
            )
            .collect();
        if hooks.is_empty() {
            return Ok(());
        }
        let frame = state.frame(step.path).map_err(|error| {
            Self::preflight_error(
                step,
                FrameKey::new("fk1:$invalid").expect("static frame key"),
                state,
                collector,
                error,
            )
        })?;
        let step_id = step.path.rsplit('/').next().unwrap_or(step.path);
        for (path, mut captured, captured_unbound) in hooks {
            let hook_frame = captured.frame(&path).map_err(|error| {
                Self::preflight_error(step, frame.clone(), state, collector, error)
            })?;
            let hook_path = hook_frame
                .as_str()
                .strip_prefix("fk1:")
                .expect("validated frame key");
            let key = FrameKey::new(format!("{}/$hook/{hook_path}", frame.as_str())).map_err(
                |error| Self::preflight_error(step, frame.clone(), state, collector, error.into()),
            )?;
            if let Some(bytes) = journal
                .store
                .with(|store| store.checkpoint(journal.run_id, &key))
                .map_err(|err| {
                    Self::preflight_error(step, key.clone(), state, collector, err.into())
                })?
            {
                let cp = Checkpoint::decode(&bytes).map_err(|err| {
                    Self::preflight_error(step, key.clone(), state, collector, err)
                })?;
                collector.record_checkpoint(&cp);
            }
            let matched = if !run_hook_bodies || collector.seen_unexecuted_call {
                false
            } else {
                match self.hook_matches(ops, &path, &captured, step_id) {
                    Ok(matched) => matched,
                    Err(err) => {
                        if captured_unbound && matches!(err, Error::Reference(_)) {
                            false
                        } else {
                            return Err(Self::preflight_error(step, frame, state, collector, err));
                        }
                    }
                }
            };
            if depth < MAX_PREFLIGHT_SUBFLOW_DEPTH && matched {
                captured.decision_hook = Some((path.clone(), frame.clone()));
                let mut hook_collector = PreflightCollector {
                    seen_unexecuted_call: collector.seen_unexecuted_call,
                    has_unbound_step: collector.has_unbound_step || captured_unbound,
                    ..Default::default()
                };
                match self.preflight_unconditional_block(
                    ops,
                    &path,
                    &captured,
                    journal,
                    depth + 1,
                    &mut hook_collector,
                ) {
                    Ok(_) => {
                        let invalid_exit =
                            hook_collector.terminated || hook_collector.block_exit.is_some();
                        collector.merge_child_ok(hook_collector);
                        if invalid_exit {
                            return Err(Self::preflight_error(
                                step,
                                frame,
                                state,
                                collector,
                                Error::Invalid("decision hook exit"),
                            ));
                        }
                    }
                    Err(mut failure) => {
                        collector.prepend_to_failure(&mut failure);
                        return Err(failure);
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_inline_approval(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<PreflightInlineApproval, Box<PreflightFailure>> {
        if step.opcode != "call" {
            return Ok(PreflightInlineApproval::None);
        }
        let Some(approval) = effects::inline_approval(ops, step) else {
            return Ok(PreflightInlineApproval::None);
        };
        let mut approval_state = state.clone();
        approval_state.path = step.path.into();
        approval_state.exit_bench_roots.clear();
        let start = self.preflight_step_hooks(
            ops,
            "on_step_start",
            approval,
            &approval_state,
            journal,
            depth,
            collector,
        )?;
        if matches!(start, PreflightHookOutcome::ExitBlock) {
            return Ok(PreflightInlineApproval::Exit);
        }
        let (approval_frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, approval, &approval_state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return match &cp.control {
                Control::Cancelled(_) | Control::Escalated(_) => Ok(PreflightInlineApproval::Exit),
                Control::Bind(val) => {
                    match self.preflight_step_hooks(
                        ops,
                        "on_step_complete",
                        approval,
                        &approval_state,
                        journal,
                        depth,
                        collector,
                    )? {
                        PreflightHookOutcome::ExitBlock => Ok(PreflightInlineApproval::Exit),
                        PreflightHookOutcome::Incomplete => Ok(PreflightInlineApproval::Incomplete),
                        PreflightHookOutcome::Continue => {
                            if val["choice"] != "approve" {
                                Ok(PreflightInlineApproval::Exit)
                            } else if matches!(start, PreflightHookOutcome::Incomplete) {
                                Ok(PreflightInlineApproval::Incomplete)
                            } else {
                                Ok(PreflightInlineApproval::Approved)
                            }
                        }
                    }
                }
                _ => {
                    match self.preflight_step_hooks(
                        ops,
                        "on_step_complete",
                        approval,
                        &approval_state,
                        journal,
                        depth,
                        collector,
                    )? {
                        PreflightHookOutcome::ExitBlock => Ok(PreflightInlineApproval::Exit),
                        PreflightHookOutcome::Continue | PreflightHookOutcome::Incomplete => {
                            Err(Self::preflight_error(
                                approval,
                                approval_frame,
                                &approval_state,
                                collector,
                                Error::Invalid("inline approval transition"),
                            ))
                        }
                    }
                }
            };
        }
        if matches!(start, PreflightHookOutcome::Incomplete) {
            self.preflight_decision_hooks(
                ops,
                approval,
                &approval_state,
                journal,
                depth,
                true,
                collector,
            )?;
            return Ok(PreflightInlineApproval::Incomplete);
        }
        let outcome =
            self.preflight_decide_step(ops, approval, &approval_state, journal, depth, collector)?;
        if matches!(outcome, decision::PreflightDecideOutcome::Unsatisfiable) {
            return Ok(PreflightInlineApproval::Exit);
        }
        Ok(PreflightInlineApproval::Pending)
    }

    fn try_preflight_checkpoint(
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &Journal<'_, '_, '_>,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<PreflightCheckpointHit, Box<PreflightFailure>> {
        let (frame, Some(cp)) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?
        else {
            return Ok(PreflightCheckpointHit::NotFound);
        };
        collector.record_checkpoint(&cp);
        Ok(match cp.control {
            Control::Next => PreflightCheckpointHit::Next,
            Control::Bind(val) => {
                let parent_roots = state.bench_roots.clone();
                match step.opcode {
                    "call" => {
                        if let Some(op) = step.operands["operation"].as_str() {
                            if op == bench::RUN_SUITE {
                                state
                                    .bench_roots
                                    .insert(step.path.into(), frame.as_str().into());
                            } else if (op == bench::RUN_PATCH || op == bench::EVALUATE_DELTA)
                                && let Some(root) =
                                    bench_root_from_args(&step.operands["args"], &parent_roots)
                            {
                                state.bench_roots.insert(step.path.into(), root);
                            }
                        }
                    }
                    "let" => {
                        record_expr_bench_roots(
                            step.path,
                            &step.operands["expression"],
                            &parent_roots,
                            &mut state.bench_roots,
                        );
                    }
                    "revise" | "for" | "branch" | "match" | "subflow" | "parallel" => {
                        if !cp.exit_bench_roots.is_empty() {
                            rekey_bench_roots(
                                &cp.exit_bench_roots,
                                "$exit",
                                step.path,
                                &mut state.bench_roots,
                            );
                        }
                    }
                    _ => {}
                }
                let step_trust: String = match step.opcode {
                    "decide" => "HumanSigned".into(),
                    "call" => effects::call_result_trust(step, state)
                        .map_err(|err| Self::preflight_error(step, frame, state, collector, err))?,
                    "let" | "context" => {
                        if let Some(eff) = step.operands["effective_trust"].as_str() {
                            eff.to_owned()
                        } else if let Some(eff) = val
                            .get("filesystem")
                            .and_then(|f| f.get("effective_trust"))
                            .and_then(Value::as_str)
                        {
                            eff.to_owned()
                        } else if let Some(root) = reference_root(&step.operands["expression"])
                            .and_then(|k| state.value_trust.get(k))
                        {
                            root.clone()
                        } else {
                            "PolicyLiteral".into()
                        }
                    }
                    _ => "TaskOutput".into(),
                };
                state.value_trust.insert(step.path.into(), step_trust);
                state.values.insert(step.path.into(), val);
                let short = step.path.rsplit('/').next().unwrap_or(step.path);
                state.settled.insert(short.to_owned());
                PreflightCheckpointHit::Next
            }
            Control::Emit(val) => {
                collector.block_exit = Some(PreflightBlockExit::Emit(
                    (!collector.seen_unexecuted_call).then_some(val),
                ));
                PreflightCheckpointHit::ExitBlock
            }
            Control::Continue(val) => {
                collector.block_exit = Some(PreflightBlockExit::Continue(
                    (!collector.seen_unexecuted_call).then_some(val),
                ));
                PreflightCheckpointHit::ExitBlock
            }
            Control::Break(_) => {
                collector.block_exit = Some(PreflightBlockExit::Break);
                PreflightCheckpointHit::ExitBlock
            }
            Control::Cancelled(_) | Control::Escalated(_) => {
                collector.terminated = true;
                PreflightCheckpointHit::Terminated
            }
        })
    }

    fn preflight_subflow_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let mut sub_state = state.clone();
        sub_state.path = step.path.into();
        sub_state.exit_bench_roots.clear();
        let mut sub_unbound = collector.has_unbound_step;
        match self.values(&step.operands["args"], state) {
            Ok(values) => {
                sub_state
                    .values
                    .insert(format!("{}/$args", step.path), values);
            }
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                sub_unbound = true;
            }
        }
        let mut sub_collector = PreflightCollector {
            seen_unexecuted_call: collector.seen_unexecuted_call,
            has_unbound_step: sub_unbound,
            ..Default::default()
        };
        match self.preflight_unconditional_block(
            ops,
            step.path,
            &sub_state,
            journal,
            depth + 1,
            &mut sub_collector,
        ) {
            Ok(unconditional) => {
                let sub_exit = sub_collector.block_exit.take();
                let sub_had_unexecuted = sub_collector.seen_unexecuted_call;
                let sub_terminated = sub_collector.terminated;
                collector.merge_child_ok(sub_collector);
                if sub_terminated && !sub_had_unexecuted {
                    collector.terminated = true;
                } else {
                    match sub_exit {
                        Some(PreflightBlockExit::Emit(Some(val))) if !sub_had_unexecuted => {
                            collector.last_step_value = Some(val);
                        }
                        Some(
                            exit @ (PreflightBlockExit::Continue(_) | PreflightBlockExit::Break),
                        ) => {
                            collector.block_exit = Some(exit);
                        }
                        _ => {}
                    }
                }
                Ok(unconditional)
            }
            Err(mut failure) => {
                collector.prepend_to_failure(&mut failure);
                Err(failure)
            }
        }
    }

    fn preflight_nested_parallel_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let raw_arms = match array(&step.operands["arms"]) {
            Ok(arms) => arms,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        enum NestedParallelExit {
            Terminated,
            Block(PreflightBlockExit),
        }
        let mut all_unconditional = true;
        let mut any_unexecuted = collector.seen_unexecuted_call;
        let mut any_unbound = collector.has_unbound_step;
        let mut any_executed = false;
        let mut first_arm_exit: Option<NestedParallelExit> = None;
        let mut lane_regs: Vec<PreflightRegistrations> = Vec::with_capacity(raw_arms.len());
        let mut first_failure: Option<(usize, Box<PreflightFailure>)> = None;
        let mut unresolved_remote_launch: Option<FrameKey> = None;
        for (idx, arm) in raw_arms.iter().enumerate() {
            let arm_path = match string(&arm["path"]) {
                Ok(path) => path,
                Err(err) => {
                    if collector.should_propagate_eval_error(&err) {
                        return Err(Self::preflight_error(step, frame, state, collector, err));
                    }
                    return Ok(false);
                }
            };
            let Some(arm_step) = ops.iter().copied().find(|op| op.path == arm_path) else {
                if !collector.seen_unexecuted_call {
                    return Err(Self::preflight_error(
                        step,
                        frame,
                        state,
                        collector,
                        Error::Invalid("parallel arm"),
                    ));
                }
                return Ok(false);
            };
            let mut arm_collector = PreflightCollector {
                seen_unexecuted_call: collector.seen_unexecuted_call,
                has_unbound_step: collector.has_unbound_step,
                ..Default::default()
            };
            match self.preflight_arm_step(
                ops,
                arm_step,
                state,
                journal,
                depth + 1,
                &mut arm_collector,
            ) {
                Ok(unconditional) => {
                    any_unexecuted |= arm_collector.seen_unexecuted_call;
                    any_unbound |= arm_collector.has_unbound_step;
                    any_executed |= arm_collector.has_executed_evidence;
                    if first_arm_exit.is_none() {
                        if arm_collector.terminated {
                            first_arm_exit = Some(NestedParallelExit::Terminated);
                        } else if let Some(exit) = arm_collector.block_exit.take() {
                            first_arm_exit = Some(NestedParallelExit::Block(exit));
                        }
                    }
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = arm_collector.unresolved_remote_launch;
                    }
                    lane_regs.push(arm_collector.executed);
                    if !unconditional {
                        all_unconditional = false;
                    }
                }
                Err(mut failure) => {
                    any_executed |= failure.has_executed_evidence;
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = failure.unresolved_remote_launch.clone();
                    }
                    let replace = first_failure.as_ref().is_none_or(|(_, current)| {
                        error_stop_priority(&failure.error) > error_stop_priority(&current.error)
                    });
                    if replace {
                        if let Some((prev_idx, mut prev_failure)) = first_failure.take() {
                            lane_regs[prev_idx] =
                                std::mem::take(&mut prev_failure.executed_registrations);
                        }
                        lane_regs.push(PreflightRegistrations::default());
                        first_failure = Some((idx, failure));
                    } else {
                        lane_regs.push(std::mem::take(&mut failure.executed_registrations));
                    }
                }
            }
        }
        if let Some((fail_idx, mut failure)) = first_failure {
            if !matches!(
                failure.error,
                Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
            ) && let Some(unresolved_frame) = unresolved_remote_launch.as_ref()
            {
                failure.error = Error::UncertainDispatch {
                    frame: unresolved_frame.as_str().into(),
                    source: Box::new(failure.error),
                };
            }
            let mut merged_executed = PreflightRegistrations::default();
            let mut merged_all = PreflightRegistrations::default();
            let mut fail_all = Some(failure.take_all_registrations());
            for (idx, regs) in lane_regs.into_iter().enumerate() {
                if idx == fail_idx {
                    if let Some(all) = fail_all.take() {
                        merged_all.extend(all);
                    }
                } else {
                    merged_executed.extend(regs);
                }
            }
            failure.executed_registrations = merged_executed;
            failure.registrations = merged_all;
            failure.has_executed_evidence |= any_executed;
            if failure.unresolved_remote_launch.is_none() {
                failure.unresolved_remote_launch = unresolved_remote_launch;
            }
            collector.prepend_to_failure(&mut failure);
            return Err(failure);
        }
        if any_executed {
            collector.promote_pending();
            for regs in lane_regs {
                collector.executed.extend(regs);
            }
        }
        if collector.unresolved_remote_launch.is_none() {
            collector.unresolved_remote_launch = unresolved_remote_launch;
        }
        collector.seen_unexecuted_call |= any_unexecuted;
        collector.has_unbound_step |= any_unbound;
        match first_arm_exit {
            Some(NestedParallelExit::Terminated) if !any_unexecuted => {
                collector.terminated = true;
            }
            Some(NestedParallelExit::Block(exit)) => {
                collector.block_exit = Some(exit);
            }
            _ => {}
        }
        Ok(all_unconditional)
    }

    fn preflight_nested_for_each_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let args = step.operands;
        let items_val = match self.eval(&args["source"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let Some(items) = items_val.as_array() else {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for_each source"),
                ));
            }
            return Ok(false);
        };
        let max_items_val = match self.eval(&args["max_items"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let Some(max_items) = max_items_val.as_u64().filter(|count| {
            args["upper_bound"]
                .as_u64()
                .is_some_and(|max| *count <= max)
        }) else {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for_each max_items bound"),
                ));
            }
            return Ok(false);
        };
        if (items.len() as u64) > max_items {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for_each source exceeds max_items"),
                ));
            }
            return Ok(false);
        }
        let is_concurrent_inner = args["parallel"].as_u64().unwrap_or(1) > 1;
        let mut all_unconditional = true;
        let mut any_unexecuted = collector.seen_unexecuted_call;
        let mut any_unbound = collector.has_unbound_step;
        let mut any_executed = false;
        let mut any_terminated = false;
        let mut lane_regs: Vec<PreflightRegistrations> = Vec::with_capacity(items.len());
        let mut first_failure: Option<(usize, Box<PreflightFailure>)> = None;
        let mut unresolved_remote_launch: Option<FrameKey> = None;
        for (idx, item) in items.iter().enumerate() {
            let mut nested = state.clone();
            nested.epochs.push((step.path.into(), idx as u64));
            nested
                .values
                .insert(format!("{}/$item", step.path), item.clone());
            record_expr_bench_roots(
                &format!("{}/$item", step.path),
                &args["source"]["expression"],
                &state.bench_roots,
                &mut nested.bench_roots,
            );
            let mut iter_collector = PreflightCollector {
                seen_unexecuted_call: collector.seen_unexecuted_call,
                has_unbound_step: collector.has_unbound_step,
                ..Default::default()
            };
            let iter_result = match self.preflight_unconditional_block(
                ops,
                step.path,
                &nested,
                journal,
                depth + 1,
                &mut iter_collector,
            ) {
                Ok(_)
                    if matches!(
                        iter_collector.block_exit,
                        Some(PreflightBlockExit::Continue(_) | PreflightBlockExit::Break)
                    ) =>
                {
                    let iter_frame = nested.frame(step.path).unwrap_or_else(|_| {
                        FrameKey::new("fk1:$invalid").expect("static frame key")
                    });
                    Err(Self::preflight_error(
                        step,
                        iter_frame,
                        &nested,
                        &mut iter_collector,
                        Error::Invalid("for_each exit"),
                    ))
                }
                result => result,
            };
            match iter_result {
                Ok(unconditional) => {
                    any_unexecuted |= iter_collector.seen_unexecuted_call;
                    any_unbound |= iter_collector.has_unbound_step;
                    any_executed |= iter_collector.has_executed_evidence;
                    any_terminated |= iter_collector.terminated;
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = iter_collector.unresolved_remote_launch;
                    }
                    lane_regs.push(iter_collector.executed);
                    if !is_concurrent_inner && iter_collector.terminated {
                        break;
                    }
                    if !unconditional {
                        all_unconditional = false;
                        if !is_concurrent_inner {
                            break;
                        }
                    }
                }
                Err(mut failure) => {
                    any_executed |= failure.has_executed_evidence;
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = failure.unresolved_remote_launch.clone();
                    }
                    let replace = first_failure.as_ref().is_none_or(|(_, current)| {
                        error_stop_priority(&failure.error) > error_stop_priority(&current.error)
                    });
                    if replace {
                        if let Some((prev_idx, mut prev_failure)) = first_failure.take() {
                            lane_regs[prev_idx] =
                                std::mem::take(&mut prev_failure.executed_registrations);
                        }
                        lane_regs.push(PreflightRegistrations::default());
                        first_failure = Some((idx, failure));
                    } else {
                        lane_regs.push(std::mem::take(&mut failure.executed_registrations));
                    }
                }
            }
        }
        if let Some((fail_idx, mut failure)) = first_failure {
            if !matches!(
                failure.error,
                Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
            ) && let Some(unresolved_frame) = unresolved_remote_launch.as_ref()
            {
                failure.error = Error::UncertainDispatch {
                    frame: unresolved_frame.as_str().into(),
                    source: Box::new(failure.error),
                };
            }
            let mut merged_executed = PreflightRegistrations::default();
            let mut merged_all = PreflightRegistrations::default();
            let mut fail_all = Some(failure.take_all_registrations());
            for (idx, regs) in lane_regs.into_iter().enumerate() {
                if idx == fail_idx {
                    if let Some(all) = fail_all.take() {
                        merged_all.extend(all);
                    }
                } else {
                    merged_executed.extend(regs);
                }
            }
            failure.executed_registrations = merged_executed;
            failure.registrations = merged_all;
            failure.has_executed_evidence |= any_executed;
            if failure.unresolved_remote_launch.is_none() {
                failure.unresolved_remote_launch = unresolved_remote_launch;
            }
            collector.prepend_to_failure(&mut failure);
            return Err(failure);
        }
        if any_executed {
            collector.promote_pending();
            for regs in lane_regs {
                collector.executed.extend(regs);
            }
        }
        if collector.unresolved_remote_launch.is_none() {
            collector.unresolved_remote_launch = unresolved_remote_launch;
        }
        collector.seen_unexecuted_call |= any_unexecuted;
        collector.has_unbound_step |= any_unbound;
        if any_terminated && !any_unexecuted {
            collector.terminated = true;
        }
        Ok(all_unconditional)
    }

    fn preflight_revise_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let args = step.operands;
        let mut value = match self.eval(&args["initial"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let count_val = match self.eval(&args["max_iterations"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let Some(count) = count_val.as_u64().filter(|count| {
            args["upper_bound"]
                .as_u64()
                .is_some_and(|max| *count <= max)
        }) else {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("revise bound"),
                ));
            }
            return Ok(false);
        };
        if count == 0 {
            return self
                .preflight_revise_exhaustion(ops, step, &frame, state, journal, depth, collector);
        }
        let mut state_roots = BTreeMap::new();
        record_expr_bench_roots(
            "$state",
            &args["initial"]["expression"],
            &state.bench_roots,
            &mut state_roots,
        );
        for epoch in 0..count {
            let mut nested = state.clone();
            nested.epochs.push((step.path.into(), epoch));
            nested
                .values
                .insert(format!("{}/$state", step.path), value.clone());
            rekey_bench_roots(
                &state_roots,
                "$state",
                &format!("{}/$state", step.path),
                &mut nested.bench_roots,
            );
            let mut iter_collector = PreflightCollector {
                seen_unexecuted_call: collector.seen_unexecuted_call,
                has_unbound_step: collector.has_unbound_step,
                ..Default::default()
            };
            match self.preflight_unconditional_block(
                ops,
                step.path,
                &nested,
                journal,
                depth + 1,
                &mut iter_collector,
            ) {
                Ok(unconditional) => {
                    let block_exit = iter_collector.block_exit.take();
                    let iter_terminated = iter_collector.terminated;
                    let iter_had_unexecuted = iter_collector.seen_unexecuted_call;
                    collector.merge_child_ok(iter_collector);
                    if matches!(block_exit, Some(PreflightBlockExit::Emit(_))) {
                        let iter_frame = nested.frame(step.path).unwrap_or_else(|_| {
                            FrameKey::new("fk1:$invalid").expect("static frame key")
                        });
                        return Err(Self::preflight_error(
                            step,
                            iter_frame,
                            &nested,
                            collector,
                            Error::Invalid("revise exit"),
                        ));
                    }
                    if iter_terminated {
                        if !iter_had_unexecuted {
                            collector.terminated = true;
                        }
                        return Ok(true);
                    }
                    if !unconditional {
                        return Ok(false);
                    }
                    match block_exit {
                        Some(PreflightBlockExit::Break) => {
                            return Ok(true);
                        }
                        Some(PreflightBlockExit::Continue(Some(next))) if !iter_had_unexecuted => {
                            value = next;
                            state_roots.clear();
                        }
                        Some(PreflightBlockExit::Continue(_)) => {
                            return Ok(false);
                        }
                        None if !iter_had_unexecuted => {
                            let iter_frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            return Err(Self::preflight_error(
                                step,
                                iter_frame,
                                &nested,
                                collector,
                                Error::Invalid("revise exit"),
                            ));
                        }
                        None => {
                            return Ok(false);
                        }
                        Some(PreflightBlockExit::Emit(_)) => unreachable!("handled above"),
                    }
                }
                Err(mut failure) => {
                    collector.prepend_to_failure(&mut failure);
                    return Err(failure);
                }
            }
        }
        self.preflight_revise_exhaustion(ops, step, &frame, state, journal, depth, collector)
    }

    fn preflight_for_fold_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let args = step.operands;
        let items_val = match self.eval(&args["source"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let Some(items) = items_val.as_array() else {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for source"),
                ));
            }
            return Ok(false);
        };
        let max_items_val = match self.eval(&args["max_items"]["expression"], state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let Some(max_items) = max_items_val.as_u64().filter(|count| {
            args["upper_bound"]
                .as_u64()
                .is_some_and(|max| *count <= max)
        }) else {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for max_items bound"),
                ));
            }
            return Ok(false);
        };
        if (items.len() as u64) > max_items {
            if !collector.seen_unexecuted_call {
                return Err(Self::preflight_error(
                    step,
                    frame,
                    state,
                    collector,
                    Error::Invalid("for source exceeds max_items"),
                ));
            }
            return Ok(false);
        }
        let acc_init = &args["accumulator"][2]["expression"];
        let mut acc = match self.eval(acc_init, state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        if items.is_empty() {
            return Ok(true);
        }
        let mut acc_roots = BTreeMap::new();
        record_expr_bench_roots("$acc", acc_init, &state.bench_roots, &mut acc_roots);
        for (index, item) in items.iter().enumerate() {
            let mut nested = state.clone();
            nested.epochs.push((step.path.into(), index as u64));
            nested
                .values
                .insert(format!("{}/$item", step.path), item.clone());
            record_expr_bench_roots(
                &format!("{}/$item", step.path),
                &args["source"]["expression"],
                &state.bench_roots,
                &mut nested.bench_roots,
            );
            nested
                .values
                .insert(format!("{}/$acc", step.path), acc.clone());
            rekey_bench_roots(
                &acc_roots,
                "$acc",
                &format!("{}/$acc", step.path),
                &mut nested.bench_roots,
            );
            let mut iter_collector = PreflightCollector {
                seen_unexecuted_call: collector.seen_unexecuted_call,
                has_unbound_step: collector.has_unbound_step,
                ..Default::default()
            };
            match self.preflight_unconditional_block(
                ops,
                step.path,
                &nested,
                journal,
                depth + 1,
                &mut iter_collector,
            ) {
                Ok(unconditional) => {
                    let block_exit = iter_collector.block_exit.take();
                    let iter_terminated = iter_collector.terminated;
                    let iter_had_unexecuted = iter_collector.seen_unexecuted_call;
                    collector.merge_child_ok(iter_collector);
                    if iter_terminated {
                        if !iter_had_unexecuted {
                            collector.terminated = true;
                        }
                        return Ok(true);
                    }
                    if !unconditional {
                        return Ok(false);
                    }
                    match block_exit {
                        Some(PreflightBlockExit::Break) => {
                            return Ok(true);
                        }
                        Some(
                            PreflightBlockExit::Emit(Some(next))
                            | PreflightBlockExit::Continue(Some(next)),
                        ) if !iter_had_unexecuted => {
                            acc = next;
                            acc_roots.clear();
                        }
                        Some(PreflightBlockExit::Emit(_) | PreflightBlockExit::Continue(_)) => {
                            return Ok(false);
                        }
                        None if !iter_had_unexecuted => {
                            let iter_frame = nested.frame(step.path).unwrap_or_else(|_| {
                                FrameKey::new("fk1:$invalid").expect("static frame key")
                            });
                            return Err(Self::preflight_error(
                                step,
                                iter_frame,
                                &nested,
                                collector,
                                Error::Invalid("for exit"),
                            ));
                        }
                        None => {
                            return Ok(false);
                        }
                    }
                }
                Err(mut failure) => {
                    collector.prepend_to_failure(&mut failure);
                    return Err(failure);
                }
            }
        }
        Ok(true)
    }

    fn preflight_monitor_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if !collector.seen_unexecuted_call {
            let bounds_res: Result<()> = (|| {
                let max_events_upper = step.operands["max_events_upper"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or(Error::Invalid("monitor max_events_upper"))?;
                let _ = self
                    .eval(&step.operands["max_events"]["expression"], state)?
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= max_events_upper)
                    .ok_or(Error::Invalid("monitor max_events"))?;
                if !step.operands["max_polls"].is_null() {
                    let upper = step.operands["max_polls_upper"]
                        .as_u64()
                        .filter(|n| *n > 0)
                        .ok_or(Error::Invalid("monitor max_polls_upper"))?;
                    let _ = self
                        .eval(&step.operands["max_polls"]["expression"], state)?
                        .as_u64()
                        .filter(|n| *n > 0 && *n <= upper)
                        .ok_or(Error::Invalid("monitor max_polls"))?;
                }
                Ok(())
            })();
            if let Err(err) = bounds_res
                && collector.should_propagate_eval_error(&err)
            {
                return Err(Self::preflight_error(step, frame, state, collector, err));
            }
        }
        if let Some(epoch) = journal
            .store
            .with(|store| store.monitor_epoch(journal.run_id, &frame))
            .map_err(|err| {
                Self::preflight_error(step, frame.clone(), state, collector, err.into())
            })?
        {
            for index in 0..epoch.diff_epoch {
                let epoch_frame =
                    FrameKey::new(format!("{}@{index}", frame.as_str())).map_err(|err| {
                        Self::preflight_error(step, frame.clone(), state, collector, err.into())
                    })?;
                if let Some(bytes) = journal
                    .store
                    .with(|store| store.checkpoint(journal.run_id, &epoch_frame))
                    .map_err(|err| {
                        Self::preflight_error(
                            step,
                            epoch_frame.clone(),
                            state,
                            collector,
                            err.into(),
                        )
                    })?
                {
                    let cp = Checkpoint::decode(&bytes).map_err(|err| {
                        Self::preflight_error(step, epoch_frame.clone(), state, collector, err)
                    })?;
                    collector.record_checkpoint(&cp);
                }
            }
            match epoch.phase {
                crate::storage::MonitorPhase::Completed => {
                    let outcome = epoch.outcome.ok_or_else(|| {
                        Self::preflight_error(
                            step,
                            frame.clone(),
                            state,
                            collector,
                            Error::Invalid(RECORDED_SHAPE),
                        )
                    })?;
                    if !collector.seen_unexecuted_call {
                        collector.promote_pending();
                        if matches!(
                            outcome,
                            crate::storage::MonitorOutcome::Cancelled
                                | crate::storage::MonitorOutcome::Escalated
                        ) {
                            collector.terminated = true;
                        }
                    }
                    return Ok(true);
                }
                crate::storage::MonitorPhase::Phase2Running => {
                    let ev_bytes = epoch.ev_payload.as_ref().ok_or_else(|| {
                        Self::preflight_error(
                            step,
                            frame.clone(),
                            state,
                            collector,
                            Error::Invalid(RECORDED_SHAPE),
                        )
                    })?;
                    let ev_ref = epoch.ev_payload_ref.as_deref().ok_or_else(|| {
                        Self::preflight_error(
                            step,
                            frame.clone(),
                            state,
                            collector,
                            Error::Invalid(RECORDED_SHAPE),
                        )
                    })?;
                    if crate::approval::encoding::hash(ev_bytes) != ev_ref {
                        return Err(Self::preflight_error(
                            step,
                            frame,
                            state,
                            collector,
                            Error::Invalid("monitor ev_payload digest mismatch"),
                        ));
                    }
                    let ev_value: Value = serde_json::from_slice(ev_bytes).map_err(|err| {
                        Self::preflight_error(step, frame.clone(), state, collector, err.into())
                    })?;
                    if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
                        return Ok(false);
                    }
                    if let Some(handler_path) = step.operands["handler_path"].as_str()
                        && let Ok(event_binding) = string(&step.operands["event_binding"])
                    {
                        let mut phase2_state = state.clone();
                        phase2_state
                            .epochs
                            .push((step.path.to_owned(), epoch.diff_epoch));
                        phase2_state
                            .values
                            .insert(event_binding.to_owned(), ev_value);
                        let mut handler_collector = PreflightCollector {
                            seen_unexecuted_call: collector.seen_unexecuted_call,
                            has_unbound_step: collector.has_unbound_step,
                            ..Default::default()
                        };
                        match self.preflight_unconditional_block(
                            ops,
                            handler_path,
                            &phase2_state,
                            journal,
                            depth + 1,
                            &mut handler_collector,
                        ) {
                            Ok(_) => {
                                let invalid_exit = handler_collector.block_exit.is_some();
                                collector.merge_child_ok(handler_collector);
                                if invalid_exit {
                                    return Err(Self::preflight_error(
                                        step,
                                        frame,
                                        state,
                                        collector,
                                        Error::Invalid("monitor on_event exit"),
                                    ));
                                }
                            }
                            Err(mut failure) => {
                                collector.prepend_to_failure(&mut failure);
                                return Err(failure);
                            }
                        }
                    }
                    return Ok(false);
                }
                crate::storage::MonitorPhase::Phase1Idle => {}
            }
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        if let Err(error) = self.preflight_watch_adapter(
            step,
            state,
            journal,
            !collector.seen_unexecuted_call,
            collector.has_unbound_step,
        ) {
            return Err(Self::preflight_error(step, frame, state, collector, error));
        }
        collector.seen_unexecuted_call = true;
        collector.has_unbound_step = true;
        Ok(false)
    }

    fn preflight_branch_or_match_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            return Ok(true);
        }
        if depth >= MAX_PREFLIGHT_SUBFLOW_DEPTH {
            return Ok(false);
        }
        let args = step.operands;
        let subject_expr = &args["subject"]["expression"];
        let subject_type = &args["subject"]["ty"];
        let subject = match self.eval(subject_expr, state) {
            Ok(val) => val,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        let arms = match array(&args["arms"]) {
            Ok(arms) => arms,
            Err(err) => {
                if collector.should_propagate_eval_error(&err) {
                    return Err(Self::preflight_error(step, frame, state, collector, err));
                }
                return Ok(false);
            }
        };
        for arm in arms {
            let path = match string(&arm["body"]) {
                Ok(path) => path,
                Err(err) => {
                    if collector.should_propagate_eval_error(&err) {
                        return Err(Self::preflight_error(step, frame, state, collector, err));
                    }
                    return Ok(false);
                }
            };
            let guard = &arm["guard"];
            let mut arm_state = state.clone();
            arm_state.path = step.path.into();
            arm_state.exit_bench_roots.clear();
            let matched = if let Some(when) = guard.get("when") {
                let val = match self.eval(&when["expression"], state) {
                    Ok(val) => val,
                    Err(err) => {
                        if collector.should_propagate_eval_error(&err) {
                            return Err(Self::preflight_error(step, frame, state, collector, err));
                        }
                        return Ok(false);
                    }
                };
                match boolean(&val) {
                    Ok(cond) => cond,
                    Err(err) => {
                        if collector.should_propagate_eval_error(&err) {
                            return Err(Self::preflight_error(step, frame, state, collector, err));
                        }
                        return Ok(false);
                    }
                }
            } else {
                match match_pattern(
                    guard,
                    &subject,
                    subject_type,
                    subject_expr,
                    path,
                    &mut arm_state,
                ) {
                    Ok(cond) => cond,
                    Err(err) => {
                        if collector.should_propagate_eval_error(&err) {
                            return Err(Self::preflight_error(step, frame, state, collector, err));
                        }
                        return Ok(false);
                    }
                }
            };
            if matched {
                let mut arm_collector = PreflightCollector {
                    seen_unexecuted_call: collector.seen_unexecuted_call,
                    has_unbound_step: collector.has_unbound_step,
                    ..Default::default()
                };
                return match self.preflight_unconditional_block(
                    ops,
                    path,
                    &arm_state,
                    journal,
                    depth + 1,
                    &mut arm_collector,
                ) {
                    Ok(unconditional) => {
                        let arm_exit = arm_collector.block_exit.take();
                        let arm_had_unexecuted = arm_collector.seen_unexecuted_call;
                        let arm_terminated = arm_collector.terminated;
                        collector.merge_child_ok(arm_collector);
                        if arm_terminated && !arm_had_unexecuted {
                            collector.terminated = true;
                        } else {
                            match arm_exit {
                                Some(PreflightBlockExit::Emit(Some(val)))
                                    if !arm_had_unexecuted =>
                                {
                                    collector.last_step_value = Some(val);
                                }
                                Some(
                                    exit @ (PreflightBlockExit::Continue(_)
                                    | PreflightBlockExit::Break),
                                ) => {
                                    collector.block_exit = Some(exit);
                                }
                                _ => {}
                            }
                        }
                        Ok(unconditional)
                    }
                    Err(mut failure) => {
                        collector.prepend_to_failure(&mut failure);
                        Err(failure)
                    }
                };
            }
        }
        Ok(true)
    }

    fn preflight_arm_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        depth: usize,
        collector: &mut PreflightCollector,
    ) -> std::result::Result<bool, Box<PreflightFailure>> {
        let inline_approval =
            self.preflight_inline_approval(ops, step, state, journal, depth, collector)?;
        let hook_start = if matches!(
            inline_approval,
            PreflightInlineApproval::Exit | PreflightInlineApproval::Pending
        ) {
            PreflightHookOutcome::Continue
        } else {
            self.preflight_step_hooks(ops, "on_step_start", step, state, journal, depth, collector)?
        };
        if matches!(hook_start, PreflightHookOutcome::ExitBlock) {
            return Ok(true);
        }
        let (frame, maybe_cp) =
            Self::load_preflight_checkpoint(ops, step, state, journal, collector)?;
        if let Some(cp) = maybe_cp {
            collector.record_checkpoint(&cp);
            if matches!(inline_approval, PreflightInlineApproval::Exit) {
                collector.terminated = true;
                return Ok(true);
            }
            match &cp.control {
                Control::Cancelled(_) | Control::Escalated(_) => {
                    collector.terminated = true;
                    return Ok(true);
                }
                Control::Emit(val) => {
                    collector.block_exit = Some(PreflightBlockExit::Emit(
                        (!collector.seen_unexecuted_call).then(|| val.clone()),
                    ));
                }
                Control::Continue(val) => {
                    collector.block_exit = Some(PreflightBlockExit::Continue(
                        (!collector.seen_unexecuted_call).then(|| val.clone()),
                    ));
                }
                Control::Break(_) => {
                    collector.block_exit = Some(PreflightBlockExit::Break);
                }
                Control::Next | Control::Bind(_) => {}
            }
            return match self.preflight_step_hooks(
                ops,
                "on_step_complete",
                step,
                state,
                journal,
                depth,
                collector,
            )? {
                PreflightHookOutcome::Continue => Ok(true),
                PreflightHookOutcome::ExitBlock => {
                    collector.block_exit = None;
                    collector.terminated = true;
                    Ok(true)
                }
                PreflightHookOutcome::Incomplete => Ok(false),
            };
        }
        if matches!(inline_approval, PreflightInlineApproval::Exit) {
            collector.terminated = true;
            return Ok(true);
        }
        if matches!(inline_approval, PreflightInlineApproval::Incomplete)
            || matches!(hook_start, PreflightHookOutcome::Incomplete)
        {
            return Ok(false);
        }
        let completed = match PreflightOpcode::parse(step.opcode) {
            Some(PreflightOpcode::Policy | PreflightOpcode::Limits) => true,
            Some(PreflightOpcode::Memory) => {
                let mut arm_state = state.clone();
                self.preflight_memory_step(step, &mut arm_state, journal, collector)?;
                true
            }
            Some(PreflightOpcode::Let) => {
                let mut arm_state = state.clone();
                self.preflight_let_step(step, &mut arm_state, collector)?;
                true
            }
            Some(PreflightOpcode::Context) => {
                let mut arm_state = state.clone();
                self.preflight_context_step(step, &mut arm_state, journal, collector)?;
                true
            }
            Some(PreflightOpcode::Outputs) => {
                let mut arm_state = state.clone();
                self.preflight_outputs_step(step, &mut arm_state, collector)?;
                true
            }
            Some(PreflightOpcode::Call) => {
                match self.preflight_call_adapter(
                    ops,
                    step,
                    state,
                    journal,
                    !collector.seen_unexecuted_call,
                    collector.has_unbound_step,
                    &mut collector.unresolved_remote_launch,
                ) {
                    Ok(true) => {
                        collector.seen_unexecuted_call = true;
                        collector.has_unbound_step = true;
                        true
                    }
                    Ok(false) => false,
                    Err(error) => {
                        return Err(Self::preflight_error(step, frame, state, collector, error));
                    }
                }
            }
            Some(PreflightOpcode::Decide) => {
                let outcome =
                    self.preflight_decide_step(ops, step, state, journal, depth, collector)?;
                if matches!(outcome, decision::PreflightDecideOutcome::Unsatisfiable) {
                    collector.terminated = true;
                    return Ok(true);
                }
                false
            }
            Some(PreflightOpcode::Grant) => {
                let outcome =
                    self.preflight_grant_step(ops, step, state, journal, depth, collector)?;
                if matches!(outcome, decision::PreflightDecideOutcome::Unsatisfiable) {
                    collector.terminated = true;
                    return Ok(true);
                }
                if step.operands["authority"]["kind"] == "owner_group" {
                    collector.has_unbound_step = true;
                    true
                } else {
                    false
                }
            }
            Some(PreflightOpcode::Subflow) => {
                self.preflight_subflow_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::Parallel) => {
                self.preflight_nested_parallel_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::ForEach) => {
                self.preflight_nested_for_each_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::Revise) => {
                self.preflight_revise_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::For) => {
                self.preflight_for_fold_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::Monitor) => {
                self.preflight_monitor_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::Branch | PreflightOpcode::Match) => {
                self.preflight_branch_or_match_step(ops, step, state, journal, depth, collector)?
            }
            Some(PreflightOpcode::Require) => {
                self.preflight_require_step(step, state, collector)?
            }
            Some(PreflightOpcode::Emit | PreflightOpcode::Yield) => {
                self.preflight_emit_or_yield_step(step, state, collector)?;
                true
            }
            Some(PreflightOpcode::Continue) => {
                self.preflight_continue_step(step, state, collector)?;
                true
            }
            Some(PreflightOpcode::Break) => {
                self.preflight_break_step(step, state, collector)?;
                true
            }
            Some(PreflightOpcode::Abort | PreflightOpcode::Escalate) => {
                self.preflight_abort_or_escalate_step(step, state, collector)?;
                false
            }
            Some(
                PreflightOpcode::Hook | PreflightOpcode::Obligation | PreflightOpcode::Cleanup,
            )
            | None => {
                if !collector.seen_unexecuted_call {
                    return Err(Self::preflight_error(
                        step,
                        frame,
                        state,
                        collector,
                        Error::Unavailable(step.opcode.into()),
                    ));
                }
                false
            }
        };
        if !completed {
            return Ok(false);
        }
        match self
            .preflight_uncheckpointed_step_complete(ops, step, state, journal, depth, collector)?
        {
            PreflightHookOutcome::Continue | PreflightHookOutcome::ExitBlock => Ok(true),
            PreflightHookOutcome::Incomplete => Ok(false),
        }
    }

    fn preflight_parallel_arms(
        &self,
        ops: &[Step<'_>],
        barrier_frame: &FrameKey,
        arms: &[ParallelArmSpec<'_>],
        state: &State,
        journal: &Journal<'_, '_, '_>,
        preflight_all_when_clean: bool,
    ) -> std::result::Result<PreflightBarrierPlan, Box<PreflightFailure>> {
        if !journal.in_teardown
            && journal
                .saved_body_failure
                .is_some_and(|saved| &saved.frame == barrier_frame)
        {
            return Ok(PreflightBarrierPlan::default());
        }
        let unresolved_requests = match effects::preflight_unresolved_remote_launches_under_barrier(
            journal,
            barrier_frame,
        ) {
            Ok(found) => found,
            Err(error) => {
                return Err(Box::new(PreflightFailure {
                    frame: barrier_frame.clone(),
                    target: String::new(),
                    state: state.clone(),
                    executed_registrations: PreflightRegistrations::default(),
                    registrations: PreflightRegistrations::default(),
                    has_executed_evidence: false,
                    unresolved_remote_launch: None,
                    error,
                }));
            }
        };
        if !preflight_all_when_clean && unresolved_requests.is_empty() {
            return Ok(PreflightBarrierPlan::default());
        }
        let mut unresolved_remote_launch = unresolved_requests.first().map(|req| req.frame.clone());
        let mut lane_regs: Vec<PreflightRegistrations> = Vec::with_capacity(arms.len());
        let mut timeout_hooks: Vec<LaneTimeoutHooks> = Vec::new();
        let mut first_failure: Option<(usize, Box<PreflightFailure>)> = None;
        for (idx, arm) in arms.iter().enumerate() {
            let mut arm_collector = PreflightCollector::default();
            match self.preflight_arm_step(ops, arm.step, state, journal, 0, &mut arm_collector) {
                Ok(_) => {
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = arm_collector.unresolved_remote_launch;
                    }
                    let arm_timeout_hooks: Vec<(String, String, State)> = arm_collector
                        .executed
                        .event_hooks
                        .iter()
                        .chain(arm_collector.pending.event_hooks.iter())
                        .filter(|(_, kind, _)| kind == "on_timeout")
                        .cloned()
                        .collect();
                    if !arm_timeout_hooks.is_empty()
                        && let Ok(arm_frame) = state.frame(arm.step.path)
                    {
                        timeout_hooks.push((arm_frame.as_str().to_owned(), arm_timeout_hooks));
                    }
                    lane_regs.push(arm_collector.executed);
                }
                Err(mut failure) => {
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = failure.unresolved_remote_launch.clone();
                    }
                    let replace = first_failure.as_ref().is_none_or(|(_, current)| {
                        error_stop_priority(&failure.error) > error_stop_priority(&current.error)
                    });
                    if replace {
                        if let Some((prev_idx, mut prev_failure)) = first_failure.take() {
                            lane_regs[prev_idx] =
                                std::mem::take(&mut prev_failure.executed_registrations);
                        }
                        lane_regs.push(PreflightRegistrations::default());
                        first_failure = Some((idx, failure));
                    } else {
                        lane_regs.push(std::mem::take(&mut failure.executed_registrations));
                    }
                }
            }
        }
        if let Some((fail_idx, mut failure)) = first_failure {
            if !matches!(
                failure.error,
                Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
            ) && let Some(unresolved_frame) = unresolved_remote_launch.as_ref()
            {
                failure.error = Error::UncertainDispatch {
                    frame: unresolved_frame.as_str().into(),
                    source: Box::new(failure.error),
                };
            }
            let mut combined = PreflightRegistrations::default();
            let mut fail_all = Some(failure.take_all_registrations());
            for (idx, regs) in lane_regs.into_iter().enumerate() {
                if idx == fail_idx {
                    if let Some(all) = fail_all.take() {
                        combined.extend(all);
                    }
                } else {
                    combined.extend(regs);
                }
            }
            failure.executed_registrations = PreflightRegistrations::default();
            failure.registrations = combined;
            if failure.unresolved_remote_launch.is_none() {
                failure.unresolved_remote_launch = unresolved_remote_launch;
            }
            return Err(failure);
        }
        Ok(PreflightBarrierPlan {
            reconcile: unresolved_requests,
            timeout_hooks,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn preflight_for_each_items(
        &self,
        ops: &[Step<'_>],
        barrier_frame: &FrameKey,
        path: &str,
        args: &Value,
        items: &[Value],
        state: &State,
        journal: &Journal<'_, '_, '_>,
        preflight_all_when_clean: bool,
    ) -> std::result::Result<PreflightBarrierPlan, Box<PreflightFailure>> {
        if !journal.in_teardown
            && journal
                .saved_body_failure
                .is_some_and(|saved| &saved.frame == barrier_frame)
        {
            return Ok(PreflightBarrierPlan::default());
        }
        let unresolved_requests = match effects::preflight_unresolved_remote_launches_under_barrier(
            journal,
            barrier_frame,
        ) {
            Ok(found) => found,
            Err(error) => {
                return Err(Box::new(PreflightFailure {
                    frame: barrier_frame.clone(),
                    target: String::new(),
                    state: state.clone(),
                    executed_registrations: PreflightRegistrations::default(),
                    registrations: PreflightRegistrations::default(),
                    has_executed_evidence: false,
                    unresolved_remote_launch: None,
                    error,
                }));
            }
        };
        if !preflight_all_when_clean && unresolved_requests.is_empty() {
            return Ok(PreflightBarrierPlan::default());
        }
        let mut unresolved_remote_launch = unresolved_requests.first().map(|req| req.frame.clone());
        let mut lane_regs: Vec<PreflightRegistrations> = Vec::with_capacity(items.len());
        let mut timeout_hooks: Vec<LaneTimeoutHooks> = Vec::new();
        let mut first_failure: Option<(usize, Box<PreflightFailure>)> = None;
        for (idx, item) in items.iter().enumerate() {
            let mut nested = state.clone();
            nested.epochs.push((path.into(), idx as u64));
            nested.values.insert(format!("{path}/$item"), item.clone());
            record_expr_bench_roots(
                &format!("{path}/$item"),
                &args["source"]["expression"],
                &state.bench_roots,
                &mut nested.bench_roots,
            );
            let mut iter_collector = PreflightCollector::default();
            let iter_result = match self.preflight_unconditional_block(
                ops,
                path,
                &nested,
                journal,
                0,
                &mut iter_collector,
            ) {
                Ok(_)
                    if matches!(
                        iter_collector.block_exit,
                        Some(PreflightBlockExit::Continue(_) | PreflightBlockExit::Break)
                    ) =>
                {
                    let iter_frame = FrameKey::new(format!("{}@{idx}", barrier_frame.as_str()))
                        .unwrap_or_else(|_| barrier_frame.clone());
                    let target = path.rsplit('/').next().unwrap_or(path).to_owned();
                    Err(Box::new(PreflightFailure {
                        frame: iter_frame,
                        target,
                        state: nested.clone(),
                        executed_registrations: std::mem::take(&mut iter_collector.executed),
                        registrations: std::mem::take(&mut iter_collector.pending),
                        has_executed_evidence: iter_collector.has_executed_evidence,
                        unresolved_remote_launch: iter_collector.unresolved_remote_launch.take(),
                        error: Error::Invalid("for_each exit"),
                    }))
                }
                result => result,
            };
            match iter_result {
                Ok(_) => {
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = iter_collector.unresolved_remote_launch;
                    }
                    let iter_timeout_hooks: Vec<(String, String, State)> = iter_collector
                        .executed
                        .event_hooks
                        .iter()
                        .chain(iter_collector.pending.event_hooks.iter())
                        .filter(|(_, kind, _)| kind == "on_timeout")
                        .cloned()
                        .collect();
                    if !iter_timeout_hooks.is_empty() {
                        timeout_hooks.push((
                            format!("{}@{idx}", barrier_frame.as_str()),
                            iter_timeout_hooks,
                        ));
                    }
                    lane_regs.push(iter_collector.executed);
                }
                Err(mut failure) => {
                    if unresolved_remote_launch.is_none() {
                        unresolved_remote_launch = failure.unresolved_remote_launch.clone();
                    }
                    let replace = first_failure.as_ref().is_none_or(|(_, current)| {
                        error_stop_priority(&failure.error) > error_stop_priority(&current.error)
                    });
                    if replace {
                        if let Some((prev_idx, mut prev_failure)) = first_failure.take() {
                            lane_regs[prev_idx] =
                                std::mem::take(&mut prev_failure.executed_registrations);
                        }
                        lane_regs.push(PreflightRegistrations::default());
                        first_failure = Some((idx, failure));
                    } else {
                        lane_regs.push(std::mem::take(&mut failure.executed_registrations));
                    }
                }
            }
        }
        if let Some((fail_idx, mut failure)) = first_failure {
            if !matches!(
                failure.error,
                Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
            ) && let Some(unresolved_frame) = unresolved_remote_launch.as_ref()
            {
                failure.error = Error::UncertainDispatch {
                    frame: unresolved_frame.as_str().into(),
                    source: Box::new(failure.error),
                };
            }
            let mut combined = PreflightRegistrations::default();
            let mut fail_all = Some(failure.take_all_registrations());
            for (idx, regs) in lane_regs.into_iter().enumerate() {
                if idx == fail_idx {
                    if let Some(all) = fail_all.take() {
                        combined.extend(all);
                    }
                } else {
                    combined.extend(regs);
                }
            }
            failure.executed_registrations = PreflightRegistrations::default();
            failure.registrations = combined;
            if failure.unresolved_remote_launch.is_none() {
                failure.unresolved_remote_launch = unresolved_remote_launch;
            }
            return Err(failure);
        }
        Ok(PreflightBarrierPlan {
            reconcile: unresolved_requests,
            timeout_hooks,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn fire_phase1_timeout_hooks(
        &self,
        ops: &[Step<'_>],
        timed_out: &[(FrameKey, String)],
        lane_timeout_hooks: &[LaneTimeoutHooks],
        state: &State,
        barrier_epoch: Option<u64>,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        for (frame, step_name) in timed_out {
            let mut pushed_barrier = false;
            let mut orig_hook_len = 0usize;
            if let Some(entry) = journal.as_mut() {
                orig_hook_len = entry.event_hooks.len();
                for (prefix, hooks) in lane_timeout_hooks {
                    let s = frame.as_str();
                    let matches_lane = s == prefix
                        || s.strip_prefix(prefix.as_str())
                            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('@'));
                    if matches_lane {
                        for hook in hooks {
                            if !entry
                                .event_hooks
                                .iter()
                                .any(|(p, k, _)| p == &hook.0 && k == &hook.1)
                            {
                                entry.event_hooks.push(hook.clone());
                            }
                        }
                    }
                }
                if let Some(epoch) = barrier_epoch {
                    let scope = if let Some(parent) = entry.barriers.last() {
                        BarrierScope::new_nested(parent)
                    } else {
                        BarrierScope::new(epoch)
                    };
                    entry.barriers.push(scope);
                    pushed_barrier = true;
                }
            }
            let hook_res = self.fire_hooks(ops, "on_timeout", step_name, frame, state, journal);
            if let Some(entry) = journal.as_mut() {
                if pushed_barrier {
                    entry.barriers.pop();
                }
                entry.event_hooks.truncate(orig_hook_len);
                entry.uncertain_remote_mutation = true;
            }
            if let Err(hook_err) = hook_res {
                return Err(if hook_err.stops_teardown() {
                    hook_err
                } else {
                    Error::UncertainDispatch {
                        frame: frame.as_str().into(),
                        source: Box::new(hook_err),
                    }
                });
            }
        }
        Ok(())
    }

    /// Phase-1 reconciliation-only pass: reconciles ONLY the persisted
    /// unresolved `RemoteMutation` launches under a concurrent barrier
    /// (bounded by `max_concurrency`) without advancing any lane into
    /// subsequent unlaunched calls, watches, or hooks. Returns `Ok(())` only
    /// once every recorded launch has reconciled to `Completed` (or a
    /// deterministic `reconcile_active_bound_ms == 0` `TimedOut` wait) in `Store`.
    #[allow(clippy::too_many_arguments)]
    fn reconcile_unresolved_remote_launches(
        &self,
        ops: &[Step<'_>],
        plan: &PreflightBarrierPlan,
        max_concurrency: u64,
        fail_fast: bool,
        state: &State,
        barrier_epoch: Option<u64>,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        let requests = &plan.reconcile;
        if requests.is_empty() {
            return Ok(());
        }
        let (store, exec, parent_batch_cancel, seq_call_cancellation) = {
            let Some(parent_journal) = journal.as_ref() else {
                return Ok(());
            };
            let Some(exec) = parent_journal.execution else {
                return Ok(());
            };
            (
                parent_journal.store,
                exec,
                parent_journal.batch_cancel.clone(),
                parent_journal
                    .call_cancellation()
                    .unwrap_or_else(|| exec.host.cancellation()),
            )
        };
        let worker_count = usize::try_from(max_concurrency)
            .unwrap_or(requests.len())
            .min(requests.len())
            .max(1);
        let host_cancelled = || exec.host.cancellation().load(Ordering::Acquire);
        let parent_batch_cancelled = || {
            parent_batch_cancel
                .as_deref()
                .is_some_and(|cancel| cancel.load(Ordering::Acquire))
        };
        let parent_cancelled = || host_cancelled() || parent_batch_cancelled();
        let run_deadline_expired =
            || matches!(store.with(|store| exec.time(store)), Err(Error::Deadline));
        if worker_count == 1 {
            let mut other_best: Option<Error> = None;
            let mut timed_out_best: Option<Error> = None;
            let mut timed_out_ambiguous: Vec<(FrameKey, String)> = Vec::new();
            let mut any_other_unresolved = false;
            let mut first_unstarted_frame: Option<&FrameKey> = None;
            for (idx, req) in requests.iter().enumerate() {
                if parent_cancelled() {
                    any_other_unresolved = true;
                    if first_unstarted_frame.is_none() {
                        first_unstarted_frame = Some(&req.frame);
                    }
                    break;
                }
                match effects::reconcile_unresolved_remote_launch(
                    ops,
                    req,
                    store,
                    exec,
                    seq_call_cancellation,
                ) {
                    Ok(effects::Phase1LaunchOutcome::Settled) => {}
                    Ok(effects::Phase1LaunchOutcome::TimedOutAmbiguous { frame, step_name }) => {
                        let err = Error::UnknownOutcome(frame.as_str().into());
                        timed_out_ambiguous.push((frame, step_name));
                        if timed_out_best
                            .as_ref()
                            .is_none_or(|cur| error_stop_priority(&err) > error_stop_priority(cur))
                        {
                            timed_out_best = Some(err);
                        }
                    }
                    Err(err) => {
                        any_other_unresolved = true;
                        let is_parked = matches!(err, Error::Suspended(_));
                        if other_best
                            .as_ref()
                            .is_none_or(|cur| error_stop_priority(&err) > error_stop_priority(cur))
                        {
                            other_best = Some(err);
                        }
                        if fail_fast && !is_parked {
                            if idx + 1 < requests.len() && first_unstarted_frame.is_none() {
                                first_unstarted_frame = Some(&requests[idx + 1].frame);
                            }
                            break;
                        }
                    }
                }
            }
            if let Some(unstarted_frame) = first_unstarted_frame
                && (parent_cancelled() || (other_best.is_none() && timed_out_best.is_none()))
            {
                let cancel_err = Error::UncertainDispatch {
                    frame: unstarted_frame.as_str().into(),
                    source: Box::new(Error::Deadline),
                };
                if other_best
                    .as_ref()
                    .is_none_or(|cur| error_stop_priority(&cancel_err) > error_stop_priority(cur))
                {
                    other_best = Some(cancel_err);
                }
            }
            if any_other_unresolved {
                // Defer `on_timeout` hooks until every other recorded launch has
                // settled; durable `SuspendWaitPhase::TimedOut` records remain in
                // `Store` so a later resume runs those hooks before normal lanes.
                let err = other_best
                    .or(timed_out_best)
                    .expect("unresolved phase-1 launch must produce an error");
                if !matches!(err, Error::Suspended(_))
                    && let Some(parent_journal) = journal.as_mut()
                {
                    parent_journal.uncertain_remote_mutation = true;
                }
                return Err(err);
            }
            if let Some(err) = timed_out_best {
                if let Some(parent_journal) = journal.as_mut() {
                    parent_journal.uncertain_remote_mutation = true;
                }
                if !timed_out_ambiguous.is_empty() && !parent_cancelled() && !run_deadline_expired()
                {
                    self.fire_phase1_timeout_hooks(
                        ops,
                        &timed_out_ambiguous,
                        &plan.timeout_hooks,
                        state,
                        barrier_epoch,
                        journal,
                    )?;
                }
                return Err(err);
            }
            return Ok(());
        }
        let batch_cancel = Arc::new(AtomicBool::new(parent_cancelled()));
        let abort = AtomicBool::new(false);
        let next_pos = AtomicUsize::new(0);
        let remaining_workers = AtomicUsize::new(worker_count);
        let watcher_done = (Mutex::new(false), Condvar::new());
        type ReconcileSlot = std::result::Result<effects::Phase1LaunchOutcome, (Error, bool)>;
        let slots: Mutex<Vec<Option<ReconcileSlot>>> =
            Mutex::new((0..requests.len()).map(|_| None).collect());

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (lock, cvar) = &watcher_done;
                let mut done = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*done {
                    if parent_cancelled() {
                        batch_cancel.store(true, Ordering::Release);
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(done, Duration::from_millis(5))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    done = guard;
                }
            });
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let _exit_guard = WorkerExitGuard {
                        remaining: &remaining_workers,
                        done: &watcher_done,
                    };
                    loop {
                        if abort.load(Ordering::Acquire) || parent_cancelled() {
                            break;
                        }
                        let idx = next_pos.fetch_add(1, Ordering::AcqRel);
                        if idx >= requests.len() {
                            break;
                        }
                        if abort.load(Ordering::Acquire) || parent_cancelled() {
                            break;
                        }
                        let outcome = effects::reconcile_unresolved_remote_launch(
                            ops,
                            &requests[idx],
                            store,
                            exec,
                            &batch_cancel,
                        );
                        match outcome {
                            Ok(effects::Phase1LaunchOutcome::Settled) => {
                                slots
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)[idx] =
                                    Some(Ok(effects::Phase1LaunchOutcome::Settled));
                            }
                            Ok(
                                outcome @ effects::Phase1LaunchOutcome::TimedOutAmbiguous { .. },
                            ) => {
                                slots
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)[idx] =
                                    Some(Ok(outcome));
                            }
                            Err(err) => {
                                let is_parked = matches!(err, Error::Suspended(_));
                                let consequential = !is_parked
                                    && fail_fast
                                    && abort.load(Ordering::Acquire)
                                    && !host_cancelled()
                                    && !parent_batch_cancelled()
                                    && !run_deadline_expired()
                                    && is_consequential_cancel_error(&err);
                                slots
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)[idx] =
                                    Some(Err((err, consequential)));
                                if fail_fast && !is_parked {
                                    abort.store(true, Ordering::Release);
                                    batch_cancel.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let slots = slots
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut other_primary: Option<Error> = None;
        let mut other_consequential: Option<Error> = None;
        let mut timed_out_best: Option<Error> = None;
        let mut timed_out_ambiguous: Vec<(FrameKey, String)> = Vec::new();
        let mut any_other_unresolved = false;
        let mut first_unstarted_frame: Option<&FrameKey> = None;
        for (req, slot) in requests.iter().zip(slots) {
            match slot {
                None => {
                    any_other_unresolved = true;
                    if first_unstarted_frame.is_none() {
                        first_unstarted_frame = Some(&req.frame);
                    }
                }
                Some(Ok(effects::Phase1LaunchOutcome::Settled)) => {}
                Some(Ok(effects::Phase1LaunchOutcome::TimedOutAmbiguous { frame, step_name })) => {
                    let err = Error::UnknownOutcome(frame.as_str().into());
                    timed_out_ambiguous.push((frame, step_name));
                    if timed_out_best
                        .as_ref()
                        .is_none_or(|cur| error_stop_priority(&err) > error_stop_priority(cur))
                    {
                        timed_out_best = Some(err);
                    }
                }
                Some(Err((err, consequential))) => {
                    any_other_unresolved = true;
                    let target = if consequential {
                        &mut other_consequential
                    } else {
                        &mut other_primary
                    };
                    if target
                        .as_ref()
                        .is_none_or(|cur| error_stop_priority(&err) > error_stop_priority(cur))
                    {
                        *target = Some(err);
                    }
                }
            }
        }
        if let Some(unstarted_frame) = first_unstarted_frame
            && (parent_cancelled()
                || (other_primary.is_none()
                    && other_consequential.is_none()
                    && timed_out_best.is_none()))
        {
            let cancel_err = Error::UncertainDispatch {
                frame: unstarted_frame.as_str().into(),
                source: Box::new(Error::Deadline),
            };
            if other_primary
                .as_ref()
                .is_none_or(|cur| error_stop_priority(&cancel_err) > error_stop_priority(cur))
            {
                other_primary = Some(cancel_err);
            }
        }
        if any_other_unresolved {
            // Defer `on_timeout` hooks until every other recorded launch has
            // settled; durable `SuspendWaitPhase::TimedOut` records remain in
            // `Store` so a later resume runs those hooks before normal lanes.
            let err = other_primary
                .or(timed_out_best)
                .or(other_consequential)
                .expect("unresolved phase-1 launch must produce an error");
            if !matches!(err, Error::Suspended(_))
                && let Some(parent_journal) = journal.as_mut()
            {
                parent_journal.uncertain_remote_mutation = true;
            }
            return Err(err);
        }
        if let Some(err) = timed_out_best {
            if let Some(parent_journal) = journal.as_mut() {
                parent_journal.uncertain_remote_mutation = true;
            }
            if !timed_out_ambiguous.is_empty() && !parent_cancelled() && !run_deadline_expired() {
                self.fire_phase1_timeout_hooks(
                    ops,
                    &timed_out_ambiguous,
                    &plan.timeout_hooks,
                    state,
                    barrier_epoch,
                    journal,
                )?;
            }
            return Err(err);
        }
        Ok(())
    }

    fn commit_preflight_registrations(
        registrations: PreflightRegistrations,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        let Some(entry) = journal.as_mut() else {
            return Ok(());
        };
        let run_id = entry.run_id;
        for (scope_key, name, contract_jcs) in registrations.memory_contracts {
            entry
                .store
                .with(|store| store.bind_memory_contract(&scope_key, &name, &contract_jcs))?;
        }
        for obligation in registrations.obligations {
            entry.store.with(|store| {
                store.register_obligation(
                    run_id,
                    &obligation.name,
                    &obligation.frame,
                    &obligation.on_mode,
                )
            })?;
            entry.obligations.push(obligation);
        }
        entry.decision_hooks.extend(registrations.decision_hooks);
        entry.event_hooks.extend(registrations.event_hooks);
        entry.drain_hooks.extend(registrations.drain_hooks);
        entry.cleanups.extend(registrations.cleanups);
        Ok(())
    }

    fn finish_preflight_failure(
        &self,
        ops: &[Step<'_>],
        barrier_frame: FrameKey,
        failure: Box<PreflightFailure>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let PreflightFailure {
            frame,
            target,
            state: failure_state,
            mut executed_registrations,
            registrations,
            has_executed_evidence: _,
            unresolved_remote_launch: _,
            error,
        } = *failure;
        if error.stops_teardown() {
            if let Some(entry) = journal.as_mut()
                && matches!(
                    error,
                    Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
                )
            {
                entry.uncertain_remote_mutation = true;
            }
            return Err(error);
        }
        executed_registrations.extend(registrations);
        let reg_start = journal
            .as_ref()
            .map_or((0, 0, 0), Journal::registration_counts);
        Self::commit_preflight_registrations(executed_registrations, journal)?;
        if !error.stops_teardown()
            && state.hook_trigger.is_none()
            && state.decision_hook.is_none()
            && let Err(hook_error) =
                self.fire_step_hooks(ops, "on_error", &frame, &target, &failure_state, journal)
            && hook_error.stops_teardown()
        {
            return Err(hook_error);
        }
        let result: Result<Control> = Err(error);
        if let Some(entry) = journal.as_mut() {
            let saved_regs = entry.checkpoint_registrations(reg_start)?;
            entry.record_body_failure_with_registrations(barrier_frame, &result, saved_regs);
        }
        result
    }

    fn parallel_step(
        &self,
        ops: &[Step<'_>],
        path: &str,
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let raw_arms = array(&args["arms"])?;
        let mut arms = Vec::with_capacity(raw_arms.len());
        for arm in raw_arms {
            let arm_path = string(&arm["path"])?;
            let arm_step = ops
                .iter()
                .copied()
                .find(|op| op.path == arm_path)
                .ok_or(Error::Invalid("parallel arm"))?;
            let name = arm_path
                .rsplit('/')
                .next()
                .ok_or(Error::Invalid("arm name"))?;
            arms.push(ParallelArmSpec {
                name,
                step: arm_step,
                optional: !arm["grace_ms"].is_null(),
            });
        }
        let max_concurrency = args["max_concurrency"].as_u64().unwrap_or(1);
        let fail_fast = args["fail_fast"].as_bool().unwrap_or(false);
        let barrier_epoch = if let Some(entry) = journal.as_mut() {
            if let Some(parent) = entry.barriers.last() {
                Some(parent.epoch)
            } else {
                let barrier_frame = state.frame(path)?;
                let run_id = entry.run_id;
                let epoch = entry
                    .store
                    .with(|store| store.allocate_barrier_epoch(run_id, &barrier_frame))?;
                Some(epoch)
            }
        } else {
            None
        };

        let contains_local_subrun = journal.as_ref().is_some_and(|entry| {
            if !entry.has_local_subruns() {
                return false;
            }
            let mut roots: Vec<&str> = arms.iter().map(|arm| arm.step.path).collect();
            roots.extend(entry.active_hook_paths());
            subtree_contains_subrun(ops, &roots)
        });
        let run_concurrent = max_concurrency > 1
            && arms.len() > 1
            && journal
                .as_ref()
                .is_some_and(|entry| entry.execution.is_some())
            && self.replay.is_none()
            && !contains_local_subrun;

        // Run unresolved-launch preflight and reconciliation-only Phase 1 BEFORE
        // selecting sequential vs concurrent lane execution (including `max_concurrency: 1`
        // and local subruns), so an unresolved or suspended remote launch is never bypassed
        // by sequential sibling dispatch even under `fail_fast: false`.
        if self.replay.is_none()
            && journal
                .as_ref()
                .is_some_and(|entry| entry.execution.is_some())
            && !arms.is_empty()
        {
            let barrier_frame = state.frame(path)?;
            if let Some(entry) = journal.as_mut()
                && !entry.in_teardown
                && let Some(saved) = entry.saved_body_failure
                && saved.frame == barrier_frame
            {
                if let Some(bytes) = saved.registrations.as_deref() {
                    entry.restore_registrations(bytes)?;
                }
                entry.replay_body_failure(&barrier_frame)?;
            }
            let plan = match journal.as_ref().map(|entry| {
                self.preflight_parallel_arms(
                    ops,
                    &barrier_frame,
                    &arms,
                    state,
                    entry,
                    run_concurrent,
                )
            }) {
                Some(Err(failure)) => {
                    return self.finish_preflight_failure(
                        ops,
                        barrier_frame,
                        failure,
                        state,
                        journal,
                    );
                }
                Some(Ok(plan)) => plan,
                None => PreflightBarrierPlan::default(),
            };
            if !plan.reconcile.is_empty() {
                self.reconcile_unresolved_remote_launches(
                    ops,
                    &plan,
                    if run_concurrent { max_concurrency } else { 1 },
                    fail_fast,
                    state,
                    barrier_epoch,
                    journal,
                )?;
            }
        }

        if !run_concurrent {
            let pushed_barrier =
                if let (Some(epoch), Some(entry)) = (barrier_epoch, journal.as_mut()) {
                    let mut scope = if let Some(parent) = entry.barriers.last() {
                        BarrierScope::new_nested(parent)
                    } else {
                        BarrierScope::new(epoch)
                    };
                    scope.hook_failed = Some(false);
                    entry.barriers.push(scope);
                    true
                } else {
                    false
                };
            let mut results = serde_json::Map::new();
            let mut arm_exit_roots = BTreeMap::new();
            let mut arm_memory_records: Vec<(BarrierReads, BarrierOutbox)> = Vec::new();
            let mut best_stop: Option<LaneStop> = None;
            let mut best_stop_from_hook = false;
            for arm in &arms {
                if journal.as_ref().is_some_and(Journal::is_cancelled) {
                    if let Some(entry) = journal.as_mut() {
                        entry.note_batch_cancel_if_applicable();
                    }
                    if pick_higher_priority_stop(&mut best_stop, LaneStop::Err(Error::Deadline)) {
                        best_stop_from_hook = false;
                    }
                    break;
                }
                let (kv_before, ev_before) = if pushed_barrier {
                    journal
                        .as_ref()
                        .and_then(|j| j.barriers.last())
                        .map_or((0, 0), |b| {
                            (b.outbox.kv_puts.len(), b.outbox.event_appends.len())
                        })
                } else {
                    (0, 0)
                };
                let mut arm_state = state.clone();
                let arm_result = self.frame(ops, arm.step, &mut arm_state, journal);
                let from_hook = journal
                    .as_mut()
                    .and_then(Journal::parallel_arm_hook_failed)
                    .is_some_and(std::mem::take);
                if pushed_barrier
                    && let Some(barrier) = journal.as_mut().and_then(|j| j.barriers.last_mut())
                {
                    let arm_reads = std::mem::take(&mut barrier.reads);
                    let arm_outbox = BarrierOutbox {
                        kv_puts: barrier.outbox.kv_puts[kv_before..].to_vec(),
                        event_appends: barrier.outbox.event_appends[ev_before..].to_vec(),
                    };
                    arm_memory_records.push((arm_reads, arm_outbox));
                }
                match arm_result {
                    Ok(Control::Bind(value)) => {
                        if !arm_state.exit_bench_roots.is_empty() {
                            rekey_bench_roots(
                                &arm_state.exit_bench_roots,
                                "$exit",
                                &format!("$exit.{}", arm.name),
                                &mut arm_exit_roots,
                            );
                        }
                        let value = if arm.optional {
                            json!({"some": value})
                        } else {
                            value
                        };
                        results.insert(arm.name.into(), value);
                    }
                    Ok(exit) => {
                        let stop = LaneStop::Exit(exit);
                        let stop_now =
                            self.replay.is_some() || should_abort_parallel_queue(&stop, fail_fast);
                        if pick_higher_priority_stop(&mut best_stop, stop) {
                            best_stop_from_hook = from_hook;
                        }
                        if stop_now {
                            break;
                        }
                    }
                    Err(err) => {
                        let stop = LaneStop::Err(err);
                        let stop_now = self.replay.is_some()
                            || journal
                                .as_ref()
                                .is_some_and(|j| j.uncertain_remote_mutation)
                            || matches!(&stop, LaneStop::Err(Error::Suspended(_)))
                            || should_abort_parallel_queue(&stop, fail_fast);
                        if pick_higher_priority_stop(&mut best_stop, stop) {
                            best_stop_from_hook = from_hook;
                        }
                        if stop_now {
                            break;
                        }
                    }
                }
            }
            let barrier = if pushed_barrier {
                journal.as_mut().and_then(|j| j.barriers.pop())
            } else {
                None
            };
            if pushed_barrier && !arm_memory_records.is_empty() {
                let lane_refs: Vec<(&BarrierReads, &BarrierOutbox)> = arm_memory_records
                    .iter()
                    .map(|(reads, outbox)| (reads, outbox))
                    .collect();
                if let Err(err) = check_cross_lane_barrier_conflicts(&lane_refs)
                    && pick_higher_priority_stop(&mut best_stop, LaneStop::Err(err))
                {
                    best_stop_from_hook = false;
                }
            }
            if let Some(stop) = best_stop {
                if best_stop_from_hook
                    && !matches!(&stop, LaneStop::Err(error) if error.stops_teardown())
                    && let Some(failed) =
                        journal.as_mut().and_then(Journal::parallel_arm_hook_failed)
                {
                    *failed = true;
                }
                return match stop {
                    LaneStop::Err(err) => Err(err),
                    LaneStop::Exit(exit) => Ok(exit),
                };
            }
            state.exit_bench_roots = arm_exit_roots;
            if let (Some(mut barrier), Some(entry)) = (barrier, journal.as_mut()) {
                for (arm_reads, _) in arm_memory_records {
                    barrier.reads.extend(arm_reads);
                }
                if let Some(parent) = entry.barriers.last_mut() {
                    parent.restore_outbox(barrier.outbox);
                    parent.reads.extend(barrier.reads);
                } else if !barrier.outbox.kv_puts.is_empty()
                    || !barrier.outbox.event_appends.is_empty()
                {
                    entry.pending_barrier_commit = Some(barrier.outbox);
                }
            }
            return Ok(Control::Bind(Value::Object(results)));
        }

        let parent_journal = journal.as_mut().expect("verified journal");

        // Bounded concurrent execution using scoped worker threads.
        let epoch = barrier_epoch.expect("concurrent parallel requires barrier epoch");
        let worker_count = usize::try_from(max_concurrency)
            .unwrap_or(arms.len())
            .min(arms.len());
        let shared = LaneShared::from_journal(parent_journal, epoch);
        let next_index = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let remaining_workers = AtomicUsize::new(worker_count);
        let watcher_done = (Mutex::new(false), Condvar::new());
        let slots: Mutex<Vec<Option<ParallelLaneOutcome>>> =
            Mutex::new((0..arms.len()).map(|_| None).collect());

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (lock, cvar) = &watcher_done;
                let mut done = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*done {
                    if shared.parent_cancelled() {
                        shared.cancel_batch();
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(done, Duration::from_millis(5))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    done = guard;
                }
            });
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let _exit_guard = WorkerExitGuard {
                        remaining: &remaining_workers,
                        done: &watcher_done,
                    };
                    loop {
                        if abort.load(Ordering::Acquire) || shared.parent_cancelled() {
                            break;
                        }
                        let idx = next_index.fetch_add(1, Ordering::AcqRel);
                        if idx >= arms.len() {
                            break;
                        }
                        if abort.load(Ordering::Acquire) || shared.parent_cancelled() {
                            break;
                        }
                        let mut arm_state = state.clone();
                        let mut lane_journal = Some(shared.make_lane_journal(true));
                        let outcome = Reducer::default().frame(
                            ops,
                            arms[idx].step,
                            &mut arm_state,
                            &mut lane_journal,
                        );
                        let mut lj = lane_journal.take().expect("lane journal");
                        debug_assert!(lj.pending_barrier_commit.is_none());
                        let (outbox, reads, from_hook) = lj
                            .barriers
                            .pop()
                            .map(|b| (b.outbox, b.reads, b.hook_failed.unwrap_or(false)))
                            .unwrap_or_default();
                        let mapped = match outcome {
                            Ok(Control::Bind(value)) => Ok(value),
                            Ok(exit) => Err(LaneStop::Exit(exit)),
                            Err(err) => Err(LaneStop::Err(err)),
                        };
                        let consequential_cancel = lj.batch_cancel_triggered
                            && !shared.host_cancelled()
                            && !shared.run_deadline_expired()
                            && !lj.uncertain_remote_mutation
                            && matches!(&mapped, Err(stop) if is_consequential_cancel_stop(stop));
                        let should_abort = match &mapped {
                            Ok(_) => false,
                            Err(stop) => {
                                !consequential_cancel
                                    && (lj.uncertain_remote_mutation
                                        || should_abort_parallel_queue(stop, fail_fast))
                            }
                        };
                        let stop_queue_only =
                            matches!(&mapped, Err(LaneStop::Err(Error::Suspended(_))));
                        let lane = match mapped {
                            Ok(value) => ParallelLaneOutcome {
                                outcome: Ok(value),
                                exit_bench_roots: arm_state.exit_bench_roots,
                                cleanups: lj.cleanups,
                                obligations: lj.obligations,
                                drain_hooks: lj.drain_hooks,
                                body_failure: lj.body_failure,
                                from_hook,
                                consequential_cancel: false,
                                parent_batch_cancel_triggered: false,
                                uncertain_remote_mutation: lj.uncertain_remote_mutation,
                                outbox,
                                reads,
                            },
                            Err(stop) => ParallelLaneOutcome {
                                outcome: Err(stop),
                                exit_bench_roots: BTreeMap::new(),
                                cleanups: lj.cleanups,
                                obligations: lj.obligations,
                                drain_hooks: lj.drain_hooks,
                                body_failure: lj.body_failure,
                                from_hook,
                                consequential_cancel,
                                parent_batch_cancel_triggered: lj.parent_batch_cancel_triggered,
                                uncertain_remote_mutation: lj.uncertain_remote_mutation,
                                outbox,
                                reads,
                            },
                        };
                        slots
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[idx] = Some(lane);
                        if should_abort {
                            abort.store(true, Ordering::Release);
                            shared.cancel_batch();
                            break;
                        }
                        if stop_queue_only {
                            abort.store(true, Ordering::Release);
                            break;
                        }
                    }
                });
            }
        });

        let run_deadline_expired = shared.run_deadline_expired();
        drop(shared);

        let slots = slots
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut results = serde_json::Map::new();
        let mut arm_exit_roots = BTreeMap::new();
        let mut merged_barrier = BarrierScope::new(epoch);
        let mut lane_memory_records: Vec<(BarrierReads, BarrierOutbox)> = Vec::new();
        let mut best_stop: Option<LaneStop> = None;
        let mut best_stop_from_hook = false;
        let mut best_stop_parent_batch_cancelled = false;
        let mut consequential_stop: Option<LaneStop> = None;
        let mut consequential_stop_from_hook = false;
        let mut consequential_body_failure: Option<SavedBodyFailure> = None;
        let mut any_unstarted = false;

        for (arm, slot) in arms.iter().zip(slots) {
            let Some(lane) = slot else {
                any_unstarted = true;
                continue;
            };
            parent_journal.cleanups.extend(lane.cleanups);
            parent_journal.obligations.extend(lane.obligations);
            parent_journal.drain_hooks.extend(lane.drain_hooks);
            parent_journal.uncertain_remote_mutation |= lane.uncertain_remote_mutation;
            if lane.consequential_cancel {
                if consequential_body_failure.is_none() {
                    consequential_body_failure = lane.body_failure;
                }
            } else if parent_journal.body_failure.is_none() {
                parent_journal.body_failure = lane.body_failure;
            }
            match lane.outcome {
                Ok(value) => {
                    if best_stop.is_none() {
                        if !lane.exit_bench_roots.is_empty() {
                            rekey_bench_roots(
                                &lane.exit_bench_roots,
                                "$exit",
                                &format!("$exit.{}", arm.name),
                                &mut arm_exit_roots,
                            );
                        }
                        let value = if arm.optional {
                            json!({"some": value})
                        } else {
                            value
                        };
                        results.insert(arm.name.into(), value);
                    }
                    lane_memory_records.push((lane.reads, lane.outbox));
                }
                Err(stop) => {
                    lane_memory_records.push((lane.reads, lane.outbox));
                    if lane.consequential_cancel {
                        if pick_higher_priority_stop(&mut consequential_stop, stop) {
                            consequential_stop_from_hook = lane.from_hook;
                        }
                    } else if pick_higher_priority_stop(&mut best_stop, stop) {
                        best_stop_from_hook = lane.from_hook;
                        best_stop_parent_batch_cancelled = lane.parent_batch_cancel_triggered;
                    }
                }
            }
        }
        if best_stop.is_none()
            && let Some(stop) = consequential_stop
        {
            best_stop = Some(stop);
            best_stop_from_hook = consequential_stop_from_hook;
            best_stop_parent_batch_cancelled = false;
        }
        if parent_journal.body_failure.is_none() {
            parent_journal.body_failure = consequential_body_failure;
        }

        if !lane_memory_records.is_empty() {
            let lane_refs: Vec<(&BarrierReads, &BarrierOutbox)> = lane_memory_records
                .iter()
                .map(|(reads, outbox)| (reads, outbox))
                .collect();
            if let Err(err) = check_cross_lane_barrier_conflicts(&lane_refs)
                && pick_higher_priority_stop(&mut best_stop, LaneStop::Err(err))
            {
                best_stop_from_hook = false;
                best_stop_parent_batch_cancelled = false;
            }
        }

        if any_unstarted
            && (parent_journal.is_cancelled() || best_stop.is_none())
            && pick_higher_priority_stop(&mut best_stop, LaneStop::Err(Error::Deadline))
        {
            best_stop_from_hook = false;
            best_stop_parent_batch_cancelled = parent_journal.batch_cancelled()
                && !parent_journal.host_cancelled()
                && !run_deadline_expired;
        }

        if let Some(stop) = best_stop {
            if best_stop_parent_batch_cancelled
                && !parent_journal.host_cancelled()
                && !run_deadline_expired
            {
                if parent_journal.parent_batch_cancelled() {
                    parent_journal.parent_batch_cancel_triggered = true;
                } else {
                    parent_journal.batch_cancel_triggered = true;
                }
            }
            if best_stop_from_hook
                && !matches!(&stop, LaneStop::Err(error) if error.stops_teardown())
                && let Some(failed) = parent_journal.parallel_arm_hook_failed()
            {
                *failed = true;
            }
            return match stop {
                LaneStop::Err(err) => Err(err),
                LaneStop::Exit(exit) => Ok(exit),
            };
        }

        for (reads, outbox) in lane_memory_records {
            merged_barrier.restore_outbox(outbox);
            merged_barrier.reads.extend(reads);
        }

        state.exit_bench_roots = arm_exit_roots;
        if let Some(parent) = parent_journal.barriers.last_mut() {
            parent.restore_outbox(merged_barrier.outbox);
            parent.reads.extend(merged_barrier.reads);
        } else if !merged_barrier.outbox.kv_puts.is_empty()
            || !merged_barrier.outbox.event_appends.is_empty()
        {
            parent_journal.pending_barrier_commit = Some(merged_barrier.outbox);
        }
        Ok(Control::Bind(Value::Object(results)))
    }

    fn dispatch(
        &self,
        ops: &[Step<'_>],
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let subject_expr = &args["subject"]["expression"];
        let subject_type = &args["subject"]["ty"];
        let subject = self.eval(subject_expr, state)?;
        for arm in array(&args["arms"])? {
            let path = string(&arm["body"])?;
            let guard = &arm["guard"];
            let mut arm_state = state.clone();
            let matched = if let Some(when) = guard.get("when") {
                boolean(&self.eval(&when["expression"], state)?)?
            } else {
                match_pattern(
                    guard,
                    &subject,
                    subject_type,
                    subject_expr,
                    path,
                    &mut arm_state,
                )?
            };
            if matched {
                let control = self.block(ops, path, &mut arm_state, journal)?;
                state.exit_bench_roots = arm_state.exit_bench_roots;
                return Ok(control);
            }
        }
        Ok(Control::Next)
    }

    fn inline_dispatch(&self, ops: &Value, state: &State) -> Result<Value> {
        let ops = array(ops)?
            .iter()
            .map(|op| {
                Ok(Step {
                    path: string(&op["path"])?,
                    opcode: string(&op["op"])?,
                    operands: &op["operands"],
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let entry = ops.first().ok_or(Error::Invalid("inline dispatch entry"))?;
        let mut scratch = state.clone();
        match self.dispatch(&ops, entry.operands, &mut scratch, &mut None)? {
            Control::Emit(value) => Ok(value),
            _ => Err(Error::Invalid("inline dispatch exit")),
        }
    }

    fn revise(
        &self,
        ops: &[Step<'_>],
        path: &str,
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let mut value = self.eval(&args["initial"]["expression"], state)?;
        let mut state_roots = BTreeMap::new();
        record_expr_bench_roots(
            "$state",
            &args["initial"]["expression"],
            &state.bench_roots,
            &mut state_roots,
        );
        let count = self.eval(&args["max_iterations"]["expression"], state)?;
        let count = count
            .as_u64()
            .filter(|count| {
                args["upper_bound"]
                    .as_u64()
                    .is_some_and(|max| *count <= max)
            })
            .ok_or(Error::Invalid("revise bound"))?;
        for epoch in 0..count {
            let mut nested = state.clone();
            nested.epochs.push((path.into(), epoch));
            nested.values.insert(format!("{path}/$state"), value);
            rekey_bench_roots(
                &state_roots,
                "$state",
                &format!("{path}/$state"),
                &mut nested.bench_roots,
            );
            match self.block(ops, path, &mut nested, journal)? {
                Control::Continue(next) => {
                    value = next;
                    state_roots.clear();
                    if !nested.exit_bench_roots.is_empty() {
                        rekey_bench_roots(
                            &nested.exit_bench_roots,
                            "$exit",
                            "$state",
                            &mut state_roots,
                        );
                    }
                }
                Control::Break(done) => {
                    state.exit_bench_roots = nested.exit_bench_roots;
                    return Ok(Control::Bind(done));
                }
                exit @ (Control::Cancelled(_) | Control::Escalated(_)) => return Ok(exit),
                _ => return Err(Error::Invalid("revise exit")),
            }
        }
        let action = string(&args["on_exhaust"])?;
        if let Err(error) = self.fire_revise_exhaust_hooks(ops, path, state, journal)
            && (action == "emit_state"
                || error.stops_teardown()
                || matches!(error, Error::Invalid(replay::REACHED_CALL)))
        {
            return Err(error);
        }
        match action {
            "emit_state" => {
                state.exit_bench_roots.clear();
                rekey_bench_roots(&state_roots, "$state", "$exit", &mut state.exit_bench_roots);
                Ok(Control::Bind(value))
            }
            action => {
                let exhaust = format!("{path}/$exhaust");
                let reason = ops
                    .iter()
                    .filter(|op| {
                        op.path == exhaust
                            || op
                                .path
                                .rsplit_once('/')
                                .is_some_and(|(parent, _)| parent == exhaust)
                    })
                    .find_map(|op| op.operands.get("expression"))
                    .map(|expr| self.eval(expr, state))
                    .transpose()?;
                failure_exit(
                    action,
                    reason
                        .as_ref()
                        .map(string)
                        .transpose()?
                        .unwrap_or("revise iteration bound exhausted"),
                )
            }
        }
    }

    fn fire_revise_exhaust_hooks(
        &self,
        ops: &[Step<'_>],
        path: &str,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        let target = path.rsplit('/').next().expect("revise path");
        let trigger = state.frame(path)?;
        if let Some(replay) = &self.replay
            && state.hook_trigger.is_none()
            && state.decision_hook.is_none()
        {
            return self.replay_exhaust_hooks(replay, ops, path, state, &trigger);
        }
        let Some(entry) = journal
            .as_mut()
            .filter(|_| state.hook_trigger.is_none() && state.decision_hook.is_none())
        else {
            return self.fire_hooks(ops, "on_exhaust", target, &trigger, state, journal);
        };
        let registered = entry.event_hooks.len();
        entry
            .event_hooks
            .extend(Self::forward_exhaust_hooks(ops, path, state));
        // Exhaustion can see later sibling hooks whose captures are already bound.
        let ops: Vec<_> = ops
            .iter()
            .copied()
            .filter(|op| {
                op.opcode != "hook"
                    || op.operands["event"] != "on_exhaust"
                    || entry
                        .event_hooks
                        .iter()
                        .any(|(path, _, _)| path.as_str() == op.path)
            })
            .collect();
        let result = self.fire_hooks(&ops, "on_exhaust", target, &trigger, state, journal);
        journal
            .as_mut()
            .expect("run journal")
            .event_hooks
            .truncate(registered);
        result
    }

    fn forward_exhaust_hooks<'a>(
        ops: &'a [Step<'a>],
        path: &'a str,
        state: &'a State,
    ) -> impl Iterator<Item = (String, String, State)> + 'a {
        let (parent, target) = path.rsplit_once('/').unwrap_or(("", path));
        ops.iter()
            .skip_while(move |op| op.path != path)
            .skip(1)
            .filter(move |hook| {
                hook.opcode == "hook"
                    && hook.operands["event"] == "on_exhaust"
                    && hook.path.rsplit_once('/').map_or("", |(parent, _)| parent) == parent
                    && hook.operands["target"]
                        .as_str()
                        .is_none_or(|name| name == target)
                    && Ir::exhaust_hook_captures_bound(
                        hook.path,
                        ops.iter().map(|op| (op.path, op.operands)),
                        |binding| state.values.contains_key(binding),
                    )
            })
            .map(move |hook| (hook.path.into(), "on_exhaust".into(), state.clone()))
    }

    fn for_fold(
        &self,
        ops: &[Step<'_>],
        path: &str,
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let items_val = self.eval(&args["source"]["expression"], state)?;
        let items = items_val.as_array().ok_or(Error::Invalid("for source"))?;
        let max_items = self.eval(&args["max_items"]["expression"], state)?;
        let max_items = max_items
            .as_u64()
            .filter(|count| {
                args["upper_bound"]
                    .as_u64()
                    .is_some_and(|max| *count <= max)
            })
            .ok_or(Error::Invalid("for max_items bound"))?;
        if (items.len() as u64) > max_items {
            return Err(Error::Invalid("for source exceeds max_items"));
        }
        let acc_init = &args["accumulator"][2]["expression"];
        let mut acc = self.eval(acc_init, state)?;
        let mut acc_roots = BTreeMap::new();
        record_expr_bench_roots("$acc", acc_init, &state.bench_roots, &mut acc_roots);
        for (index, item) in items.iter().enumerate() {
            let epoch = u64::try_from(index).map_err(|_| Error::Invalid("for epoch"))?;
            let mut nested = state.clone();
            nested.epochs.push((path.into(), epoch));
            nested.values.insert(format!("{path}/$item"), item.clone());
            record_expr_bench_roots(
                &format!("{path}/$item"),
                &args["source"]["expression"],
                &state.bench_roots,
                &mut nested.bench_roots,
            );
            nested.values.insert(format!("{path}/$acc"), acc);
            rekey_bench_roots(
                &acc_roots,
                "$acc",
                &format!("{path}/$acc"),
                &mut nested.bench_roots,
            );
            match self.block(ops, path, &mut nested, journal)? {
                Control::Emit(next) | Control::Continue(next) => {
                    acc = next;
                    acc_roots.clear();
                    if !nested.exit_bench_roots.is_empty() {
                        rekey_bench_roots(
                            &nested.exit_bench_roots,
                            "$exit",
                            "$acc",
                            &mut acc_roots,
                        );
                    }
                }
                Control::Break(done) => {
                    state.exit_bench_roots = nested.exit_bench_roots;
                    return Ok(Control::Bind(done));
                }
                exit @ (Control::Cancelled(_) | Control::Escalated(_)) => return Ok(exit),
                _ => return Err(Error::Invalid("for exit")),
            }
        }
        state.exit_bench_roots.clear();
        rekey_bench_roots(&acc_roots, "$acc", "$exit", &mut state.exit_bench_roots);
        Ok(Control::Bind(acc))
    }

    fn for_each(
        &self,
        ops: &[Step<'_>],
        path: &str,
        args: &Value,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let items_val = self.eval(&args["source"]["expression"], state)?;
        let items = items_val
            .as_array()
            .ok_or(Error::Invalid("for_each source"))?;
        let max_items = self.eval(&args["max_items"]["expression"], state)?;
        let max_items = max_items
            .as_u64()
            .filter(|count| {
                args["upper_bound"]
                    .as_u64()
                    .is_some_and(|max| *count <= max)
            })
            .ok_or(Error::Invalid("for_each max_items bound"))?;
        if (items.len() as u64) > max_items {
            return Err(Error::Invalid("for_each source exceeds max_items"));
        }
        let max_concurrency = args["parallel"].as_u64().unwrap_or(1);
        let concurrent_barrier = max_concurrency > 1;
        let barrier_epoch = if concurrent_barrier && let Some(entry) = journal.as_mut() {
            if let Some(parent) = entry.barriers.last() {
                Some(parent.epoch)
            } else {
                let barrier_frame = state.frame(path)?;
                let run_id = entry.run_id;
                let epoch = entry
                    .store
                    .with(|store| store.allocate_barrier_epoch(run_id, &barrier_frame))?;
                Some(epoch)
            }
        } else {
            None
        };

        let contains_local_subrun = journal.as_ref().is_some_and(|entry| {
            if !entry.has_local_subruns() {
                return false;
            }
            let mut roots = vec![path];
            roots.extend(entry.active_hook_paths());
            subtree_contains_subrun(ops, &roots)
        });
        let run_concurrent = max_concurrency > 1
            && items.len() > 1
            && journal
                .as_ref()
                .is_some_and(|entry| entry.execution.is_some())
            && self.replay.is_none()
            && !contains_local_subrun;

        // Run unresolved-launch preflight and reconciliation-only Phase 1 BEFORE
        // selecting sequential vs concurrent lane execution (including `parallel: 1`
        // and local subruns), so an unresolved or suspended remote launch is never
        // bypassed by sequential iteration dispatch.
        if self.replay.is_none()
            && journal
                .as_ref()
                .is_some_and(|entry| entry.execution.is_some())
            && !items.is_empty()
        {
            let barrier_frame = state.frame(path)?;
            if let Some(entry) = journal.as_mut()
                && !entry.in_teardown
                && let Some(saved) = entry.saved_body_failure
                && saved.frame == barrier_frame
            {
                if let Some(bytes) = saved.registrations.as_deref() {
                    entry.restore_registrations(bytes)?;
                }
                entry.replay_body_failure(&barrier_frame)?;
            }
            let plan = match journal.as_ref().map(|entry| {
                self.preflight_for_each_items(
                    ops,
                    &barrier_frame,
                    path,
                    args,
                    items,
                    state,
                    entry,
                    run_concurrent,
                )
            }) {
                Some(Err(failure)) => {
                    return self.finish_preflight_failure(
                        ops,
                        barrier_frame,
                        failure,
                        state,
                        journal,
                    );
                }
                Some(Ok(plan)) => plan,
                None => PreflightBarrierPlan::default(),
            };
            if !plan.reconcile.is_empty() {
                self.reconcile_unresolved_remote_launches(
                    ops,
                    &plan,
                    if run_concurrent { max_concurrency } else { 1 },
                    true,
                    state,
                    barrier_epoch,
                    journal,
                )?;
            }
        }

        if !run_concurrent {
            let pushed_barrier =
                if let (Some(epoch), Some(entry)) = (barrier_epoch, journal.as_mut()) {
                    let scope = if let Some(parent) = entry.barriers.last() {
                        BarrierScope::new_nested(parent)
                    } else {
                        BarrierScope::new(epoch)
                    };
                    entry.barriers.push(scope);
                    true
                } else {
                    false
                };
            let mut results = Vec::with_capacity(items.len());
            let mut iter_memory_records: Vec<(BarrierReads, BarrierOutbox)> = Vec::new();
            let loop_result: Result<std::result::Result<(), Control>> = (|| {
                for (idx, item) in items.iter().enumerate() {
                    if journal.as_ref().is_some_and(Journal::is_cancelled) {
                        if let Some(entry) = journal.as_mut() {
                            entry.note_batch_cancel_if_applicable();
                        }
                        return Err(Error::Deadline);
                    }
                    let (kv_before, ev_before) = if pushed_barrier {
                        journal
                            .as_ref()
                            .and_then(|j| j.barriers.last())
                            .map_or((0, 0), |b| {
                                (b.outbox.kv_puts.len(), b.outbox.event_appends.len())
                            })
                    } else {
                        (0, 0)
                    };
                    let mut nested = state.clone();
                    nested.epochs.push((path.into(), idx as u64));
                    nested.values.insert(format!("{path}/$item"), item.clone());
                    record_expr_bench_roots(
                        &format!("{path}/$item"),
                        &args["source"]["expression"],
                        &state.bench_roots,
                        &mut nested.bench_roots,
                    );
                    let iter_result = self.block(ops, path, &mut nested, journal);
                    if pushed_barrier
                        && let Some(barrier) = journal.as_mut().and_then(|j| j.barriers.last_mut())
                    {
                        let iter_reads = std::mem::take(&mut barrier.reads);
                        let iter_outbox = BarrierOutbox {
                            kv_puts: barrier.outbox.kv_puts[kv_before..].to_vec(),
                            event_appends: barrier.outbox.event_appends[ev_before..].to_vec(),
                        };
                        iter_memory_records.push((iter_reads, iter_outbox));
                    }
                    match iter_result? {
                        Control::Emit(val) => results.push(val),
                        Control::Next => {}
                        exit @ (Control::Cancelled(_) | Control::Escalated(_)) => {
                            return Ok(Err(exit));
                        }
                        _ => return Err(Error::Invalid("for_each exit")),
                    }
                }
                Ok(Ok(()))
            })();
            let barrier = if pushed_barrier {
                journal.as_mut().and_then(|j| j.barriers.pop())
            } else {
                None
            };
            if pushed_barrier && !iter_memory_records.is_empty() && loop_result.is_ok() {
                let lane_refs: Vec<(&BarrierReads, &BarrierOutbox)> = iter_memory_records
                    .iter()
                    .map(|(reads, outbox)| (reads, outbox))
                    .collect();
                check_cross_lane_barrier_conflicts(&lane_refs)?;
            }
            return match loop_result? {
                Ok(()) => {
                    if let (Some(mut barrier), Some(entry)) = (barrier, journal.as_mut()) {
                        for (iter_reads, _) in iter_memory_records {
                            barrier.reads.extend(iter_reads);
                        }
                        if let Some(parent) = entry.barriers.last_mut() {
                            parent.restore_outbox(barrier.outbox);
                            parent.reads.extend(barrier.reads);
                        } else if !barrier.outbox.kv_puts.is_empty()
                            || !barrier.outbox.event_appends.is_empty()
                        {
                            entry.pending_barrier_commit = Some(barrier.outbox);
                        }
                    }
                    Ok(Control::Bind(Value::Array(results)))
                }
                Err(exit) => Ok(exit),
            };
        }

        let parent_journal = journal.as_mut().expect("verified journal");

        // Bounded concurrent execution using scoped worker threads.
        let epoch = barrier_epoch.expect("concurrent for_each requires barrier epoch");
        let worker_count = usize::try_from(max_concurrency)
            .unwrap_or(items.len())
            .min(items.len());
        let shared = LaneShared::from_journal(parent_journal, epoch);
        let next_index = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let remaining_workers = AtomicUsize::new(worker_count);
        let watcher_done = (Mutex::new(false), Condvar::new());
        let slots: Mutex<Vec<Option<ForEachLaneOutcome>>> =
            Mutex::new((0..items.len()).map(|_| None).collect());

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (lock, cvar) = &watcher_done;
                let mut done = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*done {
                    if shared.parent_cancelled() {
                        shared.cancel_batch();
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(done, Duration::from_millis(5))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    done = guard;
                }
            });
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let _exit_guard = WorkerExitGuard {
                        remaining: &remaining_workers,
                        done: &watcher_done,
                    };
                    loop {
                        if abort.load(Ordering::Acquire) || shared.parent_cancelled() {
                            break;
                        }
                        let idx = next_index.fetch_add(1, Ordering::AcqRel);
                        if idx >= items.len() {
                            break;
                        }
                        if abort.load(Ordering::Acquire) || shared.parent_cancelled() {
                            break;
                        }
                        let mut nested = state.clone();
                        nested.epochs.push((path.into(), idx as u64));
                        nested
                            .values
                            .insert(format!("{path}/$item"), items[idx].clone());
                        record_expr_bench_roots(
                            &format!("{path}/$item"),
                            &args["source"]["expression"],
                            &state.bench_roots,
                            &mut nested.bench_roots,
                        );
                        let mut lane_journal = Some(shared.make_lane_journal(false));
                        let outcome =
                            Reducer::default().block(ops, path, &mut nested, &mut lane_journal);
                        let mut lj = lane_journal.take().expect("lane journal");
                        debug_assert!(lj.pending_barrier_commit.is_none());
                        let (outbox, reads) = lj
                            .barriers
                            .pop()
                            .map(|b| (b.outbox, b.reads))
                            .unwrap_or_default();
                        let mapped = match outcome {
                            Ok(Control::Emit(val)) => Ok(Some(val)),
                            Ok(Control::Next) => Ok(None),
                            Ok(exit @ (Control::Cancelled(_) | Control::Escalated(_))) => {
                                Err(LaneStop::Exit(exit))
                            }
                            Ok(_) => Err(LaneStop::Err(Error::Invalid("for_each exit"))),
                            Err(err) => Err(LaneStop::Err(err)),
                        };
                        let consequential_cancel = lj.batch_cancel_triggered
                            && !shared.host_cancelled()
                            && !shared.run_deadline_expired()
                            && !lj.uncertain_remote_mutation
                            && matches!(&mapped, Err(stop) if is_consequential_cancel_stop(stop));
                        let stop_queue_only =
                            matches!(&mapped, Err(LaneStop::Err(Error::Suspended(_))));
                        let should_abort =
                            mapped.is_err() && !consequential_cancel && !stop_queue_only;
                        let lane = ForEachLaneOutcome {
                            outcome: mapped,
                            cleanups: lj.cleanups,
                            obligations: lj.obligations,
                            drain_hooks: lj.drain_hooks,
                            body_failure: lj.body_failure,
                            consequential_cancel,
                            parent_batch_cancel_triggered: lj.parent_batch_cancel_triggered,
                            uncertain_remote_mutation: lj.uncertain_remote_mutation,
                            outbox,
                            reads,
                        };
                        slots
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)[idx] = Some(lane);
                        if should_abort {
                            abort.store(true, Ordering::Release);
                            shared.cancel_batch();
                            break;
                        }
                        if stop_queue_only {
                            abort.store(true, Ordering::Release);
                            break;
                        }
                    }
                });
            }
        });

        let run_deadline_expired = shared.run_deadline_expired();
        drop(shared);

        let slots = slots
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut results = Vec::with_capacity(items.len());
        let mut merged_barrier = BarrierScope::new(epoch);
        let mut lane_memory_records: Vec<(BarrierReads, BarrierOutbox)> = Vec::new();
        let mut best_stop: Option<LaneStop> = None;
        let mut best_stop_parent_batch_cancelled = false;
        let mut consequential_stop: Option<LaneStop> = None;
        let mut consequential_body_failure: Option<SavedBodyFailure> = None;
        let mut any_unstarted = false;

        for slot in slots {
            let Some(lane) = slot else {
                any_unstarted = true;
                continue;
            };
            parent_journal.cleanups.extend(lane.cleanups);
            parent_journal.obligations.extend(lane.obligations);
            parent_journal.drain_hooks.extend(lane.drain_hooks);
            parent_journal.uncertain_remote_mutation |= lane.uncertain_remote_mutation;
            if lane.consequential_cancel {
                if consequential_body_failure.is_none() {
                    consequential_body_failure = lane.body_failure;
                }
            } else if parent_journal.body_failure.is_none() {
                parent_journal.body_failure = lane.body_failure;
            }
            match lane.outcome {
                Ok(maybe_val) => {
                    if best_stop.is_none()
                        && let Some(val) = maybe_val
                    {
                        results.push(val);
                    }
                    lane_memory_records.push((lane.reads, lane.outbox));
                }
                Err(stop) => {
                    lane_memory_records.push((lane.reads, lane.outbox));
                    if lane.consequential_cancel {
                        pick_higher_priority_stop(&mut consequential_stop, stop);
                    } else if pick_higher_priority_stop(&mut best_stop, stop) {
                        best_stop_parent_batch_cancelled = lane.parent_batch_cancel_triggered;
                    }
                }
            }
        }
        if best_stop.is_none()
            && let Some(stop) = consequential_stop
        {
            best_stop = Some(stop);
            best_stop_parent_batch_cancelled = false;
        }
        if parent_journal.body_failure.is_none() {
            parent_journal.body_failure = consequential_body_failure;
        }

        if !lane_memory_records.is_empty() {
            let lane_refs: Vec<(&BarrierReads, &BarrierOutbox)> = lane_memory_records
                .iter()
                .map(|(reads, outbox)| (reads, outbox))
                .collect();
            if let Err(err) = check_cross_lane_barrier_conflicts(&lane_refs)
                && pick_higher_priority_stop(&mut best_stop, LaneStop::Err(err))
            {
                best_stop_parent_batch_cancelled = false;
            }
        }

        if any_unstarted
            && (parent_journal.is_cancelled() || best_stop.is_none())
            && pick_higher_priority_stop(&mut best_stop, LaneStop::Err(Error::Deadline))
        {
            best_stop_parent_batch_cancelled = parent_journal.batch_cancelled()
                && !parent_journal.host_cancelled()
                && !run_deadline_expired;
        }

        if let Some(stop) = best_stop {
            if best_stop_parent_batch_cancelled
                && !parent_journal.host_cancelled()
                && !run_deadline_expired
            {
                if parent_journal.parent_batch_cancelled() {
                    parent_journal.parent_batch_cancel_triggered = true;
                } else {
                    parent_journal.batch_cancel_triggered = true;
                }
            }
            return match stop {
                LaneStop::Err(err) => Err(err),
                LaneStop::Exit(exit) => Ok(exit),
            };
        }

        for (reads, outbox) in lane_memory_records {
            merged_barrier.restore_outbox(outbox);
            merged_barrier.reads.extend(reads);
        }

        if let Some(parent) = parent_journal.barriers.last_mut() {
            parent.restore_outbox(merged_barrier.outbox);
            parent.reads.extend(merged_barrier.reads);
        } else if !merged_barrier.outbox.kv_puts.is_empty()
            || !merged_barrier.outbox.event_appends.is_empty()
        {
            parent_journal.pending_barrier_commit = Some(merged_barrier.outbox);
        }
        Ok(Control::Bind(Value::Array(results)))
    }
}

fn match_pattern(
    guard: &Value,
    subject: &Value,
    subject_type: &Value,
    subject_expr: &Value,
    path: &str,
    state: &mut State,
) -> Result<bool> {
    if let Some(literal) = guard.get("literal") {
        return afl_ir::runtime::literal_matches(literal, subject, subject_type)
            .map_err(Error::Invalid);
    }
    if let Some(patterns) = guard.get("alternatives") {
        for pattern in array(patterns)? {
            if match_pattern(pattern, subject, subject_type, subject_expr, path, state)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(name) = guard.get("some") {
        let Some(inner) = subject.get("some") else {
            return Ok(false);
        };
        let binding = format!("{path}/{}", string(name)?);
        let parent_roots = state.bench_roots.clone();
        record_expr_bench_roots(
            &binding,
            subject_expr,
            &parent_roots,
            &mut state.bench_roots,
        );
        state.values.insert(binding, inner.clone());
        return Ok(true);
    }
    if let Some(name) = guard.get("bind") {
        let binding = format!("{path}/{}", string(name)?);
        let parent_roots = state.bench_roots.clone();
        record_expr_bench_roots(
            &binding,
            subject_expr,
            &parent_roots,
            &mut state.bench_roots,
        );
        state.values.insert(binding, subject.clone());
        return Ok(true);
    }
    if guard.get("wildcard") == Some(&json!(true)) || guard.get("fallback") == Some(&json!(true)) {
        return Ok(true);
    }
    Err(Error::Invalid("pattern"))
}

fn bind_emit(control: Control) -> Control {
    match control {
        Control::Emit(value) => Control::Bind(value),
        exit => exit,
    }
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().ok_or(Error::Invalid("text value"))
}

fn recorded_text(value: &Value) -> Result<&str> {
    value.as_str().ok_or(Error::Invalid(RECORDED_SHAPE))
}

fn cancel_pending_expiry(result: Result<Control>) -> Result<Control> {
    match result {
        Err(Error::Approval(approval::Error::PendingExpired)) => {
            Ok(Control::Cancelled("decide_expired".into()))
        }
        result => result,
    }
}

fn failure_exit(action: &str, reason: &str) -> Result<Control> {
    match action {
        "cancel" => Ok(Control::Cancelled(reason.into())),
        "escalate" => Ok(Control::Escalated(reason.into())),
        _ => Err(Error::Invalid("failure action")),
    }
}

fn lookup_bench_root<'a>(
    step_ref: &str,
    bench_roots: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    let mut candidate = step_ref;
    loop {
        if let Some(root) = bench_roots.get(candidate) {
            return Some(root.as_str());
        }
        match candidate.rsplit_once('.') {
            Some((prefix, _)) => candidate = prefix,
            None => return None,
        }
    }
}

fn member_ref_path(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    if let Some(step_ref) = map.get("ref").and_then(Value::as_str) {
        return Some(step_ref.to_owned());
    }
    if let Some(pair) = map.get("member").and_then(Value::as_array)
        && pair.len() == 2
        && let Some(field) = pair[1].as_str()
        && let Some(mut base) = member_ref_path(&pair[0])
    {
        base.push('.');
        base.push_str(field);
        return Some(base);
    }
    None
}

fn record_expr_bench_roots(
    binding: &str,
    expr: &Value,
    src: &BTreeMap<String, String>,
    dst: &mut BTreeMap<String, String>,
) {
    if let Some(path) = member_ref_path(expr) {
        if let Some(root) = lookup_bench_root(&path, src) {
            dst.insert(binding.to_owned(), root.to_owned());
        }
        let prefix = format!("{path}.");
        for (key, root) in src {
            if let Some(suffix) = key.strip_prefix(&prefix) {
                dst.insert(format!("{binding}.{suffix}"), root.clone());
            }
        }
        return;
    }
    if let Some(record) = expr.get("record").and_then(Value::as_object) {
        for (field, field_expr) in record {
            record_expr_bench_roots(&format!("{binding}.{field}"), field_expr, src, dst);
        }
    }
    if let Some(inner) = expr.get("some") {
        record_expr_bench_roots(binding, inner, src, dst);
        return;
    }
    if let Some(root) = bench_root_from_args(expr, src) {
        dst.insert(binding.to_owned(), root);
    }
}

fn rekey_bench_roots(
    src: &BTreeMap<String, String>,
    from_prefix: &str,
    to_prefix: &str,
    dst: &mut BTreeMap<String, String>,
) {
    if let Some(root) = src.get(from_prefix) {
        dst.insert(to_prefix.to_owned(), root.clone());
    }
    let dotted = format!("{from_prefix}.");
    for (key, root) in src {
        if let Some(suffix) = key.strip_prefix(&dotted) {
            dst.insert(format!("{to_prefix}.{suffix}"), root.clone());
        }
    }
}

pub(super) fn bench_root_from_args(
    args: &Value,
    bench_roots: &BTreeMap<String, String>,
) -> Option<String> {
    fn collect(
        value: &Value,
        bench_roots: &BTreeMap<String, String>,
        found: &mut std::collections::BTreeSet<String>,
    ) {
        match value {
            Value::Object(map) => {
                if let Some(path) = member_ref_path(value) {
                    if let Some(root) = lookup_bench_root(&path, bench_roots) {
                        found.insert(root.to_owned());
                    }
                    return;
                }
                for child in map.values() {
                    collect(child, bench_roots, found);
                }
            }
            Value::Array(items) => {
                for child in items {
                    collect(child, bench_roots, found);
                }
            }
            _ => {}
        }
    }
    let mut found = std::collections::BTreeSet::new();
    collect(args, bench_roots, &mut found);
    (found.len() == 1).then(|| found.into_iter().next().expect("len == 1"))
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    fn compile(source: &str) -> Program {
        Program {
            ir: afl_ir::compile("bindings.afl", source).unwrap().ir,
            closure_digest: String::new(),
        }
    }

    fn assert_rejected_on_start_and_resume(program: &Program, inputs: &Value, policy: &Value) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let mut store = Store::create(&path).unwrap();
        assert!(
            program
                .start(&mut store, "invalid", inputs, policy)
                .is_err(),
            "inputs {inputs}, policy {policy}"
        );
        store
            .record_run("invalid", &program.header(inputs, policy).unwrap())
            .unwrap();
        drop(store);
        let mut store = Store::open(path).unwrap();
        assert!(
            program.resume(&mut store, "invalid").is_err(),
            "inputs {inputs}, policy {policy}"
        );
    }

    #[test]
    fn declared_policy_fields_are_required_and_bounded() {
        let program = compile(
            r#"afl 1
workflow policy_bounds {
  policy { cap: Int<1..2> }
  outputs { done: true }
}
"#,
        );
        let empty = json!({});
        program
            .validate_bindings(
                &empty,
                &json!({"cap": 2, "allowed_metrics": ["hits"]}),
                &empty,
            )
            .unwrap();
        assert_rejected_on_start_and_resume(&program, &empty, &empty);
        assert_rejected_on_start_and_resume(&program, &empty, &json!({"cap": 3}));
    }

    #[test]
    fn evaluated_and_explicit_inputs_validate_identifiers() {
        for (ty, expression) in [
            ("Identifier", "policy.allowed_metrics[0]"),
            ("Optional<Identifier>", "some(policy.allowed_metrics[0])"),
        ] {
            let source = format!(
                r#"afl 1
workflow checked_inputs {{
  inputs {{ id: {ty} = {expression} }}
  outputs {{ id: in.id }}
}}
"#,
            );
            let program = compile(&source);
            let empty = json!({});
            let policy = json!({"allowed_metrics": ["two words"]});
            program
                .validate_bindings(&empty, &json!({"allowed_metrics": ["hits"]}), &empty)
                .unwrap();
            assert_rejected_on_start_and_resume(&program, &json!({"id": "two words"}), &policy);
            assert_rejected_on_start_and_resume(&program, &empty, &policy);
        }
    }
}

#[cfg(test)]
#[test]
fn admitted_bindings_expose_run_metadata() {
    let run = approval::RunContext {
        run_id: "metadata".into(),
        workflow: "metadata".into(),
        pin_digest: afl_ir::source_digest("pin"),
        trust_digest: afl_ir::source_digest("trust"),
        trust_serial: 1,
        inputs_digest: afl_ir::source_digest("{}"),
        repository: "local/example".into(),
        started_by: "principal:starter".into(),
        on_behalf_of: "principal:requester".into(),
    };
    let source = r#"afl 1
workflow metadata {
  inputs { requester: Principal = run.requested_by }
  outputs { requester: in.requester }
}
"#;
    let ir = afl_ir::compile("metadata.afl", source).unwrap().ir;
    let empty = json!({});
    let state = Program::bind_ir(
        &ir,
        &empty,
        &empty,
        &empty,
        Some(RunBinding::Admitted(&run)),
    )
    .unwrap();
    assert_eq!(state.values["in"]["requester"], "principal:requester");
    assert_eq!(
        state.values["run"],
        json!({
            "id": "metadata",
            "started_by": "principal:starter",
            "requested_by": "principal:requester",
        })
    );
}

#[cfg(test)]
#[test]
fn structural_pin_comparison_checks_deferred_default_expressions() {
    let source = r#"afl 1
workflow metadata {
  inputs { label: Text = run.id }
  outputs { label: in.label }
}
"#;
    let compile = |expression: &str| Program {
        ir: afl_ir::compile("metadata.afl", &source.replace("run.id", expression))
            .unwrap()
            .ir,
        closure_digest: String::new(),
    };
    let old = compile("run.id");
    let new = compile(r#"run.id + "-new""#);
    let empty = json!({});
    let old_bytes = old.header(&empty, &empty).unwrap().bytes;
    let new_bytes = new.header(&empty, &empty).unwrap().bytes;
    assert!(check_structural_inputs_equal(&old.ir, &old_bytes, &old.ir, &old_bytes).unwrap());
    assert!(matches!(
        check_structural_inputs_equal(&old.ir, &old_bytes, &new.ir, &new_bytes),
        Err(Error::PinMismatch)
    ));
}

#[cfg(test)]
#[test]
fn structural_pin_comparison_checks_policy_used_by_deferred_defaults() {
    let source = r#"afl 1
workflow metadata {
  policy { suffix: Text }
  inputs { label: Text = run.id + policy.suffix }
  outputs { label: in.label }
}
"#;
    let program = Program {
        ir: afl_ir::compile("metadata.afl", source).unwrap().ir,
        closure_digest: String::new(),
    };
    let empty = json!({});
    let old = program.header(&empty, &json!({"suffix": "-old"})).unwrap();
    let changed = program.header(&empty, &json!({"suffix": "-new"})).unwrap();
    assert!(matches!(
        check_structural_inputs_equal(&program.ir, &old.bytes, &program.ir, &changed.bytes),
        Err(Error::PinMismatch)
    ));

    let unrelated = program
        .header(&empty, &json!({"suffix": "-old", "unused": "different"}))
        .unwrap();
    assert!(
        check_structural_inputs_equal(&program.ir, &old.bytes, &program.ir, &unrelated.bytes)
            .unwrap()
    );
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[test]
    fn unavailable_host_state_stops_teardown() {
        let mut first_failure = None;
        let error = Error::HostUnavailable("revocations".into());
        assert!(matches!(
            record_teardown_failure(&mut first_failure, Err(error)),
            Err(Error::HostUnavailable(state)) if state == "revocations"
        ));
        assert!(first_failure.is_none());
    }

    #[test]
    fn observed_provider_usage_preserves_teardown_classification() {
        for (source, stops_teardown) in [
            (Error::Deadline, true),
            (Error::Invalid("provider output"), false),
        ] {
            let error = Error::ObservedProviderUsage {
                source: Box::new(source),
                usage: storage::Allowance {
                    cost_microusd: 1,
                    tokens: 1,
                },
            };
            assert_eq!(error.stops_teardown(), stops_teardown);
        }
    }

    #[test]
    fn worker_fingerprint_mismatch_allows_teardown() {
        use crate::pool::PoolError;

        let mismatch = Error::Pool(PoolError::WorkerFingerprintMismatch {
            pool: "fixture".into(),
            expected: "expected-worker".into(),
            actual: "different-worker".into(),
        });
        assert!(!mismatch.stops_teardown());
        let observed = Error::ObservedProviderUsage {
            source: Box::new(mismatch),
            usage: storage::Allowance {
                cost_microusd: 1,
                tokens: 1,
            },
        };
        assert!(!observed.stops_teardown());
        assert!(
            Error::Pool(PoolError::WorkerNotReady {
                pool: "fixture".into(),
                reason: "offline".into(),
            })
            .stops_teardown()
        );
    }

    fn teardown_op(path: &str, opcode: &str, operands: Value) -> afl_ir::Opcode {
        serde_json::from_value(json!({
            "path": path, "op": opcode, "operands": operands,
        }))
        .unwrap()
    }

    #[test]
    fn cleanup_compilation_refuses_unsupported_ancestors() {
        let cleanup = teardown_op("outer/arm/cleanup", "cleanup", json!({"on": "always"}));
        for enclosing in [
            "revise",
            "for",
            "for_each",
            "subflow",
            "monitor",
            "obligation",
            "hook",
            "cleanup",
        ] {
            let outer = teardown_op("outer", enclosing, Value::Null);
            let branch = teardown_op("outer/arm", "branch", Value::Null);
            let ops = [&outer, &branch, &cleanup].map(Step::from);
            let result = check_cleanup_ancestry(&cleanup.path, ops.into_iter());
            assert!(
                matches!(result, Err(Error::Unavailable(op)) if op == "cleanup"),
                "{enclosing}"
            );
        }
    }

    fn teardown_program(opcodes: Vec<afl_ir::Opcode>) -> Program {
        let mut ir = afl_ir::compile(
            "teardown.afl",
            "afl 1\nworkflow teardown { outputs { done: true } }\n",
        )
        .unwrap()
        .ir;
        ir.opcodes = opcodes;
        Program {
            ir,
            closure_digest: String::new(),
        }
    }

    #[test]
    fn parallel_preserves_a_hook_trap_when_a_sibling_stops() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        let literal = json!({"expression": {"literal": "stop"}});
        for (run, opcode, operands) in [
            ("cancel", "abort", literal.clone()),
            ("escalate", "escalate", literal.clone()),
            (
                "trap",
                "let",
                json!({"expression": {"ref": "sibling_trap"}}),
            ),
            ("pause", "let", literal.clone()),
        ] {
            let program = teardown_program(vec![
                teardown_op(
                    "completed",
                    "hook",
                    json!({"event": "on_step_complete", "target": "first"}),
                ),
                teardown_op(
                    "completed/trap",
                    "let",
                    json!({"expression": {"ref": "first_hook_trap"}}),
                ),
                teardown_op(
                    "joined",
                    "parallel",
                    json!({
                        "fail_fast": false,
                        "arms": [{"path": "joined/first"}, {"path": "joined/sibling"}]
                    }),
                ),
                teardown_op("joined/first", "subflow", json!({"args": {}})),
                teardown_op("joined/first/end", "emit", literal.clone()),
                teardown_op("joined/sibling", "subflow", json!({"args": {}})),
                teardown_op("joined/sibling/stop", opcode, operands),
            ]);
            let result = if run == "pause" {
                store
                    .record_run(run, &program.header(&empty, &empty).unwrap())
                    .unwrap();
                store
                    .record_checkpoint(
                        run,
                        &FrameKey::new("fk1:joined/sibling/stop").unwrap(),
                        br#"{"schema":"old","control":{"transition":"next"}}"#,
                    )
                    .unwrap();
                program.resume(&mut store, run)
            } else {
                program.start(&mut store, run, &empty, &empty)
            };
            if run == "pause" {
                assert!(matches!(result, Err(Error::Invalid("checkpoint schema"))));
            } else {
                assert!(
                    matches!(&result, Err(Error::Reference(path)) if path == "first_hook_trap"),
                    "{run}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn nested_hook_failures_follow_parallel_fail_fast() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        for (opcode, expression) in [
            ("let", json!({"ref": "hook_trap"})),
            ("abort", json!({"literal": "hook stop"})),
            ("escalate", json!({"literal": "hook stop"})),
        ] {
            for fail_fast in [false, true] {
                let run = format!("{opcode}-{fail_fast}");
                let program = teardown_program(
                    serde_json::from_value(json!([
                        {"path": "starting", "op": "hook", "operands": {"event": "on_step_start", "target": "work"}},
                        {"path": "starting/stop", "op": opcode, "operands": {"expression": expression}},
                        {"path": "joined", "op": "parallel", "operands": {
                            "fail_fast": fail_fast,
                            "arms": [{"path": "joined/first"}, {"path": "joined/sibling"}]
                        }},
                        {"path": "joined/first", "op": "subflow", "operands": {"args": {}}},
                        {"path": "joined/first/work", "op": "subflow", "operands": {"args": {}}},
                        {"path": "joined/first/work/end", "op": "emit", "operands": {"expression": {"literal": true}}},
                        {"path": "joined/first/end", "op": "emit", "operands": {"expression": {"ref": "joined/first/work"}}},
                        {"path": "joined/sibling", "op": "subflow", "operands": {"args": {}}},
                        {"path": "joined/sibling/end", "op": "emit", "operands": {"expression": {"literal": true}}}
                    ]))
                    .unwrap(),
                );
                let check = |store: &Store, result: Result<Outcome>| {
                    match opcode {
                        "let" => assert!(matches!(
                            result,
                            Err(Error::Reference(name)) if name == "hook_trap"
                        )),
                        "abort" => {
                            assert_eq!(result.unwrap(), Outcome::Cancelled("hook stop".into()))
                        }
                        _ => assert_eq!(result.unwrap(), Outcome::Escalated("hook stop".into())),
                    }
                    assert_eq!(
                        store
                            .checkpoint(&run, &FrameKey::new("fk1:joined/sibling").unwrap())
                            .unwrap()
                            .is_some(),
                        !fail_fast
                    );
                };
                let result = program.start(&mut store, &run, &empty, &empty);
                check(&store, result);
                let result = program.resume(&mut store, &run);
                check(&store, result);
            }
        }
    }

    #[test]
    fn match_and_parallel_cleanups_run_from_live_and_restored_registrations() {
        let dispatch = |body: &str| {
            json!({
                "subject": {"expression": {"literal": true}},
                "arms": [{"body": body, "guard": {"literal": true}}],
            })
        };
        let always = json!({"on": "always"});
        let witness = json!({"expression": {"literal": true}});
        let program = teardown_program(vec![
            teardown_op("matched", "match", dispatch("matched/body")),
            teardown_op("matched/body/cleanup", "cleanup", always.clone()),
            teardown_op("matched/body/cleanup/witness", "let", witness.clone()),
            teardown_op("matched/body/end", "emit", witness.clone()),
            teardown_op(
                "joined",
                "parallel",
                json!({"arms": [{"path": "joined/arm"}]}),
            ),
            teardown_op("joined/arm", "branch", dispatch("joined/arm/body")),
            teardown_op("joined/arm/body/cleanup", "cleanup", always),
            teardown_op("joined/arm/body/cleanup/witness", "let", witness.clone()),
            teardown_op("joined/arm/body/end", "emit", witness),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let mut first = Store::create(&path).unwrap();
        let empty = json!({});
        let expected = Outcome::Succeeded(json!({}));
        assert_eq!(
            program.start(&mut first, "seed", &empty, &empty).unwrap(),
            expected
        );
        let header = first.run("seed").unwrap().unwrap();
        first.record_run("resumed", &header).unwrap();
        for frame in ["fk1:matched", "fk1:joined"] {
            let frame = FrameKey::new(frame).unwrap();
            let bytes = first.checkpoint("seed", &frame).unwrap().unwrap();
            first.record_checkpoint("resumed", &frame, &bytes).unwrap();
        }
        let mut second = Store::open(&path).unwrap();
        assert_eq!(program.resume(&mut second, "resumed").unwrap(), expected);
        for (store, run_id) in [(&first, "seed"), (&second, "resumed")] {
            for path in [
                "fk1:matched/body/cleanup/witness",
                "fk1:joined/arm/body/cleanup/witness",
            ] {
                let frame = FrameKey::new(path).unwrap();
                assert!(
                    store.checkpoint(run_id, &frame).unwrap().is_some(),
                    "{run_id}: {path}"
                );
            }
        }
    }

    #[test]
    fn a_trapping_inline_approval_precedes_the_call_hooks() {
        let program = teardown_program(vec![
            teardown_op(
                "start",
                "hook",
                json!({"event": "on_step_start", "target": "work"}),
            ),
            teardown_op(
                "start/marker",
                "let",
                json!({"expression": {"literal": true}}),
            ),
            teardown_op(
                "failed",
                "hook",
                json!({"event": "on_error", "target": "work"}),
            ),
            teardown_op(
                "failed/marker",
                "let",
                json!({"expression": {"literal": true}}),
            ),
            teardown_op(
                "approved",
                "hook",
                json!({"event": "on_step_complete", "target": "approval"}),
            ),
            teardown_op(
                "approved/trap",
                "let",
                json!({"expression": {"ref": "missing"}}),
            ),
            teardown_op(
                "work/approval",
                "decide",
                json!({"consumer_binding": {"op_id": "test"}}),
            ),
            teardown_op("work", "call", json!({"operation": "test"})),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        let header = program.header(&empty, &empty).unwrap();
        store.record_run("run", &header).unwrap();
        store.record_checkpoint(
            "run",
            &FrameKey::new("fk1:work/approval").unwrap(),
            br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":{"choice":"approve"}}}"#,
        ).unwrap();

        assert!(matches!(
            program.resume(&mut store, "run"),
            Err(Error::Reference(name)) if name == "missing"
        ));
        for frame in [
            "fk1:work/$on_step_start/$hook/start/marker",
            "fk1:work/$on_error/$hook/failed/marker",
        ] {
            assert!(
                store
                    .checkpoint("run", &FrameKey::new(frame).unwrap())
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn trapping_drain_hook_runs_remaining_teardown_and_preserves_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        for cancel in [false, true] {
            let mut ops = vec![
                teardown_op("first", "hook", json!({"event": "on_drain"})),
                teardown_op(
                    "first/trap",
                    "let",
                    json!({"expression": {"ref": "missing"}}),
                ),
                teardown_op("second", "hook", json!({"event": "on_drain"})),
                teardown_op(
                    "second/witness",
                    "let",
                    json!({"expression": {"literal": true}}),
                ),
                teardown_op(
                    "finish",
                    "obligation",
                    json!({"name": "finish", "on": "always"}),
                ),
                teardown_op(
                    "finish/witness",
                    "let",
                    json!({"expression": {"literal": true}}),
                ),
                teardown_op("cleanup", "cleanup", json!({"on": "always"})),
                teardown_op(
                    "cleanup/witness",
                    "let",
                    json!({"expression": {"literal": true}}),
                ),
            ];
            if cancel {
                ops.push(teardown_op(
                    "stop",
                    "abort",
                    json!({"expression": {"literal": "requested"}}),
                ));
            }
            let program = teardown_program(ops);
            let run_id = if cancel { "cancelled" } else { "failed" };
            let outcome = program.start(&mut store, run_id, &empty, &empty);
            if cancel {
                assert_eq!(outcome.unwrap(), Outcome::Cancelled("requested".into()));
            } else {
                assert!(matches!(outcome, Err(Error::Reference(name)) if name == "missing"));
            }
            for path in ["fk1:$drain/$hook/second/witness", "fk1:cleanup/witness"] {
                assert!(
                    store
                        .checkpoint(run_id, &FrameKey::new(path).unwrap())
                        .unwrap()
                        .is_some()
                );
            }
            assert_eq!(
                store
                    .obligation_settled(run_id, &FrameKey::new("fk1:finish").unwrap())
                    .unwrap(),
                Some(true)
            );
        }
    }

    #[test]
    fn inherited_step_hook_checkpoints_are_reused_on_resume() {
        use crate::migration::{
            CutoverRequest, TargetRunAdmission, VerificationInput, execute_cutover,
        };

        let hook = |path, event| {
            teardown_op(
                path,
                "hook",
                json!({"event": event, "workflow": "teardown"}),
            )
        };
        let witness = |path| teardown_op(path, "let", json!({"expression": {"literal": "kept"}}));
        let mut program = teardown_program(vec![
            hook("start", "on_step_start"),
            witness("start/value"),
            hook("finish", "on_step_complete"),
            witness("finish/value"),
            teardown_op(
                "work",
                "branch",
                json!({"subject": {"expression": {"literal": true}}, "arms": []}),
            ),
            teardown_op("after", "let", json!({"expression": {"ref": "run.id"}})),
        ]);
        program.ir.ir_digest.clear();
        program.ir.ir_digest = afl_ir::source_digest(&serde_json::to_string(&program.ir).unwrap());
        program.closure_digest = afl_ir::source_digest("teardown fixture");
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        let expected = Outcome::Succeeded(json!({}));
        assert_eq!(
            program.start(&mut store, "source", &empty, &empty).unwrap(),
            expected
        );
        let header = store.run("source").unwrap().unwrap();
        let boundary = FrameKey::new("fk1:after").unwrap();
        let mut checkpoints = store.list_checkpoints("source").unwrap();
        assert_eq!(checkpoints.len(), 4);
        checkpoints.retain(|(frame, _)| frame != &boundary);
        let input = VerificationInput {
            source_run_id: "source",
            old_pin_digest: &header.pin_digest,
            new_pin_digest: &header.pin_digest,
            old_ir: &program.ir,
            old_pin_bytes: &header.bytes,
            source_execution: None,
            new_ir: &program.ir,
            new_pin_bytes: &header.bytes,
            from_step: "after",
            active_fence: None,
        };
        let request = CutoverRequest {
            migration_id: "migration".into(),
            source_run_id: "source".into(),
            target_run_id: "target".into(),
            old_pin_digest: header.pin_digest.clone(),
            new_pin_digest: header.pin_digest.clone(),
            from_step: "after".into(),
            fence_owner_id: "owner".into(),
        };
        execute_cutover(
            &mut store,
            &request,
            &input,
            TargetRunAdmission::structural("target", header.clone()),
            100,
        )
        .unwrap();
        assert_eq!(store.list_checkpoints("target").unwrap(), checkpoints);
        assert_eq!(program.resume(&mut store, "target").unwrap(), expected);
        let mut resumed = store.list_checkpoints("target").unwrap();
        assert_eq!(resumed.len(), 4);
        resumed.retain(|(frame, _)| frame != &boundary);
        assert_eq!(resumed, checkpoints);
        assert_ne!(
            store.checkpoint("target", &boundary).unwrap(),
            store.checkpoint("source", &boundary).unwrap()
        );
    }

    #[test]
    fn a_memory_idempotency_conflict_does_not_stop_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let empty = json!({});
        for (run_id, cancel) in [("success", false), ("cancelled", true)] {
            let always = json!({"on": "always"});
            let mut ops = vec![
                teardown_op("remaining", "cleanup", always.clone()),
                teardown_op(
                    "remaining/witness",
                    "let",
                    json!({"expression": {"literal": true}}),
                ),
                teardown_op("conflict", "cleanup", always),
            ];
            for path in ["conflict/first", "conflict/second"] {
                let arm = format!("{path}/arm");
                ops.push(teardown_op(
                    path,
                    "parallel",
                    json!({"arms": [{"path": arm}]}),
                ));
                ops.push(teardown_op(&arm, "let", Value::Null));
            }
            if cancel {
                ops.push(teardown_op(
                    "stop",
                    "abort",
                    json!({"expression": {"literal": "requested"}}),
                ));
            }
            let program = teardown_program(ops);
            store
                .record_run(run_id, &program.header(&empty, &empty).unwrap())
                .unwrap();

            // Replay the completed arms so each barrier commits its deferred write.
            for (step, value) in [("first", b'1'), ("second", b'2')] {
                let frame = FrameKey::new(format!("fk1:conflict/{step}/arm")).unwrap();
                let outbox: BarrierOutbox = serde_json::from_value(json!({
                    "kv_puts": [[run_id, "shared", format!("sha256:{}", "0".repeat(64)),
                        "kv", frame, 0, b"\"key\"", [value]]],
                    "event_appends": [],
                }))
                .unwrap();
                let bytes = serde_json::to_vec(&json!({
                    "schema": CHECKPOINT_SCHEMA,
                    "control": {"transition": "bind", "value": true},
                    "deferred_writes": outbox,
                }))
                .unwrap();
                store.record_checkpoint(run_id, &frame, &bytes).unwrap();
            }

            let result = program.resume(&mut store, run_id);
            let witness = FrameKey::new("fk1:remaining/witness").unwrap();
            assert!(store.checkpoint(run_id, &witness).unwrap().is_some());
            for (step, committed) in [("first", true), ("second", false)] {
                let frame = FrameKey::new(format!("fk1:conflict/{step}")).unwrap();
                assert_eq!(
                    store.checkpoint(run_id, &frame).unwrap().is_some(),
                    committed
                );
            }
            if cancel {
                assert_eq!(result.unwrap(), Outcome::Cancelled("requested".into()));
            } else {
                assert!(matches!(
                    result,
                    Err(Error::Store(storage::Error::Conflict(
                        "memory kv_put idempotency key"
                    )))
                ));
            }
        }
    }

    #[test]
    fn structural_checkpoint_decoder_rejects_positional_records() {
        for (case, bytes) in [
            (
                "positional",
                br#"["afl/structural-checkpoint@7",{"transition":"bind","value":"replayed"}]"#.as_slice(),
            ),
            (
                "positional-control",
                br#"{"schema":"afl/structural-checkpoint@7","control":["bind",["replayed"]]}"#,
            ),
            (
                "positional-outbox",
                br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},"deferred_writes":[[],[]]}"#,
            ),
            (
                "positional-write",
                br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},
                     "deferred_writes":{"event_appends":[],"kv_puts":[
                       ["run","idem","sha256:0000000000000000000000000000000000000000000000000000000000000000",
                        "kv","fk1:result",0,[1],[2]]
                     ]}}"#,
            ),
            (
                "positional-hook-state",
                br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},
                     "drain_hooks":[{"path":"hook","captured":[{},[],{},[],"",[],null,null,{},{},{}]}]}"#,
            ),
            (
                "duplicate-field",
                br#"{"schema":"afl/structural-checkpoint@7","schema":"afl/structural-checkpoint@7","control":{"transition":"next"}}"#,
            ),
            (
                "unknown-field",
                br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},"other":true}"#,
            ),
        ] {
            let result = Checkpoint::decode(bytes);
            if matches!(case, "duplicate-field" | "unknown-field") {
                assert!(matches!(result, Err(Error::Json(_))), "{case}");
            } else {
                assert!(
                    matches!(result, Err(Error::Invalid("checkpoint object encoding"))),
                    "{case}"
                );
            }
        }

        let canonical = br#" {"control":{"value":["replayed"],"transition":"bind"},
                              "deferred_writes":{"kv_puts":[],"event_appends":[]},
                              "drain_hooks":[{"path":"hook","captured":{
                                "values":{},"settled":[],"obligation_frames":{},"settled_obligations":[],
                                "path":"hook","epochs":[["loop",0]],"hook_trigger":null,
                                "decision_hook":["approve","fk1:approve"],"bench_roots":{},"exit_bench_roots":{},
                                "value_trust":{}
                              }}],
                              "exit_bench_roots":{"":"fk1:suite"},
                              "schema":"afl/structural-checkpoint@7"} "#;
        let checkpoint = Checkpoint::decode(canonical).unwrap();
        assert!(matches!(checkpoint.control, Control::Bind(value) if value == json!(["replayed"])));
        assert!(checkpoint.deferred_writes.is_some());
        assert_eq!(checkpoint.drain_hooks.len(), 1);
        assert_eq!(
            checkpoint.exit_bench_roots.get("").map(String::as_str),
            Some("fk1:suite")
        );

        for obsolete in [
            br#"{"schema":"afl/structural-checkpoint@5","control":{"transition":"bind","value":"replayed"}}"#.as_slice(),
            br#"{"schema":"afl/structural-checkpoint@6","control":{"transition":"bind","value":"replayed"}}"#.as_slice(),
        ] {
            assert!(matches!(
                Checkpoint::decode(obsolete),
                Err(Error::Invalid("checkpoint schema"))
            ));
        }
        for (mode, valid) in [
            ("always", true),
            ("cancel", true),
            ("escalate", true),
            ("error", true),
            ("never", false),
        ] {
            let bytes = serde_json::to_vec(&json!({
                "schema": CHECKPOINT_SCHEMA,
                "control": {"transition": "next"},
                "obligations": [{"path": "settle", "name": "settle", "on_mode": mode,
                                 "frame": "fk1:settle", "captured": State::default()}],
            }))
            .unwrap();
            let result = Checkpoint::decode(&bytes);
            assert_eq!(result.is_ok(), valid, "{mode}");
            assert!(valid || matches!(result, Err(Error::Invalid("checkpoint schema"))));
        }

        let bad_roots = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},"exit_bench_roots":[]}"#;
        assert!(Checkpoint::decode(bad_roots).is_err());
    }

    #[test]
    fn a_union_coercion_keeps_the_trust_root_of_its_source() {
        let source = json!({"ref": "in.topic"});
        let coerced = json!({"coerce": {"type": {}, "from": {}, "expression": source}});
        let twice = json!({"coerce": {"type": {}, "from": {}, "expression": coerced}});
        for expression in [&source, &coerced, &twice] {
            assert_eq!(super::reference_root(expression), Some("in"));
        }
        assert_eq!(super::reference_root(&json!({"literal": "text"})), None);
    }

    #[test]
    fn structural_checkpoint_versions_track_nested_cleanups() {
        let v7 = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"}}"#;
        let checkpoint = Checkpoint::decode(v7).unwrap();
        assert!(checkpoint.cleanups.is_empty());
        assert_eq!(
            serde_json::to_vec(&checkpoint).unwrap().as_slice(),
            v7.as_slice()
        );

        for bytes in [
            br#"{"schema":"afl/structural-checkpoint@8","control":{"transition":"next"}}"#.as_slice(),
            br#"{"schema":"afl/structural-checkpoint@8","control":{"transition":"next"},"cleanups":[]}"#,
            br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},"cleanups":[]}"#,
        ] {
            assert!(matches!(
                Checkpoint::decode(bytes),
                Err(Error::Invalid("checkpoint schema"))
            ));
        }

        let mut wire = json!({
            "schema": CHECKPOINT_SCHEMA_WITH_CLEANUPS,
            "control": {"transition": "next"},
            "cleanups": [{"path": "branch/arm/cleanup", "captured": State::default()}],
        });
        let decode = |wire: &Value| Checkpoint::decode(&serde_json::to_vec(wire).unwrap());
        let checkpoint = decode(&wire).unwrap();
        assert_eq!(checkpoint.cleanups[0].path, "branch/arm/cleanup");

        wire["schema"] = json!(CHECKPOINT_SCHEMA);
        assert!(matches!(
            decode(&wire),
            Err(Error::Invalid("checkpoint schema"))
        ));
        wire["schema"] = json!(CHECKPOINT_SCHEMA_WITH_CLEANUPS);
        wire["cleanups"][0]["captured"] = json!([{}, [], {}, [], "", [], null, null, {}, {}, {}]);
        assert!(matches!(
            decode(&wire),
            Err(Error::Invalid("checkpoint object encoding"))
        ));
        wire["cleanups"][0] = json!(["branch/arm/cleanup", State::default()]);
        assert!(matches!(
            decode(&wire),
            Err(Error::Invalid("checkpoint object encoding"))
        ));
    }
}

#[cfg(test)]
mod bench_lineage_tests {
    use super::*;

    #[test]
    fn bench_root_resolves_dotted_field_refs_member_let_and_revise_state() {
        let mut roots = BTreeMap::new();
        roots.insert("suite_a".into(), "fk1:suite_a".into());
        roots.insert("suite_b".into(), "fk1:suite_b".into());

        // Dotted field references resolve to their producing root suite.
        let args_a = json!({
            "repo_ref": { "expression": { "ref": "suite_a.verified_repo" } },
            "origin_base_sha": { "expression": { "ref": "suite_a.resolved_commit" } },
            "baseline_report": { "expression": { "ref": "suite_a.report_digest" } },
        });
        let args_b = json!({
            "repo_ref": { "expression": { "ref": "suite_b.verified_repo" } },
            "origin_base_sha": { "expression": { "ref": "suite_b.resolved_commit" } },
            "baseline_report": { "expression": { "ref": "suite_b.report_digest" } },
        });
        assert_eq!(
            bench_root_from_args(&args_a, &roots).as_deref(),
            Some("fk1:suite_a")
        );
        assert_eq!(
            bench_root_from_args(&args_b, &roots).as_deref(),
            Some("fk1:suite_b")
        );

        // Mixing two distinct roots in the same call stays ambiguous (None).
        let mixed = json!({
            "origin_base_sha": { "expression": { "ref": "suite_a.resolved_commit" } },
            "baseline_report": { "expression": { "ref": "suite_b.report_digest" } },
        });
        assert_eq!(bench_root_from_args(&mixed, &roots), None);

        // Propagate through `let` bindings and a multi-suite `revise` state record.
        let parent = roots.clone();
        record_expr_bench_roots(
            "a_commit",
            &json!({"ref": "suite_a.resolved_commit"}),
            &parent,
            &mut roots,
        );
        record_expr_bench_roots(
            "loop/$state",
            &json!({
                "record": {
                    "a_report": { "ref": "suite_a.report_digest" },
                    "b_report": { "ref": "suite_b.report_digest" },
                }
            }),
            &parent,
            &mut roots,
        );
        assert_eq!(
            bench_root_from_args(&json!({"expression": {"ref": "a_commit"}}), &roots).as_deref(),
            Some("fk1:suite_a")
        );
        assert_eq!(
            bench_root_from_args(
                &json!({"expression": {"ref": "loop/$state.a_report"}}),
                &roots
            )
            .as_deref(),
            Some("fk1:suite_a")
        );
        assert_eq!(
            bench_root_from_args(
                &json!({"expression": {"member": [{"ref": "loop/$state"}, "b_report"]}}),
                &roots
            )
            .as_deref(),
            Some("fk1:suite_b")
        );
    }

    #[test]
    fn decode_input_accepts_list_of_tuples_and_records_and_rejects_mismatches() {
        let text = json!({"kind": "scalar", "value": "Text"});
        let int = json!({"kind": "scalar", "value": "Int"});
        let step_tuple = json!({
            "kind": "tuple",
            "value": [text, text, text, text]
        });
        let steps_list = json!({"kind": "list", "value": step_tuple});

        let valid_steps = json!([
            ["s1", "a1", "r1", "o1"],
            ["s2", "a2", "r2", "o2"],
            ["s3", "a3", "r3", "o3"],
            ["s4", "a4", "r4", "o4"]
        ]);
        assert_eq!(
            decode_input(&steps_list, &valid_steps).unwrap(),
            valid_steps
        );

        // Wrong tuple arity or element type must be rejected.
        assert!(decode_input(&steps_list, &json!([["s1", "a1", "r1"]])).is_err());
        assert!(decode_input(&steps_list, &json!([["s1", 42, "r1", "o1"]])).is_err());
        assert!(decode_input(&step_tuple, &json!({"a": "b"})).is_err());

        // Optional inside tuple decodes into {"some": ...} / null.
        let opt_tuple = json!({
            "kind": "tuple",
            "value": [int, {"kind": "optional", "value": text}]
        });
        assert_eq!(
            decode_input(&opt_tuple, &json!([7, "hi"])).unwrap(),
            json!([7, {"some": "hi"}])
        );
        assert_eq!(
            decode_input(&opt_tuple, &json!([7, null])).unwrap(),
            json!([7, null])
        );

        // Record and schema inputs validate exact keys and recurse.
        let record_ty = json!({
            "kind": "record",
            "value": {"id": text, "count": int}
        });
        assert_eq!(
            decode_input(&record_ty, &json!({"id": "x", "count": 3})).unwrap(),
            json!({"id": "x", "count": 3})
        );
        assert!(decode_input(&record_ty, &json!({"id": "x"})).is_err());
        assert!(decode_input(&record_ty, &json!({"id": "x", "count": 3, "extra": true})).is_err());
        assert!(decode_input(&record_ty, &json!({"id": "x", "count": "bad"})).is_err());

        let schema_ty = json!({
            "kind": "schema",
            "value": ["Step", {"id": text, "step": step_tuple}]
        });
        assert_eq!(
            decode_input(
                &schema_ty,
                &json!({"id": "s1", "step": ["a", "b", "c", "d"]})
            )
            .unwrap(),
            json!({"id": "s1", "step": ["a", "b", "c", "d"]})
        );

        // Effect and decision encoders also accept tuple/record bindings and reject mismatches.
        let bound_steps = effects::bindable(&steps_list, &valid_steps).unwrap();
        assert!(bound_steps.signing_bytes().is_ok());
        assert!(effects::bindable(&step_tuple, &json!(["only", "two"])).is_err());

        let encoded_record = decision::encode(&record_ty, &json!({"id": "x", "count": 3})).unwrap();
        assert!(encoded_record.signing_bytes().is_ok());
        let encoded_steps = decision::encode(&steps_list, &valid_steps).unwrap();
        assert!(encoded_steps.signing_bytes().is_ok());
        assert!(decision::encode(&step_tuple, &json!(["only", "two"])).is_err());
        assert!(decision::encode(&record_ty, &json!({"id": "x"})).is_err());
    }

    #[test]
    fn for_accumulator_folds_items_and_enforces_max_items() {
        let source = r#"afl 1
workflow fold_demo {
  inputs {
    items: List<Text>
  }
  limits { max_active_wall: 10m, max_wall: 10m }
  step joined = for item in in.items acc selected: Text = "" with (max_items: 4) {
    emit selected + item + ";"
  }
  outputs {
    joined: joined
  }
}
"#;
        let compiled = afl_ir::compile("fold_demo.afl", source).expect("workflow compiles");
        let program = Program {
            ir: compiled.ir,
            closure_digest: String::new(),
        };
        let ops: Vec<_> = program.ir.opcodes.iter().map(Step::from).collect();

        let mut state = program
            .bind_with_env(&json!({"items": ["a", "b", "c"]}), &json!({}), &json!({}))
            .expect("bindings valid");
        let control = Reducer::default()
            .block(&ops, "", &mut state, &mut None)
            .expect("for fold succeeds");
        assert!(matches!(control, Control::Next));
        assert_eq!(state.values.get("joined"), Some(&json!("a;b;c;")));

        let mut empty_state = program
            .bind_with_env(&json!({"items": []}), &json!({}), &json!({}))
            .expect("empty bindings valid");
        let empty = Reducer::default()
            .block(&ops, "", &mut empty_state, &mut None)
            .expect("empty for fold succeeds");
        assert!(matches!(empty, Control::Next));
        assert_eq!(empty_state.values.get("joined"), Some(&json!("")));

        let mut over_state = program
            .bind_with_env(
                &json!({"items": ["1", "2", "3", "4", "5"]}),
                &json!({}),
                &json!({}),
            )
            .expect("over bindings valid");
        let over = Reducer::default().block(&ops, "", &mut over_state, &mut None);
        assert!(over.is_err(), "exceeding max_items must fail");
    }

    #[test]
    fn binding_replay_restores_checkpointed_exit_bench_roots() {
        use super::execution::{AdmittedExecution, ExecutionPolicy};
        use super::replay::{BindingReplay, SourceExecution};
        use crate::approval::RunContext;
        use crate::storage::{
            Allowance, ClockEvidence, ConsumerBinding, EffectKey, EffectRequest, FrameKey,
            RunHeader, Store,
        };
        use std::cell::RefCell;

        let source = r#"afl 1
workflow for_bench {
  inputs {
    items: List<Text>
  }
  limits { max_active_wall: 10m, max_wall: 10m }
  step picked = for item in in.items acc selected: Text = "" with (max_items: 4) {
    emit selected + item
  }
  outputs {
    picked: picked
  }
}
"#;
        let compiled = afl_ir::compile("for_bench.afl", source).expect("workflow compiles");
        let program = Program {
            ir: compiled.ir,
            closure_digest: String::new(),
        };
        let ops: Vec<_> = program.ir.opcodes.iter().map(Step::from).collect();
        let branch_step = ops
            .iter()
            .copied()
            .find(|s| s.opcode == "for")
            .expect("for opcode");

        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = Store::create(dir.path().join("store")).expect("temp store");
        let pin_digest =
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string();
        let header = RunHeader {
            pin_digest: pin_digest.clone(),
            bytes: br#"{"schema":"afl/run-header@1"}"#.to_vec(),
        };
        store.record_run("run-replay-bench", &header).unwrap();

        let frame = FrameKey::new("fk1:picked").unwrap();
        let checkpoint = Checkpoint {
            schema: CHECKPOINT_SCHEMA.into(),
            control: Control::Bind(json!("suite-val")),
            deferred_writes: None,
            obligations: Vec::new(),
            drain_hooks: Vec::new(),
            exit_bench_roots: BTreeMap::from([(String::new(), "fk1:suite".into())]),
            cleanups: Vec::new(),
        };
        store
            .record_checkpoint(
                "run-replay-bench",
                &frame,
                &serde_json::to_vec(&checkpoint).unwrap(),
            )
            .unwrap();

        let run_ctx = RunContext {
            pin_digest,
            trust_digest: "sha256:4444444444444444444444444444444444444444444444444444444444444444"
                .into(),
            trust_serial: 1,
            workflow: "for_bench".into(),
            run_id: "run-replay-bench".into(),
            repository: "PakhomovAlexander/afactory".into(),
            inputs_digest:
                "sha256:3333333333333333333333333333333333333333333333333333333333333333".into(),
            on_behalf_of: "principal:test@afactory.example".into(),
            started_by: "principal:test@afactory.example".into(),
        };
        let execution_policy = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "boot-1".into(),
                boot_ms: 0,
                utc_upper_ms: 1_700_000_000_000,
                utc_lower_ms: 1_700_000_000_000,
            },
            max_slew_ppm: 100,
            run_ceiling: Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            operations: BTreeMap::new(),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"items": ["a"]});
        let policy = json!({});
        let env = json!({});
        let owners = afl_ir::OwnerGroups::default();
        let source_exec = SourceExecution {
            binding: AdmittedExecution {
                run: &run_ctx,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &execution_policy,
            },
            owners: &owners,
            inputs_bytes: None,
        };
        let target = EffectRequest {
            run_id: "run-replay-bench".into(),
            frame: FrameKey::new("fk1:later_patch").unwrap(),
            key: EffectKey {
                authority_instance_id: "bench".into(),
                effect_id: "eff-1".into(),
            },
            idempotency_key: "k1".into(),
            consumer: ConsumerBinding {
                op_id: "@af/bench@1.run_patch@1".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let replay = BindingReplay {
            source: &source_exec,
            store: &store,
            effects: &[],
            target: &target,
            obligations: RefCell::new(Vec::new()),
            drain_hooks: RefCell::new(Vec::new()),
            cleanups: RefCell::new(Vec::new()),
            hooks: RefCell::new(Vec::new()),
            arguments: RefCell::new(None),
        };

        let mut state = program
            .bind_with_env(&inputs, &policy, &env)
            .expect("bindings valid");
        let control = Reducer::default()
            .replay_frame(&replay, &ops, branch_step, &mut state, &frame)
            .expect("replay_frame succeeds");
        assert!(matches!(control, Some(Control::Bind(v)) if v == json!("suite-val")));
        assert_eq!(
            state.exit_bench_roots.get("").map(String::as_str),
            Some("fk1:suite")
        );
    }

    #[test]
    fn for_fold_replacement_clears_initial_bench_root_and_propagates_item_root() {
        let source = r#"afl 1
workflow fold_roots {
  inputs {
    items: List<Text>
    initial: Text
    replacement: Text
  }
  limits { max_active_wall: 10m, max_wall: 10m }
  step replaced = for item in in.items acc cur: Text = in.initial with (max_items: 4) {
    emit in.replacement
  }
  step from_item = for item in in.items acc cur: Text = in.initial with (max_items: 4) {
    emit item
  }
  outputs {
    replaced: replaced
    from_item: from_item
  }
}
"#;
        let compiled = afl_ir::compile("fold_roots.afl", source).expect("workflow compiles");
        let program = Program {
            ir: compiled.ir,
            closure_digest: String::new(),
        };
        let ops: Vec<_> = program.ir.opcodes.iter().map(Step::from).collect();
        let replaced_step = ops
            .iter()
            .copied()
            .find(|s| s.path == "replaced")
            .expect("replaced step");
        let from_item_step = ops
            .iter()
            .copied()
            .find(|s| s.path == "from_item")
            .expect("from_item step");

        // 1. Nonempty fold: initial has root fk1:suite_a, items has root fk1:suite_b,
        //    replacement has NO benchmark root.
        let inputs = json!({
            "items": ["digest-same"],
            "initial": "digest-same",
            "replacement": "unrelated-digest"
        });
        let empty = json!({});
        let mut state = program
            .bind_with_env(&inputs, &empty, &empty)
            .expect("bindings valid");
        state
            .bench_roots
            .insert("in.initial".into(), "fk1:suite_a".into());
        state
            .bench_roots
            .insert("in.items".into(), "fk1:suite_b".into());

        // Execute `replaced` step through block() so the step-completion root
        // transfer (lines handling `for`) is exercised directly.
        let mut no_journal = None;
        let replaced_ops: Vec<_> = ops
            .iter()
            .copied()
            .filter(|s| s.path == "replaced" || s.path.starts_with("replaced/"))
            .collect();
        Reducer::default()
            .block(&replaced_ops, "", &mut state, &mut no_journal)
            .expect("replaced fold runs");
        assert_eq!(
            state.values.get("replaced"),
            Some(&json!("unrelated-digest"))
        );
        assert!(
            !state.bench_roots.contains_key("replaced"),
            "nonempty fold replacing benchmark-derived acc with unrelated value must not inherit initial root, got {:?}",
            state.bench_roots.get("replaced")
        );

        // Execute `from_item` step: $item must inherit fk1:suite_b from in.items
        // (distinct from fk1:suite_a on in.initial even with equal digests).
        let from_item_ops: Vec<_> = ops
            .iter()
            .copied()
            .filter(|s| s.path == "from_item" || s.path.starts_with("from_item/"))
            .collect();
        Reducer::default()
            .block(&from_item_ops, "", &mut state, &mut no_journal)
            .expect("from_item fold runs");
        assert_eq!(state.values.get("from_item"), Some(&json!("digest-same")));
        assert_eq!(
            state.bench_roots.get("from_item").map(String::as_str),
            Some("fk1:suite_b"),
            "fold $item must carry source expression benchmark root"
        );

        // 2. Empty fold: initial accumulator survives and keeps fk1:suite_a.
        let empty_inputs = json!({
            "items": [],
            "initial": "digest-same",
            "replacement": "unrelated-digest"
        });
        let mut empty_state = program
            .bind_with_env(&empty_inputs, &empty, &empty)
            .expect("bindings valid");
        empty_state
            .bench_roots
            .insert("in.initial".into(), "fk1:suite_a".into());
        Reducer::default()
            .block(&replaced_ops, "", &mut empty_state, &mut no_journal)
            .expect("empty fold runs");
        assert_eq!(
            empty_state.values.get("replaced"),
            Some(&json!("digest-same"))
        );
        assert_eq!(
            empty_state.bench_roots.get("replaced").map(String::as_str),
            Some("fk1:suite_a"),
            "empty fold must preserve initial accumulator benchmark root"
        );

        // 3. Real Store checkpoint replay of the nonempty replacement fold must NOT
        //    fall back to the initial accumulator's benchmark root.
        assert_eq!(replaced_step.opcode, "for");
        assert_eq!(from_item_step.opcode, "for");
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = crate::storage::Store::create(dir.path().join("store")).expect("store");
        let header = crate::storage::RunHeader {
            pin_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                .into(),
            bytes: br#"{"schema":"afl/run-header@1"}"#.to_vec(),
        };
        store.record_run("run-fold-replace", &header).unwrap();
        let mut first_state = program
            .bind_with_env(&inputs, &empty, &empty)
            .expect("bindings valid");
        first_state
            .bench_roots
            .insert("in.initial".into(), "fk1:suite_a".into());
        {
            let first_store = SharedStore::new(&mut store);
            let mut first_journal = Some(Journal::new_root(
                &first_store,
                "run-fold-replace",
                None,
                None,
                None,
            ));
            Reducer::default()
                .block(&replaced_ops, "", &mut first_state, &mut first_journal)
                .expect("initial journaled fold runs");
        }
        assert!(!first_state.bench_roots.contains_key("replaced"));

        let mut replay_state = program
            .bind_with_env(&inputs, &empty, &empty)
            .expect("bindings valid");
        replay_state
            .bench_roots
            .insert("in.initial".into(), "fk1:suite_a".into());
        let replay_store = SharedStore::new(&mut store);
        let mut replay_journal = Some(Journal::new_root(
            &replay_store,
            "run-fold-replace",
            None,
            None,
            None,
        ));
        Reducer::default()
            .block(&replaced_ops, "", &mut replay_state, &mut replay_journal)
            .expect("checkpoint-replayed fold runs");
        assert_eq!(
            replay_state.values.get("replaced"),
            Some(&json!("unrelated-digest"))
        );
        assert!(
            !replay_state.bench_roots.contains_key("replaced"),
            "checkpoint replay of replacement fold must not inherit initial root, got {:?}",
            replay_state.bench_roots.get("replaced")
        );
    }
}

#[cfg(test)]
mod revise_inspection_tests {
    use super::*;
    use crate::storage::{CheckpointRecord, FrameKey, RunHeader, Store};

    fn cp(frame: &str, control: Control) -> CheckpointRecord {
        let checkpoint = Checkpoint {
            schema: CHECKPOINT_SCHEMA.into(),
            control,
            deferred_writes: None,
            obligations: Vec::new(),
            drain_hooks: Vec::new(),
            exit_bench_roots: BTreeMap::new(),
            cleanups: Vec::new(),
        };
        CheckpointRecord {
            frame: FrameKey::new(frame).unwrap(),
            bytes: serde_json::to_vec(&checkpoint).unwrap(),
        }
    }

    fn raw_cp(frame: &str, bytes: &[u8]) -> CheckpointRecord {
        CheckpointRecord {
            frame: FrameKey::new(frame).unwrap(),
            bytes: bytes.to_vec(),
        }
    }

    fn compile_and_run_structural(
        source: &str,
        inputs: Value,
    ) -> (Ir, Vec<CheckpointRecord>, Outcome) {
        let compiled = afl_ir::compile("inspect.afl", source).expect("workflow compiles");
        let program = Program {
            ir: compiled.ir,
            closure_digest: String::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let outcome = program
            .start(&mut store, "run-inspect", &inputs, &json!({}))
            .expect("workflow runs");
        let snapshot = store.inspect_run("run-inspect").unwrap().unwrap();
        (program.into_ir(), snapshot.checkpoints, outcome)
    }

    #[test]
    fn tolerates_valid_non_structural_checkpoints_and_rejects_corrupt_records() {
        let review_frame =
            crate::publication::GateEvidence::review_frame(&FrameKey::new("fk1:verify").unwrap())
                .unwrap();
        let gate = crate::publication::GateEvidence {
            schema: "afl/publication-gate@1".into(),
            commit_sha: "1111111111111111111111111111111111111111".into(),
            diff_digest: format!("sha256:{}", "a".repeat(64)),
            checks: BTreeMap::from([(
                "cargo-test".into(),
                crate::publication::Check {
                    passed: true,
                    receipt_digest: format!("sha256:{}", "b".repeat(64)),
                },
            )]),
            review_digest: format!("sha256:{}", "c".repeat(64)),
            evaluation_digest: format!("sha256:{}", "d".repeat(64)),
        };
        let gate_bytes = crate::approval::encoding::canonical(&gate).unwrap();
        let dispatch_json = json!({
            "decision_digest": format!("sha256:{}", "e".repeat(64)),
            "mutation": {
                "operation": "open",
                "target": {
                    "body": "PR body",
                    "head_ref": "feat/test",
                    "idempotency_key": "idem-1",
                    "publisher_login": "bot",
                    "subject": {
                        "base_branch": "main",
                        "base_sha": "1111111111111111111111111111111111111111",
                        "head_sha": "2222222222222222222222222222222222222222",
                        "repository": "org/repo"
                    }
                }
            },
            "schema": "afl/git-dispatch@1"
        });
        let dispatch_bytes = crate::approval::encoding::canonical(&dispatch_json).unwrap();
        let merge_claim_digest = format!("sha256:{}", "f".repeat(64));
        let wake_bytes = serde_json::to_vec(&json!({
            "schema": "afl/local-subrun-wake@1",
            "at_ms": 1_700_000_000_000i64
        }))
        .unwrap();
        let park_out_bytes = serde_json::to_vec(&json!({
            "authority": "auth-1",
            "effect": "eff-1",
            "frame": "fk1:wait",
            "token": "tok-1",
            "until_utc": 1_700_000_005_000i64,
            "until_boot": 5_000u64,
            "at": 1_700_000_000_000i64
        }))
        .unwrap();
        let cli_terminal = serde_json::to_vec(&json!({
            "schema": "afl/cli-terminal@1",
            "run_id": "run-1",
            "pin_digest": format!("sha256:{}", "0".repeat(64)),
            "status": "succeeded",
            "outputs": {}
        }))
        .unwrap();

        let valid_records = vec![
            raw_cp("fk1:$cli_terminal", &cli_terminal),
            raw_cp(review_frame.as_str(), &gate_bytes),
            raw_cp("fk1:git-publication/eff-1", &dispatch_bytes),
            raw_cp(
                "fk1:git-merge-claim/v1/eff-1",
                merge_claim_digest.as_bytes(),
            ),
            raw_cp("fk1:~wake/subrun-abc", &wake_bytes),
            raw_cp("fk1:~child-park/0/out", &park_out_bytes),
            raw_cp("fk1:~child-park/0/in", b"1700000001000"),
            cp("fk1:$outputs", Control::Bind(json!({"ok": true}))),
            cp(
                "fk1:refine/$hook/on_exhaust/notify",
                Control::Bind(json!({"notified": true})),
            ),
            cp("fk1:refine@0/$exit", Control::Break(json!({"round": 1}))),
            cp("fk1:refine", Control::Bind(json!({"round": 1}))),
        ];

        let loops = inspect_revise_states(&valid_records).expect("valid records must succeed");
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].loop_frame, "fk1:refine");
        assert_eq!(loops[0].committed_epochs, 1);
        assert_eq!(loops[0].last_epoch, Some(0));
        assert!(loops[0].completed);
        assert_eq!(loops[0].final_value, Some(json!({"round": 1})));

        // Corrupt structural checkpoints at synthetic paths (`$outputs`, `$0/...`) and hook scopes
        // MUST fail closed instead of being skipped.
        for corrupt in [
            raw_cp("fk1:$outputs", b"{not-json"),
            raw_cp("fk1:$0/$arm0/refine@0/$exit", b"{not-json"),
            raw_cp("fk1:refine/$hook/on_exhaust/notify", b"{not-json"),
            raw_cp(review_frame.as_str(), b"{bad-gate}"),
            raw_cp("fk1:~wake/subrun-abc", br#"{"schema":"wrong","at_ms":1}"#),
            raw_cp("fk1:git-merge-claim/v1/eff-1", b"not-a-digest"),
        ] {
            assert!(
                inspect_revise_states(&[corrupt.clone()]).is_err(),
                "corrupt checkpoint at {} must fail closed",
                corrupt.frame.as_str()
            );
        }
    }

    #[test]
    fn projects_anonymous_branch_scoped_revise_and_rejects_malformed_epoch_keys() {
        let source = r#"afl 1
workflow scoped {
  inputs { run_it: Bool }
  branch (in.run_it) {
    true => {
      step refine = revise(
        initial: { n: 0 },
        max_iterations: 2,
        on_exhaust: emit_state
      ) state {
        break { n: state.n + 1 }
      }
      let done = refine.n
    }
    else => {
      let skipped = 0
    }
  }
  outputs { ok: true }
}
"#;
        let (ir, checkpoints, outcome) =
            compile_and_run_structural(source, json!({"run_it": true}));
        assert!(matches!(outcome, Outcome::Succeeded(_)));
        let loops = inspect_revise_states_with_ir(&checkpoints, Some(&ir)).unwrap();
        assert_eq!(loops.len(), 1, "{loops:?}");
        assert_eq!(loops[0].loop_frame, "fk1:$0/$arm0/refine");
        assert_eq!(loops[0].committed_epochs, 1);
        assert_eq!(loops[0].last_epoch, Some(0));
        assert!(loops[0].completed);
        assert_eq!(loops[0].final_value, Some(json!({"n": 1})));

        // Malformed epoch keys (leading zeros, non-numeric, trailing epoch, nested bad epoch)
        // must fail closed rather than silently merging or falling through to an outer loop.
        for bad_frame in [
            "fk1:refine@01/$exit",
            "fk1:refine@00/$exit",
            "fk1:refine@+1/$exit",
            "fk1:refine@abc/$exit",
            "fk1:refine@0",
            "fk1:refine@0@1/$exit",
            "fk1:outer@0/inner@01/$exit",
            "fk1:outer@0/inner@bad/$exit",
            "fk1:refine@0/$exit@0/step",
            "fk1:/refine@0/$exit",
            "fk1:refine@0//$exit",
        ] {
            let err =
                inspect_revise_states(&[cp(bad_frame, Control::Continue(json!({"n": 1})))]).err();
            assert!(
                err.is_some(),
                "malformed frame `{bad_frame}` must be rejected"
            );
        }

        // Conflicting transitions for the same epoch must fail closed.
        let conflict = vec![
            cp("fk1:refine@0/$0", Control::Cancelled("stop".into())),
            cp("fk1:refine@0/$exit", Control::Continue(json!({"n": 1}))),
        ];
        assert!(inspect_revise_states(&conflict).is_err());
    }

    #[test]
    fn includes_completed_zero_iteration_revise_and_empty_for_fold() {
        let source = r#"afl 1
workflow zero_loops {
  inputs { items: List<Text> }
  step refine = revise(
    initial: { round: 0, score: 42 },
    max_iterations: 0,
    on_exhaust: emit_state
  ) state {
    break { round: state.round + 1, score: state.score }
  }
  step joined = for item in in.items acc acc_val: Text = "seed" with (max_items: 4) {
    emit acc_val + item
  }
  outputs { refine: refine, joined: joined }
}
"#;
        let (ir, checkpoints, outcome) = compile_and_run_structural(source, json!({"items": []}));
        assert!(matches!(outcome, Outcome::Succeeded(_)));

        let loops = inspect_revise_states_with_ir(&checkpoints, Some(&ir)).unwrap();
        assert_eq!(loops.len(), 2, "{loops:?}");

        let joined = loops.iter().find(|l| l.loop_frame == "fk1:joined").unwrap();
        assert!(joined.completed);
        assert_eq!(joined.committed_epochs, 0);
        assert_eq!(joined.last_epoch, None);
        assert_eq!(joined.final_value, Some(json!("seed")));
        assert_eq!(joined.last_committed_state, Some(json!("seed")));
        assert!(joined.epochs.is_empty());

        let refine = loops.iter().find(|l| l.loop_frame == "fk1:refine").unwrap();
        assert!(refine.completed);
        assert_eq!(refine.committed_epochs, 0);
        assert_eq!(refine.last_epoch, None);
        assert_eq!(refine.final_value, Some(json!({"round": 0, "score": 42})));
        assert_eq!(
            refine.last_committed_state,
            Some(json!({"round": 0, "score": 42}))
        );
        assert!(refine.epochs.is_empty());
    }

    #[test]
    fn projects_sequential_for_fold_emits_separately_from_nested_emits_and_for_each_yields() {
        let source = r#"afl 1
workflow folds_and_yields {
  inputs { items: List<Text> }
  step joined = for item in in.items acc selected: Text = "" with (max_items: 4) {
    step label = branch (item == "a") {
      true => { emit "A" }
      else => { emit item }
    }
    emit selected + label + ";"
  }
  step mapped = for_each item in in.items with (max_items: 4) {
    yield item + "!"
  }
  outputs { joined: joined, mapped: mapped }
}
"#;
        let (ir, checkpoints, outcome) =
            compile_and_run_structural(source, json!({"items": ["a", "b", "c"]}));
        assert!(matches!(outcome, Outcome::Succeeded(_)));

        let loops = inspect_revise_states_with_ir(&checkpoints, Some(&ir)).unwrap();
        assert_eq!(loops.len(), 2, "{loops:?}");

        let joined = loops.iter().find(|l| l.loop_frame == "fk1:joined").unwrap();
        assert!(joined.completed);
        assert_eq!(joined.committed_epochs, 3);
        assert_eq!(joined.last_epoch, Some(2));
        assert_eq!(joined.final_value, Some(json!("A;b;c;")));
        assert_eq!(joined.last_committed_state, Some(json!("A;b;c;")));
        assert_eq!(joined.epochs.len(), 3);
        assert_eq!(joined.epochs[0].outcome, "emit");
        assert_eq!(joined.epochs[0].state, Some(json!("A;")));
        assert_eq!(
            joined.epochs[0].transition_frame.as_deref(),
            Some("fk1:joined@0/$exit")
        );
        assert_eq!(
            joined.epochs[0].step_outputs.get("label"),
            Some(&json!("A"))
        );
        assert_eq!(joined.epochs[1].outcome, "emit");
        assert_eq!(joined.epochs[1].state, Some(json!("A;b;")));
        assert_eq!(joined.epochs[2].outcome, "emit");
        assert_eq!(joined.epochs[2].state, Some(json!("A;b;c;")));

        // `for_each` yields are distinguished from accumulator folds (`outcome = "yield"`,
        // `state = None`, `last_committed_state = None`, `final_value = ["a!", "b!", "c!"]`).
        let mapped = loops.iter().find(|l| l.loop_frame == "fk1:mapped").unwrap();
        assert!(mapped.completed);
        assert_eq!(mapped.committed_epochs, 3);
        assert_eq!(mapped.last_epoch, Some(2));
        assert_eq!(mapped.final_value, Some(json!(["a!", "b!", "c!"])));
        assert_eq!(mapped.last_committed_state, None);
        assert!(
            mapped
                .epochs
                .iter()
                .all(|e| e.outcome == "yield" && e.state.is_none())
        );

        // Interrupted fold after epoch 0 committed and epoch 1 computed `label` (before `$exit`):
        let partial: Vec<CheckpointRecord> = checkpoints
            .iter()
            .filter(|rec| {
                matches!(
                    rec.frame.as_str(),
                    "fk1:joined@0/label"
                        | "fk1:joined@0/label/$arm0/$exit"
                        | "fk1:joined@0/$exit"
                        | "fk1:joined@1/label"
                        | "fk1:joined@1/label/$arm1/$exit"
                )
            })
            .cloned()
            .collect();
        let partial_loops = inspect_revise_states_with_ir(&partial, Some(&ir)).unwrap();
        assert_eq!(partial_loops.len(), 1);
        assert_eq!(partial_loops[0].committed_epochs, 1);
        assert_eq!(partial_loops[0].last_epoch, Some(0));
        assert!(!partial_loops[0].completed);
        assert_eq!(partial_loops[0].last_committed_state, Some(json!("A;")));
        assert_eq!(partial_loops[0].epochs.len(), 2);
        assert_eq!(partial_loops[0].epochs[0].outcome, "emit");
        assert_eq!(partial_loops[0].epochs[1].outcome, "in_progress");
        assert_eq!(
            partial_loops[0].epochs[1].step_outputs.get("label"),
            Some(&json!("b"))
        );
    }

    #[test]
    fn unfinished_iteration_does_not_count_as_committed_and_nested_loop_preserves_enclosing_epoch()
    {
        // 1. Unfinished epoch 0 (only `let` checkpointed before `$exit`):
        let partial_epoch0 = vec![cp("fk1:refine@0/next_round", Control::Bind(json!(1)))];
        let loops0 = inspect_revise_states(&partial_epoch0).unwrap();
        assert_eq!(loops0.len(), 1);
        assert_eq!(loops0[0].committed_epochs, 0);
        assert_eq!(loops0[0].last_epoch, None);
        assert!(!loops0[0].completed);
        assert_eq!(loops0[0].last_committed_state, None);
        assert_eq!(loops0[0].epochs.len(), 1);
        assert_eq!(loops0[0].epochs[0].epoch, 0);
        assert_eq!(loops0[0].epochs[0].outcome, "in_progress");
        assert_eq!(
            loops0[0].epochs[0].step_outputs.get("next_round"),
            Some(&json!(1))
        );

        // 2. One committed epoch + second in-progress iteration:
        let partial_epoch1 = vec![
            cp("fk1:refine@0/next_round", Control::Bind(json!(1))),
            cp("fk1:refine@0/$exit", Control::Continue(json!({"round": 1}))),
            cp("fk1:refine@1/next_round", Control::Bind(json!(2))),
        ];
        let loops1 = inspect_revise_states(&partial_epoch1).unwrap();
        assert_eq!(loops1[0].committed_epochs, 1);
        assert_eq!(loops1[0].last_epoch, Some(0));
        assert_eq!(loops1[0].last_committed_state, Some(json!({"round": 1})));
        assert_eq!(loops1[0].epochs.len(), 2);
        assert_eq!(loops1[0].epochs[0].outcome, "continue");
        assert_eq!(loops1[0].epochs[1].outcome, "in_progress");
        assert_eq!(
            loops1[0].epochs[1].step_outputs.get("next_round"),
            Some(&json!(2))
        );

        // 3. Live nested loop before inner loop returns: ONLY `fk1:outer@0/inner@0/x` exists.
        //    Both `fk1:outer` (epoch 0 in_progress, no leaked step_outputs) and
        //    `fk1:outer@0/inner` (epoch 0 in_progress, step_outputs["x"] = 7) must appear.
        let nested_wait = vec![cp("fk1:outer@0/inner@0/x", Control::Bind(json!(7)))];
        let nested = inspect_revise_states(&nested_wait).unwrap();
        assert_eq!(nested.len(), 2, "{nested:?}");

        let outer = nested.iter().find(|l| l.loop_frame == "fk1:outer").unwrap();
        assert_eq!(outer.committed_epochs, 0);
        assert_eq!(outer.last_epoch, None);
        assert!(!outer.completed);
        assert_eq!(outer.epochs.len(), 1);
        assert_eq!(outer.epochs[0].epoch, 0);
        assert_eq!(outer.epochs[0].outcome, "in_progress");
        assert!(outer.epochs[0].step_outputs.is_empty());

        let inner = nested
            .iter()
            .find(|l| l.loop_frame == "fk1:outer@0/inner")
            .unwrap();
        assert_eq!(inner.committed_epochs, 0);
        assert_eq!(inner.last_epoch, None);
        assert!(!inner.completed);
        assert_eq!(inner.epochs.len(), 1);
        assert_eq!(inner.epochs[0].epoch, 0);
        assert_eq!(inner.epochs[0].outcome, "in_progress");
        assert_eq!(inner.epochs[0].step_outputs.get("x"), Some(&json!(7)));

        // Also test via real compiled nested revise IR + Store.
        let nested_src = r#"afl 1
workflow nested_revise {
  step outer = revise(
    initial: { total: 0 },
    max_iterations: 2,
    on_exhaust: emit_state
  ) state {
    step inner = revise(
      initial: { v: state.total },
      max_iterations: 2,
      on_exhaust: emit_state
    ) state {
      let bumped = state.v + 1
      break { v: bumped }
    }
    break { total: inner.v + 10 }
  }
  outputs { result: outer }
}
"#;
        let compiled = afl_ir::compile("nested.afl", nested_src).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        store
            .record_run(
                "run-nested",
                &RunHeader {
                    pin_digest: format!("sha256:{}", "1".repeat(64)),
                    bytes: br#"{"schema":"afl/run-header@1"}"#.to_vec(),
                },
            )
            .unwrap();
        let wait_rec = cp("fk1:outer@0/inner@0/bumped", Control::Bind(json!(1)));
        store
            .record_checkpoint("run-nested", &wait_rec.frame, &wait_rec.bytes)
            .unwrap();
        let snap = store.inspect_run("run-nested").unwrap().unwrap();
        let inspected =
            inspect_revise_states_with_ir(&snap.checkpoints, Some(&compiled.ir)).unwrap();
        assert_eq!(inspected.len(), 2, "{inspected:?}");
        assert_eq!(inspected[0].loop_frame, "fk1:outer");
        assert_eq!(inspected[0].epochs[0].outcome, "in_progress");
        assert!(inspected[0].epochs[0].step_outputs.is_empty());
        assert_eq!(inspected[1].loop_frame, "fk1:outer@0/inner");
        assert_eq!(
            inspected[1].epochs[0].step_outputs.get("bumped"),
            Some(&json!(1))
        );
    }

    #[test]
    fn tolerates_teardown_failure_and_step_hook_checkpoints_and_rejects_corrupt_variants() {
        let reg_checkpoint = serde_json::to_vec(&Checkpoint {
            schema: CHECKPOINT_SCHEMA.into(),
            control: Control::Next,
            deferred_writes: None,
            obligations: Vec::new(),
            drain_hooks: Vec::new(),
            exit_bench_roots: BTreeMap::new(),
            cleanups: Vec::new(),
        })
        .unwrap();

        let body_failure_2 = serde_json::to_vec(&("fk1:refine@0/work", "body failed")).unwrap();
        let body_failure_3 = serde_json::to_vec(&(
            "fk1:refine@0/work",
            "body failed",
            Some(reg_checkpoint.clone()),
        ))
        .unwrap();
        let body_failure_poll =
            serde_json::to_vec(&("fk1:watch_step#poll@0", "poll failed")).unwrap();
        let teardown_failure = serde_json::to_vec(&(
            "fk1:cleanup_a",
            "teardown failed",
            Some(reg_checkpoint.clone()),
        ))
        .unwrap();
        let teardown_followup = serde_json::to_vec(&Some(reg_checkpoint)).unwrap();

        for body_bytes in [body_failure_2, body_failure_3, body_failure_poll] {
            let valid = vec![
                raw_cp(BODY_FAILURE_FRAME, &body_bytes),
                raw_cp(TEARDOWN_FAILURE_FRAME, &teardown_failure),
                raw_cp("fk1:$teardown/cleanup_b", &teardown_followup),
                raw_cp(
                    "fk1:refine@0/work/$on_step_start/$hook/audit/$filter",
                    b"true",
                ),
                raw_cp(
                    "fk1:refine@0/work/$on_step_complete/$hook/audit/$filter",
                    b"false",
                ),
                raw_cp("fk1:refine@0/work/$on_error/$hook/failed/$error", b"true"),
                cp(
                    "fk1:refine@0/work/$on_step_start/$hook/audit/note",
                    Control::Bind(json!("started")),
                ),
                cp(
                    "fk1:refine@0/work/$on_error/$hook/failed/note",
                    Control::Bind(json!("handled")),
                ),
                cp("fk1:refine@0/work", Control::Bind(json!(1))),
                cp("fk1:refine@0/$exit", Control::Break(json!({"round": 1}))),
                cp("fk1:refine", Control::Bind(json!({"round": 1}))),
            ];
            let loops = inspect_revise_states(&valid).expect("teardown and step hooks must pass");
            assert_eq!(loops.len(), 1);
            assert_eq!(loops[0].loop_frame, "fk1:refine");
            assert_eq!(loops[0].committed_epochs, 1);
            assert!(loops[0].completed);
            // Step hook outputs must not leak into loop step_outputs.
            assert_eq!(loops[0].epochs[0].step_outputs.len(), 1);
            assert_eq!(loops[0].epochs[0].step_outputs.get("work"), Some(&json!(1)));
        }

        // Verify with real compiled IR containing step hooks and cleanup.
        let source = r#"afl 1
workflow hook_and_revise {
  hook starting on_step_start(frame_key() == frame_key()) for hook_and_revise {
    let note = true
  }
  hook failed on_error(target: work) for hook_and_revise {
    let handled = true
  }
  cleanup(on: always) {
    let done = true
  }
  step refine = revise(
    initial: { n: 0 },
    max_iterations: 2,
    on_exhaust: emit_state
  ) state {
    step work = branch (true) {
      true => { emit state.n + 1 }
      else => { emit state.n }
    }
    break { n: work }
  }
  outputs { n: refine.n }
}
"#;
        let compiled = afl_ir::compile("hook_revise.afl", source).unwrap();
        let start_hook = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "hook" && op.operands["event"] == "on_step_start")
            .unwrap()
            .path
            .as_str();
        let error_hook = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "hook" && op.operands["event"] == "on_error")
            .unwrap()
            .path
            .as_str();
        let cleanup_path = compiled
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "cleanup")
            .unwrap()
            .path
            .as_str();
        let with_ir_records = vec![
            raw_cp(
                BODY_FAILURE_FRAME,
                &serde_json::to_vec(&("fk1:refine@0/work", "failed")).unwrap(),
            ),
            raw_cp(
                TEARDOWN_FAILURE_FRAME,
                &serde_json::to_vec(&(
                    format!("fk1:{cleanup_path}"),
                    "cleanup failed",
                    None::<Vec<u8>>,
                ))
                .unwrap(),
            ),
            raw_cp(
                &format!("fk1:refine@0/work/$on_step_start/$hook/{start_hook}/$filter"),
                b"true",
            ),
            cp(
                &format!("fk1:refine@0/work/$on_step_start/$hook/{start_hook}/note"),
                Control::Bind(json!(true)),
            ),
            raw_cp(
                &format!("fk1:refine@0/work/$on_error/$hook/{error_hook}/$error"),
                b"true",
            ),
            cp(
                &format!("fk1:refine@0/work/$on_error/$hook/{error_hook}/handled"),
                Control::Bind(json!(true)),
            ),
            cp("fk1:refine@0/work", Control::Bind(json!(1))),
        ];
        let loops = inspect_revise_states_with_ir(&with_ir_records, Some(&compiled.ir))
            .expect("compiled IR must validate teardown failure and step hook checkpoints");
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].loop_frame, "fk1:refine");
        assert_eq!(loops[0].epochs[0].outcome, "in_progress");
        assert_eq!(loops[0].epochs[0].step_outputs.get("work"), Some(&json!(1)));

        // Also run the workflow end-to-end so real step-hook filter/body/cleanup checkpoints
        // produced by the reducer pass `inspect_revise_states_with_ir`.
        let (live_ir, live_checkpoints, live_outcome) =
            compile_and_run_structural(source, json!({}));
        assert!(matches!(live_outcome, Outcome::Succeeded(_)));
        assert!(
            live_checkpoints
                .iter()
                .any(|cp| cp.frame.as_str().contains("/$on_step_start/$hook/")),
            "expected live run to emit step-hook checkpoints"
        );
        let live_loops = inspect_revise_states_with_ir(&live_checkpoints, Some(&live_ir))
            .expect("live step-hook and cleanup run must pass revise state inspection");
        assert_eq!(live_loops.len(), 1);
        assert_eq!(live_loops[0].loop_frame, "fk1:refine");
        assert!(live_loops[0].completed);
        assert_eq!(live_loops[0].committed_epochs, 1);
        assert_eq!(live_loops[0].final_value, Some(json!({"n": 1})));

        // Trailing `@epoch` on non-monitor loop opcodes MUST still be rejected even with IR.
        assert!(
            inspect_revise_states_with_ir(&[cp("fk1:refine@0", Control::Next)], Some(&compiled.ir))
                .is_err()
        );

        // Negative controls with pinned IR: mismatched hook kind, missing filter operand,
        // non-hook declaration opcode, target mismatch, and non-drain hook under `$drain`
        // MUST all be rejected fail-closed.
        for mismatched in [
            raw_cp(
                &format!("fk1:refine@0/work/$on_step_start/$hook/{error_hook}/$filter"),
                b"true",
            ),
            cp(
                &format!("fk1:refine@0/work/$on_step_start/$hook/{error_hook}/handled"),
                Control::Bind(json!(true)),
            ),
            raw_cp(
                &format!("fk1:refine@0/work/$on_error/$hook/{start_hook}/$error"),
                b"true",
            ),
            raw_cp(
                &format!("fk1:refine@0/work/$on_error/$hook/{error_hook}/$filter"),
                b"true",
            ),
            raw_cp(
                &format!("fk1:refine@0/work/$on_step_start/$hook/{cleanup_path}/$filter"),
                b"true",
            ),
            raw_cp(
                &format!("fk1:refine/$on_error/$hook/{error_hook}/$error"),
                b"true",
            ),
            cp(
                &format!("fk1:$drain/$hook/{start_hook}/note"),
                Control::Bind(json!(true)),
            ),
        ] {
            assert!(
                inspect_revise_states_with_ir(&[mismatched.clone()], Some(&compiled.ir)).is_err(),
                "mismatched hook binding at {} must be rejected with pinned IR",
                mismatched.frame.as_str()
            );
        }

        // Negative controls: malformed teardown/hook checkpoints must fail closed.
        let bad_reg_bytes = serde_json::to_vec(&(
            "fk1:cleanup_a",
            "teardown failed",
            Some(b"{not-a-checkpoint}".to_vec()),
        ))
        .unwrap();
        for corrupt in [
            raw_cp(BODY_FAILURE_FRAME, b"{not-json"),
            raw_cp(
                BODY_FAILURE_FRAME,
                &serde_json::to_vec(&("fk1:watch#poll@01", "non-canonical poll")).unwrap(),
            ),
            raw_cp(TEARDOWN_FAILURE_FRAME, b"{not-json"),
            raw_cp(TEARDOWN_FAILURE_FRAME, &bad_reg_bytes),
            raw_cp("fk1:$teardown/cleanup_b", b"{not-json"),
            raw_cp("fk1:$teardown/$body/extra", b"null"),
            raw_cp(
                "fk1:refine@0/work/$on_step_start/$hook/audit/$filter",
                b"maybe",
            ),
            raw_cp("fk1:refine@0/work/$hook/audit/$filter", b"true"),
            raw_cp(
                "fk1:refine@0/work/$on_step_start/$hook/audit/$error",
                b"true",
            ),
            raw_cp("fk1:refine@0/work/$on_error/$hook/failed/$error", b"false"),
            raw_cp("fk1:refine@0/work/$on_error/$hook/failed/note", b"{bad"),
        ] {
            assert!(
                inspect_revise_states(&[corrupt.clone()]).is_err(),
                "corrupt teardown/hook checkpoint at {} must fail closed",
                corrupt.frame.as_str()
            );
        }
    }

    #[test]
    fn preflight_opcode_covers_every_afl_ir_opcode() {
        const ALL_IR_OPCODES: &[&str] = &[
            "policy",
            "limits",
            "memory",
            "outputs",
            "context",
            "monitor",
            "let",
            "require",
            "escalate",
            "decide",
            "call",
            "subflow",
            "branch",
            "match",
            "cleanup",
            "hook",
            "parallel",
            "revise",
            "for",
            "for_each",
            "emit",
            "yield",
            "continue",
            "break",
            "abort",
            "grant",
            "obligation",
        ];
        for opcode in ALL_IR_OPCODES {
            assert!(
                PreflightOpcode::parse(opcode).is_some(),
                "PreflightOpcode::parse must handle AFL IR opcode `{opcode}`"
            );
        }
        assert!(PreflightOpcode::parse("unknown_opcode").is_none());
    }
}
