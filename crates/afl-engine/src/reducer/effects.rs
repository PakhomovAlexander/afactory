use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    CHECKPOINT_SCHEMA, Checkpoint, Control, Error, Journal, RECORDED_SHAPE, Reducer, Result,
    SharedStore, SourceExecution, State, Step, array,
    execution::{
        AgentMemoryBinding, AgentMemorySnapshot, Call, DispatchKind, Execution, ExecutionPolicy,
        Host, Observation, PublicationCall, WatchObservation, builtin_bench, builtin_review,
        capture_memory_snapshots, memory_snapshot_digest, recorded_response,
    },
    monitor::{MonitorWait, poll_is_due, retry_poll_at},
    recorded_text, string,
};
use crate::{
    approval::{
        self, Bindable, Consumer, Consumption, DecisionSpec, Quorum,
        encoding::{canonical, hash},
    },
    migration::verify::resolve_frame,
    publication::{self, PublicationTiming},
    storage::{
        AttemptBudget, ConsumerBinding, DecisionStatus, EffectKey, EffectRequest, EffectState,
        FrameKey, MemoryScopeKey, MigrationRecord, MonitorEpochState, Reservation, Store,
    },
};

/// Reconcile source calls under their original admission and reservation. This
/// path never claims a launch or invokes a dispatch method.
pub fn reconcile_cutover_effects(
    ir: &afl_ir::Ir,
    store: &mut Store,
    migration: &MigrationRecord,
    source: &SourceExecution<'_>,
    pin_bytes: &[u8],
    host: &dyn Host,
) -> crate::migration::Result<()> {
    use crate::migration::MigrationError;

    let run = source.binding.run;
    crate::migration::pin::check_pin(&migration.old_pin_digest, pin_bytes, ir)?;
    let policy = source.binding.execution;
    let checked = approval::read_run(store, &run.run_id, host.trust())
        .map_err(|error| MigrationError::PinIncompatible(error.to_string()))?;
    if !source.has_execution()
        || &checked != run
        || source.owners != host.trust().owners()
        || run.workflow != ir.workflow_id
        || migration.source_run_id != run.run_id
        || migration.old_pin_digest != run.pin_digest
    {
        return Err(MigrationError::PinIncompatible(
            "source execution binding".into(),
        ));
    }
    let execution = Execution::new(ir, checked, policy, host)
        .map_err(|error| MigrationError::PinIncompatible(error.to_string()))?;
    let effects = store.list_run_effects(&run.run_id)?;
    for effect in &effects {
        store.check_reconciling_owner(migration)?;
        let request = &effect.request;
        if publication::owns_effect(&run.pin_digest, request) {
            if matches!(effect.state, EffectState::Completed(_)) {
                continue;
            }
            let invalid = |detail: &dyn std::fmt::Display| {
                MigrationError::InvalidEffectReplay(format!("{}: {detail}", request.frame.as_str()))
            };
            let (opcode, _) = resolve_frame(ir, &request.frame)
                .ok_or_else(|| invalid(&"missing source publication call"))?;
            source
                .check_consumer(store, ir, &effects, request)
                .map_err(|error| invalid(&error))?;
            let observed = observe_cutover_publication(store, &execution, opcode, request)
                .map_err(|error| invalid(&error))?;
            if let Some(state) = observed {
                store.reconcile_migration_effect(
                    &migration.migration_id,
                    &migration.fence_owner_id,
                    migration.fence_epoch,
                    request,
                    &state,
                    None,
                )?;
            }
            continue;
        }
        let resolved = resolve_frame(ir, &request.frame);
        if let Some((op, trigger)) = resolved
            && (trigger.is_some() || op.operands["operation"] == super::replay::VERIFY_GOAL)
        {
            let validation = || {
                source.check_consumer(store, ir, &effects, request)?;
                if let EffectState::Completed(bytes) = &effect.state
                    && let Some(checkpoint) = store.checkpoint(&run.run_id, &request.frame)?
                {
                    let expected = call_checkpoint(
                        op,
                        completed_call_value(op, run, policy, request, bytes)?,
                    )?;
                    check_call_checkpoint(&checkpoint, &expected)?;
                }
                Ok::<(), Error>(())
            };
            validation().map_err(|error| {
                MigrationError::InvalidEffectReplay(format!("{}: {error}", request.frame.as_str()))
            })?;
        }
        if matches!(effect.state, EffectState::Completed(_))
            && resolved.is_some()
            && store.checkpoint(&run.run_id, &request.frame)?.is_some()
        {
            continue;
        }
        let Some((op, _)) = resolved.filter(|(op, _)| {
            op.op == "call" && op.operands["operation"] == request.consumer.op_id
        }) else {
            return Err(MigrationError::PinIncompatible(format!(
                "effect frame {} does not match its source call",
                request.frame.as_str()
            )));
        };
        let observed =
            observe_cutover_effect(store, &execution, op, request, &effect.state, |store| {
                source.replay_arguments(store, ir, &effects, request)
            })
            .map_err(|error| {
                MigrationError::PinIncompatible(format!(
                    "reconciliation at {}: {error}",
                    request.frame.as_str()
                ))
            })?;
        let Some((state, checkpoint)) = observed else {
            continue;
        };
        store.reconcile_migration_effect(
            &migration.migration_id,
            &migration.fence_owner_id,
            migration.fence_epoch,
            request,
            &state,
            checkpoint.as_deref(),
        )?;
    }
    Ok(())
}

fn observe_cutover_publication(
    store: &mut Store,
    exec: &Execution<'_>,
    opcode: &afl_ir::Opcode,
    effect: &EffectRequest,
) -> Result<Option<EffectState>> {
    let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
    let arguments = recorded_arguments(&bound["business_args"])?;
    let mut call = make_call(
        exec.pin,
        exec.host.cancellation(),
        Step::from(opcode),
        &State::default(),
        &effect.frame,
        &arguments,
    )?;
    let observed = exec.with_admission(store, |store, _, remaining| {
        if call.cancellation.load(Ordering::Acquire) {
            return Err(Error::Deadline);
        }
        exec.authorize(&call)?;
        call.timeout = reconciliation_timeout(&opcode.operands, call.timeout).min(remaining);
        let lookup =
            publication::lookup_dispatch(store, &exec.run, effect).map_err(publication_error)?;
        let adapter = exec
            .host
            .publication(&call)
            .ok_or_else(|| Error::AdapterUnavailable(call.operation.into()))?;
        adapter.lookup(&call, &lookup)
    })?;
    let Some(receipt) = observed else {
        return Ok(None);
    };
    let bytes = canonical(&receipt)?;
    let value = publication::completed_replay(
        store,
        &exec.run.pin_digest,
        &exec.run.workflow,
        effect,
        &bytes,
    )
    .map_err(publication_error)?;
    call_checkpoint(opcode, value)?;
    Ok(Some(EffectState::Completed(bytes)))
}

fn observe_cutover_effect(
    store: &mut Store,
    exec: &Execution<'_>,
    opcode: &afl_ir::Opcode,
    effect: &EffectRequest,
    state: &EffectState,
    replay_arguments: impl FnOnce(&Store) -> Result<Value>,
) -> Result<Option<(EffectState, Option<Vec<u8>>)>> {
    let operation = effect.consumer.op_id.as_str();
    if let EffectState::Completed(bytes) = state {
        let value = completed_call_value(opcode, &exec.run, exec.pin, effect, bytes)?;
        return Ok(Some((state.clone(), Some(call_checkpoint(opcode, value)?))));
    }
    // Only claimed launches can have an external outcome. The provider
    // context is recorded as a digest, which is insufficient for adapter lookup.
    if !opcode.operands["harness"].is_null()
        || builtin_review(operation).is_some()
        || !store.launch_recorded(&effect.key)?
    {
        return Ok(None);
    }
    let fields = &opcode.operands["args"];
    let arguments = if fields.as_object().is_some_and(|args| {
        args.values()
            .any(|field| contains_union(field.get("ty").unwrap_or(&field["type"])))
    }) {
        replay_arguments(store)?
    } else {
        let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
        recorded_arguments(&bound["business_args"])?
    };
    let step = Step {
        path: &opcode.path,
        opcode: &opcode.op,
        operands: &opcode.operands,
    };
    let mut call = make_call(
        exec.pin,
        exec.host.cancellation(),
        step,
        &State::default(),
        &effect.frame,
        &arguments,
    )?;
    if exec.host.publication(&call).is_some() {
        return Err(Error::Invalid("publication owns reconciliation"));
    }
    let key = operation_key(exec, &effect.frame, operation, call.pin)?;
    let subject = approval::GIT_OPS
        .contains(&operation)
        .then(|| recorded_git_subject(effect))
        .transpose()?;
    if key != effect.key
        || key.effect_id != effect.idempotency_key
        || crate::storage::ConsumerBinding::from(
            &consumer(&call, &step.operands["args"], || {
                subject.map_or_else(|| exec.host.git_subject(&call), Ok)
            })?
            .binding(&exec.run)?,
        ) != effect.consumer
    {
        return Err(Error::Invalid("reserved effect binding"));
    }
    let (adapter, declaration) = exec.host.adapter(&call)?;
    if declaration != call.pin {
        return Err(Error::Invalid(
            "live adapter differs from pinned declaration",
        ));
    }
    let observation = exec.with_admission(store, |_, _, remaining| {
        if call.cancellation.load(Ordering::Acquire) {
            return Err(Error::Deadline);
        }
        exec.authorize(&call)?;
        call.timeout = reconciliation_timeout(step.operands, call.timeout).min(remaining);
        adapter.reconcile(&call, effect)
    })?;
    match observation {
        Observation::Completed(value) => Ok(Some((
            EffectState::Completed(canonical(&value)?),
            Some(effect_checkpoint(step, value)?),
        ))),
        Observation::Unknown if *state == EffectState::Reserved => {
            Ok(Some((EffectState::Ambiguous, None)))
        }
        Observation::Unknown | Observation::ReadFailed => Ok(None),
    }
}

fn contains_union(ty: &Value) -> bool {
    match ty {
        Value::Object(fields) => ty["kind"] == "union" || fields.values().any(contains_union),
        Value::Array(items) => items.iter().any(contains_union),
        _ => false,
    }
}

fn reconciliation_timeout(operands: &Value, timeout: Duration) -> Duration {
    operands["timing"]["reconcile_timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .map_or(timeout, |ms| timeout.min(Duration::from_millis(ms)))
}

impl Reducer<'_> {
    pub(super) fn call_state(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Option<Control>> {
        if let Some(approval) = inline_approval(ops, step) {
            let value = match self.frame(ops, approval, state, journal)? {
                Control::Bind(value) => value,
                exit @ (Control::Cancelled(_) | Control::Escalated(_)) => return Ok(Some(exit)),
                _ => return Err(Error::Invalid("inline approval transition")),
            };
            if value["choice"] != "approve" {
                return Ok(Some(Control::Cancelled(approval::DECLINED.into())));
            }
            state.values.insert(approval.path.into(), value);
            state
                .value_trust
                .insert(approval.path.into(), "HumanSigned".into());
        }
        Ok(None)
    }

    pub(super) fn check_replayed_consumer(
        &self,
        step: Step<'_>,
        state: &State,
        source: &SourceExecution<'_>,
        effect: &EffectRequest,
    ) -> Result<Value> {
        let run = source.binding.run;
        let frame = state.frame(step.path)?;
        let operation = string(&step.operands["operation"])?;
        let mut arguments = self.values(&step.operands["args"], state)?;
        if (operation == super::bench::RUN_PATCH || operation == super::bench::EVALUATE_DELTA)
            && let Some(root) =
                super::bench_root_from_args(&step.operands["args"], &state.bench_roots)
            && let Some(obj) = arguments.as_object_mut()
        {
            obj.insert("_root_suite_frame".into(), Value::String(root));
        }
        if publication::owns_effect(&run.pin_digest, effect) {
            if frame != effect.frame {
                return Err(Error::Invalid(
                    "publication arguments differ from pinned source call",
                ));
            }
            check_publication_arguments(step, &arguments, &effect.consumer)?;
            return Ok(arguments);
        }
        bind_invocation_filesystem_trust(step, state, &mut arguments)?;
        verify_filesystem_bindings(&arguments, state)?;
        let recorded_bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
        if let Some(recorded_args) = recorded_bound.get("business_args") {
            let recorded_decoded = recorded_arguments(recorded_args)?;
            verify_filesystem_bindings(&recorded_decoded, state)?;
        }
        let cancellation = AtomicBool::new(false);
        let mut call = make_call(
            source.binding.execution,
            &cancellation,
            step,
            state,
            &frame,
            &arguments,
        )?;
        if !call.memory_bindings.is_empty() {
            call.memory_snapshots = recorded_memory_snapshots(effect, &call.memory_bindings)?;
        }
        let expected = consumer(&call, &step.operands["args"], || {
            recorded_git_subject(effect)
        })?;
        let binding = crate::storage::ConsumerBinding::from(&expected.binding(run)?);
        let id = operation_effect_id(&run.pin_digest, &run.run_id, &frame, call.operation)?;
        if binding != effect.consumer
            || effect.frame != frame
            || effect.run_id != run.run_id
            || effect.key.authority_instance_id != call.pin.authority_instance_id
            || effect.key.effect_id != id
            || effect.idempotency_key != id
        {
            return Err(Error::Invalid("completed effect consumer binding"));
        }
        Ok(arguments)
    }
}

fn trust_rank(label: &str) -> Result<u8> {
    match label {
        "Untrusted" => Ok(0),
        "TaskOutput" => Ok(1),
        "VerifiedOp" => Ok(2),
        "PolicyLiteral" => Ok(3),
        "HumanSigned" => Ok(4),
        "Top" => Ok(5),
        _ => Err(Error::Invalid("filesystem trust label")),
    }
}

fn trust_from_rank(rank: u8) -> &'static str {
    match rank {
        0 => "Untrusted",
        1 => "TaskOutput",
        2 => "VerifiedOp",
        3 => "PolicyLiteral",
        4 => "HumanSigned",
        _ => "Top",
    }
}

fn meet_trust(a: &str, b: &str) -> Result<&'static str> {
    Ok(trust_from_rank(trust_rank(a)?.min(trust_rank(b)?)))
}

fn valid_trust_label(label: &str) -> Result<&str> {
    trust_rank(label)?;
    Ok(label)
}

fn expr_producer_ref(expr: &Value) -> String {
    if let Some(r) = expr.get("ref").and_then(Value::as_str) {
        return r.split('.').next().unwrap_or(r).to_owned();
    }
    for access in ["member", "index", "tuple_index"] {
        if let Some(base) = expr.get(access).and_then(|pair| pair.get(0)) {
            return expr_producer_ref(base);
        }
    }
    "$literal".to_owned()
}

fn authenticate_entry_provenance(
    producer_ref: &str,
    source: &Value,
    state: &State,
) -> Result<(&'static str, String, &'static str)> {
    if producer_ref == "$literal" {
        return Ok(("policy_literal", hash(&canonical(source)?), "PolicyLiteral"));
    }
    let val = state.values.get(producer_ref).ok_or(Error::Invalid(
        "filesystem provenance producer missing from Store state",
    ))?;
    let evidence_digest = hash(&canonical(val)?);
    let max_trust = state
        .value_trust
        .get(producer_ref)
        .map(|s| valid_trust_label(s))
        .transpose()?
        .unwrap_or("Untrusted");
    let max_trust_static = trust_from_rank(trust_rank(max_trust)?);
    let kind = match max_trust_static {
        "HumanSigned" => "endorsement",
        "PolicyLiteral" => "policy_literal",
        "VerifiedOp" => "verified_op",
        "TaskOutput" => "task_output",
        _ => "run_input",
    };
    Ok((kind, evidence_digest, max_trust_static))
}

fn collect_expr_refs(expr: &Value, refs: &mut BTreeSet<String>) {
    match expr {
        Value::Object(map) => {
            if let Some(r) = map.get("ref").and_then(Value::as_str) {
                refs.insert(r.to_owned());
            }
            for value in map.values() {
                collect_expr_refs(value, refs);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_expr_refs(item, refs);
            }
        }
        _ => {}
    }
}

fn resolve_producer_root<'a>(producer_ref: &'a str, state: &State) -> &'a str {
    if state.values.contains_key(producer_ref) {
        producer_ref
    } else {
        producer_ref.split('.').next().unwrap_or(producer_ref)
    }
}

pub(super) fn call_result_trust(step: Step<'_>, state: &State) -> Result<String> {
    let op = step.operands["operation"].as_str().unwrap_or("");
    let is_agent = op.starts_with("agent.")
        || matches!(op, "@std/agent@1.run@1" | "@std/agent@1.triage_untrusted@1")
        || !step.operands["harness"].is_null();
    if !is_agent {
        return Ok("VerifiedOp".into());
    }
    let mut effective_rank = trust_rank("Top")?;
    if let Some(compiled_eff) = step
        .operands
        .get("filesystem_effective_trust")
        .and_then(Value::as_str)
    {
        effective_rank = effective_rank.min(trust_rank(valid_trust_label(compiled_eff)?)?);
    }
    if let Some(compiled_out) = step
        .operands
        .get("filesystem_output_trust")
        .and_then(Value::as_str)
    {
        effective_rank = effective_rank.min(trust_rank(valid_trust_label(compiled_out)?)?);
    }
    if let Some(context_spec) = step.operands.get("args").and_then(|a| a.get("context")) {
        if let Some(compiled_trust) = context_spec.get("trust").and_then(Value::as_str) {
            effective_rank = effective_rank.min(trust_rank(valid_trust_label(compiled_trust)?)?);
        }
        let mut refs = BTreeSet::new();
        if let Some(expr) = context_spec.get("expression") {
            collect_expr_refs(expr, &mut refs);
        }
        for producer_ref in refs {
            let root = resolve_producer_root(&producer_ref, state);
            if let Some(fs_eff) = state
                .values
                .get(root)
                .and_then(|v| v.get("filesystem"))
                .and_then(|f| f.get("effective_trust"))
                .and_then(Value::as_str)
            {
                effective_rank = effective_rank.min(trust_rank(valid_trust_label(fs_eff)?)?);
            }
            if let Some(t) = state.value_trust.get(root) {
                effective_rank = effective_rank.min(trust_rank(valid_trust_label(t)?)?);
            }
        }
    }
    if let Some(input_spec) = step.operands.get("args").and_then(|a| a.get("input")) {
        if let Some(compiled_trust) = input_spec.get("trust").and_then(Value::as_str) {
            effective_rank = effective_rank.min(trust_rank(valid_trust_label(compiled_trust)?)?);
        }
        let mut refs = BTreeSet::new();
        if let Some(expr) = input_spec.get("expression") {
            collect_expr_refs(expr, &mut refs);
        }
        for producer_ref in refs {
            let root = resolve_producer_root(&producer_ref, state);
            if state.values.contains_key(root) {
                let producer_trust = state
                    .value_trust
                    .get(root)
                    .map(|s| valid_trust_label(s))
                    .transpose()?
                    .unwrap_or("Untrusted");
                effective_rank = effective_rank.min(trust_rank(producer_trust)?);
            }
        }
    }
    Ok(meet_trust(trust_from_rank(effective_rank), "TaskOutput")?.to_owned())
}

fn bind_invocation_filesystem_trust(
    step: Step<'_>,
    state: &State,
    arguments: &mut Value,
) -> Result<()> {
    let has_fs = arguments
        .get("context")
        .and_then(|ctx| ctx.get("filesystem"))
        .is_some();
    if !has_fs {
        return Ok(());
    }
    let mut input_attestations = Vec::new();
    let mut invocation_meet_rank = trust_rank("Top")?;
    if let Some(input_spec) = step.operands.get("args").and_then(|a| a.get("input")) {
        if let Some(compiled_trust) = input_spec.get("trust").and_then(Value::as_str) {
            invocation_meet_rank =
                invocation_meet_rank.min(trust_rank(valid_trust_label(compiled_trust)?)?);
        }
        let mut refs = BTreeSet::new();
        if let Some(expr) = input_spec.get("expression") {
            collect_expr_refs(expr, &mut refs);
        }
        if refs.is_empty() {
            let input_val = arguments.get("input").cloned().unwrap_or(Value::Null);
            let (provenance_kind, evidence_digest, max_trust) =
                authenticate_entry_provenance("$literal", &input_val, state)?;
            let source_trust = input_spec
                .get("trust")
                .and_then(Value::as_str)
                .map(valid_trust_label)
                .transpose()?
                .unwrap_or(max_trust);
            let effective_source_trust =
                trust_from_rank(trust_rank(source_trust)?.min(trust_rank(max_trust)?));
            invocation_meet_rank = invocation_meet_rank.min(trust_rank(effective_source_trust)?);
            input_attestations.push(json!({
                "producer_ref": "$literal",
                "provenance_kind": provenance_kind,
                "evidence_digest": evidence_digest,
                "source_trust": effective_source_trust,
            }));
        } else {
            for producer_ref in refs {
                let root = resolve_producer_root(&producer_ref, state);
                let val = state.values.get(root).ok_or(Error::Invalid(
                    "filesystem invocation input producer missing from Store state",
                ))?;
                let (provenance_kind, evidence_digest, max_trust) =
                    authenticate_entry_provenance(root, val, state)?;
                invocation_meet_rank = invocation_meet_rank.min(trust_rank(max_trust)?);
                input_attestations.push(json!({
                    "producer_ref": producer_ref,
                    "provenance_kind": provenance_kind,
                    "evidence_digest": evidence_digest,
                    "source_trust": max_trust,
                }));
            }
        }
    }
    if let Some(compiled_eff) = step
        .operands
        .get("filesystem_effective_trust")
        .and_then(Value::as_str)
    {
        invocation_meet_rank =
            invocation_meet_rank.min(trust_rank(valid_trust_label(compiled_eff)?)?);
    }

    let Some(fs_obj) = arguments
        .get_mut("context")
        .and_then(|ctx| ctx.get_mut("filesystem"))
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let ctx_effective = valid_trust_label(string(
        fs_obj
            .get("effective_trust")
            .ok_or(Error::Invalid("filesystem binding missing effective_trust"))?,
    )?)?;
    let effective_rank = trust_rank(ctx_effective)?.min(invocation_meet_rank);
    let effective_trust = trust_from_rank(effective_rank);
    let output_trust = meet_trust(effective_trust, "TaskOutput")?;
    let cwd_val = fs_obj
        .get("cwd")
        .cloned()
        .ok_or(Error::Invalid("filesystem binding missing cwd"))?;
    let entries = fs_obj
        .get("entries")
        .cloned()
        .ok_or(Error::Invalid("filesystem binding missing entries"))?;

    fs_obj.insert("effective_trust".into(), json!(effective_trust));
    fs_obj.insert("output_trust".into(), json!(output_trust));
    let evidence_payload = if input_attestations.is_empty() {
        fs_obj.remove("input_attestations");
        json!({
            "cwd": cwd_val,
            "entries": entries,
            "effective_trust": effective_trust,
            "output_trust": output_trust,
        })
    } else {
        fs_obj.insert(
            "input_attestations".into(),
            Value::Array(input_attestations.clone()),
        );
        json!({
            "cwd": cwd_val,
            "entries": entries,
            "input_attestations": input_attestations,
            "effective_trust": effective_trust,
            "output_trust": output_trust,
        })
    };
    fs_obj.insert(
        "trust_evidence_ref".into(),
        json!(hash(&canonical(&evidence_payload)?)),
    );
    Ok(())
}

