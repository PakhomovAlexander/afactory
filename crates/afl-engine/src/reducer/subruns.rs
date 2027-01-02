use std::{collections::BTreeSet, sync::Mutex};

use afl_ir::{Trust, trust::EffectClass};
use serde_json::Value;

use super::{
    Control, Error, Journal, Reducer, Result, RunBinding, SharedStore, State, Step, effects,
    execution::{Execution, builtin_subrun},
    string,
};
use crate::{
    approval::{
        RunContext,
        encoding::{canonical, hash},
    },
    storage::Store,
    subrun::{
        DEPTH_TIER_COUNT, DepthTierQuota, MAX_ROOT_HEADER_BYTES, MAX_SUBRUN_DEPTH, OwnerFence,
        RunSlotSpec, SUBRUN_OP_ID, SubrunCoordinator, SubrunOutcome, SubrunSpawnRequest,
        SubrunState, WorkerCapacity,
        local::{self, HandoffState, LocalCompletion},
    },
};

// The Store takes an OS lease before reducing a tree. There is one
// worker per lease, reused at each level after releasing the parent's slot.
const LOCAL_FENCE: OwnerFence = OwnerFence::new(1, 1);

pub(crate) fn coordinator() -> Result<Mutex<SubrunCoordinator>> {
    Ok(Mutex::new(SubrunCoordinator::new(
        [DepthTierQuota {
            max_active_slots: 1,
            max_suspended_slots: 1,
            max_state_bytes: MAX_ROOT_HEADER_BYTES,
        }; DEPTH_TIER_COUNT],
        vec![WorkerCapacity::new("local", 1, MAX_ROOT_HEADER_BYTES)],
    )?))
}

pub(super) struct RunScope<'a> {
    pub(super) coordinator: &'a Mutex<SubrunCoordinator>,
    pub(super) requester: Option<&'a RunContext>,
    ancestors: Vec<String>,
    authority: BTreeSet<String>,
    remaining_depth: u64,
    pub(super) wall_deadline_ms: i64,
}

impl<'a> RunScope<'a> {
    pub(super) fn root(
        coordinator: &'a Mutex<SubrunCoordinator>,
        store: &mut Store,
        exec: &Execution<'_>,
        limits: &Value,
    ) -> Result<Self> {
        let now = match exec.with_admission(store, |_, admission, _| Ok(admission.now_ms)) {
            Ok(now) => now,
            Err(error) => {
                exec.settle_root_error(store, coordinator, &error)?;
                return Err(error);
            }
        };
        let mut authority = BTreeSet::new();
        for operation in exec.pin.operations.keys() {
            if exec.host.trust().allows_workflow_operation(
                &exec.run.workflow,
                &exec.run.repository,
                operation,
            )? {
                authority.insert(operation.clone());
            }
        }
        let deadline = ends_at(exec.pin.origin.utc_upper_ms, exec.wall_ms);
        let active = limit(limits, "max_active_wall_ms")?;
        let state_bytes = store
            .run(&exec.run.run_id)?
            .ok_or(Error::PinMismatch)?
            .bytes
            .len() as u64;
        let result = coordinator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admit_local_root(
                store,
                RunSlotSpec {
                    run_id: exec.run.run_id.clone(),
                    workflow_id: exec.run.workflow.clone(),
                    pin_digest: exec.run.pin_digest.clone(),
                    depth: 0,
                    fence: LOCAL_FENCE,
                    state_bytes,
                    deadline_ms: deadline,
                    active_deadline_ms: ends_at(exec.pin.origin.utc_upper_ms, active).min(deadline),
                    authority_ops: authority.clone(),
                    preferred_worker: None,
                },
                exec.pin.origin.utc_upper_ms,
                active,
                now,
            );
        match result {
            Err(crate::subrun::Error::DeadlineExpired { .. }) => {
                let mut guard = coordinator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                local::cancel_root(
                    store,
                    &exec.run.run_id,
                    "parent active deadline",
                    now,
                    Some(&mut *guard),
                )?;
                return Err(Error::Deadline);
            }
            other => other?,
        }
        Ok(Self {
            coordinator,
            requester: None,
            ancestors: vec![exec.run.workflow.clone()],
            authority,
            remaining_depth: limits["max_subrun_depth"]
                .as_u64()
                .unwrap_or(u64::from(MAX_SUBRUN_DEPTH)),
            wall_deadline_ms: deadline,
        })
    }
}

