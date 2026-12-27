//! Read-only source binding replay for migration. The normal reducer walks the
//! original control flow and captures hook state at registration.

use std::cell::RefCell;

use afl_ir::{Ir, OwnerGroups};

use super::{
    Checkpoint, Cleanup, Control, Error, Program, Reducer, Result, RunBinding, State, Step,
    effects::inline_approval, execution::AdmittedExecution, is_step_hook_event,
    read_step_hook_filter, record_teardown_failure, step_hook_in_scope,
};
use crate::{
    approval, publication,
    storage::{EffectRequest, EffectState, FrameKey, RunEffectRecord, Store},
};

pub(crate) const VERIFY_GOAL: &str = "@af/review@1.verify_goal@1";
const REACHED_CALL: &str = "completed the source call binding replay";

/// Original execution inputs, policy, environment and owner groups authenticated
/// by the embedding host against the source run's pin and requester.
#[derive(Clone, Copy, Debug)]
pub struct SourceExecution<'a> {
    pub binding: AdmittedExecution<'a>,
    pub owners: &'a OwnerGroups,
    /// Exact input bytes when the host pins their transport encoding.
    pub inputs_bytes: Option<&'a [u8]>,
}

pub(super) struct BindingReplay<'a> {
    pub(super) source: &'a SourceExecution<'a>,
    pub(super) store: &'a Store,
    pub(super) effects: &'a [RunEffectRecord],
    pub(super) target: &'a EffectRequest,
    pub(super) obligations: RefCell<Vec<FrameKey>>,
    pub(super) cleanups: RefCell<Vec<Cleanup>>,
    pub(super) hooks: RefCell<Vec<(String, String, State)>>,
}

impl BindingReplay<'_> {
    fn supports_step_hook(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        frame: &FrameKey,
        event: &str,
    ) -> Result<bool> {
        let run_id = &self.source.binding.run.run_id;
        if step.opcode == "call"
            && let Some(approval) = inline_approval(ops, step)
        {
            let Some(bytes) = self
                .store
                .checkpoint(run_id, &state.frame(approval.path)?)?
            else {
                return Ok(false);
            };
            if !matches!(Checkpoint::decode(&bytes)?.control, Control::Bind(value) if value["choice"] == "approve")
            {
                return Ok(false);
            }
        }
        if event == "on_step_start" {
            return Ok(true);
        }
        if let Some(bytes) = self.store.checkpoint(run_id, frame)? {
            return Ok(event == "on_step_complete"
                && !matches!(
                    Checkpoint::decode(&bytes)?.control,
                    Control::Cancelled(_) | Control::Escalated(_)
                ));
        }
        let completed = step.opcode == "call"
            && self.effects.iter().any(|effect| {
                &effect.request.frame == frame && matches!(effect.state, EffectState::Completed(_))
            });
        // The error phase also needs an occurrence checkpoint from the live reducer.
        Ok(completed == (event == "on_step_complete"))
    }
}

impl SourceExecution<'_> {
    pub(crate) fn check_consumer(
        &self,
        store: &Store,
        ir: &Ir,
        effects: &[RunEffectRecord],
        target: &EffectRequest,
    ) -> Result<()> {
        let binding = self.binding;
        let run = binding.run;
        if approval::recorded_run(store, &run.run_id)? != *run || run.workflow != ir.workflow_id {
            return Err(Error::PinMismatch);
        }
        let canonical_inputs;
        let input_bytes = if let Some(bytes) = self.inputs_bytes {
            if serde_json::from_slice::<serde_json::Value>(bytes)? != *binding.inputs {
                return Err(Error::PinMismatch);
            }
            bytes
        } else {
            canonical_inputs = approval::encoding::canonical(binding.inputs)?;
            &canonical_inputs
        };
        if approval::encoding::hash(input_bytes) != run.inputs_digest {
            return Err(Error::PinMismatch);
        }
        let mut state = Program::bind_ir(
            ir,
            binding.inputs,
            binding.policy,
            binding.env,
            Some(RunBinding::Admitted(run)),
        )?;
        state.bind_owners(self.owners)?;
        let ops = ir.opcodes.iter().map(Step::from).collect::<Vec<_>>();
        let reducer = Reducer {
            replay: Some(BindingReplay {
                source: self,
                store,
                effects,
                target,
                obligations: RefCell::new(Vec::new()),
                cleanups: RefCell::new(Vec::new()),
                hooks: RefCell::new(Vec::new()),
            }),
        };
        reducer.replay_to_consumer(&ops, &mut state)
    }
}

