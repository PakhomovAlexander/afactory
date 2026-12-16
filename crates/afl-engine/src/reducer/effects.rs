use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    Control, Error, Journal, Reducer, Result, State, Step, array,
    execution::{
        AgentMemoryBinding, AgentMemorySnapshot, Call, DispatchKind, Execution, Observation,
        PublicationCall, WatchObservation, builtin_bench, builtin_review, capture_memory_snapshots,
        memory_snapshot_digest, recorded_response,
    },
    monitor::{MonitorWait, poll_is_due, retry_poll_at},
    string,
};
use crate::{
    approval::{
        self, Bindable, Consumer, Consumption, DecisionSpec, Quorum,
        encoding::{canonical, hash},
    },
    publication::{self, PublicationTiming},
    storage::{
        AttemptBudget, DecisionKey, EffectKey, EffectRequest, EffectState, FrameKey,
        MemoryScopeKey, MonitorEpochState, Reservation,
    },
};

impl Reducer {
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
        match on_overflow {
            "fail" => {}
            "truncate_tail" => {
                include = truncate_include_tail(include, max_tokens)?;
            }
            _ => return Err(Error::Invalid("unsupported context overflow policy")),
        }
        Ok(json!({
            "include": include,
            "mounts": mounts,
            "max_tokens": max_tokens,
            "on_overflow": on_overflow,
        }))
    }

    pub(super) fn decision(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_>>,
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
        match exec.with_admission(store, |_, admission, _| {
            Ok(approval::check_spec_quorum(&spec, &exec.run, admission)?)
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
            let mut call = make_call(exec, *target, state, &consumer_frame, &arguments)?;
            let publication = exec.host.publication(&call);
            if publication.is_none() {
                let (_, remaining) = exec.time(store)?;
                call.timeout = call.timeout.min(remaining);
            }
            exec.authorize(&call)?;
            let saved = publication
                .map(|_| exec.publication_clock(store))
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
                    spec.consumer = consumer(&call, &binding["args"], exec, None)?;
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
        let key = prepared.key()?;
        let Some(response) = (match recorded_response(store, &key)? {
            Some(response) => Some(response),
            None => exec.host.decision(&prepared)?,
        }) else {
            return Err(Error::Waiting(key));
        };
        exec.with_admission(store, |store, admission, _| {
            let approved =
                prepared.verify(&response.choice, &response.receipt, &exec.run, admission)?;
            if !approved {
                let signed = canonical(&response.receipt)?;
                store.deny_decision(&key, admission.now_ms, &signed)?;
            }
            Ok(())
        })?;
        Ok(Control::Bind(json!({
            "choice": response.choice,
            "$nonce": key.nonce,
        })))
    }

    pub(super) fn effect(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_>>,
    ) -> Result<Control> {
        let operation = string(&step.operands["operation"])?;
        if operation == crate::subrun::SUBRUN_OP_ID {
            return self.spawn_subrun(step, state, journal);
        }
        if journal.as_ref().is_none_or(|j| j.execution.is_none()) {
            return Err(Error::AdapterUnavailable(operation.into()));
        }
        let mut nested = state.clone();
        let approval_path = format!("{}/approval", step.path);
        if let Some(inline) = ops
            .iter()
            .find(|op| op.path == approval_path && op.opcode == "decide")
        {
            let value = match self.frame(ops, *inline, &mut nested, journal)? {
                Control::Bind(value) => value,
                exit @ (Control::Cancelled(_) | Control::Escalated(_)) => return Ok(exit),
                _ => return Err(Error::Invalid("inline approval transition")),
            };
            if value["choice"] != "approve" {
                return Ok(Control::Cancelled(approval::DECLINED.into()));
            }
            nested.values.insert(approval_path, value);
        }

        let Some(Journal {
            store,
            execution: Some(exec),
            barriers,
            ..
        }) = journal
        else {
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let frame = state.frame(step.path)?;
        let mut arguments = self.values(&step.operands["args"], &nested)?;
        if (operation == super::bench::RUN_PATCH || operation == super::bench::EVALUATE_DELTA)
            && let Some(root) =
                super::bench_root_from_args(&step.operands["args"], &nested.bench_roots)
            && let Some(obj) = arguments.as_object_mut()
        {
            obj.insert("_root_suite_frame".into(), Value::String(root));
        }
        let mut call = make_call(exec, step, &nested, &frame, &arguments)?;
        if !barriers.is_empty()
            && call
                .memory_bindings
                .iter()
                .any(|binding| !binding.read_only)
        {
            return Err(Error::Invalid(
                "writable agent memory is forbidden inside concurrent barriers",
            ));
        }
        if !barriers.is_empty()
            && call.memory_bindings.iter().any(|binding| {
                barriers.iter().any(|barrier| {
                    barrier.outbox.kv_puts.iter().any(|put| {
                        put.scope.as_str() == binding.scope_key && put.memory_name == binding.name
                    }) || barrier.outbox.event_appends.iter().any(|ev| {
                        ev.scope.as_str() == binding.scope_key && ev.memory_name == binding.name
                    })
                })
            })
        {
            return Err(Error::Invalid(
                "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes",
            ));
        }
        exec.authorize(&call)?;
        let publication = exec.host.publication(&call);
        let saved = publication
            .map(|_| exec.publication_clock(store))
            .transpose()?;
        let sample = || exec.publication_sample(&call, saved.as_ref());
        let mut timing = PublicationTiming::new(&sample, None);
        let publication_deadline = publication
            .map(|_| publication_deadline(exec, &mut timing, call.timeout))
            .transpose()?;
        let has_grant = !step.operands["grant"].is_null();
        let endorsed = &step.operands["endorse_with"];
        let endorsement = if endorsed.is_null() {
            if call.pin.kind == DispatchKind::RemoteMutation && !has_grant {
                return Err(Error::Invalid("remote mutation requires signed approval"));
            }
            None
        } else {
            let path = string(&endorsed["ref"])?;
            let value = self.eval(endorsed, &nested)?;
            let key = DecisionKey {
                run_id: exec.run.run_id.clone(),
                frame: state.frame(path)?,
                step_id: path
                    .rsplit('/')
                    .next()
                    .ok_or(Error::Invalid("decision step"))?
                    .into(),
                nonce: string(&value["$nonce"])?.into(),
            };
            let (prepared, _) = approval::inspect(store, &key)?;
            let response = match recorded_response(store, &key)? {
                Some(response) => Some(response),
                None => exec.host.decision(&prepared)?,
            }
            .ok_or_else(|| Error::DecisionRequired(path.into()))?;
            if value["choice"] != response.choice {
                return Err(Error::Invalid("decision choice changed"));
            }
            Some((key, response))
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
            let value = sink.publish(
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
            )?;
            return result(step, &call, value);
        }
        let adapter = if builtin_review(operation).is_some() || builtin_bench(operation).is_some() {
            None
        } else {
            let (adapter, declaration) = exec.host.adapter(&call)?;
            if declaration != call.pin {
                return Err(Error::Invalid(
                    "live adapter differs from pinned declaration",
                ));
            }
            Some(adapter)
        };
        let key = operation_key(exec, &frame, operation, call.pin)?;
        let effect_id = key.effect_id.clone();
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
        if !call.memory_bindings.is_empty() {
            call.memory_snapshots = if let Some((recorded, _)) = &existing_effect {
                recorded_memory_snapshots(recorded, &call.memory_bindings)?
            } else {
                capture_memory_snapshots(
                    store,
                    &call.memory_bindings,
                    exec.host.memory_snapshot_limit(&call),
                )?
            };
        }
        let consumer = consumer(&call, &step.operands["args"], exec, subject)?;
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
        let _ = adapter;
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
        let reserve = exec.with_admission(store, |store, admission, _| {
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
                err => err.into(),
            })? {
                approval::Outcome::Approved(reservation) => Ok(reservation),
                approval::Outcome::Denied => Err(Error::Invalid("decision denied effect")),
            }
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
            ..
        }) = journal
        else {
            return Err(Error::AdapterUnavailable(operation.into()));
        };
        let adapter = if builtin_review(operation).is_some() || builtin_bench(operation).is_some() {
            None
        } else {
            let (adapter, declaration) = exec.host.adapter(&call)?;
            if declaration != call.pin {
                return Err(Error::Invalid(
                    "live adapter differs from pinned declaration",
                ));
            }
            Some(adapter)
        };
        exec.authorize(&call)?;
        let already_launched = store.launch_recorded(&effect.key)?;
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
        let launch = exec.with_admission(store, |store, admission, remaining| {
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
        });
        let launch = match launch {
            Err(Error::Store(crate::storage::Error::GrantExpired)) => {
                return self.expire_grant_call(ops, step, &nested, &frame, journal);
            }
            other => other?,
        };
        if !launch
            && call.pool_target.is_none()
            && let Some(bytes) = store.remote_target(&effect.key)?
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
                    exec.with_admission(store, |store, admission, remaining| {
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
                    })?;
                }
                call.local_launch_lock = pool_lease
                    .as_ref()
                    .and_then(|lease| lease.local_launch_lock());
                match adapter.dispatch_with_usage(&call, &effect) {
                    Ok(value) => value,
                    Err(source) => {
                        if let Some(usage) = observed_failure_usage(&source) {
                            store.record_provider_failure(&effect.key, usage)?;
                        } else {
                            store.note_unknown(&effect.key)?;
                        }
                        return Err(Error::UncertainDispatch {
                            frame: frame.as_str().into(),
                            source: Box::new(source),
                        });
                    }
                }
            }
            (Some(adapter), false) => {
                if let Some((_, EffectState::Completed(bytes))) = store.effect(&effect.key)? {
                    return result(step, &call, serde_json::from_slice(&bytes)?);
                }
                if let Some(timeout) = step.operands["timing"]["reconcile_timeout_ms"]
                    .as_u64()
                    .filter(|ms| *ms > 0)
                {
                    call.timeout = call.timeout.min(Duration::from_millis(timeout));
                }
                match adapter.reconcile_with_usage(&call, &effect) {
                    Ok((Observation::Completed(value), usage)) => (value, usage),
                    Ok((Observation::Unknown | Observation::ReadFailed, _)) => {
                        store.note_unknown(&effect.key)?;
                        if let Some((_, EffectState::Completed(bytes))) =
                            store.effect(&effect.key)?
                        {
                            return result(step, &call, serde_json::from_slice(&bytes)?);
                        }
                        return Err(Error::UnknownOutcome(frame.as_str().into()));
                    }
                    Err(source) => {
                        if let Some(usage) = observed_failure_usage(&source) {
                            store.record_provider_failure(&effect.key, usage)?;
                        }
                        return Err(source);
                    }
                }
            }
            (None, _) => {
                // These deterministic reads can be recomputed after a crash
                // between claiming the launch and recording completion.
                if builtin_bench(operation).is_some() {
                    let value = exec.with_admission(store, |store, _, _| {
                        exec.authorize(&call)?;
                        super::bench::dispatch(ops, state, store, exec, &call)
                    })?;
                    (value, None)
                } else {
                    let (value, evidence) = exec.with_admission(store, |store, _, _| {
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
                    (value, None)
                }
            }
        };
        let validation = match operation {
            super::bench::RUN_SUITE => super::bench::verify_run_suite(exec, &call, &mut value),
            super::bench::RUN_PATCH => {
                super::bench::verify_run_patch(step, exec, &call, &mut value)
            }
            super::bench::TRIAGE_UNTRUSTED => {
                super::bench::verify_triage_output(step, &call, &value, endorsement.is_some())
            }
            _ => Ok(()),
        };
        let outcome = validation.and_then(|()| {
            let bytes = canonical(&value)?;
            Ok((bytes, result(step, &call, value)?))
        });
        drop(pool_lease);
        match outcome {
            Ok((bytes, transition)) => {
                store.complete_operation(&effect, bytes, usage)?;
                Ok(transition)
            }
            Err(err) => {
                if let Some(usage) = usage {
                    store.record_provider_failure(&effect.key, usage)?;
                } else {
                    store.note_unknown(&effect.key)?;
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
    let effect_id = hash(&canonical(&json!([
        "afl/effect@1",
        exec.run.pin_digest,
        exec.run.run_id,
        frame.as_str(),
        operation
    ]))?);
    Ok(EffectKey {
        authority_instance_id: pin.authority_instance_id.clone(),
        effect_id,
    })
}

fn make_call<'a>(
    exec: &Execution<'a>,
    step: Step<'a>,
    state: &State,
    frame: &'a FrameKey,
    arguments: &'a Value,
) -> Result<Call<'a>> {
    let operation = string(&step.operands["operation"])?;
    let (pin, kind, provider) = if step.operands["harness"] == "afl-harness@1" {
        let provider = string(&arguments["provider"])?;
        (
            exec.pin.providers.get(provider),
            DispatchKind::Provider,
            Some(provider),
        )
    } else {
        let kind = if afl_ir::is_remote_mutation(operation) {
            DispatchKind::RemoteMutation
        } else {
            DispatchKind::Local
        };
        (exec.pin.operations.get(operation), kind, None)
    };
    let pin = pin.ok_or_else(|| Error::AdapterUnavailable(operation.into()))?;
    if (pin.kind != kind
        && !(kind == DispatchKind::Local
            && pin.kind == DispatchKind::ReadOnlyObservation
            && afl_ir::is_monitor_watch(operation)))
        || pin.authority_instance_id.is_empty()
        || !af_contracts::is_digest(&pin.adapter_digest)
        || kind == DispatchKind::Provider
            && (pin.ceiling.cost_microusd == 0 || pin.ceiling.tokens == 0)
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
        cancellation: exec.host.cancellation(),
        tools: step.operands["tools"].as_array().map_or(&[], Vec::as_slice),
        memory_bindings,
        memory_snapshots: Vec::new(),
        read_only,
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
        .ok_or(Error::Invalid("missing reserved memory snapshots"))?;
    let snapshots: Vec<AgentMemorySnapshot> = serde_json::from_value(raw.clone())
        .map_err(|_| Error::Invalid("reserved memory snapshots"))?;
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
        repository: string(&git["repository"])?.into(),
        base: string(&git["base"])?.into(),
        head: string(&git["head"])?.into(),
        cumulative_diff_digest: string(&git["cumulative_diff_digest"]["$digest"])?.into(),
        changed_paths: serde_json::from_value(git["changed_paths"].clone())?,
    })
}