fn verify_filesystem_bindings(arguments: &Value, state: &State) -> Result<()> {
    let Some(fs_val) = arguments
        .get("context")
        .and_then(|ctx| ctx.get("filesystem"))
    else {
        return Ok(());
    };
    let fs_obj = fs_val
        .as_object()
        .ok_or(Error::Invalid("filesystem binding must be an object"))?;
    let cwd_val = fs_obj
        .get("cwd")
        .ok_or(Error::Invalid("filesystem binding missing cwd"))?;
    let effective_trust = valid_trust_label(string(&fs_val["effective_trust"])?)?;
    let output_trust = valid_trust_label(string(&fs_val["output_trust"])?)?;
    let recorded_fs_ref = string(&fs_val["trust_evidence_ref"])?;
    let entries = fs_obj
        .get("entries")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or(Error::Invalid("filesystem binding missing entries"))?;
    let mut entries_meet_rank = trust_rank("Top")?;
    for entry in entries.values() {
        let kind = string(&entry["kind"])?;
        let source = entry
            .get("source")
            .ok_or(Error::Invalid("filesystem entry missing source"))?;
        let _access = string(&entry["access"])?;
        let source_trust = valid_trust_label(string(&entry["source_trust"])?)?;
        let origin_attestation = entry.get("origin_attestation").ok_or(Error::Invalid(
            "filesystem entry missing origin_attestation",
        ))?;
        let producer_ref = string(&origin_attestation["producer_ref"])?;
        let (provenance_kind, evidence_digest, max_trust) =
            authenticate_entry_provenance(producer_ref, source, state)?;
        if trust_rank(source_trust)? > trust_rank(max_trust)? {
            return Err(Error::Invalid(
                "filesystem entry source_trust exceeds authenticated Store provenance",
            ));
        }
        let expected_attestation = json!({
            "kind": kind,
            "source": source,
            "source_trust": source_trust,
            "provenance_kind": provenance_kind,
            "producer_ref": producer_ref,
            "evidence_digest": evidence_digest,
        });
        if origin_attestation != &expected_attestation {
            return Err(Error::Invalid(
                "filesystem entry origin_attestation mismatch",
            ));
        }
        let recorded_entry_ref = string(&entry["trust_evidence_ref"])?;
        let expected_entry_ref = hash(&canonical(origin_attestation)?);
        if recorded_entry_ref != expected_entry_ref {
            return Err(Error::Invalid(
                "filesystem entry trust_evidence_ref mismatch",
            ));
        }
        entries_meet_rank = entries_meet_rank.min(trust_rank(source_trust)?);
    }
    let input_attestations_val = fs_obj.get("input_attestations");
    if arguments.get("input").is_some() && input_attestations_val.is_none() {
        return Err(Error::Invalid(
            "filesystem binding missing input_attestations for agent invocation input",
        ));
    }
    if let Some(input_atts) = input_attestations_val {
        let list = input_atts.as_array().ok_or(Error::Invalid(
            "filesystem input_attestations must be an array",
        ))?;
        if list.is_empty() {
            return Err(Error::Invalid(
                "filesystem input_attestations must not be empty",
            ));
        }
        for att in list {
            let producer_ref = string(&att["producer_ref"])?;
            let source_trust = valid_trust_label(string(&att["source_trust"])?)?;
            let source_val = if producer_ref == "$literal" {
                arguments.get("input").cloned().unwrap_or(Value::Null)
            } else {
                let root = resolve_producer_root(producer_ref, state);
                state.values.get(root).cloned().ok_or(Error::Invalid(
                    "filesystem invocation input producer missing from Store state",
                ))?
            };
            let lookup_ref = if producer_ref == "$literal" {
                "$literal"
            } else {
                resolve_producer_root(producer_ref, state)
            };
            let (provenance_kind, evidence_digest, max_trust) =
                authenticate_entry_provenance(lookup_ref, &source_val, state)?;
            if trust_rank(source_trust)? > trust_rank(max_trust)? {
                return Err(Error::Invalid(
                    "filesystem invocation input source_trust exceeds authenticated Store provenance",
                ));
            }
            let expected_att = json!({
                "producer_ref": producer_ref,
                "provenance_kind": provenance_kind,
                "evidence_digest": evidence_digest,
                "source_trust": source_trust,
            });
            if att != &expected_att {
                return Err(Error::Invalid(
                    "filesystem invocation input attestation mismatch",
                ));
            }
            entries_meet_rank = entries_meet_rank.min(trust_rank(source_trust)?);
        }
    }
    if trust_rank(effective_trust)? > entries_meet_rank {
        return Err(Error::Invalid(
            "filesystem effective_trust exceeds recomputed entry and input trust meet",
        ));
    }
    let expected_output_trust = meet_trust(effective_trust, "TaskOutput")?;
    if output_trust != expected_output_trust {
        return Err(Error::Invalid(
            "filesystem output_trust violates mandatory TaskOutput cap",
        ));
    }
    let expected_payload = match input_attestations_val {
        Some(input_atts) => json!({
            "cwd": cwd_val,
            "entries": entries,
            "input_attestations": input_atts,
            "effective_trust": effective_trust,
            "output_trust": output_trust,
        }),
        None => json!({
            "cwd": cwd_val,
            "entries": entries,
            "effective_trust": effective_trust,
            "output_trust": output_trust,
        }),
    };
    let expected_fs_ref = hash(&canonical(&expected_payload)?);
    if recorded_fs_ref != expected_fs_ref {
        return Err(Error::Invalid("filesystem trust_evidence_ref mismatch"));
    }
    Ok(())
}

fn check_publication_arguments(
    step: Step<'_>,
    arguments: &Value,
    consumer: &ConsumerBinding,
) -> Result<()> {
    let invalid = Error::Invalid("publication arguments differ from pinned source call");
    let stored: Value = serde_json::from_slice(&consumer.args_jcs)?;
    let fields = step.operands["args"]
        .as_object()
        .ok_or(Error::Invalid("compiled publication argument types"))?;
    if step.operands["operation"] != consumer.op_id {
        return Err(invalid);
    }
    let original = stored["business_args"]
        .as_object()
        .ok_or(Error::Invalid(RECORDED_SHAPE))?;
    for (name, field) in fields {
        let value = &arguments[name];
        if name == "review_summary" && consumer.op_id == publication::MERGE && value.is_null() {
            continue;
        }
        let ty = field.get("ty").unwrap_or(&field["type"]);
        let argument = if matches!(name.as_str(), "base_sha" | "head_sha") {
            Bindable::Text(publication::publication_oid(string(value)?).into())
        } else {
            bindable(ty, value)?
        };
        let expected: Value = serde_json::from_slice(&argument.signing_bytes()?)?;
        if original.get(name) != Some(&expected) {
            return Err(invalid);
        }
    }
    if original.keys().any(|name| {
        !(fields.contains_key(name)
            || matches!(name.as_str(), "protected_paths" | "sponsors")
            || name == "pr_body_digest" && consumer.op_id == publication::MERGE)
    }) {
        return Err(invalid);
    }
    Ok(())
}

pub(crate) fn completed_call_value(
    opcode: &afl_ir::Opcode,
    run: &approval::RunContext,
    policy: &super::execution::ExecutionPolicy,
    effect: &EffectRequest,
    bytes: &[u8],
) -> Result<Value> {
    let operation = effect.consumer.op_id.as_str();
    let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
    let pin = if opcode.operands["harness"] == "afl-harness@1" {
        let provider = string(&bound["business_args"]["provider"]["$ident"])?;
        if opcode.operands["args"]["provider"]["expression"]["ref"]
            .as_str()
            .and_then(|reference| reference.strip_prefix("env."))
            != Some(provider)
        {
            return Err(Error::Invalid("completed provider binding"));
        }
        policy.providers.get(provider)
    } else {
        policy.operations.get(operation)
    }
    .ok_or_else(|| Error::AdapterUnavailable(operation.into()))?;
    if effect.key.authority_instance_id != pin.authority_instance_id
        || bound["repository"] != run.repository
        || bound["workflow"] != run.workflow
        || !bound["business_args"].is_object()
        || canonical(&bound)? != effect.consumer.args_jcs
    {
        return Err(Error::Invalid("completed effect binding"));
    }
    check_completed_call_identity(opcode, &run.pin_digest, &run.run_id, effect)?;
    decode_completed_call_result(bytes)
}

fn check_completed_call_identity(
    opcode: &afl_ir::Opcode,
    pin_digest: &str,
    run_id: &str,
    effect: &EffectRequest,
) -> Result<()> {
    let operation = &effect.consumer.op_id;
    let id = operation_effect_id(pin_digest, run_id, &effect.frame, operation)?;
    if opcode.op != "call"
        || opcode.operands["operation"] != *operation
        || effect.run_id != run_id
        || effect.key.effect_id != id
        || effect.idempotency_key != id
        || serde_json::from_slice::<Value>(&effect.consumer.args_jcs)?["consumer_frame"]
            != effect.frame.as_str()
    {
        return Err(Error::Invalid("completed effect binding"));
    }
    Ok(())
}

fn decode_completed_call_result(bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes)?;
    if canonical(&value)? != bytes {
        return Err(Error::Invalid("completed effect result encoding"));
    }
    Ok(value)
}

pub(crate) fn check_call_checkpoint(bytes: &[u8], expected: &[u8]) -> Result<()> {
    let checkpoint = Checkpoint::decode(bytes)?;
    let expected = Checkpoint::decode(expected)?;
    // Compare parsed values without normalizing a float into an AFL Int.
    if serde_json::to_value(checkpoint)? != serde_json::to_value(expected)? {
        return Err(Error::Invalid("checkpoint differs from completed effect"));
    }
    Ok(())
}

pub(crate) fn read_call_checkpoint(bytes: &[u8]) -> Result<Value> {
    let checkpoint = Checkpoint::decode(bytes)?;
    if checkpoint.deferred_writes.is_none()
        && checkpoint.drain_hooks.is_empty()
        && checkpoint.obligations.is_empty()
        && checkpoint.cleanups.is_empty()
        && let Control::Bind(value) = checkpoint.control
    {
        return Ok(value);
    }
    Err(Error::Invalid("call checkpoint"))
}

fn effect_checkpoint(step: Step<'_>, value: Value) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&Checkpoint {
        schema: CHECKPOINT_SCHEMA.into(),
        control: bind_result(step, value)?,
        deferred_writes: None,
        drain_hooks: Vec::new(),
        obligations: Vec::new(),
        exit_bench_roots: std::collections::BTreeMap::new(),
        cleanups: Vec::new(),
    })?)
}

pub(crate) fn call_checkpoint(op: &afl_ir::Opcode, value: Value) -> Result<Vec<u8>> {
    effect_checkpoint(
        Step {
            path: &op.path,
            opcode: &op.op,
            operands: &op.operands,
        },
        value,
    )
}

fn recorded_arguments(value: &Value) -> Result<Value> {
    match value {
        Value::Object(fields) => {
            if fields.len() == 1
                && let Some((tag, value)) = fields.iter().next()
                && tag.starts_with('$')
            {
                return match tag.as_str() {
                    "$i64" | "$dur_ms" | "$ts_ms" => {
                        let number = recorded_text(value)?
                            .parse::<i64>()
                            .map_err(|_| Error::Invalid(RECORDED_SHAPE))?;
                        Ok(json!(number))
                    }
                    "$ident" | "$principal" | "$digest" | "$uri" | "$artifact_ref" | "$b64u" => {
                        Ok(json!(recorded_text(value)?))
                    }
                    _ => Err(Error::Invalid(RECORDED_SHAPE)),
                };
            }
            Ok(Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), recorded_arguments(value)?)))
                    .collect::<Result<_>>()?,
            ))
        }
        Value::Array(items) => Ok(Value::Array(
            items
                .iter()
                .map(recorded_arguments)
                .collect::<Result<_>>()?,
        )),
        value => Ok(value.clone()),
    }
}

