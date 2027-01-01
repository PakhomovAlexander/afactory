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
    call_checkpoint, check_call_checkpoint, completed_call_value, operation_effect_id,
    read_call_checkpoint,
};
pub use monitor::MonitorWait;
use std::collections::{BTreeMap, BTreeSet};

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

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid {0} in AFL execution")]
    Invalid(&'static str),
    #[error("unresolved AFL reference: {0}")]
    Reference(String),
    #[error("required AFL adapter unavailable for {0}")]
    AdapterUnavailable(String),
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
    #[error("AFL dispatch at {frame} has no confirmed outcome: {source}")]
    UncertainDispatch { frame: String, source: Box<Error> },
    #[error("AFL subrun capacity is temporarily unavailable")]
    SubrunCapacity,
    #[error("{source}")]
    ObservedProviderUsage {
        source: Box<Error>,
        usage: storage::Allowance,
    },
    #[error("AFL provider attempt ended with {status:?} and no usable result")]
    ProviderTerminal {
        status: storage::ProviderStatus,
        usage: Option<storage::Allowance>,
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

impl Error {
    /// Apply the same admission policy before dispatch and during recovery.
    pub fn managed_authority_block(&self) -> Option<&'static str> {
        match self {
            Self::ProviderTerminal {
                status: storage::ProviderStatus::Blocked,
                ..
            } => Some("E_ADMISSION_REQUIRED"),
            Self::Invalid(code) | Self::Approval(approval::Error::Trust(code))
                if matches!(
                    *code,
                    "E_OWNER_DENIED"
                        | "E_ADMISSION_EXPIRED"
                        | "E_STALE_ADMISSION"
                        | "E_ADMISSION_REQUIRED"
                        | "E_INVALID_ADMISSION"
                        | "E_EXECUTION_AUTHORITY_UNAVAILABLE"
                ) =>
            {
                Some(*code)
            }
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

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
        let mut state = self.bind_with_env(inputs, policy, env)?;
        state.values.insert(
            "run".into(),
            json!({"id": run_id, "started_by": run.started_by, "requested_by": run.on_behalf_of}),
        );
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
        let state = self.bind(inputs, policy)?;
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
            self.bind(&bindings.inputs, &bindings.policy)?,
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

    fn bind(&self, inputs: &Value, policy: &Value) -> Result<State> {
        self.bind_with_env(inputs, policy, &json!({}))
    }

    fn bind_with_env(&self, inputs: &Value, policy: &Value, env: &Value) -> Result<State> {
        Self::bind_ir(&self.ir, inputs, policy, env)
    }

    fn bind_ir(ir: &Ir, inputs: &Value, policy: &Value, env: &Value) -> Result<State> {
        Self::bind_ir_with_reducer(ir, inputs, policy, env, &Reducer::default())
    }

    fn bind_ir_with_reducer(
        ir: &Ir,
        inputs: &Value,
        policy: &Value,
        env: &Value,
        reducer: &Reducer<'_>,
    ) -> Result<State> {
        let mut state = State::default();
        state.values.insert("env".into(), env.clone());
        state
            .value_trust
            .insert("env".into(), "PolicyLiteral".into());
        if !policy.is_object() {
            return Err(Error::Invalid("policy bindings"));
        }
        state.values.insert("policy".into(), policy.clone());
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
                    reducer.eval(&field["default"]["expression"], &state)?
                }
                None => return Err(Error::Reference(format!("in.{name}"))),
            };
            validate_binding(field, &value, &state)?;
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
        mut state: State,
        admission: Option<&approval::Admission<'_>>,
        execution: Option<&execution::Execution<'_>>,
    ) -> Result<Outcome> {
        state
            .values
            .entry("run".into())
            .or_insert_with(|| json!({"id": run_id}));
        let ops: Vec<_> = self.ir.opcodes.iter().map(Step::from).collect();
        let mut journal = Some(Journal {
            store,
            run_id,
            execution,
            admission,
            cleanups: Vec::new(),
            obligations: Vec::new(),
            decision_hooks: Vec::new(),
            event_hooks: Vec::new(),
            drain_hooks: Vec::new(),
            barriers: Vec::new(),
            pending_barrier_commit: None,
        });
        let result = Reducer::default().block(&ops, "", &mut state, &mut journal);
        let control = match result {
            Err(Error::Waiting(key)) => return Ok(Outcome::Waiting(key)),
            Err(Error::WaitingMonitor(wait)) => return Ok(Outcome::WaitingMonitor(wait)),
            Err(Error::Suspended(key)) => return Ok(Outcome::Suspended(*key)),
            Err(
                error @ (Error::DecisionRequired(_)
                | Error::Store(_)
                | Error::Json(_)
                | Error::Invalid("checkpoint schema")
                | Error::Approval(_)
                | Error::UnknownOutcome(_)
                | Error::UncertainDispatch { .. }
                | Error::ProviderTerminal { .. }
                | Error::Deadline
                | Error::SubrunCapacity
                | Error::Subrun(
                    crate::subrun::Error::Store(_)
                    | crate::subrun::Error::Json(_)
                    | crate::subrun::Error::UnresolvedLaunch { .. },
                )
                | Error::Pool(_)
                | Error::PinMismatch
                | Error::ObligationUnsettled(_)),
            ) => return Err(error),
            terminal => {
                let terminal_kind = match &terminal {
                    Ok(Control::Cancelled(_)) => "cancel",
                    Ok(Control::Escalated(_)) => "escalate",
                    Err(_) => "error",
                    Ok(_) => "succeeded",
                };
                let drain_frame = FrameKey::new("fk1:$drain")?;
                Reducer::default().fire_hooks(
                    &ops,
                    "on_drain",
                    &self.ir.workflow_id,
                    &drain_frame,
                    &state,
                    &mut journal,
                )?;
                let obligations =
                    std::mem::take(&mut journal.as_mut().expect("run journal").obligations);
                for obligation in obligations.into_iter().rev() {
                    let Obligation {
                        path,
                        name,
                        on_mode,
                        frame,
                        mut captured,
                    } = obligation;
                    if on_mode != "always" && on_mode != terminal_kind {
                        continue;
                    }
                    let already_settled = journal
                        .as_ref()
                        .expect("run journal")
                        .store
                        .obligation_settled(run_id, &frame)?
                        .ok_or(crate::storage::Error::Missing("obligation"))?;
                    if already_settled {
                        state.settled_obligations.insert(frame);
                        continue;
                    }
                    captured.settled.extend(state.settled.iter().cloned());
                    captured
                        .settled_obligations
                        .extend(state.settled_obligations.iter().cloned());
                    match Reducer::default().block(&ops, &path, &mut captured, &mut journal) {
                        Ok(Control::Next) => {
                            journal
                                .as_mut()
                                .expect("run journal")
                                .store
                                .mark_obligation_settled(run_id, &frame)?;
                            state.settled_obligations.insert(frame);
                        }
                        Ok(_) | Err(_) => return Err(Error::ObligationUnsettled(name)),
                    }
                }
                let cleanups = std::mem::take(&mut journal.as_mut().expect("run journal").cleanups);
                for (path, mut captured) in cleanups.into_iter().rev() {
                    captured.settled.extend(state.settled.iter().cloned());
                    captured
                        .settled_obligations
                        .extend(state.settled_obligations.iter().cloned());
                    if !matches!(
                        Reducer::default().block(&ops, &path, &mut captured, &mut journal)?,
                        Control::Next
                    ) {
                        return Err(Error::Invalid("workflow cleanup exit"));
                    }
                }
                terminal?
            }
        };
        if let Some(entry) = journal.as_mut()
            && let Some(exec) = entry.execution.as_ref()
            && exec.subruns.is_some()
        {
            exec.with_admission(entry.store, |_, _, _| Ok(()))?;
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
    let old_state = Program::bind_ir(input.old_ir, &old.inputs, &old.policy, &json!({}))?;
    let new_state = Program::bind_ir(input.new_ir, &new.inputs, &new.policy, &json!({}))?;
    for field in &input.old_ir.inputs {
        let name = string(&field["name"])?;
        if old_state.values["in"].get(name) != new_state.values["in"].get(name) {
            return Err(Error::PinMismatch);
        }
    }
    Ok(())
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
    let old_state = Program::bind_ir(old_ir, &old.inputs, &old.policy, &json!({}))?;
    let new_state = Program::bind_ir(new_ir, &new.inputs, &new.policy, &json!({}))?;
    for field in &old_ir.inputs {
        let name = string(&field["name"])?;
        if old_state.values["in"].get(name) != new_state.values["in"].get(name) {
            return Err(Error::PinMismatch);
        }
    }
    Ok(true)
}

pub(crate) fn resolve_workflow_cost_cap(
    ir: &Ir,
    pin_bytes: &[u8],
    admitted: Option<(&Value, &Value, &Value)>,
) -> std::result::Result<Option<u64>, Error> {
    let Some(limits) = ir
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
    let state = if let Ok(bindings) = serde_json::from_slice::<RunBindings>(pin_bytes)
        && bindings.schema == "afl/structural-run@1"
    {
        Program::bind_ir(ir, &bindings.inputs, &bindings.policy, &json!({}))?
    } else if let Some((inputs, policy, env)) = admitted {
        Program::bind_ir(ir, inputs, policy, env)?
    } else {
        return Err(Error::Invalid(
            "dynamic max_cost_usd_expr requires authenticated bindings",
        ));
    };
    execution::resolve_max_cost_usd(limits, &state)
}

fn validate_binding(field: &Value, value: &Value, state: &State) -> Result<()> {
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
            return Err(Error::Invalid("input outside range"));
        }
    }
    if let Some(path) = field["within"].as_str() {
        let allowed = Reducer::default().eval(&json!({"ref": path}), state)?;
        if !array(&allowed)?.contains(value) {
            return Err(Error::Invalid("input outside allowlist"));
        }
    }
    Ok(())
}

fn decode_input(ty: &Value, value: &Value) -> Result<Value> {
    let member = &ty["value"];
    match string(&ty["kind"])? {
        "scalar" => {
            let valid = match string(member)? {
                "Int" => value.is_i64(),
                "Bool" => value.is_boolean(),
                "Text" => value.is_string(),
                _ => {
                    effects::bindable(ty, value)?.signing_bytes()?;
                    true
                }
            };
            if !valid {
                return Err(Error::Invalid("input type"));
            }
            Ok(value.clone())
        }
        "list" => array(value)?
            .iter()
            .map(|value| decode_input(member, value))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        "optional" if value.is_null() => Ok(Value::Null),
        "optional" => Ok(json!({"some": decode_input(member, value)?})),
        "tuple" => {
            let types = array(member)?;
            let values = array(value)?;
            if types.len() != values.len() {
                return Err(Error::Invalid("input type"));
            }
            types
                .iter()
                .zip(values)
                .map(|(ty, value)| decode_input(ty, value))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array)
        }
        kind @ ("record" | "schema") => {
            let fields = if kind == "schema" { &member[1] } else { member };
            let fields = fields
                .as_object()
                .ok_or(Error::Invalid("compiled record"))?;
            let obj = value.as_object().ok_or(Error::Invalid("input type"))?;
            if obj.len() != fields.len() || !fields.keys().all(|key| obj.contains_key(key)) {
                return Err(Error::Invalid("input type"));
            }
            fields
                .iter()
                .map(|(name, ty)| Ok((name.clone(), decode_input(ty, &obj[name])?)))
                .collect::<Result<serde_json::Map<_, _>>>()
                .map(Value::Object)
        }
        _ => Err(Error::Invalid("unsupported input type")),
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

impl State {
    fn bind_actor(
        &mut self,
        run: &approval::RunContext,
        owners: &afl_ir::OwnerGroups,
    ) -> Result<()> {
        self.values.insert(
            "run".into(),
            json!({"started_by": run.started_by, "requested_by": run.on_behalf_of}),
        );
        self.values
            .insert("$owners".into(), serde_json::to_value(owners)?);
        Ok(())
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
}

const CHECKPOINT_SCHEMA: &str = "afl/structural-checkpoint@7";

impl Checkpoint {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let checkpoint: Self = serde_json::from_slice(bytes)?;
        if checkpoint.schema != CHECKPOINT_SCHEMA {
            return Err(Error::Invalid("checkpoint schema"));
        }

        // Derived Serde readers also accept positional structs. Check the original
        // record shapes separately so typed decoding still catches duplicate fields
        // and the shape check leaves opaque business values alone.
        let wire: Value = serde_json::from_slice(bytes)?;
        let outbox = &wire["deferred_writes"];
        let writes = [&outbox["kv_puts"], &outbox["event_appends"]];
        let drains = [&wire["obligations"], &wire["drain_hooks"]];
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
            || drains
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

pub(crate) fn check_structural_checkpoint(bytes: &[u8]) -> Result<()> {
    Checkpoint::decode(bytes).map(drop)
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

fn validate_auxiliary_checkpoint(frame: &str, bytes: &[u8]) -> Result<bool> {
    if frame == "fk1:$cli_terminal" {
        let value: Value = serde_json::from_slice(bytes)?;
        if !value.is_object()
            || value.get("schema").and_then(Value::as_str) != Some("afl/cli-terminal@1")
        {
            return Err(Error::Invalid("cli terminal checkpoint"));
        }
        return Ok(true);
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
            if epoch.to_string() != epoch_str || idx + 1 >= parts.len() {
                return Err(Error::Invalid("checkpoint frame"));
            }
            ParsedSegment {
                name,
                epoch: Some(epoch),
            }
        } else {
            if *segment == "$hook" {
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
                        if owner.operands["upper_bound"]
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
        parse_structural_segments(trigger, ir, true)?;
        parse_structural_segments(hook_body, ir, false)?;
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
        if validate_auxiliary_checkpoint(frame, &record.bytes)? {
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

struct BarrierScope {
    epoch: u64,
    next_seq: u64,
    outbox: BarrierOutbox,
}

impl BarrierScope {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            next_seq: 0,
            outbox: BarrierOutbox::default(),
        }
    }

    fn new_nested(parent: &Self) -> Self {
        Self {
            epoch: parent.epoch,
            next_seq: parent.next_seq,
            outbox: BarrierOutbox::default(),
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

struct Journal<'a, 'host> {
    store: &'a mut Store,
    run_id: &'a str,
    admission: Option<&'a approval::Admission<'a>>,
    execution: Option<&'host execution::Execution<'host>>,
    cleanups: Vec<(String, State)>,
    obligations: Vec<Obligation>,
    decision_hooks: Vec<(String, State)>,
    event_hooks: Vec<(String, String, State)>,
    // Like obligations, terminal drain hooks outlive the block that registered them.
    drain_hooks: Vec<DrainHook>,
    barriers: Vec<BarrierScope>,
    pending_barrier_commit: Option<crate::storage::BarrierOutbox>,
}

#[derive(Clone, Copy)]
struct Step<'a> {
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

#[derive(Default)]
struct Reducer<'a> {
    replay: Option<replay::BindingReplay<'a>>,
    /// Size a fixed request using only bindings available before launch.
    fixed_provider_only: bool,
}

impl Reducer<'_> {
    fn block(
        &self,
        ops: &[Step<'_>],
        prefix: &str,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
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
            }
        }
        result
    }

    fn block_steps(
        &self,
        ops: &[Step<'_>],
        prefix: &str,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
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
                if let Some(replay) = &self.replay
                    && event == "on_decision_requested"
                {
                    replay
                        .hooks
                        .borrow_mut()
                        .push((step.path.into(), state.clone()));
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
                    } else if matches!(event, "on_exhaust" | "on_timeout") {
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
                    journal
                        .store
                        .register_obligation(journal.run_id, name, &frame, on_mode)?;
                    if journal
                        .store
                        .obligation_settled(journal.run_id, &frame)?
                        .unwrap_or(false)
                    {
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
                }
                continue;
            }
            if prefix.is_empty() && step.opcode == "cleanup" {
                if let Some(replay) = &self.replay {
                    replay
                        .cleanups
                        .borrow_mut()
                        .push((step.path.into(), state.clone()));
                    continue;
                }
                if let Some(journal) = journal.as_mut().filter(|entry| entry.execution.is_some()) {
                    if step.operands["on"] != "always" {
                        return Err(Error::Invalid("workflow cleanup mode"));
                    }
                    journal.cleanups.push((step.path.to_owned(), state.clone()));
                    continue;
                }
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
                            } else if let Some(root) = step.operands["expression"]
                                .get("ref")
                                .and_then(Value::as_str)
                                .map(|r| r.split('.').next().unwrap_or(r))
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
        journal: &mut Option<Journal<'_, '_>>,
    ) -> Result<Control> {
        let key = state.frame(step.path)?;
        if let Some(replay) = &self.replay
            && let Some(control) = self.replay_frame(replay, ops, step, state, &key)?
        {
            return Ok(control);
        }
        if let Some(journal) = journal.as_mut()
            && let Some(bytes) = journal.store.checkpoint(journal.run_id, &key)?
        {
            let checkpoint = Checkpoint::decode(&bytes)?;
            if let (Some(outbox), Some(barrier)) =
                (checkpoint.deferred_writes, journal.barriers.last_mut())
            {
                barrier.restore_outbox(outbox);
            }
            journal.obligations.extend(checkpoint.obligations);
            journal.drain_hooks.extend(checkpoint.drain_hooks);
            state.exit_bench_roots = checkpoint.exit_bench_roots;
            return Ok(checkpoint.control);
        }
        if let Some(entry) = journal.as_mut()
            && let Some(exec) = entry.execution.as_ref()
            && exec.subruns.is_some()
        {
            exec.with_admission(entry.store, |_, _, _| Ok(()))?;
        }
        let barrier_snapshot = journal
            .as_ref()
            .and_then(|j| j.barriers.last())
            .map(|b| (b.outbox.kv_puts.len(), b.outbox.event_appends.len()));
        let obligation_start = journal.as_ref().map_or(0, |entry| entry.obligations.len());
        let drain_hook_start = journal.as_ref().map_or(0, |entry| entry.drain_hooks.len());
        let mut child = state.clone();
        child.path = step.path.into();
        child.exit_bench_roots.clear();
        let control = self.step(ops, step, &mut child, journal)?;
        state.exit_bench_roots = child.exit_bench_roots;
        if let Some(journal) = journal {
            let deferred_writes = if let (Some((kv_before, ev_before)), Some(barrier)) =
                (barrier_snapshot, journal.barriers.last())
            {
                let kv_puts = barrier.outbox.kv_puts[kv_before..].to_vec();
                let event_appends = barrier.outbox.event_appends[ev_before..].to_vec();
                if kv_puts.is_empty() && event_appends.is_empty() {
                    None
                } else {
                    Some(crate::storage::BarrierOutbox {
                        kv_puts,
                        event_appends,
                    })
                }
            } else {
                None
            };
            let checkpoint = Checkpoint {
                schema: CHECKPOINT_SCHEMA.into(),
                control,
                deferred_writes,
                obligations: journal.obligations[obligation_start..].to_vec(),
                drain_hooks: journal.drain_hooks[drain_hook_start..].to_vec(),
                exit_bench_roots: state.exit_bench_roots.clone(),
            };
            let bytes = serde_json::to_vec(&checkpoint)?;
            if let Some(outbox) = journal.pending_barrier_commit.take() {
                journal.store.commit_memory_barrier_with_checkpoint(
                    &outbox,
                    journal.run_id,
                    &key,
                    &bytes,
                )?;
            } else {
                journal
                    .store
                    .record_checkpoint(journal.run_id, &key, &bytes)?;
            }
            return Ok(checkpoint.control);
        }
        Ok(control)
    }

    fn step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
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
            "grant" => self.grant_step(ops, step, state, journal)?,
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
            "parallel" => {
                let mut results = serde_json::Map::new();
                let pushed_barrier = if let Some(journal) = journal.as_mut() {
                    let scope = if let Some(parent) = journal.barriers.last() {
                        BarrierScope::new_nested(parent)
                    } else {
                        let barrier_frame = state.frame(path)?;
                        let epoch = journal
                            .store
                            .allocate_barrier_epoch(journal.run_id, &barrier_frame)?;
                        BarrierScope::new(epoch)
                    };
                    journal.barriers.push(scope);
                    true
                } else {
                    false
                };
                let mut arm_exit_roots = BTreeMap::new();
                let arms_result: Result<std::result::Result<(), Control>> = (|| {
                    for arm in array(&args["arms"])? {
                        let arm_path = string(&arm["path"])?;
                        let arm_step = ops
                            .iter()
                            .find(|op| op.path == arm_path)
                            .ok_or(Error::Invalid("parallel arm"))?;
                        let mut arm_state = state.clone();
                        let outcome = self.frame(ops, *arm_step, &mut arm_state, journal)?;
                        match outcome {
                            Control::Bind(value) => {
                                let name = arm_path
                                    .rsplit('/')
                                    .next()
                                    .ok_or(Error::Invalid("arm name"))?;
                                if !arm_state.exit_bench_roots.is_empty() {
                                    rekey_bench_roots(
                                        &arm_state.exit_bench_roots,
                                        "$exit",
                                        &format!("$exit.{name}"),
                                        &mut arm_exit_roots,
                                    );
                                }
                                let value = if arm["grace_ms"].is_null() {
                                    value
                                } else {
                                    json!({"some": value})
                                };
                                results.insert(name.into(), value);
                            }
                            exit => return Ok(Err(exit)),
                        }
                    }
                    Ok(Ok(()))
                })();
                state.exit_bench_roots = arm_exit_roots;
                let barrier = if pushed_barrier {
                    journal.as_mut().and_then(|j| j.barriers.pop())
                } else {
                    None
                };
                match arms_result? {
                    Ok(()) => {
                        if let (Some(barrier), Some(journal)) = (barrier, journal.as_mut()) {
                            if let Some(parent) = journal.barriers.last_mut() {
                                parent.restore_outbox(barrier.outbox);
                            } else if !barrier.outbox.kv_puts.is_empty()
                                || !barrier.outbox.event_appends.is_empty()
                            {
                                journal.pending_barrier_commit = Some(barrier.outbox);
                            }
                        }
                        Control::Bind(Value::Object(results))
                    }
                    Err(exit) => return Ok(exit),
                }
            }
            "for" => self.for_fold(ops, path, args, state, journal)?,
            "for_each" => self.for_each(ops, path, args, state, journal)?,
            "revise" => self.revise(ops, path, args, state, journal)?,
            "call"
                if args["operation"]
                    .as_str()
                    .is_some_and(|op| op.starts_with("@std/memory@1.")) =>
            {
                return self.memory_op(step, state, journal);
            }
            "call" => return self.effect(ops, step, state, journal),
            "decide" if args["consumer_binding"].is_null() => {
                self.structural_decision(ops, step, state, journal)?
            }
            "decide" => return self.decision(ops, step, state, journal),
            _ => return Err(Error::Unavailable(opcode.into())),
        })
    }

    fn dispatch(
        &self,
        ops: &[Step<'_>],
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
    ) -> Result<Control> {
        let subject_expr = &args["subject"]["expression"];
        let subject = self.eval(subject_expr, state)?;
        for arm in array(&args["arms"])? {
            let path = string(&arm["body"])?;
            let guard = &arm["guard"];
            let mut arm_state = state.clone();
            let matched = if let Some(when) = guard.get("when") {
                boolean(&self.eval(&when["expression"], state)?)?
            } else {
                match_pattern(guard, &subject, subject_expr, path, &mut arm_state)?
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
        journal: &mut Option<Journal<'_, '_>>,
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
        let target_name = path.rsplit('/').next().unwrap_or(path);
        let trigger_frame = state.frame(path)?;
        self.fire_hooks(
            ops,
            "on_exhaust",
            target_name,
            &trigger_frame,
            state,
            journal,
        )?;
        match string(&args["on_exhaust"])? {
            "emit_state" => {
                state.exit_bench_roots.clear();
                rekey_bench_roots(&state_roots, "$state", "$exit", &mut state.exit_bench_roots);
                Ok(Control::Bind(value))
            }
            action => failure_exit(action, "revise iteration bound exhausted"),
        }
    }

    fn for_fold(
        &self,
        ops: &[Step<'_>],
        path: &str,
        args: &Value,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_>>,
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
        journal: &mut Option<Journal<'_, '_>>,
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
        let concurrent = args["parallel"].as_u64().unwrap_or(1) > 1;
        let pushed_barrier = if concurrent && let Some(journal) = journal.as_mut() {
            let scope = if let Some(parent) = journal.barriers.last() {
                BarrierScope::new_nested(parent)
            } else {
                let barrier_frame = state.frame(path)?;
                let epoch = journal
                    .store
                    .allocate_barrier_epoch(journal.run_id, &barrier_frame)?;
                BarrierScope::new(epoch)
            };
            journal.barriers.push(scope);
            true
        } else {
            false
        };
        let mut results = Vec::with_capacity(items.len());
        let loop_result: Result<std::result::Result<(), Control>> = (|| {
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
                match self.block(ops, path, &mut nested, journal)? {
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
        match loop_result? {
            Ok(()) => {
                if let (Some(barrier), Some(journal)) = (barrier, journal.as_mut()) {
                    if let Some(parent) = journal.barriers.last_mut() {
                        parent.restore_outbox(barrier.outbox);
                    } else if !barrier.outbox.kv_puts.is_empty()
                        || !barrier.outbox.event_appends.is_empty()
                    {
                        journal.pending_barrier_commit = Some(barrier.outbox);
                    }
                }
                Ok(Control::Bind(Value::Array(results)))
            }
            Err(exit) => Ok(exit),
        }
    }
}

fn match_pattern(
    guard: &Value,
    subject: &Value,
    subject_expr: &Value,
    path: &str,
    state: &mut State,
) -> Result<bool> {
    if let Some(literal) = guard.get("literal") {
        return Ok(literal == subject);
    }
    if let Some(patterns) = guard.get("alternatives") {
        for pattern in array(patterns)? {
            if match_pattern(pattern, subject, subject_expr, path, state)? {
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
mod checkpoint_tests {
    use super::*;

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
        let bad_roots = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"next"},"exit_bench_roots":[]}"#;
        assert!(Checkpoint::decode(bad_roots).is_err());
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
            cleanups: RefCell::new(Vec::new()),
            hooks: RefCell::new(Vec::new()),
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
        let mut first_journal = Some(Journal {
            store: &mut store,
            run_id: "run-fold-replace",
            execution: None,
            admission: None,
            cleanups: Vec::new(),
            obligations: Vec::new(),
            decision_hooks: Vec::new(),
            event_hooks: Vec::new(),
            drain_hooks: Vec::new(),
            barriers: Vec::new(),
            pending_barrier_commit: None,
        });
        Reducer::default()
            .block(&replaced_ops, "", &mut first_state, &mut first_journal)
            .expect("initial journaled fold runs");
        drop(first_journal);
        assert!(!first_state.bench_roots.contains_key("replaced"));

        let mut replay_state = program
            .bind_with_env(&inputs, &empty, &empty)
            .expect("bindings valid");
        replay_state
            .bench_roots
            .insert("in.initial".into(), "fk1:suite_a".into());
        let mut replay_journal = Some(Journal {
            store: &mut store,
            run_id: "run-fold-replace",
            execution: None,
            admission: None,
            cleanups: Vec::new(),
            obligations: Vec::new(),
            decision_hooks: Vec::new(),
            event_hooks: Vec::new(),
            drain_hooks: Vec::new(),
            barriers: Vec::new(),
            pending_barrier_commit: None,
        });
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
}