fn consumer(
    call: &Call<'_>,
    fields: &Value,
    exec: &Execution<'_>,
    recorded: Option<approval::GitSubject>,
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
        let subject = match recorded {
            Some(subject) => subject,
            None => exec.host.git_subject(call)?,
        };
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

fn result(step: Step<'_>, call: &Call<'_>, value: Value) -> Result<Control> {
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
    bindable(&step.operands["result_type"], &value)?.signing_bytes()?;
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
            "Duration" => Bindable::Duration(number()?),
            "Timestamp" => Bindable::Timestamp(number()?),
            "Principal" => Bindable::Principal(text()?),
            "Identifier" | "Provider" => Bindable::Identifier(text()?),
            "Digest" => Bindable::Digest(text()?),
            "@af/git@1.Sha" => {
                let sha = text()?;
                let raw_hex = matches!(sha.len(), 40 | 64)
                    && sha
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !(raw_hex || afl_ir::valid_git_sha(&sha)) {
                    return Err(invalid);
                }
                Bindable::Text(sha)
            }
            "ArtifactRef" => Bindable::ArtifactRef(text()?),
            "Uri" | "@std/types@1.Url" => Bindable::Uri(text()?),
            "@af/git@1.RepoSlug" => {
                let repo = text()?;
                if !repo.split_once('/').is_some_and(|(owner, name)| {
                    [owner, name].iter().all(|part| {
                        !matches!(*part, "" | "." | "..")
                            && part
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                    })
                }) {
                    return Err(invalid);
                }
                Bindable::Text(repo)
            }
            "Text"
            | "@af/git@1.Branch"
            | "@std/types@1.Email"
            | "@std/types@1.Slug"
            | "@std/types@1.DateIso" => Bindable::Text(text()?),
            _ => return Err(invalid),
        },
        "list" => Bindable::List(
            array(value)?
                .iter()
                .map(|item| bindable(spec, item))
                .collect::<Result<_>>()?,
        ),
        "optional" if value.is_null() => Bindable::Optional(None),
        "optional" => Bindable::Optional(Some(Box::new(bindable(spec, &value["some"])?))),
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
                    .map(|(name, ty)| Ok((name.clone(), bindable(ty, &value[name])?)))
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
        error => Error::Reference(error.to_string()),
    }
}