impl Reducer<'_> {
    pub(super) fn context(&self, args: &Value, state: &State) -> Result<Value> {
        let mut include = array(&args["include"])?
            .iter()
            .map(|item| self.eval(&item["expression"], state))
            .collect::<Result<Vec<_>>>()?;
        let mounts = self.eval(&args["mounts"]["expression"], state)?;
        let max_tokens = args["max_tokens"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(Error::Invalid("context max_tokens"))?;
        let on_overflow = string(&args["on_overflow"])?;
        let mut filesystem = None;
        let mut header_tokens = 0u64;
        if let Some(fs_spec) = args.get("filesystem") {
            let mut entries = serde_json::Map::new();
            let raw_entries = fs_spec
                .get("entries")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
                .ok_or(Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: empty context.filesystem.entries",
                ))?;
            let cwd = fs_spec.get("cwd").and_then(Value::as_str).unwrap_or(".");
            let mut header_lines = vec![
                "[AF WORKSPACE]".to_owned(),
                "workspace_root: \".\"".to_owned(),
                format!("cwd: {cwd:?}"),
                "mode: read_only".to_owned(),
                "entries:".to_owned(),
            ];
            for (mount_path, entry) in raw_entries {
                let source_expr = entry["source"]
                    .get("expression")
                    .unwrap_or(&entry["source"]);
                let source = self.eval(source_expr, state)?;
                let kind = string(&entry["kind"])?;
                let access = string(&entry["access"])?;
                let source_trust = valid_trust_label(string(&entry["source_trust"])?)?;
                if kind == "artifact_file"
                    && let Some(parsed) =
                        source.as_str().and_then(afl_ir::value::ArtifactRef::parse)
                    && matches!(
                        parsed.media_type,
                        "application/vnd.afl.local-tree+json" | "application/vnd.afl.fs-dir+json"
                    )
                {
                    return Err(Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: generic ArtifactRef mount cannot carry structured media type",
                    ));
                }
                let src_str = source.as_str().unwrap_or("");
                header_lines.push(format!(
                    "  - {mount_path}: kind={kind} access={access} trust={source_trust} ref={src_str}"
                ));
                let producer_ref = expr_producer_ref(source_expr);
                let (provenance_kind, evidence_digest, max_trust) =
                    authenticate_entry_provenance(&producer_ref, &source, state)?;
                if trust_rank(source_trust)? > trust_rank(max_trust)? {
                    return Err(Error::Invalid(
                        "E_FILESYSTEM_MOUNT_ERROR: filesystem entry source_trust exceeds authenticated Store provenance",
                    ));
                }
                let origin_attestation = json!({
                    "kind": kind,
                    "source": source,
                    "source_trust": source_trust,
                    "provenance_kind": provenance_kind,
                    "producer_ref": producer_ref,
                    "evidence_digest": evidence_digest,
                });
                let trust_evidence_ref = hash(&canonical(&origin_attestation)?);
                let mut resolved = json!({
                    "kind": kind,
                    "source": source,
                    "access": access,
                    "source_trust": source_trust,
                    "origin_attestation": origin_attestation,
                    "trust_evidence_ref": trust_evidence_ref,
                });
                if let Some(paths) = entry.get("paths") {
                    resolved["paths"] = paths.clone();
                }
                entries.insert(mount_path.clone(), resolved);
            }
            header_tokens = context_item_tokens(&Value::String(header_lines.join("\n")))?;
            if header_tokens > max_tokens {
                return Err(Error::Invalid(
                    "E_TOKEN_CEILING_EXCEEDED: pinned workspace header exceeds context max_tokens",
                ));
            }
            let effective_trust = valid_trust_label(string(&fs_spec["effective_trust"])?)?;
            let output_trust = valid_trust_label(string(&fs_spec["output_trust"])?)?;
            let mut entries_meet_rank = trust_rank("Top")?;
            for entry in entries.values() {
                entries_meet_rank =
                    entries_meet_rank.min(trust_rank(string(&entry["source_trust"])?)?);
            }
            if trust_rank(effective_trust)? > entries_meet_rank {
                return Err(Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: filesystem effective_trust exceeds recomputed entry trust meet",
                ));
            }
            let expected_output_trust = meet_trust(effective_trust, "TaskOutput")?;
            if output_trust != expected_output_trust {
                return Err(Error::Invalid(
                    "E_FILESYSTEM_MOUNT_ERROR: filesystem output_trust violates mandatory TaskOutput cap",
                ));
            }
            let cwd_val = fs_spec.get("cwd").cloned().unwrap_or_else(|| json!("."));
            let fs_trust_evidence_ref = hash(&canonical(&json!({
                "cwd": cwd_val,
                "entries": entries,
                "effective_trust": effective_trust,
                "output_trust": output_trust,
            }))?);
            filesystem = Some(json!({
                "cwd": cwd_val,
                "entries": entries,
                "effective_trust": effective_trust,
                "output_trust": output_trust,
                "trust_evidence_ref": fs_trust_evidence_ref,
            }));
        }
        let remaining_tokens = max_tokens.saturating_sub(header_tokens);
        match on_overflow {
            "fail" => {
                if header_tokens > 0 {
                    let mut used = 0u64;
                    for item in &include {
                        used = used.saturating_add(context_item_tokens(item)?);
                    }
                    if used > remaining_tokens {
                        return Err(Error::Invalid(
                            "E_TOKEN_CEILING_EXCEEDED: context exceeds max_tokens with pinned workspace header",
                        ));
                    }
                }
            }
            "truncate_tail" => {
                include = truncate_include_tail(include, remaining_tokens)?;
            }
            _ => return Err(Error::Invalid("unsupported context overflow policy")),
        }
        let mut ctx = json!({
            "include": include,
            "mounts": mounts,
            "max_tokens": max_tokens,
            "on_overflow": on_overflow,
        });
        if let Some(fs_val) = filesystem {
            ctx["filesystem"] = fs_val;
        }
        Ok(ctx)
    }

    /// Side-effect-free preflight of an uncheckpointed compiled `decide` step
    /// (`!consumer_binding.is_null()`, including inline `with approval(...)`),
    /// evaluating and validating every operand matching `decision` without
    /// mutating `Store` or querying `Host::clock`/`Host::authorize`/`Host::decision`.
    pub(super) fn preflight_compiled_decision(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        concrete_env: bool,
        has_unbound_step: bool,
    ) -> Result<super::decision::PreflightDecideOutcome> {
        use super::decision::PreflightDecideOutcome;
        let propagate_eval_err = |err: &Error| {
            concrete_env && (!has_unbound_step || !matches!(err, Error::Reference(_)))
        };
        let Some(exec) = journal.execution else {
            let operation = string(&step.operands["consumer_binding"]["op_id"])?;
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let binding = &step.operands["consumer_binding"];
        let issue_grant = binding["op_id"] == afl_ir::ISSUE_GRANT_OP;
        let mut consumers = ops.iter().filter(|op| {
            if issue_grant {
                op.opcode == "grant"
                    && op.operands["authority"]["kind"] == "receipt"
                    && op.operands["authority"]["receipt"]["ref"].as_str() == Some(step.path)
            } else {
                op.opcode == "call"
                    && op.operands["endorse_with"]["ref"].as_str() == Some(step.path)
            }
        });
        let target = match consumers.next() {
            Some(target) => target,
            None if concrete_env => return Err(Error::Invalid("decision without consumer")),
            None => return Ok(PreflightDecideOutcome::Pending),
        };
        if consumers.next().is_some()
            || (!issue_grant && binding["op_id"] != target.operands["operation"])
        {
            if concrete_env {
                return Err(Error::Invalid("ambiguous decision consumer frame"));
            }
            return Ok(PreflightDecideOutcome::Pending);
        }
        let frame = state.frame(step.path)?;
        let target_frame = state.frame(target.path)?;
        let args = step.operands;
        let authority = &args["authority"];
        let mut existing_decision = None;
        if concrete_env {
            if authority["allow_self_approval"] != false
                || exec
                    .host
                    .trust()
                    .workflow(&exec.run.workflow, &exec.run.repository)?
                    .allow_self_approval
            {
                return Err(Error::Invalid(
                    "compiled decision requires separation of duties",
                ));
            }
            let mut excluded = BTreeSet::new();
            for expression in array(&authority["exclude"])? {
                match self.eval(&expression["expression"], state) {
                    Ok(Value::Array(values)) => {
                        for value in &values {
                            excluded.insert(string(value)?.into());
                        }
                    }
                    Ok(value) => {
                        excluded.insert(string(&value)?.into());
                    }
                    Err(err) if propagate_eval_err(&err) => return Err(err),
                    Err(_) => return Ok(PreflightDecideOutcome::Pending),
                }
            }
            let prompt = if args["prompt"].is_null() {
                Value::Null
            } else {
                match self.eval(&args["prompt"]["expression"], state) {
                    Ok(val) => val,
                    Err(err) if propagate_eval_err(&err) => return Err(err),
                    Err(_) => return Ok(PreflightDecideOutcome::Pending),
                }
            };
            let payload = if args["payload_digest"].is_null() {
                Value::Null
            } else {
                match self.eval(&args["payload_digest"]["expression"], state) {
                    Ok(val) => val,
                    Err(err) if propagate_eval_err(&err) => return Err(err),
                    Err(_) => return Ok(PreflightDecideOutcome::Pending),
                }
            };
            let spec = DecisionSpec {
                run_id: exec.run.run_id.clone(),
                frame,
                step_id: step
                    .path
                    .rsplit('/')
                    .next()
                    .ok_or(Error::Invalid("decision step"))?
                    .into(),
                expires_at_ms: 0,
                choices: serde_json::from_value(args["choice"].clone())?,
                authorized_choices: serde_json::from_value(args["authorized_choices"].clone())?,
                quorum: Quorum {
                    k: authority["quorum"]["k"]
                        .as_i64()
                        .ok_or(Error::Invalid("quorum"))?,
                    group: string(&authority["quorum"]["group"])?.into(),
                },
                require_groups: serde_json::from_value(authority["require_groups"].clone())?,
                all_of_groups: serde_json::from_value(authority["all_of_groups"].clone())?,
                exclude_principals: excluded,
                prompt_digest: hash(&canonical(
                    &json!({"prompt": prompt, "payload_digest": payload}),
                )?),
                consumer: Consumer {
                    frame: target_frame.clone(),
                    op_id: string(&binding["op_id"])?.into(),
                    args: Default::default(),
                    git: None,
                    memory_snapshots: Vec::new(),
                },
            };
            existing_decision = journal.store.with(|store| {
                store
                    .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
                    .map_err(Error::from)
            })?;
            if let Some(key) = existing_decision.as_ref() {
                let _ = journal
                    .store
                    .with(|store| approval::inspect(store, key).map_err(Error::from))?;
            } else {
                let revoked = exec.host.revoked()?;
                let admission = approval::Admission {
                    trust: exec.host.trust(),
                    revoked: &revoked,
                    now_ms: 0,
                };
                match approval::check_spec_quorum(&spec, &exec.run, &admission) {
                    Ok(()) => {}
                    Err(approval::Error::Unsatisfiable) => {
                        return Ok(PreflightDecideOutcome::Unsatisfiable);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            if spec.authorized_choices.is_empty()
                || !spec.authorized_choices.is_subset(&spec.choices)
            {
                return Err(approval::Error::Invalid("explicit authorized_choices").into());
            }
        }
        let duration = match args["expires_ms"].as_i64() {
            Some(duration) => duration,
            None if concrete_env => return Err(Error::Invalid("decision expiry")),
            None => return Ok(PreflightDecideOutcome::Pending),
        };
        if issue_grant {
            if concrete_env {
                let fields = binding["args"]
                    .as_object()
                    .ok_or(Error::Invalid("compiled grant consumer arguments"))?;
                for field in fields.values() {
                    match self.eval(&field["expression"], state) {
                        Ok(value) => {
                            let _ = bindable(&field["type"], &value)?;
                        }
                        Err(err) if propagate_eval_err(&err) => return Err(err),
                        Err(_) => return Ok(PreflightDecideOutcome::Pending),
                    }
                }
                if existing_decision.is_none() && duration <= 0 {
                    return Err(approval::Error::Expired.into());
                }
            }
        } else {
            let (arguments, args_evaluated) = match self.values(&binding["args"], state) {
                Ok(args) => (args, true),
                Err(err) if propagate_eval_err(&err) => return Err(err),
                Err(_) => (json!({}), false),
            };
            let call_cancellation = journal
                .call_cancellation()
                .unwrap_or_else(|| exec.host.cancellation());
            let call = match make_call(
                exec.pin,
                call_cancellation,
                *target,
                state,
                &target_frame,
                &arguments,
            ) {
                Ok(call) => call,
                Err(err @ (Error::AdapterUnavailable(_) | Error::HostUnavailable(_))) => {
                    return Err(err);
                }
                Err(err) if propagate_eval_err(&err) => return Err(err),
                Err(_) => return Ok(PreflightDecideOutcome::Pending),
            };
            let publication = exec.host.publication(&call);
            if concrete_env {
                let trust = exec.host.trust();
                if !trust.allows_workflow_operation(
                    &exec.run.workflow,
                    &exec.run.repository,
                    call.operation,
                )? {
                    return Err(Error::Invalid("operation outside signed workflow"));
                }
                trust.check_execution_operation(call.operation)?;
                if args_evaluated
                    && call
                        .arguments
                        .get("repo")
                        .or_else(|| call.arguments.get("repo_ref"))
                        .is_some_and(|repo| repo.as_str() != Some(&exec.run.repository))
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
            }
            if publication.is_none()
                && builtin_review(call.operation).is_none()
                && builtin_bench(call.operation).is_none()
            {
                let (adapter, declaration) = exec.host.adapter(&call)?;
                if call.pin.kind == DispatchKind::Provider
                    && call.pin.ceiling.cost_microusd == 0
                    && (declaration != call.pin || !adapter.uses_token_only_budget())
                {
                    return Err(Error::Invalid("pinned provider monetary ceiling"));
                }
                if declaration != call.pin {
                    return Err(Error::Invalid(
                        "live adapter differs from pinned declaration",
                    ));
                }
            }
            if concrete_env && args_evaluated {
                if publication.is_some() {
                    let _ = publication_gate(ops, state, &call)?;
                } else {
                    let fields = binding["args"]
                        .as_object()
                        .ok_or(Error::Invalid("compiled argument types"))?;
                    for (name, field) in fields {
                        let ty = field.get("ty").unwrap_or(&field["type"]);
                        let value = &call.arguments[name];
                        if ty["kind"] == "context" && call.provider.is_some() && name == "context" {
                            let max = value["max_tokens"]
                                .as_u64()
                                .filter(|n| *n > 0)
                                .ok_or(Error::Invalid("provider context ceiling"))?;
                            let policy = value["on_overflow"].as_str();
                            if max > call.pin.ceiling.tokens
                                || !matches!(policy, Some("fail" | "truncate_tail"))
                            {
                                return Err(Error::Store(crate::storage::Error::Budget));
                            }
                            if policy == Some("truncate_tail")
                                && context_include_tokens(&value["include"])? > max
                            {
                                return Err(Error::Store(crate::storage::Error::Budget));
                            }
                            let _ = hash(&canonical(value)?);
                        } else {
                            let _ = bindable(ty, value)?;
                        }
                    }
                }
            }
            if concrete_env && existing_decision.is_none() && duration <= 0 {
                return Err(approval::Error::Expired.into());
            }
        }
        Ok(PreflightDecideOutcome::Pending)
    }

    pub(super) fn decision(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let Some(Journal {
            store,
            execution: Some(exec),
            ..
        }) = journal
        else {
            let operation = string(&step.operands["consumer_binding"]["op_id"])?;
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let store = *store;
        let exec = *exec;
        let binding = &step.operands["consumer_binding"];
        let issue_grant = binding["op_id"] == afl_ir::ISSUE_GRANT_OP;
        let mut consumers = ops.iter().filter(|op| {
            if issue_grant {
                op.opcode == "grant"
                    && op.operands["authority"]["kind"] == "receipt"
                    && op.operands["authority"]["receipt"]["ref"].as_str() == Some(step.path)
            } else {
                op.opcode == "call"
                    && op.operands["endorse_with"]["ref"].as_str() == Some(step.path)
            }
        });
        let target = consumers
            .next()
            .ok_or(Error::Invalid("decision without consumer"))?;
        if consumers.next().is_some()
            || (!issue_grant && binding["op_id"] != target.operands["operation"])
        {
            return Err(Error::Invalid("ambiguous decision consumer frame"));
        }
        let frame = state.frame(step.path)?;
        let target_frame = state.frame(target.path)?;
        let args = step.operands;
        let authority = &args["authority"];
        if authority["allow_self_approval"] != false
            || exec
                .host
                .trust()
                .workflow(&exec.run.workflow, &exec.run.repository)?
                .allow_self_approval
        {
            return Err(Error::Invalid(
                "compiled decision requires separation of duties",
            ));
        }
        let mut excluded = BTreeSet::new();
        for expression in array(&authority["exclude"])? {
            match self.eval(&expression["expression"], state)? {
                Value::Array(values) => {
                    for value in &values {
                        excluded.insert(string(value)?.into());
                    }
                }
                value => {
                    excluded.insert(string(&value)?.into());
                }
            }
        }
        let prompt = if args["prompt"].is_null() {
            Value::Null
        } else {
            self.eval(&args["prompt"]["expression"], state)?
        };
        let payload = if args["payload_digest"].is_null() {
            Value::Null
        } else {
            self.eval(&args["payload_digest"]["expression"], state)?
        };
        let mut spec = DecisionSpec {
            run_id: exec.run.run_id.clone(),
            frame,
            step_id: step
                .path
                .rsplit('/')
                .next()
                .ok_or(Error::Invalid("decision step"))?
                .into(),
            expires_at_ms: 0,
            choices: serde_json::from_value(args["choice"].clone())?,
            authorized_choices: serde_json::from_value(args["authorized_choices"].clone())?,
            quorum: Quorum {
                k: authority["quorum"]["k"]
                    .as_i64()
                    .ok_or(Error::Invalid("quorum"))?,
                group: string(&authority["quorum"]["group"])?.into(),
            },
            require_groups: serde_json::from_value(authority["require_groups"].clone())?,
            all_of_groups: serde_json::from_value(authority["all_of_groups"].clone())?,
            exclude_principals: excluded,
            prompt_digest: hash(&canonical(
                &json!({"prompt": prompt, "payload_digest": payload}),
            )?),
            consumer: Consumer {
                frame: target_frame,
                op_id: string(&binding["op_id"])?.into(),
                args: Default::default(),
                git: None,
                memory_snapshots: Vec::new(),
            },
        };
        match store.with(|store| {
            exec.with_admission(store, |store, admission, _| {
                // Recovery validates the recorded binding and expiry before checking quorum.
                if store
                    .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)?
                    .is_none()
                {
                    approval::check_spec_quorum(&spec, &exec.run, admission)?;
                }
                Ok(())
            })
        }) {
            Ok(()) => {}
            Err(Error::Approval(approval::Error::Unsatisfiable)) => {
                return Ok(super::decision::unsatisfiable());
            }
            Err(error) => return Err(error),
        }
        let duration = args["expires_ms"]
            .as_i64()
            .ok_or(Error::Invalid("decision expiry"))?;
        let prepared = if issue_grant {
            spec.consumer.args = binding["args"]
                .as_object()
                .ok_or(Error::Invalid("compiled grant consumer arguments"))?
                .iter()
                .map(|(name, field)| {
                    let value = self.eval(&field["expression"], state)?;
                    Ok((name.clone(), bindable(&field["type"], &value)?))
                })
                .collect::<Result<_>>()?;
            self.request_decision(ops, &spec, duration, journal, |_, _| None)?
        } else {
            let arguments = self.values(&binding["args"], state)?;
            let consumer_frame = spec.consumer.frame.clone();
            let batch_cancel = journal.as_ref().and_then(|j| j.batch_cancel.clone());
            let call_cancellation = batch_cancel
                .as_deref()
                .unwrap_or_else(|| exec.host.cancellation());
            let mut call = make_call(
                exec.pin,
                call_cancellation,
                *target,
                state,
                &consumer_frame,
                &arguments,
            )?;
            let publication = exec.host.publication(&call);
            if publication.is_none() {
                let (_, remaining) = store.with(|store| exec.time(store))?;
                call.timeout = call.timeout.min(remaining);
            }
            check_call_cancellation(exec, store, call.cancellation, journal)?;
            exec.authorize(&call)?;
            let saved = publication
                .map(|_| store.with(|store| exec.publication_clock(store)))
                .transpose()?;
            let sample = || exec.publication_sample(&call, saved.as_ref());
            let mut timing = PublicationTiming::new(&sample, None);
            let publication_deadline = publication
                .map(|_| publication_deadline(exec, &mut timing, call.timeout))
                .transpose()?;
            if publication.is_none()
                && builtin_review(call.operation).is_none()
                && builtin_bench(call.operation).is_none()
            {
                let (_, declaration) = exec.host.adapter(&call)?;
                if declaration != call.pin {
                    return Err(Error::Invalid(
                        "live adapter differs from pinned declaration",
                    ));
                }
            }
            let publication = match (publication, publication_deadline) {
                (Some(sink), Some(deadline)) => {
                    Some((sink, deadline, publication_gate(ops, state, &call)?))
                }
                _ => {
                    spec.consumer =
                        consumer(&call, &binding["args"], || exec.host.git_subject(&call))?;
                    None
                }
            };
            self.request_decision(ops, &spec, duration, journal, |store, record| {
                publication.as_ref().map(|(sink, deadline, gate)| {
                    let live = timing.sample().map_err(publication_error)?;
                    sink.prepare(
                        store,
                        &PublicationCall {
                            call: &call,
                            gate: gate.as_ref(),
                            timing: &timing,
                            deadline: *deadline,
                        },
                        spec.clone(),
                        &live.admission(),
                        duration,
                        record,
                    )
                })
            })?
        };
        let Some(prepared) = prepared else {
            return Ok(super::decision::unsatisfiable());
        };
        let Some(Journal {
            store,
            execution: Some(exec),
            ..
        }) = journal
        else {
            return Err(Error::Invalid("decision execution journal"));
        };
        let store = *store;
        let exec = *exec;
        let key = prepared.key()?;
        let mut response = match store.with(|store| recorded_response(store, &key))? {
            Some(response) => Some(response),
            None => exec.host.decision(&prepared)?,
        };
        store.with(|store| {
            exec.with_admission(store, |store, admission, _| {
                let (_, status) = approval::inspect(store, &key)?;
                if status == DecisionStatus::Revoked {
                    return Err(Error::Waiting(key.clone()));
                }
                prepared
                    .check_pending_expiry(&status, admission.now_ms)
                    .map_err(|error| error.at_decision(&key, admission.now_ms))?;
                let settled = matches!(
                    status,
                    DecisionStatus::Consumed { .. } | DecisionStatus::Denied
                );
                // Preparation skips the quorum check for a recorded denial.
                if status == DecisionStatus::Denied {
                    match prepared.check_live_quorum(&exec.run, admission) {
                        Err(approval::Error::Unsatisfiable) => {
                            return Ok(super::decision::unsatisfiable());
                        }
                        result => result?,
                    }
                }
                let response = if settled {
                    recorded_response(store, &key)?
                } else {
                    response.take()
                };
                let Some(response) = response else {
                    return Err(Error::Waiting(key.clone()));
                };
                let approved = prepared.verify_inner(
                    &response.choice,
                    &response.receipt,
                    &exec.run,
                    admission,
                    !matches!(status, DecisionStatus::Consumed { .. }),
                )?;
                if !approved && !settled {
                    let signed = canonical(&response.receipt)?;
                    store.deny_decision(&key, admission.now_ms, &signed)?;
                }
                Ok(Control::Bind(json!({
                    "choice": response.choice,
                    "$nonce": key.nonce,
                })))
            })
        })
    }

    /// Side-effect-free preflight checking whether a direct `call` step's required
    /// adapter/provider is pinned and available on the live host before launching
    /// sibling concurrent lanes. Returns `Ok(true)` if subsequent steps in the same
    /// block remain unconditional, or `Ok(false)` when an inline approval gate may
    /// halt the lane before later steps execute.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn preflight_call_adapter(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        concrete_env: bool,
        has_unbound_step: bool,
        unresolved_remote_launch: &mut Option<FrameKey>,
    ) -> Result<bool> {
        let propagate_eval_err = |err: &Error| {
            concrete_env && (!has_unbound_step || !matches!(err, Error::Reference(_)))
        };
        let Some(exec) = journal.execution else {
            return Ok(true);
        };
        let frame = state.frame(step.path)?;
        if let Some(bytes) = journal
            .store
            .with(|store| store.checkpoint(journal.run_id, &frame))?
        {
            Checkpoint::decode(&bytes)?;
            return Ok(true);
        }
        let operation = string(&step.operands["operation"])?;
        if operation.starts_with("@std/memory@1.") {
            if let Err(err) = self.values(&step.operands["args"], state)
                && propagate_eval_err(&err)
            {
                return Err(err);
            }
            return Ok(true);
        }
        if operation == crate::subrun::SUBRUN_OP_ID
            || builtin_review(operation).is_some()
            || builtin_bench(operation).is_some()
        {
            if let Err(err) = self.values(&step.operands["args"], state)
                && propagate_eval_err(&err)
            {
                return Err(err);
            }
            return Ok(true);
        }
        let is_harness = step.operands["harness"] == "afl-harness@1";
        let is_remote_mutation = !is_harness && afl_ir::is_remote_mutation(operation);
        let remote_launch_unresolved = if is_remote_mutation {
            let Some(pin) = exec.pin.operations.get(operation) else {
                return Err(Error::AdapterUnavailable(operation.into()));
            };
            match remote_mutation_unresolved_launch(exec, journal.store, &frame, operation, pin) {
                Ok(true) => {
                    unresolved_remote_launch.get_or_insert_with(|| frame.clone());
                    true
                }
                Ok(false) => false,
                Err(err) => {
                    return Err(Error::UncertainDispatch {
                        frame: frame.as_str().into(),
                        source: Box::new(err),
                    });
                }
            }
        } else {
            false
        };
        let wrap_unresolved = |err: Error| {
            if remote_launch_unresolved {
                Error::UncertainDispatch {
                    frame: frame.as_str().into(),
                    source: Box::new(err),
                }
            } else {
                err
            }
        };
        let mut inline_approved = false;
        if let Some(approval) = inline_approval(ops, step) {
            let approval_frame = state.frame(approval.path)?;
            if let Some(bytes) = journal
                .store
                .with(|store| store.checkpoint(journal.run_id, &approval_frame))
                .map_err(Error::from)
                .map_err(wrap_unresolved)?
            {
                let cp = Checkpoint::decode(&bytes).map_err(wrap_unresolved)?;
                match &cp.control {
                    Control::Bind(val) => {
                        inline_approved = val["choice"] == "approve";
                    }
                    Control::Cancelled(_) | Control::Escalated(_) => {}
                    _ => {
                        return Err(wrap_unresolved(Error::Invalid(
                            "inline approval transition",
                        )));
                    }
                }
            }
            if !remote_launch_unresolved && !inline_approved {
                return Ok(false);
            }
        }
        let resolved_provider = if is_harness {
            let provider_val =
                match self.eval(&step.operands["args"]["provider"]["expression"], state) {
                    Ok(val) => val,
                    Err(Error::Reference(path)) if path.starts_with("env.") => {
                        return Err(Error::Reference(path));
                    }
                    Err(err) if propagate_eval_err(&err) => return Err(wrap_unresolved(err)),
                    Err(_) => return Ok(true),
                };
            let provider = string(&provider_val)?.to_owned();
            if !exec.pin.providers.contains_key(&provider) {
                return Err(Error::AdapterUnavailable(operation.into()));
            }
            Some(provider)
        } else {
            if !exec.pin.operations.contains_key(operation) {
                return Err(wrap_unresolved(Error::AdapterUnavailable(operation.into())));
            }
            None
        };
        if !remote_launch_unresolved
            && !inline_approved
            && is_remote_mutation
            && step.operands["endorse_with"].is_null()
            && step.operands["grant"].is_null()
        {
            return Ok(true);
        }
        let mut arguments = match self.values(&step.operands["args"], state) {
            Ok(mut args) => match bind_invocation_filesystem_trust(step, state, &mut args) {
                Ok(()) => args,
                Err(err) if propagate_eval_err(&err) => return Err(wrap_unresolved(err)),
                Err(_) => {
                    if let Some(provider) = &resolved_provider {
                        json!({"provider": provider})
                    } else {
                        json!({})
                    }
                }
            },
            Err(err) if propagate_eval_err(&err) => return Err(wrap_unresolved(err)),
            Err(_) => {
                if let Some(provider) = &resolved_provider {
                    json!({"provider": provider})
                } else {
                    json!({})
                }
            }
        };
        if let Some(provider) = &resolved_provider
            && arguments.get("provider").and_then(Value::as_str).is_none()
        {
            arguments = json!({"provider": provider});
        }
        let call_cancellation = journal
            .call_cancellation()
            .unwrap_or_else(|| exec.host.cancellation());
        let call = match make_call(exec.pin, call_cancellation, step, state, &frame, &arguments) {
            Ok(call) => call,
            Err(err @ (Error::AdapterUnavailable(_) | Error::HostUnavailable(_))) => {
                return Err(wrap_unresolved(err));
            }
            Err(err) if propagate_eval_err(&err) => return Err(wrap_unresolved(err)),
            Err(Error::Reference(_)) => {
                // Step arguments or subflow-local memory bindings depend on an
                // earlier step; construct a minimal Call carrying the resolved
                // provider/operation pin so `Host::adapter` availability is still checked.
                let pin = if let Some(provider) = resolved_provider.as_deref() {
                    exec.pin
                        .providers
                        .get(provider)
                        .ok_or_else(|| Error::AdapterUnavailable(operation.into()))?
                } else {
                    exec.pin
                        .operations
                        .get(operation)
                        .ok_or_else(|| Error::AdapterUnavailable(operation.into()))?
                };
                Call {
                    frame: &frame,
                    operation,
                    arguments: &arguments,
                    provider: resolved_provider.as_deref(),
                    pin,
                    timeout: Duration::from_millis(
                        step.operands["timing"]["timeout_ms"].as_u64().unwrap_or(1),
                    ),
                    cancellation: call_cancellation,
                    tools: step.operands["tools"].as_array().map_or(&[], Vec::as_slice),
                    memory_bindings: Vec::new(),
                    memory_snapshots: Vec::new(),
                    read_only: step.operands["read_only"].as_bool().unwrap_or(false),
                    workspace_access: step
                        .operands
                        .get("workspace_access")
                        .and_then(Value::as_str),
                    result_type: &step.operands["result_type"],
                    placement: step.operands["placement"].as_str(),
                    pool_target: None,
                    local_launch_lock: None,
                }
            }
            Err(err) if remote_launch_unresolved => return Err(wrap_unresolved(err)),
            Err(_) => return Ok(true),
        };
        if !is_harness && exec.host.publication(&call).is_some() {
            return Ok(true);
        }
        let (_, declaration) = exec.host.adapter(&call).map_err(wrap_unresolved)?;
        if declaration != call.pin {
            return Err(wrap_unresolved(Error::Invalid(
                "live adapter differs from pinned declaration",
            )));
        }
        Ok(true)
    }

    /// Validates a `monitor` step's watch operation pin and live adapter
    /// declaration before concurrent barrier workers launch.
    pub(super) fn preflight_watch_adapter(
        &self,
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        concrete_env: bool,
        has_unbound_step: bool,
    ) -> Result<()> {
        let propagate_eval_err = |err: &Error| {
            concrete_env && (!has_unbound_step || !matches!(err, Error::Reference(_)))
        };
        let Some(exec) = journal.execution else {
            return Ok(());
        };
        let frame = state.frame(step.path)?;
        if let Some(bytes) = journal
            .store
            .with(|store| store.checkpoint(journal.run_id, &frame))?
        {
            Checkpoint::decode(&bytes)?;
            return Ok(());
        }
        let watch = &step.operands["watch"];
        let operation = string(&watch["operation"])?;
        let pin = exec
            .pin
            .operations
            .get(operation)
            .ok_or_else(|| Error::AdapterUnavailable(operation.into()))?;
        if pin.kind != DispatchKind::ReadOnlyObservation
            || !afl_ir::is_monitor_watch(operation)
            || pin.authority_instance_id.is_empty()
            || !af_contracts::is_digest(&pin.adapter_digest)
        {
            return Err(Error::Invalid("pinned watch operation declaration"));
        }
        let arguments = match self.values(&watch["arguments"], state) {
            Ok(args) => args,
            Err(err) if propagate_eval_err(&err) => return Err(err),
            Err(_) => json!({}),
        };
        let call_cancellation = journal
            .call_cancellation()
            .unwrap_or_else(|| exec.host.cancellation());
        let call = Call {
            frame: &frame,
            operation,
            arguments: &arguments,
            provider: None,
            pin,
            timeout: Duration::from_millis(watch["timing"]["timeout_ms"].as_u64().unwrap_or(1)),
            cancellation: call_cancellation,
            tools: &[],
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            read_only: true,
            workspace_access: None,
            result_type: &watch["return_type"],
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        let (_, declaration) = exec.host.adapter(&call)?;
        if declaration != call.pin {
            return Err(Error::Invalid(
                "live adapter differs from pinned declaration",
            ));
        }
        Ok(())
    }

    pub(super) fn effect(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
        approved: Option<State>,
    ) -> Result<Control> {
        let operation = string(&step.operands["operation"])?;
        let nested = match approved {
            Some(nested) => nested,
            None => {
                let mut nested = state.clone();
                if operation != crate::subrun::SUBRUN_OP_ID
                    && journal.as_ref().is_some_and(|j| j.execution.is_some())
                    && let Some(exit) = self.call_state(ops, step, &mut nested, journal)?
                {
                    return Ok(exit);
                }
                nested
            }
        };

        let frame = state.frame(step.path)?;
        if let Some(entry) = journal.as_ref() {
            entry.replay_body_failure(&frame)?;
        }
        let registrations = journal.as_ref().map(Journal::registration_counts);
        let result = if operation == crate::subrun::SUBRUN_OP_ID {
            self.spawn_subrun(step, state, journal)
        } else {
            self.execute_call(ops, step, state, nested, frame.clone(), journal)
        };
        // Let hooks restore their teardown work when the failed call is replayed.
        if let Some(entry) = journal
            && registrations == Some(entry.registration_counts())
        {
            entry.record_body_failure(frame, &result);
        }
        result
    }

    fn execute_call(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        nested: State,
        frame: FrameKey,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let operation = string(&step.operands["operation"])?;
        let (store, exec, in_barrier, batch_cancel) = {
            let Some(entry) = journal.as_ref() else {
                return Err(Error::AdapterUnavailable(operation.into()));
            };
            let Some(exec) = entry.execution else {
                return Err(Error::AdapterUnavailable(operation.into()));
            };
            (
                entry.store,
                exec,
                !entry.barriers.is_empty(),
                entry.batch_cancel.clone(),
            )
        };
        let call_cancellation = batch_cancel
            .as_deref()
            .unwrap_or_else(|| exec.host.cancellation());
        let mut arguments = self.values(&step.operands["args"], &nested)?;
        bind_invocation_filesystem_trust(step, &nested, &mut arguments)?;
        if (operation == super::bench::RUN_PATCH || operation == super::bench::EVALUATE_DELTA)
            && let Some(root) =
                super::bench_root_from_args(&step.operands["args"], &nested.bench_roots)
            && let Some(obj) = arguments.as_object_mut()
        {
            obj.insert("_root_suite_frame".into(), Value::String(root));
        }
        let mut call = make_call(
            exec.pin,
            call_cancellation,
            step,
            &nested,
            &frame,
            &arguments,
        )?;
        if in_barrier
            && call
                .memory_bindings
                .iter()
                .any(|binding| !binding.read_only)
        {
            return Err(Error::Invalid(
                "writable agent memory is forbidden inside concurrent barriers",
            ));
        }
        if in_barrier
            && let Some(entry) = journal.as_mut()
            && !call.memory_bindings.is_empty()
        {
            for binding in &call.memory_bindings {
                if entry.has_deferred_memory_write(&binding.scope_key, &binding.name) {
                    return Err(Error::Invalid(
                        "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
                    ));
                }
                let scope = crate::storage::MemoryScopeKey::parse(&binding.scope_key)?;
                entry.record_barrier_snapshot_read(&scope, &binding.name);
            }
        }
        check_call_cancellation_for_call(exec, store, &call, journal)?;
        exec.authorize(&call)?;
        check_call_cancellation_for_call(exec, store, &call, journal)?;
        let publication = exec.host.publication(&call);
        let saved = publication
            .map(|_| store.with(|store| exec.publication_clock(store)))
            .transpose()?;
        let sample = || exec.publication_sample(&call, saved.as_ref());
        let mut timing = PublicationTiming::new(&sample, None);
        let publication_deadline = publication
            .map(|_| publication_deadline(exec, &mut timing, call.timeout))
            .transpose()?;
        let has_grant = !step.operands["grant"].is_null();
        let endorsed = &step.operands["endorse_with"];
        let mut missing_endorsement = None;
        let endorsement = if endorsed.is_null() {
            if call.pin.kind == DispatchKind::RemoteMutation && !has_grant {
                return Err(Error::Invalid("remote mutation requires signed approval"));
            }
            None
        } else {
            let path = string(&endorsed["ref"])?;
            let value = self.eval(endorsed, &nested)?;
            let key = super::decision::bound_key(&exec.run.run_id, path, state, &value)?;
            let (prepared, recorded) = store.with(|store| {
                let (prepared, _) = approval::inspect(store, &key)?;
                let recorded = recorded_response(store, &key)?;
                Ok::<_, Error>((prepared, recorded))
            })?;
            let response = match recorded {
                Some(response) => Some(response),
                None => {
                    let response = exec.host.decision(&prepared);
                    if store
                        .with(|store| store.checkpoint(&exec.run.run_id, &frame))?
                        .is_some()
                    {
                        // The frame will replay the committed transition and registrations.
                        return Err(Error::DecisionRequired(path.into()));
                    }
                    response?
                }
            };
            if let Some(response) = response {
                if value["choice"] != response.choice {
                    return Err(Error::Invalid("decision choice changed"));
                }
                Some((key, response))
            } else if let (Some(sink), Some(deadline)) = (publication, publication_deadline) {
                let (pending, status) = store
                    .with(|store| store.decision(&key))?
                    .ok_or(approval::Error::Binding)?;
                if status == DecisionStatus::Pending {
                    let choice = match operation {
                        publication::OPEN => "open_pr",
                        publication::MERGE => "merge",
                        _ => return Err(approval::Error::Binding.into()),
                    };
                    if value["choice"] != choice {
                        return Err(approval::Error::Binding.into());
                    }
                    prepared
                        .signing_bytes(choice)
                        .map_err(|_| approval::Error::Binding)?;
                    check_publication_arguments(step, &arguments, &pending.consumer)
                        .map_err(|_| approval::Error::Binding)?;
                    let gate = publication_gate(ops, state, &call)?;
                    let live = timing.sample().map_err(publication_error)?;
                    store.with(|store| {
                        let local_sample = || exec.publication_sample(&call, saved.as_ref());
                        let local_timing = timing.child(&local_sample);
                        let res = sink.check_pending_consumer(&publication::PendingConsumer {
                            store,
                            call: PublicationCall {
                                call: &call,
                                gate: gate.as_ref(),
                                timing: &local_timing,
                                deadline,
                            },
                            prepared: &prepared,
                            admission: live,
                        });
                        timing.sync_from(&local_timing);
                        res
                    })?;
                    // The host may have answered slowly, and another process may have voted.
                    let live = timing.sample().map_err(publication_error)?;
                    let (_, status) = store.with(|store| approval::inspect(store, &key))?;
                    prepared
                        .check_live_expiry(&status, &live)
                        .map_err(|error| error.at_decision(&key, live.now_ms))?;
                }
                return Err(Error::DecisionRequired(path.into()));
            } else {
                missing_endorsement = Some((key, path, value));
                None
            }
        };
        let is_suspend_wait = step.operands["timing"]["execution_mode"] == "suspend_wait";
        if is_suspend_wait && call.placement.is_some() {
            return Err(Error::Invalid(
                "suspend_wait does not support pool placement",
            ));
        }

        if let (Some(sink), Some(deadline)) = (publication, publication_deadline) {
            if is_suspend_wait {
                return Err(Error::Invalid("suspend_wait requires an external adapter"));
            }
            let (key, response) = endorsement
                .as_ref()
                .ok_or(Error::Invalid("publication requires signed approval"))?;
            let gate = publication_gate(ops, state, &call)?;
            let live = timing.sample().map_err(publication_error)?;
            let value = store
                .with(|store| {
                    sink.publish(
                        store,
                        &PublicationCall {
                            call: &call,
                            gate: gate.as_ref(),
                            timing: &timing,
                            deadline,
                        },
                        publication::Approval {
                            key,
                            choice: &response.choice,
                            signed: &response.receipt,
                        },
                        &live.admission(),
                    )
                })
                .map_err(|error| match error {
                    Error::Approval(error) => error
                        .at_decision(key, timing.last_now_ms().unwrap_or(live.now_ms))
                        .into(),
                    error => error,
                })?;
            return result(step, &call, value);
        }
        if missing_endorsement.is_none()
            && builtin_review(operation).is_none()
            && builtin_bench(operation).is_none()
        {
            let unresolved_remote = in_barrier
                && call.pin.kind == DispatchKind::RemoteMutation
                && match remote_mutation_unresolved_launch(exec, store, &frame, operation, call.pin)
                {
                    Ok(recorded) => recorded,
                    Err(err) => {
                        if let Some(entry) = journal.as_mut() {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(err),
                        });
                    }
                };
            let (_, declaration) = match exec.host.adapter(&call) {
                Ok(found) => found,
                Err(err) => {
                    if unresolved_remote {
                        if let Some(entry) = journal.as_mut() {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(err),
                        });
                    }
                    return Err(err);
                }
            };
            if declaration != call.pin {
                let err = Error::Invalid("live adapter differs from pinned declaration");
                if unresolved_remote {
                    if let Some(entry) = journal.as_mut() {
                        entry.uncertain_remote_mutation = true;
                    }
                    return Err(Error::UncertainDispatch {
                        frame: frame.as_str().into(),
                        source: Box::new(err),
                    });
                }
                return Err(err);
            }
        }
        let key = operation_key(exec, &frame, operation, call.pin)?;
        let effect_id = key.effect_id.clone();
        if in_barrier
            && let Some(entry) = journal.as_ref()
            && call
                .memory_bindings
                .iter()
                .any(|binding| entry.has_deferred_memory_write(&binding.scope_key, &binding.name))
        {
            return Err(Error::Invalid(
                "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
            ));
        }
        let (existing_effect, subject, snapshots) = store.with(|store| {
            let existing_effect = store.effect(&key)?;
            // A successful merge may itself have moved the live base. Once launch
            // was claimed, reconcile against the original signed subject.
            let subject = if approval::GIT_OPS.contains(&operation)
                && let Some((effect, _)) = &existing_effect
                && store.launch_recorded(&key)?
            {
                Some(recorded_git_subject(effect)?)
            } else {
                None
            };
            // Capture read-only memory snapshots BEFORE reserving the effect so
            // crash-and-resume always replays the exact reserved snapshot rather
            // than re-reading live SQLite memory after reservation.
            let snapshots = if !call.memory_bindings.is_empty() {
                if let Some((recorded, _)) = &existing_effect {
                    recorded_memory_snapshots(recorded, &call.memory_bindings)?
                } else {
                    capture_memory_snapshots(
                        store,
                        &call.memory_bindings,
                        exec.host.memory_snapshot_limit(&call),
                    )?
                }
            } else {
                Vec::new()
            };
            Ok::<_, Error>((existing_effect, subject, snapshots))
        })?;
        let _ = existing_effect;
        call.memory_snapshots = snapshots;
        let consumer = consumer(&call, &step.operands["args"], || {
            subject.map_or_else(|| exec.host.git_subject(&call), Ok)
        });
        if let Some((key, path, value)) = missing_endorsement {
            let (now_ms, prepared, status) = store.with(|store| {
                let now_ms = exec.with_admission(store, |_, admission, _| Ok(admission.now_ms))?;
                let (prepared, status) = approval::inspect(store, &key)?;
                Ok::<_, Error>((now_ms, prepared, status))
            })?;
            if status == DecisionStatus::Pending {
                let consumer = consumer.map_err(|error| match error {
                    Error::Invalid("live Git subject differs from compiled arguments") => {
                        approval::Error::Binding.into()
                    }
                    error => error,
                })?;
                prepared.check_consumer(&consumer, &exec.run, exec.host.trust())?;
                let choice = value["choice"].as_str().ok_or(approval::Error::Binding)?;
                prepared
                    .signing_bytes(choice)
                    .map_err(|_| approval::Error::Binding)?;
                prepared
                    .check_pending_expiry(&status, now_ms)
                    .map_err(|error| error.at_decision(&key, now_ms))?;
            }
            return Err(Error::DecisionRequired(path.into()));
        }
        let consumer = consumer?;
        let effect = EffectRequest {
            key,
            run_id: exec.run.run_id.clone(),
            frame: frame.clone(),
            idempotency_key: effect_id,
            consumer: (&consumer.binding(&exec.run)?).into(),
        };
        let budget = AttemptBudget {
            attempt: call.pin.ceiling,
            run: exec.run_ceiling,
        };
        if has_grant
            && let Some(exit) =
                self.enforce_grant_for_call(ops, step, &nested, &arguments, &effect, journal)?
        {
            return Ok(exit);
        }
        let Some(Journal {
            store,
            execution: Some(exec),
            ..
        }) = journal
        else {
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let store = *store;
        let exec = *exec;
        check_call_cancellation_for_call(exec, store, &call, journal)?;
        let reserve = store.with(|store| {
            exec.with_admission(store, |store, admission, _| {
                let Some((key, response)) = &endorsement else {
                    if has_grant {
                        return Ok(store.reserve_granted_operation(&effect, budget)?);
                    }
                    return Ok(store.reserve_operation(&effect, budget)?);
                };
                match approval::consume_with_budget(
                    store,
                    Consumption {
                        key,
                        choice: &response.choice,
                        receipt: &response.receipt,
                        current: &consumer,
                        effect: effect.key.clone(),
                        idempotency_key: effect.idempotency_key.clone(),
                    },
                    admission,
                    Some(budget),
                )
                .map_err(|err| match err {
                    approval::Error::Store(err) => Error::Store(err),
                    err => err.at_decision(key, admission.now_ms).into(),
                })? {
                    approval::Outcome::Approved(reservation) => Ok(reservation),
                    approval::Outcome::Denied => Err(Error::Invalid("decision denied effect")),
                }
            })
        })?;
        if let Reservation::Replay(EffectState::Completed(bytes)) = reserve {
            return result(step, &call, serde_json::from_slice(&bytes)?);
        }

        if is_suspend_wait {
            if builtin_review(operation).is_some() || builtin_bench(operation).is_some() {
                return Err(Error::Invalid("suspend_wait requires an external adapter"));
            }
            return self.execute_suspend_wait(
                ops,
                step,
                state,
                &mut call,
                &effect,
                endorsement.as_ref().map(|(key, _)| key),
                journal,
            );
        }

        let Some(Journal {
            store,
            execution: Some(exec),
            in_teardown,
            ..
        }) = journal
        else {
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let store = *store;
        let exec = *exec;
        let in_teardown = *in_teardown;
        let adapter = if builtin_review(operation).is_some() || builtin_bench(operation).is_some() {
            None
        } else {
            let unresolved_remote = in_barrier
                && call.pin.kind == DispatchKind::RemoteMutation
                && match remote_mutation_unresolved_launch(exec, store, &frame, operation, call.pin)
                {
                    Ok(recorded) => recorded,
                    Err(err) => {
                        if let Some(entry) = journal.as_mut() {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(err),
                        });
                    }
                };
            let (adapter, declaration) = match exec.host.adapter(&call) {
                Ok(found) => found,
                Err(err) => {
                    if unresolved_remote {
                        if let Some(entry) = journal.as_mut() {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(err),
                        });
                    }
                    return Err(err);
                }
            };
            if declaration != call.pin {
                let err = Error::Invalid("live adapter differs from pinned declaration");
                if unresolved_remote {
                    if let Some(entry) = journal.as_mut() {
                        entry.uncertain_remote_mutation = true;
                    }
                    return Err(Error::UncertainDispatch {
                        frame: frame.as_str().into(),
                        source: Box::new(err),
                    });
                }
                return Err(err);
            }
            Some(adapter)
        };
        check_call_cancellation_for_call(exec, store, &call, journal)?;
        exec.authorize(&call)?;
        check_call_cancellation_for_call(exec, store, &call, journal)?;
        let already_launched = store.with(|store| store.launch_recorded(&effect.key))?;
        let pool_lease = if let Some(placement) = call.placement
            && !already_launched
        {
            let lease = exec.host.admit_placement(&exec.run, &call, placement)?;
            call.pool_target = Some(lease.target());
            Some(lease)
        } else {
            None
        };
        let persisted_remote_bytes = if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == crate::pool::PoolDispatchMode::Remote
        {
            let persisted = crate::pool::PersistedRemoteTarget::from_target(
                target,
                &call.pin.adapter_digest,
                &effect.idempotency_key,
            )?;
            Some(serde_json::to_vec(&persisted)?)
        } else {
            None
        };
        let mut launch_batch_cancelled = false;
        let mut launch_parent_batch_cancelled = false;
        let mut launch_uncertain_remote = false;
        let has_batch_cancel = journal.as_ref().is_some_and(|j| j.batch_cancel.is_some());
        let parent_batch_cancel = journal.as_ref().and_then(|j| j.parent_batch_cancel.clone());
        let is_parent_batch_cancelled = || {
            parent_batch_cancel
                .as_deref()
                .is_some_and(|cancel| cancel.load(Ordering::Acquire))
        };
        let launch = store.with(|store| {
            exec.with_admission(store, |store, admission, remaining| {
                if call.cancellation.load(Ordering::Acquire) {
                    if call.pin.kind == DispatchKind::RemoteMutation {
                        match store.launch_recorded(&effect.key) {
                            Ok(false) => {}
                            Ok(true) => {
                                launch_uncertain_remote = true;
                                return Err(Error::UncertainDispatch {
                                    frame: frame.as_str().into(),
                                    source: Box::new(Error::Deadline),
                                });
                            }
                            Err(err) => {
                                launch_uncertain_remote = true;
                                return Err(Error::UncertainDispatch {
                                    frame: frame.as_str().into(),
                                    source: Box::new(err.into()),
                                });
                            }
                        }
                    }
                    if has_batch_cancel && !exec.host.cancellation().load(Ordering::Acquire) {
                        if is_parent_batch_cancelled() {
                            launch_parent_batch_cancelled = true;
                        } else {
                            launch_batch_cancelled = true;
                        }
                    }
                    return Err(Error::Deadline);
                }
                call.timeout = call.timeout.min(remaining);
                if store.launch_recorded(&effect.key)? {
                    return Ok(false);
                }
                if let Some((key, _)) = &endorsement {
                    let (prepared, _) = approval::inspect(store, key)?;
                    prepared.remaining_ms(admission.now_ms)?;
                }
                Ok(store.claim_with_placement(
                    &effect.key,
                    has_grant.then_some(admission.now_ms),
                    persisted_remote_bytes.as_deref(),
                )?)
            })
        });
        if let Some(entry) = journal.as_mut() {
            if launch_uncertain_remote {
                entry.uncertain_remote_mutation = true;
            }
            if launch_batch_cancelled {
                entry.batch_cancel_triggered = true;
            }
            if launch_parent_batch_cancelled {
                entry.parent_batch_cancel_triggered = true;
            }
        }
        let launch = match launch {
            Err(Error::Store(crate::storage::Error::GrantExpired)) => {
                return self.expire_grant_call(ops, step, &nested, &frame, journal);
            }
            other => other?,
        };
        if !launch
            && call.pool_target.is_none()
            && let Some(bytes) = store.with(|store| store.remote_target(&effect.key))?
        {
            let persisted: crate::pool::PersistedRemoteTarget = serde_json::from_slice(&bytes)?;
            if persisted.adapter_digest != call.pin.adapter_digest
                || persisted.idempotency_key != effect.idempotency_key
            {
                return Err(Error::Invalid(
                    "persisted remote target differs from pinned call identity",
                ));
            }
            call.pool_target = Some(persisted.to_pool_target());
        }
        let (mut value, usage) = match (adapter, launch) {
            (Some(adapter), true) => {
                if !has_grant {
                    let mut pre_dispatch_batch_cancelled = false;
                    let mut pre_dispatch_parent_batch_cancelled = false;
                    let mut pre_dispatch_uncertain_remote = false;
                    let pre_dispatch = store.with(|store| {
                        exec.with_admission(store, |store, admission, remaining| {
                            if call.cancellation.load(Ordering::Acquire) {
                                if call.pin.kind == DispatchKind::RemoteMutation {
                                    pre_dispatch_uncertain_remote = true;
                                    return Err(Error::UncertainDispatch {
                                        frame: frame.as_str().into(),
                                        source: Box::new(Error::Deadline),
                                    });
                                } else if has_batch_cancel
                                    && !exec.host.cancellation().load(Ordering::Acquire)
                                {
                                    if is_parent_batch_cancelled() {
                                        pre_dispatch_parent_batch_cancelled = true;
                                    } else {
                                        pre_dispatch_batch_cancelled = true;
                                    }
                                }
                                return Err(Error::Deadline);
                            }
                            exec.authorize(&call)?;
                            call.timeout = call.timeout.min(remaining);
                            if let Some((key, response)) = &endorsement {
                                if let Some(subject) = &consumer.git
                                    && exec.host.git_subject(&call)? != *subject
                                {
                                    return Err(Error::Invalid(
                                        "Git consumer subject changed before dispatch",
                                    ));
                                }
                                let (prepared, _) = approval::inspect(store, key)?;
                                if !prepared.verify(
                                    &response.choice,
                                    &response.receipt,
                                    &exec.run,
                                    admission,
                                )? {
                                    return Err(Error::Invalid("decision denied launch"));
                                }
                                call.timeout = call.timeout.min(Duration::from_millis(
                                    prepared.remaining_ms(admission.now_ms)?,
                                ));
                            }
                            Ok(())
                        })
                    });
                    if let Some(entry) = journal.as_mut() {
                        if pre_dispatch_uncertain_remote {
                            entry.uncertain_remote_mutation = true;
                        }
                        if pre_dispatch_batch_cancelled {
                            entry.batch_cancel_triggered = true;
                        }
                        if pre_dispatch_parent_batch_cancelled {
                            entry.parent_batch_cancel_triggered = true;
                        }
                    }
                    pre_dispatch?;
                }
                check_call_cancellation_for_call(exec, store, &call, journal)?;
                call.local_launch_lock = pool_lease
                    .as_ref()
                    .and_then(|lease| lease.local_launch_lock());
                let dispatch_started = Instant::now();
                match adapter.dispatch_with_usage(&call, &effect) {
                    Ok(value) => value,
                    Err(source) => {
                        let uncertain_remote = call.pin.kind == DispatchKind::RemoteMutation
                            && (!matches!(source, Error::NotDispatched(_))
                                || matches!(&source, Error::NotDispatched(inner) if inner.stops_teardown()));
                        if uncertain_remote {
                            if let Some(entry) = journal.as_mut() {
                                entry.uncertain_remote_mutation = true;
                            }
                        } else if super::is_adapter_cancel_error(&source)
                            && dispatch_started.elapsed() < call.timeout
                        {
                            note_batch_cancel_if_active(exec, store, call.cancellation, journal);
                        }
                        store.with(|store| {
                            if let Some(usage) = observed_failure_usage(&source) {
                                store.record_provider_failure(&effect.key, usage)
                            } else {
                                store.note_unknown(&effect.key)
                            }
                        })?;
                        return Err(source.into_dispatch_error(&frame, true));
                    }
                }
            }
            (Some(adapter), false) => {
                if let Some((_, EffectState::Completed(bytes))) =
                    store.with(|store| store.effect(&effect.key))?
                {
                    return result(step, &call, serde_json::from_slice(&bytes)?);
                }
                if let Some(timeout) = step.operands["timing"]["reconcile_timeout_ms"]
                    .as_u64()
                    .filter(|ms| *ms > 0)
                {
                    call.timeout = call.timeout.min(Duration::from_millis(timeout));
                }
                let reconcile_started = Instant::now();
                match adapter.reconcile_with_usage(&call, &effect) {
                    Ok((Observation::Completed(value), usage)) => (value, usage),
                    Ok((Observation::Unknown | Observation::ReadFailed, _)) => {
                        let completed = store.with(|store| {
                            store.note_unknown(&effect.key)?;
                            if let Some((_, EffectState::Completed(bytes))) =
                                store.effect(&effect.key)?
                            {
                                return Ok::<_, Error>(Some(bytes));
                            }
                            Ok(None)
                        })?;
                        if let Some(bytes) = completed {
                            return result(step, &call, serde_json::from_slice(&bytes)?);
                        }
                        if call.pin.kind == DispatchKind::RemoteMutation
                            && let Some(entry) = journal.as_mut()
                        {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UnknownOutcome(frame.as_str().into()));
                    }
                    Err(source) => {
                        if call.pin.kind == DispatchKind::RemoteMutation {
                            if let Some(entry) = journal.as_mut() {
                                entry.uncertain_remote_mutation = true;
                            }
                        } else if super::is_adapter_cancel_error(&source)
                            && reconcile_started.elapsed() < call.timeout
                        {
                            note_batch_cancel_if_active(exec, store, call.cancellation, journal);
                        }
                        store.with(|store| {
                            if let Some(usage) = observed_failure_usage(&source) {
                                store.record_provider_failure(&effect.key, usage)
                            } else {
                                store.note_unknown(&effect.key)
                            }
                        })?;
                        // An adapter error cannot settle a pending decision.
                        if source.stops_teardown()
                            && !matches!(
                                source,
                                Error::NotDispatched(_)
                                    | Error::Approval(
                                        approval::Error::PendingExpired
                                            | approval::Error::PendingExpiry(..)
                                    )
                            )
                        {
                            return Err(source);
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(source),
                        });
                    }
                }
            }
            (None, _) => {
                // These deterministic reads can be recomputed after a crash
                // between claiming the launch and recording completion.
                let mut builtin_batch_cancelled = false;
                let mut builtin_parent_batch_cancelled = false;
                if builtin_bench(operation).is_some() {
                    let value = store.with(|store| {
                        exec.with_admission(store, |store, _, _| {
                            if call.cancellation.load(Ordering::Acquire) {
                                if has_batch_cancel
                                    && !exec.host.cancellation().load(Ordering::Acquire)
                                {
                                    if is_parent_batch_cancelled() {
                                        builtin_parent_batch_cancelled = true;
                                    } else {
                                        builtin_batch_cancelled = true;
                                    }
                                }
                                return Err(Error::Deadline);
                            }
                            exec.authorize(&call)?;
                            super::bench::dispatch(ops, state, store, exec, &call)
                        })
                    });
                    if let Some(entry) = journal.as_mut() {
                        if builtin_batch_cancelled {
                            entry.batch_cancel_triggered = true;
                        }
                        if builtin_parent_batch_cancelled {
                            entry.parent_batch_cancel_triggered = true;
                        }
                    }
                    (value?, None)
                } else {
                    let value = store.with(|store| {
                        let (value, evidence) = exec.with_admission(store, |store, _, _| {
                            if call.cancellation.load(Ordering::Acquire) {
                                if has_batch_cancel
                                    && !exec.host.cancellation().load(Ordering::Acquire)
                                {
                                    if is_parent_batch_cancelled() {
                                        builtin_parent_batch_cancelled = true;
                                    } else {
                                        builtin_batch_cancelled = true;
                                    }
                                }
                                return Err(Error::Deadline);
                            }
                            exec.authorize(&call)?;
                            super::review::dispatch(ops, state, store, exec, &call)
                        })?;
                        if let Some(gate) = evidence {
                            // This checkpoint is the kernel's journal of the read, for later
                            // publication admission. The operation only reads admitted evidence.
                            crate::publication::GateEvidence::review_frame(call.frame)
                                .and_then(|frame| gate.record(store, &exec.run.run_id, &frame))
                                .map_err(|error| match error {
                                    crate::publication::Error::Store(error) => Error::Store(error),
                                    _ => Error::Invalid("publication evidence checkpoint"),
                                })?;
                        }
                        Ok::<_, Error>(value)
                    });
                    if let Some(entry) = journal.as_mut() {
                        if builtin_batch_cancelled {
                            entry.batch_cancel_triggered = true;
                        }
                        if builtin_parent_batch_cancelled {
                            entry.parent_batch_cancel_triggered = true;
                        }
                    }
                    (value?, None)
                }
            }
        };
        let union_triage =
            operation == super::bench::TRIAGE_UNTRUSTED && contains_union(call.result_type);
        let validation = match operation {
            super::bench::RUN_SUITE => super::bench::verify_run_suite(exec, &call, &mut value),
            super::bench::RUN_PATCH => {
                super::bench::verify_run_patch(step, exec, &call, &mut value)
            }
            super::bench::TRIAGE_UNTRUSTED if !union_triage => {
                super::bench::verify_triage_output(step, &call, &value, endorsement.is_some())
            }
            _ => Ok(()),
        };
        let outcome = validation.and_then(|()| {
            let bytes = canonical(&value)?;
            let transition = result(step, &call, value)?;
            if union_triage && let Control::Bind(value) = &transition {
                super::bench::verify_triage_output(step, &call, value, endorsement.is_some())?;
            }
            Ok((bytes, transition))
        });
        match outcome {
            Ok((bytes, transition)) => {
                drop(pool_lease);
                store.with(|store| store.complete_operation(&effect, bytes, usage))?;
                Ok(transition)
            }
            Err(err) => {
                store.with(|store| {
                    if let Some(usage) = usage {
                        store.record_provider_failure(&effect.key, usage)
                    } else {
                        store.note_unknown(&effect.key)
                    }
                })?;
                if adapter.is_some() {
                    let recorded = store.with(|store| store.effect(&effect.key))?;
                    if let Some((_, EffectState::Completed(bytes))) = recorded {
                        return result(step, &call, serde_json::from_slice(&bytes)?);
                    }
                    if !launch
                        || in_teardown && matches!(recorded, Some((_, EffectState::Ambiguous)))
                    {
                        if call.pin.kind == DispatchKind::RemoteMutation
                            && let Some(entry) = journal.as_mut()
                        {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(err),
                        });
                    }
                }
                Err(err)
            }
        }
    }
}

