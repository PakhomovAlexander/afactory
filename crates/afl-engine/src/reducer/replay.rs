//! Read-only source binding replay for migration. The normal reducer walks the
//! original control flow and captures hook state at registration.

use std::{cell::RefCell, sync::LazyLock};

use afl_ir::{Ir, OwnerGroups};
use serde_json::Value;

use super::{
    Checkpoint, Cleanup, Control, DrainHook, Error, Obligation, Program, Reducer, Result,
    RunBinding, State, Step, check_teardown_registration, decision_request_trigger,
    effects::inline_approval,
    execution::{AdmittedExecution, ExecutionPolicy},
    is_step_hook_event, read_step_hook_filter, record_teardown_failure, step_hook_in_scope,
    terminal_kind,
};
use crate::{
    approval, publication,
    storage::{
        Allowance, ClockEvidence, EffectRequest, EffectState, FrameKey, RunEffectRecord, Store,
    },
};

pub(crate) const VERIFY_GOAL: &str = "@af/review@1.verify_goal@1";
pub(super) const REACHED_CALL: &str = "completed the source call binding replay";
const UNREACHED_DECISION_HOOK: &str = "source decision hook was not reached during binding replay";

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
    pub(super) obligations: RefCell<Vec<Obligation>>,
    pub(super) drain_hooks: RefCell<Vec<DrainHook>>,
    pub(super) cleanups: RefCell<Vec<Cleanup>>,
    pub(super) hooks: RefCell<Vec<(String, String, State)>>,
    pub(super) arguments: RefCell<Option<Value>>,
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

impl BindingReplay<'_> {
    fn restore_registrations(&self, checkpoint: &mut Checkpoint) {
        self.obligations
            .borrow_mut()
            .append(&mut checkpoint.obligations);
        self.drain_hooks
            .borrow_mut()
            .append(&mut checkpoint.drain_hooks);
        self.cleanups.borrow_mut().append(&mut checkpoint.cleanups);
    }
}

static BINDINGS_ONLY: LazyLock<ExecutionPolicy> = LazyLock::new(|| ExecutionPolicy {
    origin: ClockEvidence {
        boot_id: String::new(),
        boot_ms: 0,
        utc_lower_ms: 0,
        utc_upper_ms: 0,
    },
    max_slew_ppm: 0,
    run_ceiling: Allowance {
        cost_microusd: 0,
        tokens: 0,
    },
    operations: Default::default(),
    providers: Default::default(),
});

impl<'a> SourceExecution<'a> {
    /// Supply authenticated workflow bindings for a source with no execution declaration.
    pub fn bindings_only(
        run: &'a approval::RunContext,
        inputs: &'a Value,
        policy: &'a Value,
        env: &'a Value,
        owners: &'a OwnerGroups,
        inputs_bytes: Option<&'a [u8]>,
    ) -> Self {
        Self {
            binding: AdmittedExecution {
                run,
                inputs,
                policy,
                env,
                execution: &BINDINGS_ONLY,
            },
            owners,
            inputs_bytes,
        }
    }

    pub(crate) fn has_execution(&self) -> bool {
        !std::ptr::eq(self.binding.execution, &*BINDINGS_ONLY)
    }

    pub(crate) fn check_consumer(
        &self,
        store: &Store,
        ir: &Ir,
        effects: &[RunEffectRecord],
        target: &EffectRequest,
    ) -> Result<()> {
        self.replay_arguments(store, ir, effects, target).map(drop)
    }