fn ends_at(start: i64, duration: u64) -> i64 {
    start.saturating_add(i64::try_from(duration).unwrap_or(i64::MAX))
}

fn limit(value: &Value, field: &str) -> Result<u64> {
    value[field]
        .as_u64()
        .ok_or(Error::Invalid("compiled subrun limit"))
}

fn external_input(value: &Value, ty: &Value) -> Result<Value> {
    let spec = &ty["value"];
    match ty["kind"].as_str() {
        Some("optional") if value.is_null() => Ok(Value::Null),
        Some("optional") => external_input(
            afl_ir::runtime::unwrap_some(value).ok_or(Error::Invalid("subrun optional input"))?,
            spec,
        ),
        Some("union") => {
            let (arm, inner) = spec
                .as_array()
                .and_then(|arms| afl_ir::runtime::tagged_member(value, arms))
                .ok_or(Error::Invalid("subrun union input"))?;
            Ok(afl_ir::binding::tagged(arm, external_input(inner, arm)?))
        }
        Some("list" | "tuple") => super::array(value)?
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let item_type = if ty["kind"] == "tuple" {
                    &spec[i]
                } else {
                    spec
                };
                external_input(item, item_type)
            })
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Some("record" | "schema") => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            value
                .as_object()
                .ok_or(Error::Invalid("subrun input record"))?
                .iter()
                .map(|(name, item)| Ok((name.clone(), external_input(item, &fields[name])?)))
                .collect::<Result<serde_json::Map<_, _>>>()
                .map(Value::Object)
        }
        Some("scalar") => Ok(value.clone()),
        _ => Err(Error::Invalid("subrun input type")),
    }
}