pub(super) fn observed_failure_usage(error: &Error) -> Option<crate::storage::Allowance> {
    match error {
        Error::ObservedProviderUsage { usage, .. } => Some(*usage),
        Error::Pool(crate::pool::PoolError::RemoteUsageFailure { usage, .. }) => {
            Some((*usage).into())
        }
        _ => None,
    }
}

// Resolve only a completed, visible native verification step for this digest.
fn publication_gate(ops: &[Step<'_>], state: &State, call: &Call<'_>) -> Result<Option<FrameKey>> {
    if call.operation != crate::publication::OPEN {
        return Ok(None);
    }
    let mut sources = ops.iter().filter(|step| {
        step.opcode == "call"
            && step.operands["operation"] == "@af/review@1.verify_goal@1"
            && state.values.get(step.path).is_some_and(|value| {
                value["accepted"] == true
                    && value["evidence_digest"] == call.arguments["evidence_digest"]
            })
    });
    let source = sources
        .next()
        .ok_or(Error::Invalid("missing publication verification step"))?;
    if sources.next().is_some() {
        return Err(Error::Invalid("ambiguous publication verification step"));
    }
    let frame = crate::publication::GateEvidence::review_frame(&state.frame(source.path)?)
        .map_err(|_| Error::Invalid("publication verification frame"))?;
    Ok(Some(frame))
}

pub(super) fn operation_key(
    exec: &Execution<'_>,
    frame: &FrameKey,
    operation: &str,
    pin: &super::execution::OperationPin,
) -> Result<EffectKey> {
    Ok(EffectKey {
        authority_instance_id: pin.authority_instance_id.clone(),
        effect_id: operation_effect_id(&exec.run.pin_digest, &exec.run.run_id, frame, operation)?,
    })
}

pub(crate) fn operation_effect_id(
    pin_digest: &str,
    run_id: &str,
    frame: &FrameKey,
    operation: &str,
) -> Result<String> {
    Ok(hash(&canonical(&json!([
        "afl/effect@1",
        pin_digest,
        run_id,
        frame.as_str(),
        operation
    ]))?))
}

pub(super) fn inline_approval<'a>(ops: &[Step<'a>], step: Step<'_>) -> Option<Step<'a>> {
    ops.iter()
        .copied()
        .find(|op| op.opcode == "decide" && op.path.strip_suffix("/approval") == Some(step.path))
}

