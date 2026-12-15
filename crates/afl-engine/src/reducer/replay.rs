//! Read-only source binding replay for migration. The normal reducer walks the
//! original control flow and captures hook state at registration.

use std::cell::RefCell;

use afl_ir::{Ir, OwnerGroups};

use super::{
    CHECKPOINT_SCHEMA, Checkpoint, Control, Error, Program, Reducer, Result, State, Step,
    execution::AdmittedExecution,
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
    source: &'a SourceExecution<'a>,
    store: &'a Store,
    effects: &'a [RunEffectRecord],
    target: &'a EffectRequest,
    pub(super) cleanups: RefCell<Vec<(String, State)>>,
    pub(super) hooks: RefCell<Vec<(String, State)>>,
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
        let mut state = Program::bind_ir(ir, binding.inputs, binding.policy, binding.env)?;
        state.bind_actor(run, self.owners)?;
        let ops = ir.opcodes.iter().map(Step::from).collect::<Vec<_>>();
        let reducer = Reducer {
            replay: Some(BindingReplay {
                source: self,
                store,
                effects,
                target,
                cleanups: RefCell::new(Vec::new()),
                hooks: RefCell::new(Vec::new()),
            }),
        };
        let result = (|| {
            reducer.block(&ops, "", &mut state, &mut None)?;
            let cleanups = reducer
                .replay
                .as_ref()
                .expect("binding replay")
                .cleanups
                .take();
            for (path, mut captured) in cleanups.into_iter().rev() {
                if !matches!(
                    reducer.block(&ops, &path, &mut captured, &mut None)?,
                    Control::Next
                ) {
                    return Err(Error::Invalid("workflow cleanup exit"));
                }
            }
            Ok(())
        })();
        match result {
            Err(Error::Invalid(REACHED_CALL)) => Ok(()),
            Err(error) => Err(error),
            Ok(()) => Err(Error::Invalid(
                "source call was not reached during binding replay",
            )),
        }
    }
}

impl Reducer<'_> {
    pub(super) fn replay_frame(
        &self,
        replay: &BindingReplay<'_>,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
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
            if step.opcode == "decide"
                && let Some(body) = tail.strip_prefix("/$hook/")
            {
                let step_id = step.path.rsplit('/').next().expect("decision path");
                let hooks = replay.hooks.borrow().clone();
                for (path, captured) in hooks {
                    let registration = captured.frame(&path)?;
                    let prefix = registration
                        .as_str()
                        .strip_prefix("fk1:")
                        .expect("frame key");
                    if body
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('/'))
                    {
                        self.decision_hook(ops, &path, captured, frame, step_id, &mut None)?;
                    }
                }
                return Err(Error::Invalid(
                    "source decision hook was not reached during binding replay",
                ));
            }
            if tail.starts_with(['/', '@']) {
                if step.opcode == "call" {
                    self.call_state(ops, step, &mut state.clone(), &mut None)?;
                } else if matches!(
                    step.opcode,
                    "branch" | "match" | "subflow" | "parallel" | "revise" | "for_each"
                ) {
                    return Ok(None);
                }
            }
        }

        if let Some(bytes) = replay
            .store
            .checkpoint(&replay.source.binding.run.run_id, frame)?
        {
            let checkpoint: Checkpoint = serde_json::from_slice(&bytes)?;
            if checkpoint.schema != CHECKPOINT_SCHEMA {
                return Err(Error::Invalid("checkpoint schema"));
            }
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
            if state.decision_hook.is_some() || step.operands["operation"] == VERIFY_GOAL {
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