    pub(super) fn replay_arguments(
        &self,
        store: &Store,
        ir: &Ir,
        effects: &[RunEffectRecord],
        target: &EffectRequest,
    ) -> Result<Value> {
        let binding = self.binding;
        let run = binding.run;
        if !self.has_execution()
            || approval::recorded_run(store, &run.run_id)? != *run
            || run.workflow != ir.workflow_id
        {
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
                drain_hooks: RefCell::new(Vec::new()),
                cleanups: RefCell::new(Vec::new()),
                hooks: RefCell::new(Vec::new()),
                arguments: RefCell::new(None),
            }),
        };
        reducer.replay_to_consumer(&ops, &mut state)?;
        reducer
            .replay
            .expect("binding replay")
            .arguments
            .into_inner()
            .ok_or(Error::Invalid("missing replayed source call arguments"))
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
        let mut first_failure = None;
        let drain_frame = FrameKey::new("fk1:$drain")?;
        let kind = terminal_kind(&terminal);
        let mut drain_hooks = replay.drain_hooks.take().into_iter();
        // Follow the order of `Program::reduce`: a body can register more teardown work.
        loop {
            let result = if let Some(DrainHook { path, mut captured }) = drain_hooks.next() {
                let hook = ops
                    .iter()
                    .find(|op| op.path == path && op.opcode == "hook")
                    .ok_or_else(|| Error::Reference(path.clone()))?;
                if !hook.operands["target"].is_null()
                    && hook.operands["target"] != replay.source.binding.run.workflow
                {
                    continue;
                }
                let filter = hook
                    .operands
                    .get("filter")
                    .filter(|filter| !filter.is_null());
                let fires = match filter {
                    Some(filter) => self.eval(filter, &captured).map(|value| value == true),
                    None => Ok(true),
                };
                match fires {
                    Ok(false) => continue,
                    Ok(true) => {
                        captured.hook_trigger = Some(drain_frame.clone());
                        match self.block(ops, &path, &mut captured, &mut None) {
                            Ok(Control::Next) => Ok(()),
                            Ok(_) => Err(Error::Invalid("event hook exit")),
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                }
            } else if !replay.drain_hooks.borrow().is_empty() {
                drain_hooks = replay.drain_hooks.take().into_iter();
                continue;
            } else if let Some(obligation) = { replay.obligations.borrow_mut().pop() } {
                if obligation.on_mode != "always" && obligation.on_mode != kind {
                    continue;
                }
                check_teardown_registration(ops, &obligation.path, "obligation")?;
                self.replay_obligation(ops, replay, obligation, state)
            } else if let Some(Cleanup { path, mut captured }) =
                { replay.cleanups.borrow_mut().pop() }
            {
                captured.inherit_settlement(state);
                self.cleanup(ops, &path, &mut captured, &mut None)
            } else {
                break;
            };
            if matches!(result, Err(Error::Invalid(REACHED_CALL))) {
                return Ok(());
            }
            record_teardown_failure(&mut first_failure, result)?;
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

    fn replay_obligation(
        &self,
        ops: &[Step<'_>],
        replay: &BindingReplay<'_>,
        obligation: Obligation,
        state: &mut State,
    ) -> Result<()> {
        let Obligation {
            path,
            name,
            frame,
            mut captured,
            ..
        } = obligation;
        let run_id = &replay.source.binding.run.run_id;
        let settled = replay
            .store
            .obligation_settled(run_id, &frame)?
            .unwrap_or(false);
        let in_body = replay
            .target
            .frame
            .as_str()
            .strip_prefix(frame.as_str())
            .is_some_and(|tail| tail.starts_with('/'));
        if settled && !in_body {
            if let Some(bytes) = replay.store.checkpoint(run_id, &frame)? {
                replay.restore_registrations(&mut Checkpoint::decode(&bytes)?);
            }
        } else {
            captured.inherit_settlement(state);
            match self.block(ops, &path, &mut captured, &mut None) {
                Ok(Control::Next) => {}
                Err(error)
                    if error.stops_teardown() || matches!(error, Error::Invalid(REACHED_CALL)) =>
                {
                    return Err(error);
                }
                _ => return Err(Error::ObligationUnsettled(name)),
            }
        }
        state.settled_obligations.insert(frame);
        Ok(())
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
            *replay.arguments.borrow_mut() =
                Some(self.replay_call(replay, ops, step, state, replay.target)?);
            return Err(Error::Invalid(REACHED_CALL));
        }

        // A completed container checkpoint can hide the call being validated.
        // Descend only into containers that can enclose the exact runtime frame.
        let mut searched_decision_hook = false;
        if let Some(tail) = target.strip_prefix(frame.as_str()) {
            let hook = tail.split_once("/$hook/").and_then(|(suffix, body)| {
                if suffix.is_empty() && decision_request_trigger(step.opcode, step.operands) {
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
                let obligation_start = replay.obligations.borrow().len();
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
                    let contains_call = body
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('/'));
                    if !decision || contains_call {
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
                                    if contains_call {
                                        break;
                                    }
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
                            captured.inherit_settlement(state);
                            match self.block(ops, &path, &mut captured, &mut None)? {
                                Control::Next => {}
                                Control::Cancelled(_) | Control::Escalated(_) => break,
                                _ => return Err(Error::Invalid("step hook exit")),
                            }
                        }
                    }
                    if !decision && contains_call {
                        break;
                    }
                }
                if !decision {
                    return Err(Error::Invalid(
                        "source step hook was not reached during binding replay",
                    ));
                }
                // The decision checkpoint restores its registrations in teardown order.
                let registered_target = replay
                    .obligations
                    .borrow_mut()
                    .drain(obligation_start..)
                    .any(|obligation| {
                        target
                            .strip_prefix(obligation.frame.as_str())
                            .is_some_and(|tail| tail.starts_with('/'))
                    });
                if !registered_target {
                    return Err(Error::Invalid(UNREACHED_DECISION_HOOK));
                }
                searched_decision_hook = true;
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
            let mut checkpoint = Checkpoint::decode(&bytes)?;
            replay.restore_registrations(&mut checkpoint);
            state.exit_bench_roots = checkpoint.exit_bench_roots;
            return Ok(Some(checkpoint.control));
        }
        if searched_decision_hook {
            return Err(Error::Invalid(UNREACHED_DECISION_HOOK));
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

    pub(super) fn replay_exhaust_hooks(
        &self,
        replay: &BindingReplay<'_>,
        ops: &[Step<'_>],
        path: &str,
        state: &State,
        trigger: &FrameKey,
    ) -> Result<()> {
        let prefix = format!("{}/$hook/", trigger.as_str());
        if !replay.target.frame.as_str().starts_with(&prefix) {
            return Ok(());
        }
        let target = path.rsplit('/').next().expect("revise path");
        let hooks = replay.hooks.borrow().clone();
        for (path, kind, mut captured) in hooks
            .into_iter()
            .chain(Self::forward_exhaust_hooks(ops, path, state))
        {
            if kind != "on_exhaust" {
                continue;
            }
            let hook = ops
                .iter()
                .find(|op| op.path == path && op.opcode == "hook")
                .ok_or(Error::Invalid("registered exhaustion hook"))?;
            if !hook.operands["target"].is_null() && hook.operands["target"] != target {
                continue;
            }
            captured.path.clone_from(&path);
            if !hook.operands["filter"].is_null()
                && !self.hook_matches(ops, &path, &captured, target)?
            {
                continue;
            }
            captured.hook_trigger = Some(trigger.clone());
            captured.inherit_settlement(state);
            match self.block(ops, &path, &mut captured, &mut None)? {
                Control::Next => {}
                _ => return Err(Error::Invalid("event hook exit")),
            }
        }
        Ok(())
    }

    fn replay_call(
        &self,
        replay: &BindingReplay<'_>,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        effect: &EffectRequest,
    ) -> Result<Value> {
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
    use crate::reducer::Outcome;
    use crate::{
        approval::encoding::{canonical, hash},
        reducer::execution::{AdmittedExecution, ExecutionPolicy},
        storage::{ConsumerBinding, EffectKey, Store},
    };
    use serde_json::json;

    fn teardown_trust() -> approval::VerifiedTrust {
        use crate::approval::{KeyQuorum, TrustAnchor, VerifiedTrust};
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use ed25519_dalek::{Signer, SigningKey};

        let key = SigningKey::from_bytes(&[1; 32]);
        let public_key = format!(
            "ed25519:{}",
            af_contracts::hex::encode(key.verifying_key().as_bytes())
        );
        let quorum = || KeyQuorum {
            threshold: 1,
            keys: [("fixture".into(), public_key.clone())].into(),
        };
        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        };
        let body = format!(
            r#"
schema = "afl-trust/1"
serial = 1
expires_at = "2027-06-01T00:00:00Z"
[principals."principal:owner@example.test"]
pubkey = "{public_key}"
[owners]
owners = ["principal:owner@example.test"]
[workflows.teardown]
repositories = ["local/example"]
allowed_ops = ["@std/exec@1.run@1"]
allow_self_approval = false
quorum_group = "owners"
minimum_quorum = 1
required_groups = []
protected_paths = []
[packages."@std/exec@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
"#
        );
        let signature = URL_SAFE_NO_PAD.encode(
            key.sign(&VerifiedTrust::signing_bytes(&body).unwrap())
                .to_bytes(),
        );
        VerifiedTrust::verify(
            &format!(
                r#"{body}
[[root_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
[[policy_admin_signatures]]
signer = "fixture"
signature = "ed25519:{signature}"
"#
            ),
            &anchor,
            0,
        )
        .unwrap()
    }

    enum BindingReplayCase {
        Fold,
        Cleanups,
        Settlement,
        ExpiredDecision,
        ExpiredHook,
    }

    #[test]
    fn binding_replay_descends_into_completed_for_fold() {
        check_binding_replay(BindingReplayCase::Fold);
    }

    #[test]
    fn binding_replay_restores_cleanups_and_continues_past_a_trap() {
        check_binding_replay(BindingReplayCase::Cleanups);
    }

    #[test]
    fn binding_replay_gives_cleanups_live_obligation_settlement() {
        check_binding_replay(BindingReplayCase::Settlement);
    }

    #[test]
    fn binding_replay_reaches_the_cancel_obligation_from_a_decision_hook() {
        check_binding_replay(BindingReplayCase::ExpiredDecision);
    }

    #[test]
    fn migration_verifies_a_completed_obligation_effect() {
        for on in ["error", "cancel", "escalate"] {
            verify_teardown_effect(false, on);
        }
    }

    #[test]
    fn migration_verifies_a_completed_drain_effect() {
        verify_teardown_effect(true, "error");
    }

    fn verify_teardown_effect(drain: bool, on: &str) {
        use crate::migration::{MigrationError, VerificationInput, verify_migration};

        let trust = teardown_trust();
        let revoked = Default::default();

        let operation = "@std/notify@1.send@1";
        let (opcode, registration, frame) = if drain {
            (
                "hook",
                json!({"event": "on_drain", "workflow": "teardown"}),
                "fk1:$drain/$hook/chosen/body/notice/when_pending/body/ping",
            )
        } else {
            (
                "obligation",
                json!({"name": "notice", "on": on}),
                "fk1:chosen/body/notice/when_pending/body/ping",
            )
        };
        let ending = match on {
            "cancel" => {
                json!({"path": "fail", "op": "abort", "operands": {"expression": {"literal": "stop"}}})
            }
            "escalate" => {
                json!({"path": "fail", "op": "escalate", "operands": {"expression": {"literal": "stop"}}})
            }
            _ => {
                json!({"path": "fail", "op": "let", "operands": {"expression": {"ref": "main_failure"}}})
            }
        };
        let mut ir = afl_ir::compile(
            "teardown.afl",
            "afl 1\nworkflow teardown { outputs { done: true } }\n",
        )
        .unwrap()
        .ir;
        ir.opcodes = serde_json::from_value(json!([
            {"path": "prior", "op": "obligation", "operands": {"name": "prior", "on": "always"}},
            {"path": "first", "op": "hook", "operands": {"event": "on_drain", "workflow": "teardown"}},
            {"path": "first/trap", "op": "let", "operands": {"expression": {"ref": "drain_failure"}}},
            {"path": "chosen", "op": "branch", "operands": {
                "subject": {"expression": {"literal": true}},
                "arms": [{"body": "chosen/body", "guard": {"literal": true}}]
            }},
            {"path": "chosen/body/message", "op": "let", "operands": {"expression": {"literal": "done"}}},
            {"path": "chosen/body/cleanup", "op": "cleanup", "operands": {"on": "always"}},
            {"path": "chosen/body/notice", "op": opcode, "operands": registration},
            {"path": "chosen/body/notice/when_pending", "op": "branch", "operands": {
                "subject": {"expression": {"settled": "prior"}},
                "arms": [{"body": "chosen/body/notice/when_pending/body", "guard": {"literal": false}}]
            }},
            {"path": "chosen/body/notice/when_pending/body/ping", "op": "call", "operands": {
                "operation": operation,
                "args": {
                    "message": {"expression": {"ref": "chosen/body/message"}, "type": {"kind": "scalar", "value": "Text"}},
                    "recipient": {"expression": {"literal": "principal:owner@example.test"}, "type": {"kind": "scalar", "value": "Principal"}}
                },
                "timing": {"timeout_ms": 100},
                "result_type": {"kind": "scalar", "value": "Text"}
            }},
            {"path": "chosen/body/notice/when_pending/body/witness", "op": "let", "operands": {"expression": {"literal": true}}},
            {"path": "later", "op": "let", "operands": {"expression": {"literal": true}}},
            ending
        ]))
        .unwrap();
        ir.ir_digest.clear();
        ir.ir_digest = hash(&serde_json::to_vec(&ir).unwrap());
        let program = Program {
            ir,
            closure_digest: hash(b"closure"),
        };
        let ir = program.ir();
        let pin = serde_json::to_vec(&json!({
            "schema": "afl/pin@1", "source": "workflow.afl", "env": "env.toml",
            "trust": "trust.toml", "policy": null, "source_digest": hash(b"source"),
            "ir_digest": ir.ir_digest, "closure_digest": hash(b"closure"),
            "environment_digest": hash(b"env"), "trust_digest": trust.digest(),
            "trust_document_digest": hash(b"trust"), "policy_digest": null
        }))
        .unwrap();
        let empty = json!({});
        let run = approval::RunContext {
            pin_digest: hash(&pin),
            trust_digest: trust.digest().into(),
            trust_serial: trust.serial(),
            run_id: "source".into(),
            workflow: ir.workflow_id.clone(),
            repository: "local/example".into(),
            inputs_digest: hash(b"{}"),
            on_behalf_of: "principal:owner@example.test".into(),
            started_by: "principal:owner@example.test".into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::create(dir.path().join("teardown.sqlite")).unwrap();
        approval::admit_local_actor(&mut store, run.clone(), &trust, &revoked, 0).unwrap();

        let frame = FrameKey::new(frame).unwrap();
        let id = crate::reducer::effects::operation_effect_id(
            &run.pin_digest,
            &run.run_id,
            &frame,
            operation,
        )
        .unwrap();
        let request = EffectRequest {
            run_id: run.run_id.clone(),
            frame: frame.clone(),
            key: EffectKey {
                authority_instance_id: "notify-adapter".into(),
                effect_id: id.clone(),
            },
            idempotency_key: id,
            consumer: ConsumerBinding {
                op_id: operation.into(),
                args_jcs: canonical(&json!({
                    "business_args": {
                        "recipient": {"$principal": "principal:owner@example.test"},
                        "message": "done"
                    },
                    "consumer_frame": frame.as_str(),
                    "git": null, "repository": "local/example", "workflow": "teardown"
                }))
                .unwrap(),
            },
        };
        assert_eq!(
            store.reserve_effect(&request).unwrap(),
            crate::storage::Reservation::Send
        );
        let value = json!("sent");
        store
            .record_reconciliation(
                &request,
                &EffectState::Completed(canonical(&value).unwrap()),
            )
            .unwrap();
        let call = ir.opcodes.iter().find(|op| op.op == "call").unwrap();
        let checkpoint = crate::reducer::call_checkpoint(call, value).unwrap();
        store
            .record_checkpoint(&run.run_id, &frame, &checkpoint)
            .unwrap();
        let admission = approval::Admission {
            trust: &trust,
            revoked: &revoked,
            now_ms: 0,
        };
        let outcome =
            program.replay_admitted(&mut store, &run.run_id, &empty, &empty, &empty, &admission);
        match on {
            "cancel" => assert_eq!(outcome.unwrap(), Outcome::Cancelled("stop".into())),
            "escalate" => assert_eq!(outcome.unwrap(), Outcome::Escalated("stop".into())),
            _ => assert!(matches!(outcome, Err(Error::Reference(name)) if name == "main_failure")),
        }
        let branch = store
            .checkpoint(&run.run_id, &FrameKey::new("fk1:chosen").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            Checkpoint::decode(&branch).unwrap().schema,
            "afl/structural-checkpoint@7"
        );
        let witness = FrameKey::new(frame.as_str().replace("/ping", "/witness")).unwrap();
        assert!(store.checkpoint(&run.run_id, &witness).unwrap().is_some());
        if !drain {
            let registration = FrameKey::new("fk1:chosen/body/notice").unwrap();
            assert_eq!(
                store
                    .obligation_settled(&run.run_id, &registration)
                    .unwrap(),
                Some(true)
            );
        }
        let execution: ExecutionPolicy = serde_json::from_value(json!({
            "origin": {"boot_id": "fixture", "boot_ms": 0, "utc_lower_ms": 0, "utc_upper_ms": 0},
            "max_slew_ppm": 0,
            "run_ceiling": {"cost_microusd": 0, "tokens": 0},
            "operations": {operation: {
                "adapter_digest": hash(b"notify-adapter"),
                "authority_instance_id": "notify-adapter",
                "kind": "local",
                "ceiling": {"cost_microusd": 0, "tokens": 0}
            }},
            "providers": {}
        }))
        .unwrap();
        let input = VerificationInput {
            source_run_id: &run.run_id,
            old_pin_digest: &run.pin_digest,
            new_pin_digest: &run.pin_digest,
            old_ir: ir,
            old_pin_bytes: &pin,
            source_execution: Some(SourceExecution {
                binding: AdmittedExecution {
                    run: &run,
                    inputs: &empty,
                    policy: &empty,
                    env: &empty,
                    execution: &execution,
                },
                owners: trust.owners(),
                inputs_bytes: None,
            }),
            new_ir: ir,
            new_pin_bytes: &pin,
            from_step: "later",
            active_fence: None,
        };
        let report = verify_migration(&store, &input).unwrap();
        assert!(
            report
                .prefix_checkpoints_to_copy
                .iter()
                .any(|path| path == frame.as_str())
        );

        let notice = "chosen/body/notice";
        if drain {
            let source = input.source_execution.unwrap();
            let mut replay_ir: Ir =
                serde_json::from_value(serde_json::to_value(ir).unwrap()).unwrap();
            replay_ir
                .opcodes
                .iter_mut()
                .find(|op| op.path == notice)
                .unwrap()
                .operands["target"] = json!("other");
            assert!(matches!(
                source.check_consumer(&store, &replay_ir, &[], &request),
                Err(Error::Reference(name)) if name == "main_failure"
            ));

            replay_ir.opcodes = serde_json::from_value(json!([
                {"path": "notice", "op": "hook", "operands": {
                    "event": "on_decision_requested", "target": "issue", "workflow": "teardown"
                }},
                {"path": "notice/probe", "op": "let", "operands": {}},
                {"path": "issue", "op": "grant", "operands": {"authority": {"kind": "all_of", "group": "owners"}}}
            ]))
            .unwrap();
            let grant_target = EffectRequest {
                frame: FrameKey::new("fk1:issue/$hook/notice/probe").unwrap(),
                ..request.clone()
            };
            // The opcode error proves replay reached the target inside the grant's hook.
            assert!(matches!(
                source.check_consumer(&store, &replay_ir, &[], &grant_target),
                Err(Error::Invalid("source effect opcode"))
            ));
        }
        let mut target_ir: Ir = serde_json::from_value(serde_json::to_value(ir).unwrap()).unwrap();
        for removed in [false, true] {
            if removed {
                target_ir
                    .opcodes
                    .retain(|op| op.path != notice && !op.path.starts_with("chosen/body/notice/"));
            } else {
                let witness = target_ir
                    .opcodes
                    .iter_mut()
                    .find(|op| op.path.ends_with("/witness"))
                    .unwrap();
                witness.operands["expression"]["literal"] = json!(false);
            }
            target_ir.ir_digest.clear();
            target_ir.ir_digest = hash(&serde_json::to_vec(&target_ir).unwrap());
            let mut target_pin: serde_json::Value = serde_json::from_slice(&pin).unwrap();
            target_pin["ir_digest"] = json!(target_ir.ir_digest);
            let target_pin = serde_json::to_vec(&target_pin).unwrap();
            let result = verify_migration(
                &store,
                &VerificationInput {
                    new_ir: &target_ir,
                    new_pin_digest: &hash(&target_pin),
                    new_pin_bytes: &target_pin,
                    from_step: "chosen/body/message",
                    ..input.clone()
                },
            );
            assert!(
                matches!(&result, Err(MigrationError::PrefixDivergence { step, detail })
                    if step == notice && detail.contains(opcode)),
                "{opcode}, removed={removed}: {result:?}"
            );
        }

        let missing_target = EffectRequest {
            frame: FrameKey::new("fk1:unreached").unwrap(),
            ..request
        };
        let replay = input.source_execution.unwrap().check_consumer(
            &store,
            &target_ir,
            &[],
            &missing_target,
        );
        assert!(matches!(replay, Err(Error::Reference(path)) if path == notice));

        let target_program = Program {
            ir: target_ir,
            closure_digest: hash(b"closure"),
        };
        let target_header = target_program.header(&empty, &empty).unwrap();
        store.record_run("unverified", &target_header).unwrap();
        store
            .record_checkpoint("unverified", &FrameKey::new("fk1:chosen").unwrap(), &branch)
            .unwrap();
        let registration = FrameKey::new(format!("fk1:{notice}")).unwrap();
        if !drain {
            store
                .register_obligation("unverified", "notice", &registration, on)
                .unwrap();
        }
        let outcome = target_program.resume(&mut store, "unverified");
        assert!(
            matches!(&outcome, Err(Error::Reference(path)) if path == notice),
            "{on}: {outcome:?}"
        );
        if !drain {
            assert_eq!(
                store
                    .obligation_settled("unverified", &registration)
                    .unwrap(),
                Some(false)
            );
        }
    }

    #[test]
    fn binding_replay_rejects_a_root_step_hook_effect_during_cleanup() {
        check_binding_replay(BindingReplayCase::ExpiredHook);
    }

    fn check_binding_replay(case: BindingReplayCase) {
        let with_cleanups = matches!(
            case,
            BindingReplayCase::Cleanups | BindingReplayCase::Settlement
        );
        let with_obligations = matches!(case, BindingReplayCase::Settlement);
        let expired_decision = matches!(case, BindingReplayCase::ExpiredDecision);
        let expired_hook = matches!(case, BindingReplayCase::ExpiredHook);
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
        if expired_decision {
            let call_index = ir
                .opcodes
                .iter()
                .position(|op| op.path == "total/ping")
                .unwrap();
            let mut call = ir.opcodes.remove(call_index);
            call.path = "requested/finish/ping".into();
            call.operands["args"]["message"]["expression"] = json!({"literal": "b"});
            ir.opcodes = serde_json::from_value(json!([
                {"path": "requested", "op": "hook", "operands": {
                    "event": "on_decision_requested", "target": "gate", "workflow": "fold_replay"
                }},
                {"path": "requested/finish", "op": "obligation", "operands": {"name": "finish", "on": "cancel"}},
                {"path": "gate", "op": "decide", "operands": {}}
            ]))
            .unwrap();
            ir.opcodes.push(call);
        }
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
            if !with_obligations {
                let declarations: Vec<afl_ir::Opcode> = serde_json::from_value(json!([
                    {"path": "stop", "op": "abort", "operands": {"expression": {"literal": "stop"}}},
                    {"path": "finish", "op": "cleanup", "operands": {"on": "always"}},
                    {"path": "trap", "op": "cleanup", "operands": {"on": "always"}},
                ]))
                .unwrap();
                ir.opcodes.extend(declarations);
            }
        }
        if expired_hook {
            let index = ir
                .opcodes
                .iter()
                .position(|op| op.path == "total/ping")
                .unwrap();
            let mut call = ir.opcodes.remove(index);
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
        let mut checkpoint = Checkpoint {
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
        };
        let checkpoint_frame = if expired_decision {
            let decision = FrameKey::new("fk1:gate").unwrap();
            let path = "requested/finish";
            let mut captured = state.clone();
            captured.decision_hook = Some(("requested".into(), decision.clone()));
            let frame = captured.frame(path).unwrap();
            store
                .register_obligation(&run.run_id, "finish", &frame, "cancel")
                .unwrap();
            store.mark_obligation_settled(&run.run_id, &frame).unwrap();
            checkpoint.control = Control::Cancelled("decide_expired".into());
            checkpoint.obligations.push(Obligation {
                path: path.into(),
                name: "finish".into(),
                on_mode: "cancel".into(),
                frame,
                captured,
            });
            decision
        } else {
            FrameKey::new("fk1:total").unwrap()
        };
        store
            .record_checkpoint(
                &run.run_id,
                &checkpoint_frame,
                &serde_json::to_vec(&checkpoint).unwrap(),
            )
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
        if !expired_decision {
            store
                .record_checkpoint(
                    &run.run_id,
                    &FrameKey::new("fk1:total@0/ping").unwrap(),
                    &iter0_cp,
                )
                .unwrap();
        }

        let target_frame = FrameKey::new(if expired_hook {
            "fk1:finish/read/$on_step_start/$hook/starting/ping"
        } else if expired_decision {
            "fk1:gate/$hook/requested/finish/ping"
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
                drain_hooks: RefCell::new(Vec::new()),
                cleanups: RefCell::new(Vec::new()),
                hooks: RefCell::new(if expired_hook {
                    // Exercise teardown with a registration already present at root entry.
                    vec![("starting".into(), "on_step_start".into(), state.clone())]
                } else {
                    Vec::new()
                }),
                arguments: RefCell::new(None),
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