fn make_call<'a>(
    policy: &'a ExecutionPolicy,
    cancellation: &'a AtomicBool,
    step: Step<'a>,
    state: &State,
    frame: &'a FrameKey,
    arguments: &'a Value,
) -> Result<Call<'a>> {
    let operation = string(&step.operands["operation"])?;
    let (pin, kind, provider) = if step.operands["harness"] == "afl-harness@1" {
        let provider = string(&arguments["provider"])?;
        (
            policy.providers.get(provider),
            DispatchKind::Provider,
            Some(provider),
        )
    } else {
        let kind = if afl_ir::is_remote_mutation(operation) {
            DispatchKind::RemoteMutation
        } else {
            DispatchKind::Local
        };
        (policy.operations.get(operation), kind, None)
    };
    let pin = pin.ok_or_else(|| Error::AdapterUnavailable(operation.into()))?;
    if (pin.kind != kind
        && !(kind == DispatchKind::Local
            && pin.kind == DispatchKind::ReadOnlyObservation
            && afl_ir::is_monitor_watch(operation)))
        || pin.authority_instance_id.is_empty()
        || !af_contracts::is_digest(&pin.adapter_digest)
        // The host admits the route's monetary ceiling. A subscription route
        // reserves tokens without allocating any metered provider spend.
        || kind == DispatchKind::Provider && pin.ceiling.tokens == 0
    {
        return Err(Error::Invalid("pinned operation declaration"));
    }
    let timeout = step.operands["timing"]["timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .ok_or(Error::Invalid("call timeout"))?;
    let read_only = step.operands["read_only"].as_bool().unwrap_or(false);
    let memory_bindings = resolve_agent_memories(step.operands.get("memory"), state, read_only)?;
    Ok(Call {
        frame,
        operation,
        arguments,
        provider,
        pin,
        timeout: Duration::from_millis(timeout),
        cancellation,
        tools: step.operands["tools"].as_array().map_or(&[], Vec::as_slice),
        memory_bindings,
        memory_snapshots: Vec::new(),
        read_only,
        workspace_access: step
            .operands
            .get("workspace_access")
            .and_then(Value::as_str),
        result_type: &step.operands["result_type"],
        placement: step.operands["placement"].as_str(),
        pool_target: None,
        local_launch_lock: None,
    })
}

fn resolve_agent_memories(
    raw: Option<&Value>,
    state: &State,
    call_read_only: bool,
) -> Result<Vec<AgentMemoryBinding>> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let mut bindings = Vec::new();
    for entry in array(raw)? {
        let path = string(&entry["path"])?;
        let state_binding = state
            .values
            .get(path)
            .ok_or_else(|| Error::Reference(path.into()))?;
        let name = string(&state_binding["name"])?;
        let scope_key = string(&state_binding["scope_key"])?;
        MemoryScopeKey::parse(scope_key)?;
        if entry["name"].as_str() != Some(name) {
            return Err(Error::Invalid("agent memory binding name"));
        }
        let kind = string(&entry["kind"])?;
        if !matches!(kind, "key_value" | "event_log") {
            return Err(Error::Invalid("agent memory binding kind"));
        }
        let min_trust = string(&entry["min_trust"])?;
        let read_only = entry["read_only"]
            .as_bool()
            .ok_or(Error::Invalid("agent memory binding mode"))?;
        if call_read_only && !read_only {
            return Err(Error::Invalid(
                "read-only agent cannot hold writable memory binding",
            ));
        }
        bindings.push(AgentMemoryBinding {
            name: name.into(),
            scope_key: scope_key.into(),
            kind: kind.into(),
            min_trust: min_trust.into(),
            read_only,
        });
    }
    Ok(bindings)
}

fn recorded_memory_snapshots(
    effect: &EffectRequest,
    bindings: &[AgentMemoryBinding],
) -> Result<Vec<AgentMemorySnapshot>> {
    let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
    let raw = bound
        .get("memory_snapshots")
        .ok_or(Error::Invalid(RECORDED_SHAPE))?;
    let snapshots: Vec<AgentMemorySnapshot> =
        serde_json::from_value(raw.clone()).map_err(|_| Error::Invalid(RECORDED_SHAPE))?;
    if snapshots.len() != bindings.len() {
        return Err(Error::Invalid("reserved memory snapshot count mismatch"));
    }
    for (snapshot, binding) in snapshots.iter().zip(bindings.iter()) {
        if !binding.read_only
            || !snapshot.read_only
            || snapshot.name != binding.name
            || snapshot.scope_key != binding.scope_key
            || snapshot.kind != binding.kind
            || snapshot.min_trust != binding.min_trust
        {
            return Err(Error::Invalid("reserved memory snapshot binding mismatch"));
        }
        let expected_digest = memory_snapshot_digest(
            &snapshot.name,
            &snapshot.scope_key,
            &snapshot.kind,
            &snapshot.min_trust,
            snapshot.read_only,
            &snapshot.entries,
        )?;
        if snapshot.digest != expected_digest {
            return Err(Error::Invalid("reserved memory snapshot digest mismatch"));
        }
    }
    Ok(snapshots)
}

fn recorded_git_subject(effect: &EffectRequest) -> Result<approval::GitSubject> {
    let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)?;
    let git = &bound["git"];
    Ok(approval::GitSubject {
        repository: recorded_text(&git["repository"])?.into(),
        base: recorded_text(&git["base"])?.into(),
        head: recorded_text(&git["head"])?.into(),
        cumulative_diff_digest: recorded_text(&git["cumulative_diff_digest"]["$digest"])?.into(),
        changed_paths: serde_json::from_value(git["changed_paths"].clone())?,
    })
}