/// Execute one logical poll using separately reserved, bounded read attempts.
pub(super) fn dispatch_watch_call(
    reducer: &Reducer,
    watch: &Value,
    state: &State,
    monitor_frame: &FrameKey,
    epoch: &MonitorEpochState,
    journal: &mut Journal<'_, '_>,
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
    let poll_frame = FrameKey::new(format!(
        "{}#poll@{}",
        monitor_frame.as_str(),
        epoch.poll_count
    ))?;

    let arguments = reducer.values(&watch["arguments"], state)?;
    let mut call = Call {
        frame: &poll_frame,
        operation,
        arguments: &arguments,
        provider: None,
        pin,
        timeout: Duration::from_millis(timeout_ms),
        cancellation: exec.host.cancellation(),
        tools: &[],
        memory_bindings: Vec::new(),
        memory_snapshots: Vec::new(),
        read_only: true,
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
    let consumer = consumer(&call, &watch["arguments"], exec, None)?;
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

        let reserve = exec.with_admission(store, |store, _, _| {
            Ok(store.reserve_operation(&effect, budget)?)
        })?;
        let saved = store.watch_attempt(&effect.key)?;
        if let Reservation::Replay(EffectState::Completed(bytes)) = reserve {
            adapter.discard_watch_evidence(&effect);
            return replay(
                &bytes,
                saved
                    .started
                    .ok_or(Error::Invalid("watch observation time"))?,
            );
        }
        let admit = |admission: &approval::Admission<'_>, remaining| -> Result<Duration> {
            check_retention(admission.now_ms, retries - attempt)?;
            exec.authorize(&call)?;
            Ok(Duration::from_millis(timeout_ms).min(remaining))
        };
        if saved.started.is_none() {
            let now = exec.host.clock()?.evidence;
            let prepared = exec.with_admission(store, |store, admission, remaining| {
                admit(admission, remaining)?;
                Ok(store.claim_watch_launch(&effect.key, now.utc_lower_ms)?)
            })?;
            if prepared {
                adapter.watch_prepared();
            }
        }
        let saved = store.watch_attempt(&effect.key)?;
        let retry_at = if let Some(at) = saved.retry_at {
            adapter.discard_watch_evidence(&effect);
            at
        } else {
            let started = saved
                .started
                .ok_or(Error::Invalid("watch observation time"))?;
            if let Some(result) = saved.result {
                let observation = replay(&result.bytes, started)?;
                store.complete_operation(&effect, result.bytes, result.usage)?;
                adapter.discard_watch_evidence(&effect);
                return Ok(observation);
            }
            if let Some((_, EffectState::Completed(bytes))) = store.effect(&effect.key)? {
                adapter.discard_watch_evidence(&effect);
                return replay(&bytes, started);
            }

            let (timeout, dispatch) =
                exec.with_admission(store, |store, admission, remaining| {
                    let timeout = admit(admission, remaining)?;
                    Ok((timeout, store.claim_watch_dispatch(&effect.key)?))
                })?;
            call.timeout = timeout;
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
                    store.note_unknown(&effect.key)?;
                    return Err(Error::UncertainDispatch {
                        frame: poll_frame.as_str().into(),
                        source: Box::new(source),
                    });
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
                        store.note_unknown(&effect.key)?;
                        return Err(err);
                    }
                    let bytes = canonical(&value)?;
                    store.record_watch_result(&effect.key, &bytes, usage)?;
                    adapter.watch_receipt_recorded(&effect);
                    store.complete_operation(&effect, bytes, usage)?;
                    return Ok((value, started));
                }
                Observation::Unknown => {
                    store.note_unknown(&effect.key)?;
                    if let Some((_, EffectState::Completed(bytes))) = store.effect(&effect.key)? {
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
                    store.record_watch_failure(&effect.key, &at, usage)?;
                    adapter.watch_receipt_recorded(&effect);
                    at
                }
            }
        };
        if attempt == retries {
            return Err(Error::WatchReadFailed(poll_frame.as_str().into()));
        }
        exec.time(store)?;
        if !poll_is_due(&retry_at, &exec.host.clock()?.evidence)? {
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
}