impl Reducer<'_> {
    pub(super) fn spawn_subrun(
        &self,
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
            return Err(Error::AdapterUnavailable(SUBRUN_OP_ID.into()));
        };
        let store = *store;
        let exec = *exec;
        let scope = exec
            .subruns
            .as_ref()
            .ok_or(Error::AdapterUnavailable(SUBRUN_OP_ID.into()))?;
        if !scope.authority.contains(SUBRUN_OP_ID)
            || exec.pin.operations.get(SUBRUN_OP_ID) != builtin_subrun(SUBRUN_OP_ID).as_ref()
        {
            return Err(Error::Invalid("subrun outside pinned workflow authority"));
        }
        exec.host.trust().check_execution_operation(SUBRUN_OP_ID)?;
        let arguments = self.values(&step.operands["args"], state)?;
        let spec = &step.operands["subrun"];
        let target = string(&arguments["target"])?;
        let pin = string(&arguments["pin_digest"])?;
        let input_arg = &step.operands["args"]["inputs"];
        let inputs = &external_input(
            &arguments["inputs"],
            input_arg.get("ty").unwrap_or(&input_arg["type"]),
        )?;
        let depth = limit(spec, "depth")?;
        let child_depth_limit = limit(spec, "child_max_subrun_depth")?;
        if depth == 0 || depth.saturating_add(child_depth_limit) > scope.remaining_depth {
            return Err(Error::Invalid(
                "subrun depth exceeds admitted max_subrun_depth",
            ));
        }
        if spec["workflow"] != target || scope.ancestors.iter().any(|name| name == target) {
            return Err(Error::Invalid("cyclic or changed pinned subrun target"));
        }
        let authority: BTreeSet<String> = match arguments.get("authority_ops") {
            Some(ops) => serde_json::from_value::<Vec<String>>(ops.clone())?
                .into_iter()
                .collect(),
            None => BTreeSet::new(),
        };
        let child = exec.host.subrun(pin)?;
        if child.program.ir().workflow_id != target {
            return Err(Error::PinMismatch);
        }
        let active = limit(spec, "child_max_active_wall_ms")?;
        let wall = limit(spec, "child_max_wall_ms")?;
        let child_limits = child.program.execution_limits();
        let child_active = child_limits
            .map(|limits| limit(limits, "max_active_wall_ms"))
            .transpose()?
            .unwrap_or(active);
        let child_wall = child_limits
            .map(|limits| limit(limits, "max_wall_ms"))
            .transpose()?
            .unwrap_or(wall);
        if child_active > active
            || child_wall > wall
            || child_limits
                .and_then(|limits| limits["max_subrun_depth"].as_u64())
                .unwrap_or(0)
                > child_depth_limit
        {
            return Err(Error::Invalid(
                "pinned child exceeds declared subrun limits",
            ));
        }
        let pc: Trust = serde_json::from_value(step.operands["pc_entry"].clone())?;
        for op in &child.program.ir().opcodes {
            if matches!(op.op.as_str(), "decide" | "memory" | "monitor" | "grant") {
                return Err(Error::Invalid(
                    "subrun operation requires independent runtime authority",
                ));
            }
            let Some(operation) = op.operands["operation"].as_str() else {
                continue;
            };
            let permitted = exec
                .pin
                .operations
                .get(operation)
                .is_some_and(|pin| pin.ceiling.cost_microusd == 0 && pin.ceiling.tokens == 0);
            if !pc.satisfies(Trust::VerifiedOp)
                || !authority.contains(operation)
                || !permitted
                || !matches!(
                    afl_ir::trust::effect_class(operation),
                    Some(EffectClass::Pure | EffectClass::ReadOnly)
                )
                || !exec.host.trust().allows_workflow_operation(
                    target,
                    &exec.run.repository,
                    operation,
                )?
            {
                return Err(Error::Invalid(
                    "child operation outside attenuated subrun authority",
                ));
            }
        }

        let input_bytes = canonical(inputs)?;
        let request = SubrunSpawnRequest {
            parent_run_id: exec.run.run_id.clone(),
            parent_fence: LOCAL_FENCE,
            frame_key: state.frame(step.path)?,
            workflow_id: target.to_owned(),
            pin_digest: pin.to_owned(),
            inputs_digest: hash(&input_bytes),
            child_max_active_wall_ms: child_active,
            child_max_wall_ms: child_wall,
            child_state_bytes: input_bytes.len() as u64,
            authority_ops: authority.clone(),
            preferred_worker: None,
        };
        // Check bindings that do not need the allocated child ID before handoff.
        child
            .program
            .validate_bindings(inputs, &child.policy, &child.env)?;
        let now = store
            .with(|store| exec.with_admission(store, |_, admission, _| Ok(admission.now_ms)))?;
        let requester = scope.requester.unwrap_or(&exec.run);
        let mut run = requester.clone();
        run.workflow = request.workflow_id.clone();
        run.pin_digest = request.pin_digest.clone();
        run.inputs_digest = request.inputs_digest.clone();
        // Check the original requester ID against the projected child workflow
        // and repository before assigning the durable child ID.
        crate::approval::check_run(&run, exec.host.trust(), &exec.host.revoked()?, now)?;
        let durable = store.with(|store| {
            let mut coord = scope
                .coordinator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok::<_, Error>(coord.handoff(store, &request, now)?)
        })?;
        let reacquire_wait = limit(spec, "parent_slot_reacquire_wait_ms")?;
        let completion = match durable {
            HandoffState::Completed(completion) => completion,
            HandoffState::Pending(record, recorded_at_ms) => {
                let id = &record.child_run_id;
                let now = store.with(|store| {
                    exec.with_admission(store, |_, admission, _| Ok(admission.now_ms))
                })?;
                let child_admission_wait = limit(spec, "child_admission_wait_ms")?;
                let admission = store.with(|store| {
                    let mut coord = scope
                        .coordinator
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    coord.admit_local_child(
                        store,
                        &record,
                        &request,
                        recorded_at_ms,
                        child_admission_wait,
                        now,
                    )
                });
                match admission {
                    Ok(()) => {}
                    Err(crate::subrun::Error::DeadlineExpired { .. }) => {
                        let completion = store.with(|store| {
                            let mut coord = scope
                                .coordinator
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            local::cancel_pending_with_owner(
                                store,
                                id,
                                record.child_depth,
                                "child deadline",
                                now,
                                Some(&mut *coord),
                            )?;
                            let outcome = local::cancelled(id.clone(), "child deadline");
                            Ok::<_, Error>(coord.settle_local(
                                store,
                                SubrunState::Cancelled,
                                outcome,
                                now,
                            )?)
                        })?;
                        return finish(store, exec, step, scope, completion, reacquire_wait);
                    }
                    Err(
                        crate::subrun::Error::DepthTierSaturated { .. }
                        | crate::subrun::Error::ByteBudgetExceeded { .. }
                        | crate::subrun::Error::NoEligibleWorker { .. },
                    ) => return Err(Error::SubrunCapacity),
                    Err(error) => return Err(error.into()),
                }
                run.run_id.clone_from(id);
                exec.host.delegate_subrun_inputs(
                    &exec.run.run_id,
                    id,
                    &exec.run.repository,
                    inputs,
                )?;
                let mut ancestors = scope.ancestors.clone();
                ancestors.push(target.into());
                let child_exec = Execution {
                    run,
                    pin: exec.pin,
                    host: exec.host,
                    wall_ms: exec.wall_ms,
                    run_ceiling: exec.run_ceiling,
                    subruns: Some(RunScope {
                        coordinator: scope.coordinator,
                        requester: Some(requester),
                        ancestors,
                        authority,
                        remaining_depth: child_depth_limit,
                        wall_deadline_ms: record.propagated_deadline_ms,
                    }),
                };
                use super::Outcome;
                // The reducer exposes an Identifier while the journal uses the durable ID.
                let afl_run = RunContext {
                    run_id: id.replacen(':', "_", 1),
                    ..child_exec.run.clone()
                };
                let reduced = child
                    .program
                    .bind_with_run(
                        inputs,
                        &child.policy,
                        &child.env,
                        RunBinding::Admitted(&afl_run),
                    )
                    .and_then(|mut state| {
                        state.values.insert(
                            "$owners".into(),
                            serde_json::to_value(exec.host.trust().groups())?,
                        );
                        child
                            .program
                            .reduce_shared(store, id, state, None, Some(&child_exec))
                    });
                // Pending effects must remain reachable through the child handoff.
                let reduced = match reduced {
                    Err(error)
                        if matches!(error, Error::Subrun(_))
                            || error.stops_teardown() && !matches!(error, Error::Deadline) =>
                    {
                        return Err(error);
                    }
                    other => other,
                };
                // Recheck cancellation and requester authority before recording the
                // child's result. The last reducer frame may have started while live.
                let cancelled = || {
                    exec.host
                        .cancellation()
                        .load(std::sync::atomic::Ordering::SeqCst)
                };
                let (settled_at_ms, live) = match store.with(|store| {
                    exec.with_admission(store, |_, admission, _| Ok(admission.now_ms))
                }) {
                    Ok(at) => (at, true),
                    Err(Error::Deadline) if cancelled() => (exec.settlement_time()?, false),
                    Err(Error::Deadline) => (
                        store.with(|store| {
                            Ok::<_, Error>(exec.record_clock(store)?.0.utc_upper_ms)
                        })?,
                        false,
                    ),
                    Err(error) => return Err(error),
                };
                let deadline = scope
                    .coordinator
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .local_active_deadline(id)
                    .unwrap_or(i64::MAX)
                    .min(record.propagated_deadline_ms);
                let expired_or_cancelled = settled_at_ms >= deadline || cancelled();
                let reduced = child_completion(reduced, live, expired_or_cancelled)?;
                let (terminal, status, outputs, summary) = match reduced {
                    Ok(Outcome::Succeeded(outputs)) => {
                        let summary = serde_json::to_string(&outputs)?;
                        (SubrunState::Succeeded, "succeeded", outputs, summary)
                    }
                    Ok(Outcome::Cancelled(reason)) => {
                        (SubrunState::Cancelled, "cancelled", Value::Null, reason)
                    }
                    Ok(Outcome::Escalated(reason)) => {
                        (SubrunState::Failed, "failed", Value::Null, reason)
                    }
                    Ok(Outcome::Suspended(key)) => {
                        if &key.run_id == id {
                            store.with(|store| local::park_gateway(store, &key, settled_at_ms))?;
                        }
                        return Err(Error::Suspended(Box::new(key)));
                    }
                    Ok(Outcome::WaitingMonitor(_)) => {
                        return Err(Error::Invalid("unexpected subrun monitor"));
                    }
                    Ok(Outcome::Waiting(_)) => {
                        return Err(Error::Invalid("unexpected subrun decision"));
                    }
                    Err(Error::Deadline) => {
                        store.with(|store| {
                            let mut coord = scope
                                .coordinator
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            local::cancel_pending_with_owner(
                                store,
                                id,
                                record.child_depth,
                                "child deadline or cancellation",
                                settled_at_ms,
                                Some(&mut *coord),
                            )
                        })?;
                        (
                            SubrunState::Cancelled,
                            "cancelled",
                            Value::Null,
                            "child deadline or cancellation".into(),
                        )
                    }
                    Err(error) => (
                        SubrunState::Failed,
                        "failed",
                        Value::Null,
                        error.to_string(),
                    ),
                };
                let outcome = SubrunOutcome {
                    child_run_id: id.clone(),
                    status: status.into(),
                    outputs_digest: hash(&canonical(&outputs)?),
                    output_summary: summary,
                };
                store.with(|store| {
                    let mut coord = scope
                        .coordinator
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    Ok::<_, Error>(coord.settle_local(store, terminal, outcome, settled_at_ms)?)
                })?
            }
        };
        finish(store, exec, step, scope, completion, reacquire_wait)
    }
}