fn consumer(
    call: &Call<'_>,
    fields: &Value,
    git_subject: impl FnOnce() -> Result<approval::GitSubject>,
) -> Result<Consumer> {
    let fields = fields
        .as_object()
        .ok_or(Error::Invalid("compiled argument types"))?;
    let mut args: std::collections::BTreeMap<String, Bindable> = fields
        .iter()
        .map(|(name, field)| {
            let ty = field.get("ty").unwrap_or(&field["type"]);
            let value = &call.arguments[name];
            let bound = if ty["kind"] == "context" && call.provider.is_some() && name == "context" {
                let max = value["max_tokens"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or(Error::Invalid("provider context ceiling"))?;
                let policy = value["on_overflow"].as_str();
                if max > call.pin.ceiling.tokens
                    || !matches!(policy, Some("fail" | "truncate_tail"))
                {
                    return Err(Error::Store(crate::storage::Error::Budget));
                }
                if policy == Some("truncate_tail")
                    && context_include_tokens(&value["include"])? > max
                {
                    return Err(Error::Store(crate::storage::Error::Budget));
                }
                Bindable::Digest(hash(&canonical(value)?))
            } else {
                bindable(ty, value)?
            };
            Ok((name.clone(), bound))
        })
        .collect::<Result<_>>()?;
    if (call.operation == super::bench::RUN_PATCH || call.operation == super::bench::EVALUATE_DELTA)
        && let Some(root) = call
            .arguments
            .get("_root_suite_frame")
            .and_then(Value::as_str)
    {
        args.insert("_root_suite_frame".into(), Bindable::Text(root.to_owned()));
    }
    let git = if approval::GIT_OPS.contains(&call.operation) {
        let subject = git_subject()?;
        if call.arguments["base_sha"].as_str() != Some(&subject.base)
            || call.arguments["head_sha"].as_str() != Some(&subject.head)
            || call.arguments["diff_digest"].as_str() != Some(&subject.cumulative_diff_digest)
            || call
                .arguments
                .get("changed_paths")
                .is_some_and(|paths| paths != &json!(subject.changed_paths))
        {
            return Err(Error::Invalid(
                "live Git subject differs from compiled arguments",
            ));
        }
        Some(subject)
    } else {
        None
    };
    Ok(Consumer {
        frame: call.frame.clone(),
        op_id: call.operation.into(),
        args,
        git,
        memory_snapshots: call.memory_snapshots.clone(),
    })
}

fn note_batch_cancel_if_active(
    exec: &Execution<'_>,
    store: &SharedStore<'_>,
    call_cancellation: &AtomicBool,
    journal: &mut Option<Journal<'_, '_, '_>>,
) {
    if !call_cancellation.load(Ordering::Acquire)
        || exec.host.cancellation().load(Ordering::Acquire)
    {
        return;
    }
    let Some(entry) = journal.as_mut() else {
        return;
    };
    if entry.batch_cancel.is_none() {
        return;
    }
    if !matches!(store.with(|store| exec.time(store)), Err(Error::Deadline)) {
        if entry.parent_batch_cancelled() {
            entry.parent_batch_cancel_triggered = true;
        } else {
            entry.batch_cancel_triggered = true;
        }
    }
}

fn check_call_cancellation(
    exec: &Execution<'_>,
    store: &SharedStore<'_>,
    call_cancellation: &AtomicBool,
    journal: &mut Option<Journal<'_, '_, '_>>,
) -> Result<()> {
    if !call_cancellation.load(Ordering::Acquire) {
        return Ok(());
    }
    note_batch_cancel_if_active(exec, store, call_cancellation, journal);
    Err(Error::Deadline)
}

pub(super) fn frame_is_under_barrier(frame: &FrameKey, barrier_frame: &FrameKey) -> bool {
    let f = frame.as_str();
    let b = barrier_frame.as_str();
    f.strip_prefix(b)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('@'))
}

/// Scans the durable `Store` for every unresolved `RemoteMutation` launch whose
/// frame lives anywhere under `barrier_frame` (covering nested `for_each`,
/// `parallel`, `for`, `revise`, `branch`, `match`, `subflow`, `monitor`, and
/// hook bodies at arbitrary nesting depth, even when dynamic expressions cannot
/// be evaluated statically during preflight).
///
/// Validates each unresolved launch's live adapter and pinned declaration outside
/// the `Store` lock so adapter loss, pin drift, or Store lookup failures fail
/// closed immediately with `Error::UncertainDispatch` (zero dispatches, zero
/// error hooks, zero teardown). Returns the deterministically sorted list of
/// healthy unresolved launch requests under `barrier_frame` (empty only when
/// every pending remote mutation under `barrier_frame` is affirmatively proven
/// unlaunched).
pub(super) fn preflight_unresolved_remote_launches_under_barrier(
    journal: &Journal<'_, '_, '_>,
    barrier_frame: &FrameKey,
) -> Result<Vec<EffectRequest>> {
    let Some(exec) = journal.execution else {
        return Ok(Vec::new());
    };
    let mut authorities: std::collections::BTreeSet<&str> = exec
        .pin
        .operations
        .iter()
        .filter(|(op, pin)| {
            afl_ir::is_remote_mutation(op) || pin.kind == DispatchKind::RemoteMutation
        })
        .map(|(_, pin)| pin.authority_instance_id.as_str())
        .collect();
    // Publication mutations (`@af/git@1.open_pr@1`, `@af/git@1.merge@1`) store
    // their durable effects under `authority_instance_id == run_id`.
    if exec.pin.operations.contains_key(publication::OPEN)
        || exec.pin.operations.contains_key(publication::MERGE)
    {
        authorities.insert(journal.run_id);
    }
    if authorities.is_empty() {
        return Ok(Vec::new());
    }
    let mut unresolved: Vec<EffectRequest> = journal.store.with(|store| {
        let mut found = Vec::new();
        for authority in authorities {
            let requests = store
                .effect_requests(journal.run_id, authority, true)
                .map_err(|err| Error::UncertainDispatch {
                    frame: barrier_frame.as_str().into(),
                    source: Box::new(err.into()),
                })?;
            for req in requests {
                let is_remote = afl_ir::is_remote_mutation(&req.consumer.op_id)
                    || exec
                        .pin
                        .operations
                        .get(&req.consumer.op_id)
                        .is_some_and(|pin| pin.kind == DispatchKind::RemoteMutation);
                if !is_remote || !frame_is_under_barrier(&req.frame, barrier_frame) {
                    continue;
                }
                let Some((_, state)) =
                    store
                        .effect(&req.key)
                        .map_err(|err| Error::UncertainDispatch {
                            frame: req.frame.as_str().into(),
                            source: Box::new(err.into()),
                        })?
                else {
                    continue;
                };
                if matches!(state, EffectState::Completed(_) | EffectState::Absent) {
                    continue;
                }
                if publication::owns_effect(&exec.run.pin_digest, &req) {
                    found.push(req);
                    continue;
                }
                if let Some(wait) =
                    store
                        .suspend_wait(&req.key)
                        .map_err(|err| Error::UncertainDispatch {
                            frame: req.frame.as_str().into(),
                            source: Box::new(err.into()),
                        })?
                    && wait.phase == crate::storage::SuspendWaitPhase::TimedOut
                    && wait.reconcile_active_bound_ms == 0
                {
                    continue;
                }
                let launched =
                    store
                        .launch_recorded(&req.key)
                        .map_err(|err| Error::UncertainDispatch {
                            frame: req.frame.as_str().into(),
                            source: Box::new(err.into()),
                        })?;
                if launched || matches!(state, EffectState::Ambiguous) {
                    found.push(req);
                }
            }
        }
        Ok::<_, Error>(found)
    })?;
    if unresolved.is_empty() {
        return Ok(Vec::new());
    }
    unresolved.sort_by(|a, b| {
        a.frame
            .as_str()
            .cmp(b.frame.as_str())
            .then_with(|| {
                a.key
                    .authority_instance_id
                    .cmp(&b.key.authority_instance_id)
            })
            .then_with(|| a.key.effect_id.cmp(&b.key.effect_id))
    });
    let call_cancellation = journal
        .call_cancellation()
        .unwrap_or_else(|| exec.host.cancellation());
    let empty_args = json!({});
    for req in &unresolved {
        let operation = req.consumer.op_id.as_str();
        let pin = exec
            .pin
            .operations
            .get(operation)
            .ok_or_else(|| Error::UncertainDispatch {
                frame: req.frame.as_str().into(),
                source: Box::new(Error::AdapterUnavailable(operation.into())),
            })?;
        let call = Call {
            frame: &req.frame,
            operation,
            arguments: &empty_args,
            provider: None,
            pin,
            timeout: Duration::from_millis(1),
            cancellation: call_cancellation,
            tools: &[],
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            read_only: false,
            workspace_access: None,
            result_type: &Value::Null,
            placement: None,
            pool_target: None,
            local_launch_lock: None,
        };
        if publication::owns_effect(&exec.run.pin_digest, req) {
            if exec.host.publication(&call).is_none() {
                return Err(Error::UncertainDispatch {
                    frame: req.frame.as_str().into(),
                    source: Box::new(Error::AdapterUnavailable(operation.into())),
                });
            }
            continue;
        }
        if exec.host.publication(&call).is_some() {
            continue;
        }
        let (_, declaration) =
            exec.host
                .adapter(&call)
                .map_err(|err| Error::UncertainDispatch {
                    frame: req.frame.as_str().into(),
                    source: Box::new(err),
                })?;
        if declaration != call.pin {
            return Err(Error::UncertainDispatch {
                frame: req.frame.as_str().into(),
                source: Box::new(Error::Invalid(
                    "live adapter differs from pinned declaration",
                )),
            });
        }
    }
    Ok(unresolved)
}

pub(super) enum Phase1LaunchOutcome {
    Settled,
    TimedOutAmbiguous { frame: FrameKey, step_name: String },
}

/// Reconciles a single persisted unresolved `RemoteMutation` effect strictly
/// against its recorded launch, without claiming any new launch, executing any
/// subsequent steps in its lane, or invoking any hooks.
///
/// The `Store` mutex is never held across external adapter reconciliation or
/// authorization calls so multiple unresolved launches in Phase 1 reconcile
/// concurrently up to `max_concurrency`.
pub(super) fn reconcile_unresolved_remote_launch(
    ops: &[Step<'_>],
    effect: &EffectRequest,
    store: &SharedStore<'_>,
    exec: &Execution<'_>,
    call_cancellation: &AtomicBool,
) -> Result<Phase1LaunchOutcome> {
    let wrap_uncertain = |err: Error| -> Error {
        if matches!(
            err,
            Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
        ) {
            return err;
        }
        Error::UncertainDispatch {
            frame: effect.frame.as_str().into(),
            source: Box::new(err),
        }
    };

    if let Some((_, EffectState::Completed(_))) = store
        .with(|store| store.effect(&effect.key))
        .map_err(|err| wrap_uncertain(err.into()))?
    {
        return Ok(Phase1LaunchOutcome::Settled);
    }

    let ir_path = super::ir_path_from_frame_key(effect.frame.as_str());
    let step = ops
        .iter()
        .copied()
        .find(|op| {
            op.path == ir_path
                && op.opcode == "call"
                && op.operands["operation"] == effect.consumer.op_id
        })
        .ok_or_else(|| wrap_uncertain(Error::Invalid("effect frame does not match call")))?;

    let bound: Value = serde_json::from_slice(&effect.consumer.args_jcs)
        .map_err(|err| wrap_uncertain(err.into()))?;
    let arguments = recorded_arguments(&bound["business_args"]).map_err(wrap_uncertain)?;
    let mut call = make_call(
        exec.pin,
        call_cancellation,
        step,
        &State::default(),
        &effect.frame,
        &arguments,
    )
    .map_err(wrap_uncertain)?;

    let operation = effect.consumer.op_id.as_str();
    if publication::owns_effect(&exec.run.pin_digest, effect)
        || exec.host.publication(&call).is_some()
    {
        if !publication::owns_effect(&exec.run.pin_digest, effect) {
            return Err(wrap_uncertain(Error::Invalid("reserved effect binding")));
        }
        let sink = exec
            .host
            .publication(&call)
            .ok_or_else(|| wrap_uncertain(Error::AdapterUnavailable(call.operation.into())))?;
        if call.cancellation.load(Ordering::Acquire) {
            return Err(wrap_uncertain(Error::Deadline));
        }
        exec.authorize(&call).map_err(wrap_uncertain)?;
        let (remaining, lookup) = store
            .with(|store| {
                exec.with_admission(store, |store, _, remaining| {
                    if call.cancellation.load(Ordering::Acquire) {
                        return Err(Error::Deadline);
                    }
                    let lookup = publication::lookup_dispatch(store, &exec.run, effect)
                        .map_err(publication_error)?;
                    Ok((remaining, lookup))
                })
            })
            .map_err(wrap_uncertain)?;
        call.timeout = reconciliation_timeout(step.operands, call.timeout).min(remaining);
        if call.cancellation.load(Ordering::Acquire) {
            return Err(wrap_uncertain(Error::Deadline));
        }
        let observed = sink.lookup(&call, &lookup);
        let receipt = match observed {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                store
                    .with(|store| store.record_reconciliation(effect, &EffectState::Ambiguous))
                    .map_err(|err| wrap_uncertain(err.into()))?;
                return Err(Error::UnknownOutcome(effect.frame.as_str().into()));
            }
            Err(err) => return Err(wrap_uncertain(err)),
        };
        let bytes = canonical(&receipt).map_err(|err| wrap_uncertain(err.into()))?;
        let value = store
            .with(|store| {
                publication::completed_replay(
                    store,
                    &exec.run.pin_digest,
                    &exec.run.workflow,
                    effect,
                    &bytes,
                )
                .map_err(publication_error)
            })
            .map_err(wrap_uncertain)?;
        result(step, &call, value).map_err(wrap_uncertain)?;
        store
            .with(|store| store.record_reconciliation(effect, &EffectState::Completed(bytes)))
            .map_err(|err| wrap_uncertain(err.into()))?;
        return Ok(Phase1LaunchOutcome::Settled);
    }

    let key = operation_key(exec, &effect.frame, operation, call.pin).map_err(wrap_uncertain)?;
    if key != effect.key || key.effect_id != effect.idempotency_key {
        return Err(wrap_uncertain(Error::Invalid("reserved effect binding")));
    }

    let (adapter, declaration) = exec.host.adapter(&call).map_err(wrap_uncertain)?;
    if declaration != call.pin {
        return Err(wrap_uncertain(Error::Invalid(
            "live adapter differs from pinned declaration",
        )));
    }
    if call.cancellation.load(Ordering::Acquire) {
        return Err(wrap_uncertain(Error::Deadline));
    }
    exec.authorize(&call).map_err(wrap_uncertain)?;

    if step.operands["timing"]["execution_mode"] == "suspend_wait" {
        return match super::grant::reconcile_launched_suspend_wait(
            step, &mut call, effect, adapter, store, exec,
        ) {
            Ok(super::grant::SuspendWaitRecovery::Completed(_)) => Ok(Phase1LaunchOutcome::Settled),
            Ok(super::grant::SuspendWaitRecovery::Suspended(key)) => {
                Err(Error::Suspended(Box::new(key)))
            }
            Ok(super::grant::SuspendWaitRecovery::TimedOut(record)) => {
                if record.reconcile_active_bound_ms > 0 {
                    let step_name = step.path.rsplit('/').next().unwrap_or(step.path).to_owned();
                    Ok(Phase1LaunchOutcome::TimedOutAmbiguous {
                        frame: effect.frame.clone(),
                        step_name,
                    })
                } else {
                    Ok(Phase1LaunchOutcome::Settled)
                }
            }
            Err(err) => Err(wrap_uncertain(err)),
        };
    }

    let remaining = store
        .with(|store| {
            exec.with_admission(store, |_, _, remaining| {
                if call.cancellation.load(Ordering::Acquire) {
                    return Err(Error::Deadline);
                }
                Ok(remaining)
            })
        })
        .map_err(wrap_uncertain)?;
    call.timeout = reconciliation_timeout(step.operands, call.timeout).min(remaining);
    if call.cancellation.load(Ordering::Acquire) {
        return Err(wrap_uncertain(Error::Deadline));
    }

    let (value, usage) = match adapter.reconcile_with_usage(&call, effect) {
        Ok((Observation::Completed(value), usage)) => (value, usage),
        Ok((Observation::Unknown | Observation::ReadFailed, _)) => {
            let completed = store
                .with(|store| {
                    store.note_unknown(&effect.key)?;
                    if let Some((_, EffectState::Completed(bytes))) = store.effect(&effect.key)? {
                        return Ok::<_, Error>(Some(bytes));
                    }
                    Ok(None)
                })
                .map_err(wrap_uncertain)?;
            if completed.is_some() {
                return Ok(Phase1LaunchOutcome::Settled);
            }
            return Err(Error::UnknownOutcome(effect.frame.as_str().into()));
        }
        Err(source) => {
            store
                .with(|store| {
                    if let Some(usage) = observed_failure_usage(&source) {
                        store.record_provider_failure(&effect.key, usage)
                    } else {
                        store.note_unknown(&effect.key)
                    }
                })
                .map_err(|err| wrap_uncertain(err.into()))?;
            if source.stops_teardown()
                && !matches!(
                    source,
                    Error::NotDispatched(_)
                        | Error::Approval(
                            approval::Error::PendingExpired | approval::Error::PendingExpiry(..)
                        )
                )
            {
                return Err(source);
            }
            return Err(Error::UncertainDispatch {
                frame: effect.frame.as_str().into(),
                source: Box::new(source),
            });
        }
    };

    let outcome = (|| {
        let bytes = canonical(&value)?;
        let _ = result(step, &call, value)?;
        Ok::<_, Error>(bytes)
    })();
    match outcome {
        Ok(bytes) => {
            store
                .with(|store| store.complete_operation(effect, bytes, usage))
                .map_err(|err| wrap_uncertain(err.into()))?;
            Ok(Phase1LaunchOutcome::Settled)
        }
        Err(err) => {
            store
                .with(|store| {
                    if let Some(usage) = usage {
                        store.record_provider_failure(&effect.key, usage)
                    } else {
                        store.note_unknown(&effect.key)
                    }
                })
                .map_err(|store_err| wrap_uncertain(store_err.into()))?;
            let recorded = store
                .with(|store| store.effect(&effect.key))
                .map_err(|store_err| wrap_uncertain(store_err.into()))?;
            if let Some((_, EffectState::Completed(_))) = recorded {
                return Ok(Phase1LaunchOutcome::Settled);
            }
            Err(Error::UncertainDispatch {
                frame: effect.frame.as_str().into(),
                source: Box::new(err),
            })
        }
    }
}

/// Returns `Ok(true)` if this `RemoteMutation` has a recorded launch whose
/// outcome is still unresolved (neither `Completed` nor `Absent`), `Ok(false)`
/// only when the Store affirmatively proves no unresolved launch exists, or
/// `Err(err)` when key derivation or launch-record lookup fails.
fn remote_mutation_unresolved_launch(
    exec: &Execution<'_>,
    store: &SharedStore<'_>,
    frame: &FrameKey,
    operation: &str,
    pin: &super::execution::OperationPin,
) -> Result<bool> {
    if matches!(operation, publication::OPEN | publication::MERGE) {
        let (pub_key, _) = publication::effect_key(&exec.run.pin_digest, &exec.run.run_id, frame);
        let pub_unresolved = store.with(|store| {
            let Some((req, state)) = store.effect(&pub_key)? else {
                return Ok::<_, Error>(false);
            };
            Ok(publication::owns_effect(&exec.run.pin_digest, &req)
                && !matches!(state, EffectState::Completed(_) | EffectState::Absent))
        })?;
        if pub_unresolved {
            return Ok(true);
        }
    }
    let key = operation_key(exec, frame, operation, pin)?;
    store.with(|store| {
        let Some((_, state)) = store.effect(&key)? else {
            return Ok(false);
        };
        if matches!(state, EffectState::Completed(_) | EffectState::Absent) {
            return Ok(false);
        }
        if let Some(wait) = store.suspend_wait(&key)?
            && wait.phase == crate::storage::SuspendWaitPhase::TimedOut
            && wait.reconcile_active_bound_ms == 0
        {
            return Ok(false);
        }
        let launched = store.launch_recorded(&key)?;
        Ok(launched || matches!(state, EffectState::Ambiguous))
    })
}

fn check_call_cancellation_for_call(
    exec: &Execution<'_>,
    store: &SharedStore<'_>,
    call: &Call<'_>,
    journal: &mut Option<Journal<'_, '_, '_>>,
) -> Result<()> {
    if !call.cancellation.load(Ordering::Acquire) {
        return Ok(());
    }
    if call.pin.kind == DispatchKind::RemoteMutation {
        match remote_mutation_unresolved_launch(exec, store, call.frame, call.operation, call.pin) {
            Ok(false) => {}
            Ok(true) => {
                if let Some(entry) = journal.as_mut() {
                    entry.uncertain_remote_mutation = true;
                }
                return Err(Error::UncertainDispatch {
                    frame: call.frame.as_str().into(),
                    source: Box::new(Error::Deadline),
                });
            }
            Err(err) => {
                if let Some(entry) = journal.as_mut() {
                    entry.uncertain_remote_mutation = true;
                }
                return Err(Error::UncertainDispatch {
                    frame: call.frame.as_str().into(),
                    source: Box::new(err),
                });
            }
        }
    }
    note_batch_cancel_if_active(exec, store, call.cancellation, journal);
    Err(Error::Deadline)
}

pub(super) fn replay_result(step: Step<'_>, bytes: &[u8]) -> Result<Control> {
    let value: Value = serde_json::from_slice(bytes)?;
    if canonical(&value)? != bytes {
        return Err(Error::Invalid("completed effect result encoding"));
    }
    bind_result(step, value)
}

pub(super) fn result(step: Step<'_>, call: &Call<'_>, value: Value) -> Result<Control> {
    if call.operation == afl_ir::INSPECT_CANDIDATE
        && !afl_ir::candidate_observation_matches(call.arguments, &value)
    {
        return Err(Error::Invalid(
            "missing or mismatched Git candidate contributor evidence",
        ));
    }
    bind_result(step, value)
}