impl Reducer<'_> {
    fn replay_to_consumer(&self, ops: &[Step<'_>], state: &mut State) -> Result<()> {
        let terminal = match self.block(ops, "", state, &mut None) {
            Err(Error::Invalid(REACHED_CALL)) => return Ok(()),
            Err(error) if error.stops_teardown() => return Err(error),
            terminal => terminal,
        };
        let replay = self.replay.as_ref().expect("binding replay");
        replay
            .hooks
            .borrow_mut()
            .retain(|(_, event, _)| !is_step_hook_event(event));
        let run_id = &replay.source.binding.run.run_id;
        for frame in replay.obligations.borrow().iter() {
            if replay
                .store
                .obligation_settled(run_id, frame)?
                .unwrap_or(false)
            {
                state.settled_obligations.insert(frame.clone());
            }
        }
        let pop_cleanup = || replay.cleanups.borrow_mut().pop();
        let mut first_failure = None;
        while let Some(Cleanup { path, mut captured }) = pop_cleanup() {
            captured.settled.extend(state.settled.iter().cloned());
            captured
                .settled_obligations
                .extend(state.settled_obligations.iter().cloned());
            match self.cleanup(ops, &path, &mut captured, &mut None) {
                Err(Error::Invalid(REACHED_CALL)) => return Ok(()),
                result => record_teardown_failure(&mut first_failure, result)?,
            }
        }
        if matches!(terminal?, Control::Next)
            && let Some(error) = first_failure
        {
            return Err(error);
        }
        Err(Error::Invalid(
            "source call was not reached during binding replay",
        ))
    }

    pub(super) fn replay_frame(
        &self,
        replay: &BindingReplay<'_>,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &mut State,
        frame: &FrameKey,
    ) -> Result<Option<Control>> {
        let target = replay.target.frame.as_str();
        if frame == &replay.target.frame {
            if step.opcode != "call" {
                return Err(Error::Invalid("source effect opcode"));
            }
            self.replay_call(replay, ops, step, state, replay.target)?;
            return Err(Error::Invalid(REACHED_CALL));
        }

        // A completed container checkpoint can hide the call being validated.
        // Descend only into containers that can enclose the exact runtime frame.
        if let Some(tail) = target.strip_prefix(frame.as_str()) {
            let hook = tail.split_once("/$hook/").and_then(|(suffix, body)| {
                if suffix.is_empty() && step.opcode == "decide" {
                    return Some(("on_decision_requested", body));
                }
                let event = suffix.strip_prefix("/$")?;
                (step.is_step()
                    && state.hook_trigger.is_none()
                    && state.decision_hook.is_none()
                    && is_step_hook_event(event))
                .then_some((event, body))
            });
            if let Some((event, body)) = hook {
                let step_id = step.path.rsplit('/').next().expect("step path");
                let decision = event == "on_decision_requested";
                if !decision && !replay.supports_step_hook(ops, step, state, frame, event)? {
                    return Err(Error::Invalid("source step hook phase"));
                }
                let hooks = replay.hooks.borrow().clone();
                for (path, kind, mut captured) in hooks {
                    if kind != event {
                        continue;
                    }
                    let registration = captured.frame(&path)?;
                    if !decision && !step_hook_in_scope(&registration, frame) {
                        continue;
                    }
                    let prefix = registration
                        .as_str()
                        .strip_prefix("fk1:")
                        .expect("frame key");
                    if body
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('/'))
                    {
                        if decision {
                            self.decision_hook(ops, &path, captured, frame, step_id, &mut None)?;
                        } else {
                            let hook = ops
                                .iter()
                                .find(|op| op.path == path && op.opcode == "hook")
                                .ok_or(Error::Invalid("registered step hook"))?;
                            if !hook.operands["target"].is_null()
                                && hook.operands["target"] != step_id
                            {
                                continue;
                            }
                            captured.hook_trigger =
                                Some(FrameKey::new(format!("{}/${event}", frame.as_str()))?);
                            let run_id = &replay.source.binding.run.run_id;
                            if !hook.operands["filter"].is_null() {
                                let filter = captured.frame(&format!("{path}/$filter"))?;
                                let bytes = replay
                                    .store
                                    .checkpoint(run_id, &filter)?
                                    .ok_or(Error::Invalid("missing step hook filter checkpoint"))?;
                                if !read_step_hook_filter(&bytes)? {
                                    continue;
                                }
                            }
                            if event == "on_error" {
                                let evidence = captured.frame(&format!("{path}/$error"))?;
                                if replay.store.checkpoint(run_id, &evidence)?.as_deref()
                                    != Some(b"true")
                                {
                                    return Err(Error::Invalid(
                                        "missing step hook error checkpoint",
                                    ));
                                }
                            }
                            if !matches!(
                                self.block(ops, &path, &mut captured, &mut None)?,
                                Control::Next
                            ) {
                                return Err(Error::Invalid("step hook exit"));
                            }
                        }
                    }
                }
                return Err(Error::Invalid(if decision {
                    "source decision hook was not reached during binding replay"
                } else {
                    "source step hook was not reached during binding replay"
                }));
            }
            if tail.starts_with(['/', '@']) {
                if step.opcode == "call" {
                    self.call_state(ops, step, &mut state.clone(), &mut None)?;
                } else if matches!(
                    step.opcode,
                    "branch" | "match" | "subflow" | "parallel" | "revise" | "for" | "for_each"
                ) {
                    return Ok(None);
                }
            }
        }

        if let Some(bytes) = replay
            .store
            .checkpoint(&replay.source.binding.run.run_id, frame)?
        {
            let checkpoint = Checkpoint::decode(&bytes)?;
            replay
                .obligations
                .borrow_mut()
                .extend(checkpoint.obligations.into_iter().map(|item| item.frame));
            replay.cleanups.borrow_mut().extend(checkpoint.cleanups);
            state.exit_bench_roots = checkpoint.exit_bench_roots;
            return Ok(Some(checkpoint.control));
        }

        // A predecessor in the hook may itself have stopped after completing
        // its effect and before writing its frame. Use its validated result in
        // memory, leaving reconstruction to the fenced cutover transaction.
        if step.opcode == "call"
            && let Some(effect) = replay
                .effects
                .iter()
                .find(|effect| &effect.request.frame == frame)
            && let EffectState::Completed(bytes) = &effect.state
        {
            let run = replay.source.binding.run;
            if publication::owns_effect(&run.pin_digest, &effect.request) {
                self.replay_call(replay, ops, step, state, &effect.request)?;
                let value = publication::completed_replay(
                    replay.store,
                    &run.pin_digest,
                    &run.workflow,
                    &effect.request,
                    bytes,
                )
                .map_err(|error| Error::Reference(error.to_string()))?;
                let bytes = approval::encoding::canonical(&value)?;
                return super::effects::replay_result(step, &bytes).map(Some);
            }
            if state.decision_hook.is_some()
                || state.hook_trigger.is_some()
                || step.operands["operation"] == VERIFY_GOAL
            {
                self.replay_call(replay, ops, step, state, &effect.request)?;
                return super::effects::replay_result(step, bytes).map(Some);
            }
        }
        Ok(None)
    }
    fn replay_call(
        &self,
        replay: &BindingReplay<'_>,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        effect: &EffectRequest,
    ) -> Result<()> {
        let mut nested = state.clone();
        nested.path = step.path.into();
        if self
            .call_state(ops, step, &mut nested, &mut None)?
            .is_some()
        {
            return Err(Error::Invalid(
                "completed source call without inline approval",
            ));
        }
        let source = replay.source;
        if publication::owns_effect(&source.binding.run.pin_digest, effect) {
            let pin = &step.operands["endorse_with"];
            let path = super::string(&pin["ref"])?;
            let vote = self.eval(pin, &nested)?;
            let key = crate::storage::DecisionKey {
                run_id: source.binding.run.run_id.clone(),
                frame: nested.frame(path)?,
                step_id: path.rsplit('/').next().expect("step path").into(),
                nonce: super::string(&vote["$nonce"])?.into(),
            };
            let choice = if effect.consumer.op_id == publication::OPEN {
                "open_pr"
            } else {
                "merge"
            };
            if vote["choice"] != choice
                || replay.store.effect_decision(&effect.key)?.as_ref() != Some(&key)
            {
                return Err(Error::Invalid(
                    "publication decision differs from pinned source call",
                ));
            }
        }
        self.check_replayed_consumer(step, &nested, source, effect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        approval::encoding::{canonical, hash},
        reducer::execution::{AdmittedExecution, ExecutionPolicy},
        storage::{ConsumerBinding, EffectKey, Store},
    };
    use serde_json::json;

    #[test]
    fn binding_replay_descends_into_completed_for_fold() {
        check_binding_replay(ReplayCase::Fold);
    }

    #[test]
    fn binding_replay_restores_cleanups_and_continues_past_a_trap() {
        check_binding_replay(ReplayCase::Cleanup);
    }

    #[test]
    fn binding_replay_gives_cleanups_live_obligation_settlement() {
        check_binding_replay(ReplayCase::SettledCleanup);
    }

    #[test]
    fn binding_replay_rejects_a_root_step_hook_effect_during_cleanup() {
        check_binding_replay(ReplayCase::ExpiredHook);
    }

    enum ReplayCase {
        Fold,
        Cleanup,
        SettledCleanup,
        ExpiredHook,
    }

    fn check_binding_replay(case: ReplayCase) {
        let with_cleanups = matches!(case, ReplayCase::Cleanup | ReplayCase::SettledCleanup);
        let with_obligations = matches!(case, ReplayCase::SettledCleanup);
        let expired_hook = matches!(case, ReplayCase::ExpiredHook);
        let source_afl = r#"afl 1
import "@std/notify@1" as notify

workflow fold_replay {
  inputs {
    items: List<Text>
    owner: Principal within policy.allowed_recipients
  }
  policy {
    allowed_recipients: List<Principal>
  }
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  step total = for item in in.items acc count: Int = 0 with (max_items: 4) {
    step ping = call notify.send@1(
      recipient: in.owner
      message: item
      timeout: 30s
      retries: 0
    )
    emit count + 1
  }
  outputs { total: total }
}
"#;
        let compiled = afl_ir::compile("fold_replay.afl", source_afl).unwrap();
        let mut ir = compiled.ir;
        if with_cleanups {
            let call = ir
                .opcodes
                .iter_mut()
                .find(|op| op.path == "total/ping")
                .unwrap();
            call.path = "finish/ping".into();
            call.operands["args"]["message"]["expression"] = json!({"literal": "b"});
            ir.opcodes.push(
                serde_json::from_value(json!({
                    "path": "trap/fail", "op": "let",
                    "operands": {"expression": {"ref": "missing"}},
                }))
                .unwrap(),
            );
        }
        if expired_hook {
            let mut call = ir
                .opcodes
                .iter()
                .find(|op| op.path == "total/ping")
                .cloned()
                .unwrap();
            call.path = "starting/ping".into();
            call.operands["args"]["message"]["expression"] = json!({"literal": "b"});
            ir.opcodes = serde_json::from_value(json!([
                {"path": "starting", "op": "hook", "operands": {
                    "event": "on_step_start", "target": "read", "workflow": "fold_replay"
                }},
                call,
                {"path": "finish", "op": "cleanup", "operands": {"on": "always"}},
                {"path": "finish/read", "op": "branch", "operands": {
                    "subject": {"expression": {"literal": true}}, "arms": []
                }}
            ]))
            .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("fold_replay.sqlite")).unwrap();
        let inputs = json!({"items": ["a", "b"], "owner": "principal:owner@example.com"});
        let policy_val = json!({"allowed_recipients": ["principal:owner@example.com"]});
        let empty = json!({});
        let operation = "@std/notify@1.send@1";
        let adapter_digest = hash(b"notify-adapter");
        let policy: ExecutionPolicy = serde_json::from_value(json!({
            "origin": {"boot_id": "boot", "boot_ms": 0, "utc_lower_ms": 1_700_000_000_000i64, "utc_upper_ms": 1_700_000_000_000i64},
            "max_slew_ppm": 100500,
            "run_ceiling": {"cost_microusd": 0, "tokens": 0},
            "operations": {
                operation: {
                    "adapter_digest": adapter_digest,
                    "authority_instance_id": "notify-adapter",
                    "kind": "local",
                    "ceiling": {"cost_microusd": 0, "tokens": 0}
                }
            },
            "providers": {}
        }))
        .unwrap();
        let run = approval::RunContext {
            pin_digest: hash(b"pin"),
            trust_digest: hash(b"trust"),
            trust_serial: 1,
            workflow: "fold_replay".into(),
            run_id: "run-fold-replay".into(),
            repository: "local/example".into(),
            inputs_digest: hash(&canonical(&inputs).unwrap()),
            on_behalf_of: "principal:owner@example.com".into(),
            started_by: "principal:owner@example.com".into(),
        };
        let header = crate::storage::RunHeader {
            pin_digest: run.pin_digest.clone(),
            bytes: b"fold-replay-header".to_vec(),
        };
        store.record_run(&run.run_id, &header).unwrap();

        let mut state = Program::bind_ir(
            &ir,
            &inputs,
            &policy_val,
            &empty,
            Some(RunBinding::Admitted(&run)),
        )
        .unwrap();
        state.bind_owners(&OwnerGroups::default()).unwrap();
        if with_obligations {
            let opcode = |path: &str, op: &str, operands: serde_json::Value| {
                serde_json::from_value::<afl_ir::Opcode>(json!({
                    "path": path, "op": op, "operands": operands,
                }))
                .unwrap()
            };
            let live = vec![
                opcode(
                    "outer",
                    "obligation",
                    json!({"name": "outer", "on": "always"}),
                ),
                opcode(
                    "chosen",
                    "branch",
                    json!({
                        "subject": {"expression": {"literal": true}},
                        "arms": [{"body": "chosen/body", "guard": {"literal": true}}],
                    }),
                ),
                opcode(
                    "chosen/body/inner",
                    "obligation",
                    json!({"name": "inner", "on": "always"}),
                ),
                opcode("finish", "cleanup", json!({"on": "always"})),
                opcode(
                    "chosen/body/end",
                    "emit",
                    json!({"expression": {"literal": true}}),
                ),
            ];
            let rest = std::mem::replace(&mut ir.opcodes, live);
            let program = Program {
                ir,
                closure_digest: String::new(),
            };
            assert_eq!(
                program
                    .reduce(&mut store, &run.run_id, state.clone(), None, None)
                    .unwrap(),
                crate::reducer::Outcome::Succeeded(json!({}))
            );
            ir = program.ir;
            ir.opcodes.push(opcode(
                "finish/check_settlement",
                "require",
                json!({
                    "condition": {"settled": "outer"},
                    "failure": {"action": "cancel", "reason": {"literal": "unsettled"}},
                }),
            ));
            ir.opcodes.extend(rest);
        }
        let cleanups = if with_cleanups && !with_obligations {
            vec![
                Cleanup {
                    path: "finish".into(),
                    captured: state.clone(),
                },
                Cleanup {
                    path: "trap".into(),
                    captured: state.clone(),
                },
            ]
        } else {
            Vec::new()
        };
        let fold_cp = serde_json::to_vec(&Checkpoint {
            schema: if !cleanups.is_empty() {
                crate::reducer::CHECKPOINT_SCHEMA_WITH_CLEANUPS
            } else {
                crate::reducer::CHECKPOINT_SCHEMA
            }
            .into(),
            control: Control::Bind(json!(2)),
            deferred_writes: None,
            obligations: Vec::new(),
            drain_hooks: Vec::new(),
            exit_bench_roots: std::collections::BTreeMap::new(),
            cleanups,
        })
        .unwrap();
        store
            .record_checkpoint(&run.run_id, &FrameKey::new("fk1:total").unwrap(), &fold_cp)
            .unwrap();
        let iter0_cp = serde_json::to_vec(&Checkpoint {
            schema: crate::reducer::CHECKPOINT_SCHEMA.into(),
            control: Control::Bind(json!({})),
            deferred_writes: None,
            obligations: Vec::new(),
            drain_hooks: Vec::new(),
            exit_bench_roots: std::collections::BTreeMap::new(),
            cleanups: Vec::new(),
        })
        .unwrap();
        store
            .record_checkpoint(
                &run.run_id,
                &FrameKey::new("fk1:total@0/ping").unwrap(),
                &iter0_cp,
            )
            .unwrap();

        let target_frame = FrameKey::new(if expired_hook {
            "fk1:finish/read/$on_step_start/$hook/starting/ping"
        } else if with_cleanups {
            "fk1:finish/ping"
        } else {
            "fk1:total@1/ping"
        })
        .unwrap();
        let effect_id = crate::reducer::effects::operation_effect_id(
            &run.pin_digest,
            &run.run_id,
            &target_frame,
            operation,
        )
        .unwrap();
        let binding = json!({
            "business_args": {
                "message": "b",
                "recipient": {"$principal": "principal:owner@example.com"},
            },
            "consumer_frame": target_frame.as_str(),
            "git": null,
            "repository": "local/example",
            "workflow": "fold_replay",
        });
        let target = EffectRequest {
            key: EffectKey {
                authority_instance_id: "notify-adapter".into(),
                effect_id: effect_id.clone(),
            },
            run_id: run.run_id.clone(),
            frame: target_frame,
            idempotency_key: effect_id,
            consumer: ConsumerBinding {
                op_id: operation.into(),
                args_jcs: canonical(&binding).unwrap(),
            },
        };
        let owners = OwnerGroups::default();
        let source_exec = SourceExecution {
            binding: AdmittedExecution {
                run: &run,
                inputs: &inputs,
                policy: &policy_val,
                env: &empty,
                execution: &policy,
            },
            owners: &owners,
            inputs_bytes: None,
        };
        let ops = ir.opcodes.iter().map(Step::from).collect::<Vec<_>>();
        let reducer = Reducer {
            replay: Some(BindingReplay {
                source: &source_exec,
                store: &store,
                effects: &[],
                target: &target,
                obligations: RefCell::new(Vec::new()),
                cleanups: RefCell::new(Vec::new()),
                hooks: RefCell::new(if expired_hook {
                    // Exercise teardown with a registration already present at root entry.
                    vec![("starting".into(), "on_step_start".into(), state.clone())]
                } else {
                    Vec::new()
                }),
            }),
        };
        let result = reducer.replay_to_consumer(&ops, &mut state);
        if expired_hook {
            assert!(matches!(
                result,
                Err(Error::Invalid(
                    "source step hook was not reached during binding replay"
                ))
            ));
            return;
        }
        result.unwrap();
        if with_obligations {
            assert!(
                state
                    .settled_obligations
                    .contains(&FrameKey::new("fk1:chosen/body/inner").unwrap())
            );
        }
    }
}