fn child_completion(
    reduced: Result<super::Outcome>,
    live: bool,
    expired_or_cancelled: bool,
) -> Result<Result<super::Outcome>> {
    if expired_or_cancelled {
        Ok(Err(Error::Deadline))
    } else if !live || matches!(reduced, Err(Error::Deadline)) {
        Err(Error::Deadline)
    } else {
        Ok(reduced)
    }
}

fn finish(
    store: &SharedStore<'_>,
    exec: &Execution<'_>,
    step: Step<'_>,
    scope: &RunScope<'_>,
    completion: LocalCompletion,
    reacquire_wait: u64,
) -> Result<Control> {
    let now =
        store.with(|store| exec.with_admission(store, |_, admission, _| Ok(admission.now_ms)))?;
    store
        .with(|store| {
            let mut coord = scope
                .coordinator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            coord.wake_local(
                store,
                &exec.run.run_id,
                &completion,
                LOCAL_FENCE,
                now,
                ends_at(completion.settled_at_ms, reacquire_wait),
            )
        })
        .map_err(|error| match error {
            crate::subrun::Error::DeadlineExpired { .. } => Error::Deadline,
            other => other.into(),
        })?;
    effects::bind_result(step, serde_json::to_value(completion.outcome)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_deadline_error_stays_resumable_after_a_live_check() {
        assert!(matches!(
            child_completion(Err(Error::Deadline), true, false),
            Err(Error::Deadline)
        ));
        assert!(matches!(
            child_completion(Err(Error::Deadline), false, false),
            Err(Error::Deadline)
        ));
        assert!(matches!(
            child_completion(Err(Error::Deadline), true, true),
            Ok(Err(Error::Deadline))
        ));
    }

    #[test]
    fn forwards_optional_union_in_external_form() {
        use crate::reducer::Program;
        use serde_json::json;

        let source = r#"afl 1
workflow parent {
  inputs {
    x: Optional<Int> | Bool
  }
  outputs { x: in.x }
}
"#;
        let parent = afl_ir::compile("parent.afl", source).unwrap().ir;
        let child = afl_ir::compile(
            "child.afl",
            &source.replace("workflow parent", "workflow child"),
        )
        .unwrap()
        .ir;
        let empty = json!({});
        let bind = |ir: &afl_ir::Ir, inputs: &Value| {
            Program::bind_ir(ir, inputs, &empty, &empty, None).unwrap()
        };
        let ty = json!({"kind": "record", "value": {"x": parent.inputs[0]["type"]}});
        let parent = bind(&parent, &json!({"x": 7}));
        let value = &parent.values["in"];
        let wire = external_input(value, &ty).unwrap();
        assert_eq!(wire, json!({"x": {"type": value["x"]["type"], "value": 7}}));
        let bytes = canonical(&wire).unwrap();
        let resumed = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(bind(&child, &resumed).values["in"], *value);
    }

    #[test]
    fn external_subrun_inputs_require_a_type() {
        use serde_json::json;

        let wrapped = json!({"some": 7});
        for (value, ty) in [
            (wrapped.clone(), Value::Null),
            (
                json!({"x": wrapped}),
                json!({"kind": "record", "value": {}}),
            ),
            (json!([wrapped]), json!({"kind": "tuple", "value": []})),
        ] {
            assert!(matches!(
                external_input(&value, &ty),
                Err(Error::Invalid("subrun input type"))
            ));
        }
    }
}