pub(super) fn bind_result(step: Step<'_>, value: Value) -> Result<Control> {
    let ty = &step.operands["result_type"];
    let value = if contains_union(ty) {
        afl_ir::runtime::normalize(value, ty, &Value::Null).map_err(Error::Invalid)?
    } else {
        value
    };
    bindable(ty, &value)?.signing_bytes()?;
    Ok(Control::Bind(value))
}

fn context_item_tokens(item: &Value) -> Result<u64> {
    Ok(canonical(item)?.len().div_ceil(4) as u64)
}

fn context_include_tokens(include: &Value) -> Result<u64> {
    let mut total = 0u64;
    for item in array(include)? {
        total = total.saturating_add(context_item_tokens(item)?);
    }
    Ok(total)
}

fn truncate_string_tail(text: &str, max_tokens: u64) -> Result<Option<String>> {
    if max_tokens == 0 || text.is_empty() {
        return Ok(None);
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(idx, _)| idx)
        .chain(std::iter::once(text.len()))
        .collect();
    let mut lo = 0usize;
    let mut hi = boundaries.len() - 1;
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = &text[..boundaries[mid]];
        if context_item_tokens(&Value::String(candidate.to_owned()))? <= max_tokens {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    let prefix = &text[..boundaries[best]];
    if prefix.is_empty() {
        Ok(None)
    } else {
        Ok(Some(prefix.to_owned()))
    }
}

fn truncate_include_tail(items: Vec<Value>, max_tokens: u64) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut used = 0u64;
    for item in items {
        let cost = context_item_tokens(&item)?;
        if used.saturating_add(cost) <= max_tokens {
            out.push(item);
            used = used.saturating_add(cost);
            continue;
        }
        let remaining = max_tokens.saturating_sub(used);
        if remaining > 0
            && let Value::String(text) = &item
            && let Some(truncated) = truncate_string_tail(text, remaining)?
        {
            out.push(Value::String(truncated));
        }
        break;
    }
    Ok(out)
}

pub(super) fn bindable(ty: &Value, value: &Value) -> Result<Bindable> {
    bindable_value(ty, value, false)
}

fn bindable_value(ty: &Value, value: &Value, in_union: bool) -> Result<Bindable> {
    let spec = &ty["value"];
    let invalid = Error::Invalid("typed operation value");
    let number = || {
        value
            .as_i64()
            .ok_or(Error::Invalid("typed operation integer"))
    };
    let text = || string(value).map(str::to_owned);
    Ok(match string(&ty["kind"])? {
        "group" => Bindable::List(
            array(value)?
                .iter()
                .map(|principal| Ok(Bindable::Principal(string(principal)?.into())))
                .collect::<Result<_>>()?,
        ),
        "scalar" => match string(spec)? {
            "Bool" => Bindable::Bool(value.as_bool().ok_or(invalid)?),
            "Int" => Bindable::Int(number()?),
            "Size" => Bindable::Int(value.as_i64().filter(|size| *size >= 0).ok_or(invalid)?),
            "Bytes" => {
                Bindable::Bytes(afl_ir::runtime::decode_bytes(string(value)?).map_err(|_| invalid)?)
            }
            "Duration" => Bindable::Duration(number()?),
            "Timestamp" => Bindable::Timestamp(number()?),
            "Principal" => Bindable::Principal(text()?),
            "Identifier" | "Provider" => Bindable::Identifier(text()?),
            "Digest" => Bindable::Digest(text()?),
            "@af/git@1.Sha" => {
                let sha = text()?;
                let Some(canonical) = afl_ir::canonical_git_sha(&sha) else {
                    return Err(invalid);
                };
                if in_union {
                    Bindable::Digest(canonical)
                } else {
                    Bindable::Text(sha)
                }
            }
            "ArtifactRef" | "@af/git@1.RepoTree" | "@std/fs@1.DirRef" => {
                Bindable::ArtifactRef(text()?)
            }
            "Uri" | "@std/types@1.Url" => Bindable::Uri(text()?),
            "Text" => Bindable::Text(text()?),
            domain @ ("@af/git@1.RepoSlug"
            | "@af/git@1.Branch"
            | "@std/types@1.Email"
            | "@std/types@1.Slug"
            | "@std/types@1.DateIso") => {
                let value = string(value)?;
                if !afl_ir::valid_refined_string(domain, value) {
                    return Err(invalid);
                }
                Bindable::Text(value.into())
            }
            _ => return Err(invalid),
        },
        "union" => {
            let (arm, inner) =
                afl_ir::runtime::tagged_member(value, array(spec)?).ok_or(invalid)?;
            bindable_value(arm, inner, true)?
        }
        "list" => Bindable::List(
            array(value)?
                .iter()
                .map(|item| bindable_value(spec, item, in_union))
                .collect::<Result<_>>()?,
        ),
        "optional" if value.is_null() => Bindable::Optional(None),
        "optional" => Bindable::Optional(Some(Box::new(bindable_value(
            spec,
            &value["some"],
            in_union,
        )?))),
        "tuple" => {
            let types = array(spec)?;
            let values = array(value)?;
            if types.len() != values.len() {
                return Err(invalid);
            }
            Bindable::List(
                types
                    .iter()
                    .zip(values)
                    .map(|(ty, item)| bindable_value(ty, item, in_union))
                    .collect::<Result<_>>()?,
            )
        }
        kind @ ("record" | "schema") => {
            let fields = if kind == "schema" { &spec[1] } else { spec };
            let fields = fields
                .as_object()
                .ok_or(Error::Invalid("compiled record"))?;
            if !value.as_object().is_some_and(|obj| {
                obj.len() == fields.len() && fields.keys().all(|key| obj.contains_key(key))
            }) {
                return Err(invalid);
            }
            Bindable::Record(
                fields
                    .iter()
                    .map(|(name, ty)| {
                        Ok((name.clone(), bindable_value(ty, &value[name], in_union)?))
                    })
                    .collect::<Result<_>>()?,
            )
        }
        _ => return Err(invalid),
    })
}

fn publication_deadline(
    exec: &Execution<'_>,
    timing: &mut PublicationTiming<'_>,
    timeout: Duration,
) -> Result<Instant> {
    let start = Instant::now();
    let sample = timing.sample().map_err(publication_error)?;
    let remaining = exec.remaining_wall(sample.now_ms)?;
    let deadline = start
        .checked_add(timeout.min(remaining))
        .ok_or(Error::Deadline)?;
    timing.set_deadline(deadline);
    Ok(deadline)
}

fn publication_error(error: publication::Error) -> Error {
    match error {
        publication::Error::Deadline => Error::Deadline,
        publication::Error::Approval(error) => Error::Approval(error),
        publication::Error::Store(error) => Error::Store(error),
        publication::Error::Host(error) => *error,
        error => Error::Reference(error.to_string()),
    }
}

/// Execute one logical poll using separately reserved, bounded read attempts.
pub(super) fn dispatch_watch_call(
    reducer: &Reducer,
    watch: &Value,
    state: &State,
    poll_frame: FrameKey,
    (monitor_frame, epoch): (&FrameKey, &MonitorEpochState),
    journal: &mut Journal<'_, '_, '_>,
    check_retention: impl Fn(i64, u64) -> Result<()>,
) -> Result<(Value, i64)> {
    let result = dispatch_watch_attempts(
        reducer,
        watch,
        state,
        poll_frame.clone(),
        (monitor_frame, epoch),
        journal,
        check_retention,
    );
    journal.record_body_failure(poll_frame, &result);
    result
}

fn dispatch_watch_attempts(
    reducer: &Reducer,
    watch: &Value,
    state: &State,
    poll_frame: FrameKey,
    (monitor_frame, epoch): (&FrameKey, &MonitorEpochState),
    journal: &mut Journal<'_, '_, '_>,
    check_retention: impl Fn(i64, u64) -> Result<()>,
) -> Result<(Value, i64)> {
    let operation = string(&watch["operation"])?;
    let Journal {
        store,
        execution: Some(exec),
        ..
    } = journal
    else {
        return Err(Error::AdapterUnavailable(operation.into()));
    };
    let store = *store;
    let exec = *exec;

    let pin = exec
        .pin
        .operations
        .get(operation)
        .ok_or_else(|| Error::AdapterUnavailable(operation.into()))?;
    if pin.kind != DispatchKind::ReadOnlyObservation
        || !afl_ir::is_monitor_watch(operation)
        || pin.authority_instance_id.is_empty()
        || !af_contracts::is_digest(&pin.adapter_digest)
    {
        return Err(Error::Invalid("pinned watch operation declaration"));
    }
    let timing = &watch["timing"];
    let timeout_ms = timing["timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .ok_or(Error::Invalid("watch timeout"))?;
    let retries = timing["retries"].as_u64().unwrap_or(0);
    let backoff_ms = timing["retry_backoff_ms"].as_u64().unwrap_or(0);

    let arguments = reducer.values(&watch["arguments"], state)?;
    let batch_cancel = journal.batch_cancel.clone();
    let call_cancellation = batch_cancel
        .as_deref()
        .unwrap_or_else(|| exec.host.cancellation());
    let mut call = Call {
        frame: &poll_frame,
        operation,
        arguments: &arguments,
        provider: None,
        pin,
        timeout: Duration::from_millis(timeout_ms),
        cancellation: call_cancellation,
        tools: &[],
        memory_bindings: Vec::new(),
        memory_snapshots: Vec::new(),
        read_only: true,
        workspace_access: None,
        result_type: &watch["return_type"],
        placement: None,
        pool_target: None,
        local_launch_lock: None,
    };

    let (adapter, declaration) = exec.host.adapter(&call)?;
    if declaration != call.pin {
        return Err(Error::Invalid(
            "live adapter differs from pinned declaration",
        ));
    }
    exec.authorize(&call)?;
    let consumer = consumer(&call, &watch["arguments"], || exec.host.git_subject(&call))?;
    let binding = consumer.binding(&exec.run)?;
    let budget = AttemptBudget {
        attempt: call.pin.ceiling,
        run: exec.run_ceiling,
    };
    let replay = |bytes: &[u8], cursor| {
        let value = serde_json::from_slice(bytes)?;
        bindable(&watch["return_type"], &value)?;
        Ok((value, cursor))
    };
    for attempt in 0..=retries {
        let frame = if attempt == 0 {
            poll_frame.clone()
        } else {
            FrameKey::new(format!("{}#attempt@{attempt}", poll_frame.as_str()))?
        };
        let key = operation_key(exec, &frame, operation, pin)?;
        let effect = EffectRequest {
            idempotency_key: key.effect_id.clone(),
            key,
            run_id: exec.run.run_id.clone(),
            frame,
            consumer: (&binding).into(),
        };

        let (reserve, saved) = store.with(|store| {
            let reserve = exec.with_admission(store, |store, _, _| {
                Ok(store.reserve_operation(&effect, budget)?)
            })?;
            let saved = store.watch_attempt(&effect.key)?;
            Ok::<_, Error>((reserve, saved))
        })?;
        if let Reservation::Replay(EffectState::Completed(bytes)) = reserve {
            adapter.discard_watch_evidence(&effect);
            return replay(
                &bytes,
                saved
                    .started
                    .ok_or(Error::Invalid("watch observation time"))?,
            );
        }
        let has_batch_cancel = journal.batch_cancel.is_some();
        let parent_batch_cancel = journal.parent_batch_cancel.clone();
        let is_parent_batch_cancelled = || {
            parent_batch_cancel
                .as_deref()
                .is_some_and(|cancel| cancel.load(Ordering::Acquire))
        };
        let watch_batch_cancelled = AtomicBool::new(false);
        let watch_parent_batch_cancelled = AtomicBool::new(false);
        let admit = |admission: &approval::Admission<'_>, remaining| -> Result<Duration> {
            check_retention(admission.now_ms, retries - attempt)?;
            if call.cancellation.load(Ordering::Acquire) {
                if has_batch_cancel && !exec.host.cancellation().load(Ordering::Acquire) {
                    if is_parent_batch_cancelled() {
                        watch_parent_batch_cancelled.store(true, Ordering::Release);
                    } else {
                        watch_batch_cancelled.store(true, Ordering::Release);
                    }
                }
                return Err(Error::Deadline);
            }
            exec.authorize(&call)?;
            Ok(Duration::from_millis(timeout_ms).min(remaining))
        };
        if saved.started.is_none() {
            let prepared = store.with(|store| {
                let now = exec.host.clock()?.evidence;
                exec.with_admission(store, |store, admission, remaining| {
                    admit(admission, remaining)?;
                    Ok(store.claim_watch_launch(&effect.key, now.utc_lower_ms)?)
                })
            });
            if watch_batch_cancelled.load(Ordering::Acquire) {
                journal.batch_cancel_triggered = true;
            }
            if watch_parent_batch_cancelled.load(Ordering::Acquire) {
                journal.parent_batch_cancel_triggered = true;
            }
            if prepared? {
                adapter.watch_prepared();
            }
        }
        let saved = store.with(|store| store.watch_attempt(&effect.key))?;
        let retry_at = if let Some(at) = saved.retry_at {
            adapter.discard_watch_evidence(&effect);
            at
        } else {
            let started = saved
                .started
                .ok_or(Error::Invalid("watch observation time"))?;
            if let Some(result) = saved.result {
                let observation = replay(&result.bytes, started)?;
                store
                    .with(|store| store.complete_operation(&effect, result.bytes, result.usage))?;
                adapter.discard_watch_evidence(&effect);
                return Ok(observation);
            }
            if let Some((_, EffectState::Completed(bytes))) =
                store.with(|store| store.effect(&effect.key))?
            {
                adapter.discard_watch_evidence(&effect);
                return replay(&bytes, started);
            }

            let dispatch_admit = store.with(|store| {
                exec.with_admission(store, |store, admission, remaining| {
                    let timeout = admit(admission, remaining)?;
                    Ok((timeout, store.claim_watch_dispatch(&effect.key)?))
                })
            });
            if watch_batch_cancelled.load(Ordering::Acquire) {
                journal.batch_cancel_triggered = true;
            }
            if watch_parent_batch_cancelled.load(Ordering::Acquire) {
                journal.parent_batch_cancel_triggered = true;
            }
            let (timeout, dispatch) = dispatch_admit?;
            call.timeout = timeout;
            let watch_started = Instant::now();
            let observed = if dispatch {
                adapter.dispatch_watch(&call, &effect, started)
            } else {
                adapter.reconcile_watch(&call, &effect, started)
            };
            let WatchObservation {
                outcome,
                usage,
                completed_at,
            } = match observed {
                Ok(value) => value,
                Err(
                    Error::WatchReadFailed(_) | Error::Connector(af_connector::Error::Remote(_)),
                ) => WatchObservation {
                    outcome: Observation::ReadFailed,
                    usage: None,
                    completed_at: None,
                },
                Err(source) => {
                    if super::is_adapter_cancel_error(&source)
                        && watch_started.elapsed() < call.timeout
                        && call.cancellation.load(Ordering::Acquire)
                        && has_batch_cancel
                        && !exec.host.cancellation().load(Ordering::Acquire)
                        && !matches!(store.with(|s| exec.time(s)), Err(Error::Deadline))
                    {
                        if is_parent_batch_cancelled() {
                            journal.parent_batch_cancel_triggered = true;
                        } else {
                            journal.batch_cancel_triggered = true;
                        }
                    }
                    store.with(|store| store.note_unknown(&effect.key))?;
                    return Err(source.into_dispatch_error(&poll_frame, dispatch));
                }
            };
            if usage.is_some_and(|amount| {
                amount.cost_microusd > pin.ceiling.cost_microusd
                    || amount.tokens > pin.ceiling.tokens
            }) {
                return Err(crate::storage::Error::Budget.into());
            }

            match outcome {
                Observation::Completed(value) => {
                    if let Err(err) = bindable(call.result_type, &value) {
                        store.with(|store| store.note_unknown(&effect.key))?;
                        return Err(err);
                    }
                    let bytes = canonical(&value)?;
                    store.with(|store| store.record_watch_result(&effect.key, &bytes, usage))?;
                    adapter.watch_receipt_recorded(&effect);
                    store.with(|store| store.complete_operation(&effect, bytes, usage))?;
                    return Ok((value, started));
                }
                Observation::Unknown => {
                    let completed = store.with(|store| {
                        store.note_unknown(&effect.key)?;
                        if let Some((_, EffectState::Completed(bytes))) =
                            store.effect(&effect.key)?
                        {
                            return Ok::<_, Error>(Some(bytes));
                        }
                        Ok(None)
                    })?;
                    if let Some(bytes) = completed {
                        return replay(&bytes, started);
                    }
                    return Err(Error::UnknownOutcome(poll_frame.as_str().into()));
                }
                Observation::ReadFailed => {
                    let completed_at = match completed_at {
                        Some(clock) => clock,
                        None => exec.host.clock()?.evidence,
                    };
                    let at = retry_poll_at(&completed_at, backoff_ms, exec.pin.max_slew_ppm)?;
                    store.with(|store| store.record_watch_failure(&effect.key, &at, usage))?;
                    adapter.watch_receipt_recorded(&effect);
                    at
                }
            }
        };
        if attempt == retries {
            return Err(Error::WatchReadFailed(poll_frame.as_str().into()));
        }
        let due = store.with(|store| {
            exec.time(store)?;
            poll_is_due(&retry_at, &exec.host.clock()?.evidence)
        })?;
        if !due {
            return Err(Error::WaitingMonitor(MonitorWait {
                frame_key: monitor_frame.clone(),
                poll_count: epoch.poll_count,
                diff_epoch: epoch.diff_epoch,
                next_poll_at: retry_at,
            }));
        }
    }
    Err(Error::Invalid("watch retry bound"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::execution::ExecutionPolicy;

    #[test]
    fn durable_encoders_recurse_into_the_selected_union_member() {
        let bytes = json!({"kind": "scalar", "value": "Bytes"});
        let size = json!({"kind": "scalar", "value": "Size"});
        let tuple = json!({"kind": "tuple", "value": [bytes, size]});
        let text = json!({"kind": "scalar", "value": "Text"});
        let ty = json!({"kind": "union", "value": [tuple, text]});
        let value = json!({"type": tuple, "value": ["AQI", 2]});
        for bound in [
            bindable(&ty, &value),
            super::super::decision::encode(&ty, &value),
        ] {
            assert_eq!(
                bound.unwrap().signing_bytes().unwrap(),
                br#"[{"$b64u":"AQI"},{"$i64":"2"}]"#.to_vec()
            );
        }
    }

    #[test]
    fn union_call_results_are_tagged_on_completion_and_replay() {
        let int = json!({"kind": "scalar", "value": "Int"});
        let expected = json!({"topic": {"type": int, "value": 7}});
        for (other, topic, valid) in [
            ("Text", json!(7), true),
            ("Text", json!(false), false),
            ("Size", json!(7), false),
        ] {
            let operands = json!({
                "result_type": {"kind": "record", "value": {
                    "topic": {"kind": "union", "value": [int, {"kind": "scalar", "value": other}]}
                }}
            });
            let step = Step {
                path: "triage",
                opcode: "call",
                operands: &operands,
            };
            let value = json!({"topic": topic});
            let bytes = canonical(&value).unwrap();
            for result in [bind_result(step, value), replay_result(step, &bytes)] {
                if valid {
                    assert!(matches!(result.unwrap(), Control::Bind(value) if value == expected));
                } else {
                    assert!(result.is_err());
                }
            }
        }
    }

    #[test]
    fn completed_hook_checkpoint_requires_the_pinned_binding_and_result() {
        let operation = "@std/notify@1.send@1";
        let opcode: afl_ir::Opcode = serde_json::from_value(json!({
            "path": "notify/alert", "op": "call", "operands": {
                "operation": operation, "result_type": {"kind": "scalar", "value": "Bool"},
                "timing": {"timeout_ms": 1},
                "args": {
                    "recipient": {"expression": {"literal": ["principal:owner"]},
                        "ty": {"kind": "list", "value": {"kind": "scalar", "value": "Principal"}}},
                    "message": {"expression": {"ref": "notify/message"},
                        "ty": {"kind": "scalar", "value": "Text"}}
                }
            }
        }))
        .unwrap();
        let mut binding = json!({
            "business_args": {
                "recipient": [{"$principal": "principal:owner"}], "message": "original message"
            },
            "consumer_frame": "fk1:approve/$hook/notify/alert",
            "git": null, "repository": "local/example", "workflow": "issue"
        });
        let run = approval::RunContext {
            pin_digest: hash(b"pin"),
            trust_digest: hash(b"trust"),
            trust_serial: 1,
            workflow: "issue".into(),
            run_id: "source".into(),
            repository: "local/example".into(),
            inputs_digest: hash(b"inputs"),
            on_behalf_of: "principal:requester".into(),
            started_by: "principal:requester".into(),
        };
        let policy: ExecutionPolicy = serde_json::from_value(json!({
            "origin": {"boot_id": "boot", "boot_ms": 0, "utc_lower_ms": 0, "utc_upper_ms": 0},
            "max_slew_ppm": 100500, "run_ceiling": {"cost_microusd": 0, "tokens": 0},
            "operations": {operation: {
                "adapter_digest": hash(b"adapter"), "authority_instance_id": "notify-adapter",
                "kind": "local", "ceiling": {"cost_microusd": 0, "tokens": 0}
            }},
            "providers": {}
        }))
        .unwrap();
        let frame = FrameKey::new(binding["consumer_frame"].as_str().unwrap()).unwrap();
        let id = operation_effect_id(&run.pin_digest, &run.run_id, &frame, operation).unwrap();
        let mut request = EffectRequest {
            key: EffectKey {
                authority_instance_id: "notify-adapter".into(),
                effect_id: id.clone(),
            },
            run_id: run.run_id.clone(),
            frame,
            idempotency_key: id,
            consumer: crate::storage::ConsumerBinding {
                op_id: operation.into(),
                args_jcs: canonical(&binding).unwrap(),
            },
        };
        let empty = json!({});
        let source = SourceExecution {
            binding: crate::reducer::execution::AdmittedExecution {
                run: &run,
                inputs: &empty,
                policy: &empty,
                env: &empty,
                execution: &policy,
            },
            owners: &Default::default(),
            inputs_bytes: None,
        };
        let state = State {
            decision_hook: Some(("notify".into(), FrameKey::new("fk1:approve").unwrap())),
            values: [("notify/message".into(), json!("original message"))].into(),
            ..State::default()
        };
        let check = |request: &EffectRequest| {
            Reducer::default().check_replayed_consumer(
                Step::from(&opcode),
                &state,
                &source,
                request,
            )
        };
        check(&request).unwrap();
        let mut altered = request.clone();
        for (name, value) in [
            ("recipient", json!([{"$principal": "principal:other"}])),
            ("message", json!("altered message")),
        ] {
            let mut wrong_binding = binding.clone();
            wrong_binding["business_args"][name] = value;
            altered.consumer.args_jcs = canonical(&wrong_binding).unwrap();
            assert!(matches!(
                check(&altered),
                Err(Error::Invalid("completed effect consumer binding"))
            ));
        }
        let mut missing_binding = binding.clone();
        missing_binding["business_args"]
            .as_object_mut()
            .unwrap()
            .remove("message");
        altered.consumer.args_jcs = canonical(&missing_binding).unwrap();
        assert!(matches!(
            check(&altered),
            Err(Error::Invalid("completed effect consumer binding"))
        ));

        let result = completed_call_value(&opcode, &run, &policy, &request, b"true").unwrap();
        let checkpoint = call_checkpoint(&opcode, result).unwrap();
        check_call_checkpoint(&checkpoint, &checkpoint).unwrap();
        assert!(check_call_checkpoint(b"true", &checkpoint).is_err());
        let left = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":{"z":0,"a":true}}}"#;
        let right = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":{"a":true,"z":0}}}"#;
        check_call_checkpoint(left, right).unwrap();
        let obsolete = br#"{"schema":"afl/structural-checkpoint@5","control":{"transition":"bind","value":{"a":true,"z":0}}}"#;
        assert!(check_call_checkpoint(obsolete, right).is_err());
        let float = br#"{"schema":"afl/structural-checkpoint@7","control":{"transition":"bind","value":{"a":true,"z":0.0}}}"#;
        assert!(check_call_checkpoint(float, right).is_err());
        let different = call_checkpoint(&opcode, json!(false)).unwrap();
        assert!(check_call_checkpoint(&different, &checkpoint).is_err());

        request.key.authority_instance_id = "different-adapter".into();
        assert!(completed_call_value(&opcode, &run, &policy, &request, b"true").is_err());
        request.key.authority_instance_id = "notify-adapter".into();
        binding["repository"] = json!("local/other");
        request.consumer.args_jcs = canonical(&binding).unwrap();
        assert!(completed_call_value(&opcode, &run, &policy, &request, b"true").is_err());
    }

    #[test]
    fn a_recorded_effect_with_an_unsupported_shape_keeps_the_run_resumable() {
        let request = |bound: Value| EffectRequest {
            key: EffectKey {
                authority_instance_id: "agent".into(),
                effect_id: hash(b"effect"),
            },
            run_id: "source".into(),
            frame: FrameKey::new("fk1:ask").unwrap(),
            idempotency_key: hash(b"effect"),
            consumer: crate::storage::ConsumerBinding {
                op_id: "@std/agent@1.run@1".into(),
                args_jcs: canonical(&bound).unwrap(),
            },
        };
        for bound in [
            json!({}),
            json!({"memory_snapshots": {}}),
            json!({"memory_snapshots": [{"name": "notes"}]}),
        ] {
            let error = recorded_memory_snapshots(&request(bound), &[]).unwrap_err();
            assert!(error.stops_teardown(), "{error:?}");
        }
        let git = json!({
            "repository": "local/example", "base": "a", "head": "b",
            "cumulative_diff_digest": {"$digest": "c"}, "changed_paths": [],
        });
        recorded_git_subject(&request(json!({"git": git}))).unwrap();
        for field in ["repository", "cumulative_diff_digest", "changed_paths"] {
            let mut git = git.clone();
            git[field] = json!(1);
            let error = recorded_git_subject(&request(json!({"git": git}))).unwrap_err();
            assert!(error.stops_teardown(), "{field}: {error:?}");
        }
        for argument in [
            json!({"$i64": 1}),
            json!({"$i64": "x"}),
            json!({"$new": "x"}),
        ] {
            let error = recorded_arguments(&argument).unwrap_err();
            assert!(error.stops_teardown(), "{argument}: {error:?}");
        }

        // A readable record that does not match the call still fails it.
        let binding = AgentMemoryBinding {
            name: "notes".into(),
            scope_key: MemoryScopeKey::for_run("source").unwrap().as_str().into(),
            kind: "key_value".into(),
            min_trust: "Untrusted".into(),
            read_only: true,
        };
        let empty = request(json!({"memory_snapshots": []}));
        assert!(recorded_memory_snapshots(&empty, &[]).unwrap().is_empty());
        let error = recorded_memory_snapshots(&empty, &[binding]).unwrap_err();
        assert!(!error.stops_teardown(), "{error:?}");
    }

    #[test]
    fn hook_frame_keeps_captured_review_dependencies_at_their_original_address() {
        let state = State {
            epochs: vec![("loop".into(), 1)],
            decision_hook: Some((
                "loop/notify".into(),
                FrameKey::new("fk1:loop@1/approve").unwrap(),
            )),
            ..State::default()
        };
        assert_eq!(
            state.frame("loop/notify/verify").unwrap().as_str(),
            "fk1:loop@1/approve/$hook/loop@1/notify/verify"
        );
        assert_eq!(
            state.frame("loop/review").unwrap().as_str(),
            "fk1:loop@1/review"
        );
    }
}

#[cfg(test)]
mod git_sha_tests {
    use super::*;

    #[test]
    fn git_sha_binding_preserves_canonical_and_adapter_spellings() {
        let ty = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        for sha in [
            format!("sha1:{sha1}"),
            format!("sha256:{sha256}"),
            sha1,
            sha256,
        ] {
            let value = json!(sha);
            assert_eq!(
                bindable(&ty, &value).unwrap().signing_bytes().unwrap(),
                serde_json::to_vec(&value).unwrap(),
                "{sha}"
            );
        }
    }

    #[test]
    fn git_sha_union_alternatives_keep_disjoint_wrappers_in_consumer_bindable() {
        let sha = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
        let text = json!({"kind": "scalar", "value": "Text"});
        let union = json!({"kind": "union", "value": [sha, text]});
        let value = json!("sha1:0123456789abcdef0123456789abcdef01234567");
        let sha_bytes = bindable(&union, &afl_ir::binding::tagged(&sha, value.clone()))
            .unwrap()
            .signing_bytes()
            .unwrap();
        let text_bytes = bindable(&union, &afl_ir::binding::tagged(&text, value.clone()))
            .unwrap()
            .signing_bytes()
            .unwrap();
        assert_eq!(
            sha_bytes,
            br#"{"$digest":"sha1:0123456789abcdef0123456789abcdef01234567"}"#.to_vec()
        );
        assert_eq!(text_bytes, serde_json::to_vec(&value).unwrap());
        assert_ne!(sha_bytes, text_bytes);
    }

    #[test]
    fn git_sha_binding_refuses_malformed_values() {
        let ty = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        for sha in [
            format!("sha2:{sha1}"),
            format!("SHA1:{sha1}"),
            format!("sha1::{sha1}"),
            format!("sha1:{sha256}"),
            format!("sha256:{sha1}"),
            format!("sha1:{}g", &sha1[..39]),
            format!("sha256:{}B", &sha256[..63]),
            format!("{}A", &sha1[..39]),
        ] {
            assert!(
                matches!(
                    bindable(&ty, &json!(sha)),
                    Err(Error::Invalid("typed operation value"))
                ),
                "{sha}"
            );
        }
    }

    /// The compiler and the engine must agree on the shape of a filesystem entry.
    #[test]
    fn a_compiled_context_filesystem_binds_its_source() {
        use afl_ir::package::{self, LockMode};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.afl");
        std::fs::write(
            &path,
            r#"afl 1
workflow reader {
  inputs { note: ArtifactRef }
  limits { max_wall: 2m, max_active_wall: 2m }
  context files {
    include: ["read the note"]
    filesystem: { entries: { "docs/note.txt": { source: in.note, access: read_only } } }
    max_tokens: 1000
    on_overflow: fail
  }
}
"#,
        )
        .unwrap();
        let loaded = package::load(&path, LockMode::Generate).unwrap();
        let program = crate::reducer::Program::compile(&loaded, "workflow.afl").unwrap();
        let context = program
            .ir()
            .opcodes
            .iter()
            .find(|op| op.op == "context")
            .unwrap();
        let note = format!("artifact:sha256:{}@text/plain:4", "0".repeat(64));
        let mut state = State::default();
        state.values.insert("in".into(), json!({"note": note}));
        state.value_trust.insert("in".into(), "Untrusted".into());

        let bound = Reducer::default()
            .context(&context.operands, &state)
            .unwrap();
        let entry = &bound["filesystem"]["entries"]["docs/note.txt"];
        assert_eq!(entry["source"], note);
        assert_eq!(entry["origin_attestation"]["producer_ref"], "in");
        verify_filesystem_bindings(&json!({"context": bound}), &state).unwrap();
    }

    #[test]
    fn filesystem_provenance_follows_member_access_to_the_producer() {
        let output = json!({"member": [{"ref": "build"}, "report"]});
        assert_eq!(expr_producer_ref(&output), "build");
        assert_eq!(
            expr_producer_ref(&json!({"index": [output, {"literal": 0}]})),
            "build"
        );
        assert_eq!(expr_producer_ref(&json!({"literal": "x"})), "$literal");
    }

    #[test]
    fn filesystem_bindings_verify_provenance_and_reject_tamper_or_legacy_shape() {
        let src_ref = "artifact:sha256:0000000000000000000000000000000000000000000000000000000000000000@text/plain:4";
        let mut state = State::default();
        let producer_val = json!({"file": src_ref});
        let evidence_digest = hash(&canonical(&producer_val).unwrap());
        state.values.insert("in".into(), producer_val);
        state.value_trust.insert("in".into(), "Untrusted".into());

        let build_args = |source_trust: &str,
                          provenance_kind: &str,
                          effective_trust: &str,
                          output_trust: &str| {
            let origin = json!({
                "kind": "artifact_file",
                "source": src_ref,
                "source_trust": source_trust,
                "provenance_kind": provenance_kind,
                "producer_ref": "in",
                "evidence_digest": evidence_digest,
            });
            let entry_ref = hash(&canonical(&origin).unwrap());
            let entries = json!({
                "note.txt": {
                    "kind": "artifact_file",
                    "source": src_ref,
                    "access": "read_only",
                    "source_trust": source_trust,
                    "origin_attestation": origin,
                    "trust_evidence_ref": entry_ref,
                }
            });
            let fs_ref = hash(
                &canonical(&json!({
                    "cwd": ".",
                    "entries": entries,
                    "effective_trust": effective_trust,
                    "output_trust": output_trust,
                }))
                .unwrap(),
            );
            json!({
                "context": {
                    "filesystem": {
                        "cwd": ".",
                        "entries": entries,
                        "effective_trust": effective_trust,
                        "output_trust": output_trust,
                        "trust_evidence_ref": fs_ref,
                    }
                }
            })
        };

        let valid_args = build_args("Untrusted", "run_input", "Untrusted", "Untrusted");
        verify_filesystem_bindings(&valid_args, &state)
            .expect("valid authenticated filesystem binding must pass");

        // Consistently rehashed forged trust promotion (Untrusted -> VerifiedOp) MUST be rejected.
        let forged_promotion = build_args("VerifiedOp", "verified_op", "VerifiedOp", "TaskOutput");
        assert!(
            verify_filesystem_bindings(&forged_promotion, &state).is_err(),
            "consistently rehashed forged source_trust promotion must be rejected"
        );

        // Consistently rehashed output_trust violating mandatory TaskOutput cap MUST be rejected.
        let mut verified_state = State::default();
        let snap_val = json!({"file": src_ref});
        verified_state.values.insert("in".into(), snap_val);
        verified_state
            .value_trust
            .insert("in".into(), "VerifiedOp".into());
        let valid_capped = build_args("VerifiedOp", "verified_op", "VerifiedOp", "TaskOutput");
        verify_filesystem_bindings(&valid_capped, &verified_state)
            .expect("VerifiedOp source capped at TaskOutput must pass");
        let forged_uncapped = build_args("VerifiedOp", "verified_op", "VerifiedOp", "VerifiedOp");
        assert!(
            verify_filesystem_bindings(&forged_uncapped, &verified_state).is_err(),
            "output_trust exceeding mandatory TaskOutput cap must be rejected"
        );

        // Legacy v37 shape (missing trust evidence) must be refused.
        let legacy_args = json!({
            "context": {
                "filesystem": {
                    "cwd": ".",
                    "entries": {
                        "note.txt": {
                            "kind": "artifact_file",
                            "source": src_ref,
                            "access": "read_only",
                        }
                    }
                }
            }
        });
        assert!(verify_filesystem_bindings(&legacy_args, &state).is_err());

        // Tampered trust_evidence_ref must be refused.
        let mut tampered = valid_args.clone();
        tampered["context"]["filesystem"]["trust_evidence_ref"] = json!("sha256:tampered");
        assert!(verify_filesystem_bindings(&tampered, &state).is_err());

        // Reusing a VerifiedOp RepoTree context with an Untrusted invocation input must meet
        // effective_trust and output_trust down to Untrusted and authenticate input provenance.
        let mut mixed_state = verified_state.clone();
        mixed_state
            .values
            .insert("user_prompt".into(), json!("untrusted user text"));
        mixed_state
            .value_trust
            .insert("user_prompt".into(), "Untrusted".into());
        let mut invoked_args = build_args("VerifiedOp", "verified_op", "VerifiedOp", "TaskOutput");
        invoked_args["input"] = json!("untrusted user text");
        // Context-only evidence (missing input_attestations) must be rejected on replay.
        assert!(verify_filesystem_bindings(&invoked_args, &mixed_state).is_err());

        let opcode = afl_ir::Opcode {
            path: "a1".into(),
            op: "call".into(),
            operands: json!({
                "operation": "@std/agent@1.run@1",
                "args": {
                    "input": {
                        "trust": "Untrusted",
                        "expression": { "ref": "user_prompt" }
                    }
                },
                "filesystem_effective_trust": "Untrusted",
                "filesystem_output_trust": "Untrusted",
            }),
        };
        bind_invocation_filesystem_trust(Step::from(&opcode), &mixed_state, &mut invoked_args)
            .expect("invocation filesystem trust binding should succeed");
        assert_eq!(
            invoked_args["context"]["filesystem"]["effective_trust"],
            json!("Untrusted")
        );
        assert_eq!(
            invoked_args["context"]["filesystem"]["output_trust"],
            json!("Untrusted")
        );
        verify_filesystem_bindings(&invoked_args, &mixed_state)
            .expect("recomputed invocation meet with authenticated input must pass");

        // Forging VerifiedOp effective_trust despite Untrusted input must be rejected.
        let mut forged_mixed = invoked_args.clone();
        forged_mixed["context"]["filesystem"]["effective_trust"] = json!("VerifiedOp");
        forged_mixed["context"]["filesystem"]["output_trust"] = json!("TaskOutput");
        let forged_payload = json!({
            "cwd": forged_mixed["context"]["filesystem"]["cwd"],
            "entries": forged_mixed["context"]["filesystem"]["entries"],
            "input_attestations": forged_mixed["context"]["filesystem"]["input_attestations"],
            "effective_trust": "VerifiedOp",
            "output_trust": "TaskOutput",
        });
        forged_mixed["context"]["filesystem"]["trust_evidence_ref"] =
            json!(hash(&canonical(&forged_payload).unwrap()));
        assert!(verify_filesystem_bindings(&forged_mixed, &mixed_state).is_err());

        // Chained canonical agent calls (`@std/agent@1.run@1`):
        // (1) First agent with VerifiedOp context + PolicyLiteral input must persist TaskOutput
        //     (NOT VerifiedOp) in `state.value_trust`, and the second agent must authenticate it
        //     as `task_output` / `TaskOutput` during both live binding and replay.
        let agent1_task_output_step = afl_ir::Opcode {
            path: "agent1".into(),
            op: "call".into(),
            operands: json!({
                "operation": "@std/agent@1.run@1",
                "harness": "afl-harness@1",
                "args": {
                    "input": { "trust": "PolicyLiteral", "expression": { "literal": "clean" } }
                },
                "filesystem_effective_trust": "VerifiedOp",
                "filesystem_output_trust": "TaskOutput",
            }),
        };
        let agent1_trust = call_result_trust(Step::from(&agent1_task_output_step), &verified_state)
            .expect("canonical agent1 call_result_trust should succeed");
        assert_eq!(agent1_trust, "TaskOutput");
        let mut chain_state = verified_state.clone();
        chain_state
            .values
            .insert("agent1".into(), json!({"summary": "first agent result"}));
        chain_state
            .value_trust
            .insert("agent1".into(), agent1_trust);
        let mut agent2_args = build_args("VerifiedOp", "verified_op", "VerifiedOp", "TaskOutput");
        agent2_args["input"] = json!({"summary": "first agent result"});
        let agent2_step = afl_ir::Opcode {
            path: "agent2".into(),
            op: "call".into(),
            operands: json!({
                "operation": "@std/agent@1.run@1",
                "harness": "afl-harness@1",
                "args": {
                    "input": { "trust": "TaskOutput", "expression": { "ref": "agent1.summary" } }
                },
                "filesystem_effective_trust": "TaskOutput",
                "filesystem_output_trust": "TaskOutput",
            }),
        };
        bind_invocation_filesystem_trust(Step::from(&agent2_step), &chain_state, &mut agent2_args)
            .expect("chained agent2 binding should succeed");
        assert_eq!(
            agent2_args["context"]["filesystem"]["input_attestations"][0]["provenance_kind"],
            json!("task_output")
        );
        assert_eq!(
            agent2_args["context"]["filesystem"]["input_attestations"][0]["source_trust"],
            json!("TaskOutput")
        );
        assert_eq!(
            agent2_args["context"]["filesystem"]["effective_trust"],
            json!("TaskOutput")
        );
        verify_filesystem_bindings(&agent2_args, &chain_state)
            .expect("replaying chained agent2 with TaskOutput producer must pass");

        // (2) First agent with VerifiedOp context + Untrusted input must persist Untrusted,
        //     and the second agent consuming its output must meet down to Untrusted on replay.
        let agent1_untrusted_trust = call_result_trust(Step::from(&opcode), &mixed_state)
            .expect("untrusted-input agent1 call_result_trust should succeed");
        assert_eq!(agent1_untrusted_trust, "Untrusted");
        let mut untrusted_chain_state = mixed_state.clone();
        untrusted_chain_state
            .values
            .insert("a1".into(), json!({"summary": "tainted agent result"}));
        untrusted_chain_state
            .value_trust
            .insert("a1".into(), agent1_untrusted_trust);
        let mut agent2_tainted_args =
            build_args("VerifiedOp", "verified_op", "VerifiedOp", "TaskOutput");
        agent2_tainted_args["input"] = json!({"summary": "tainted agent result"});
        let agent2_tainted_step = afl_ir::Opcode {
            path: "a2".into(),
            op: "call".into(),
            operands: json!({
                "operation": "@std/agent@1.run@1",
                "harness": "afl-harness@1",
                "args": {
                    "input": { "trust": "Untrusted", "expression": { "ref": "a1" } }
                },
                "filesystem_effective_trust": "Untrusted",
                "filesystem_output_trust": "Untrusted",
            }),
        };
        bind_invocation_filesystem_trust(
            Step::from(&agent2_tainted_step),
            &untrusted_chain_state,
            &mut agent2_tainted_args,
        )
        .expect("tainted chained agent2 binding should succeed");
        assert_eq!(
            agent2_tainted_args["context"]["filesystem"]["input_attestations"][0]["source_trust"],
            json!("Untrusted")
        );
        assert_eq!(
            agent2_tainted_args["context"]["filesystem"]["effective_trust"],
            json!("Untrusted")
        );
        assert_eq!(
            agent2_tainted_args["context"]["filesystem"]["output_trust"],
            json!("Untrusted")
        );
        verify_filesystem_bindings(&agent2_tainted_args, &untrusted_chain_state)
            .expect("replaying chained agent2 with Untrusted producer must pass");
    }

    #[test]
    fn store_v38_rejects_legacy_v37_format() {
        assert_eq!(crate::storage::STORE_ID, "afl/store@38");
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE store_meta (format TEXT PRIMARY KEY);
             INSERT INTO store_meta (format) VALUES ('afl/store@37');",
        )
        .unwrap();
        drop(conn);
        assert!(crate::storage::Store::open(&db).is_err());
    }
}
