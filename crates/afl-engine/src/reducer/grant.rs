//! Stage 5B bounded grant issuance, obligation/hook dispatch helpers,
//! and two-phase `suspend_wait` clock & deadline accounting.

use std::{collections::BTreeMap, sync::atomic::Ordering};

use serde_json::{Value, json};

use super::{
    Checkpoint, Control, Error, Journal, Reducer, Result, SharedStore, State, Step, array,
    effects::bindable,
    execution::{
        Adapter, Call, Observation, SuspendInitiateOutcome, SuspendResumeOutcome, recorded_response,
    },
    string,
};
use crate::{
    approval::{
        self, Bindable, Consumer, DecisionSpec, Quorum,
        encoding::{canonical, hash},
    },
    storage::{
        DecisionKey, EffectKey, EffectRequest, EffectState, FrameKey, GrantRecord,
        InitiateSuspendWait, SuspendProbePhase, SuspendWaitIdentity, SuspendWaitKey,
        SuspendWaitPhase, SuspendWaitRecord,
    },
};

/// Conservative local clock slew error: `ceil(d * rho_local / (1 - rho_local))`
/// where `rho_local = max_slew_ppm / 1_000_000`.
pub(crate) fn err_local_ms(duration_ms: u64, max_slew_ppm: u32) -> Result<u64> {
    if duration_ms == 0 || max_slew_ppm == 0 {
        return Ok(0);
    }
    let ppm = u128::from(max_slew_ppm);
    if ppm >= 1_000_000 {
        return Err(Error::Deadline);
    }
    let denom = 1_000_000u128 - ppm;
    let err = (u128::from(duration_ms) * ppm).div_ceil(denom);
    u64::try_from(err).map_err(|_| Error::Deadline)
}

/// Deterministic `reconcile_active_bound = (retries + 1) * (reconcile_timeout + cancel_grace)`
/// for reconcilable operations (`0` otherwise).
pub(crate) fn reconcile_active_bound_ms(timing: &Value) -> u64 {
    if let Some(bound) = timing["reconcile_active_bound_ms"].as_u64() {
        return bound;
    }
    let reconcile_timeout_ms = timing["reconcile_timeout_ms"].as_u64().unwrap_or(0);
    if reconcile_timeout_ms == 0 {
        return 0;
    }
    let retries = timing["retries"].as_u64().unwrap_or(0);
    let cancel_grace_ms = timing["cancel_grace_ms"].as_u64().unwrap_or(0);
    retries
        .saturating_add(1)
        .saturating_mul(reconcile_timeout_ms.saturating_add(cancel_grace_ms))
}

fn suspend_wait_identity<'a>(
    step: Step<'_>,
    effect: &'a EffectRequest,
) -> Result<SuspendWaitIdentity<'a>> {
    let timing = &step.operands["timing"];
    let reconcile_timeout_ms = timing["reconcile_timeout_ms"].as_u64().unwrap_or(0);
    let host_wait_token = format!(
        "wt1-{}",
        hash(&canonical(&json!([
            "afl/wait-token@1",
            &effect.run_id,
            effect.frame.as_str(),
            &effect.key.effect_id,
        ]))?)
        .trim_start_matches("sha256:")
    );
    Ok(SuspendWaitIdentity {
        run_id: &effect.run_id,
        frame: &effect.frame,
        op_id: &effect.consumer.op_id,
        host_wait_token,
        reconcile_active_bound_ms: reconcile_active_bound_ms(timing),
        reconcile_timeout_ms,
        reconcile_cancel_grace_ms: if reconcile_timeout_ms > 0 {
            timing["cancel_grace_ms"].as_u64().unwrap_or(0)
        } else {
            0
        },
    })
}

/// Deterministic `initiate_active_bound = timeout * (1 + retries) + retries * retry_backoff + retries * (reconcile_timeout + cancel_grace)`.
pub(crate) fn initiate_active_bound_ms(timing: &Value) -> u64 {
    if let Some(bound) = timing["initiate_active_bound_ms"].as_u64() {
        return bound;
    }
    let timeout_ms = timing["timeout_ms"].as_u64().unwrap_or(0);
    let retries = timing["retries"].as_u64().unwrap_or(0);
    let retry_backoff_ms = timing["retry_backoff_ms"].as_u64().unwrap_or(0);
    let reconcile_timeout_ms = timing["reconcile_timeout_ms"].as_u64().unwrap_or(0);
    let cancel_grace_ms = timing["cancel_grace_ms"].as_u64().unwrap_or(0);
    let reconcile_per_attempt = if reconcile_timeout_ms > 0 {
        reconcile_timeout_ms.saturating_add(cancel_grace_ms)
    } else {
        0
    };
    timeout_ms
        .saturating_mul(retries.saturating_add(1))
        .saturating_add(retries.saturating_mul(retry_backoff_ms))
        .saturating_add(retries.saturating_mul(reconcile_per_attempt))
}

struct ValidatedGrant<'a> {
    grant_name: &'a str,
    scope_val: Value,
    targets: Vec<String>,
    max_sends: u64,
    expires_ms: i64,
    authority: &'a Value,
    authority_kind: &'a str,
    frame: FrameKey,
    consumer: Option<Consumer>,
}

impl Reducer<'_> {
    fn validate_grant_operands<'a>(
        &self,
        step: Step<'a>,
        state: &State,
        exec: Option<&super::execution::Execution<'_>>,
    ) -> Result<ValidatedGrant<'a>> {
        let args = step.operands;
        let grant_name = string(&args["name"])?;
        let scope_val = self.values(&args["scope"], state)?;
        let scope_obj = scope_val
            .as_object()
            .filter(|map| !map.is_empty())
            .ok_or(Error::Invalid("grant scope"))?;
        let targets: Vec<String> = array(&args["targets"])?
            .iter()
            .map(|v| Ok(string(v)?.to_owned()))
            .collect::<Result<_>>()?;
        if targets.is_empty() {
            return Err(Error::Invalid("grant targets"));
        }
        let max_sends = self.eval(&args["max_sends"]["expression"], state)?;
        let max_sends = max_sends
            .as_u64()
            .filter(|n| {
                *n >= 1
                    && args["max_sends_upper_bound"]
                        .as_u64()
                        .is_some_and(|upper| *n <= upper)
            })
            .ok_or(Error::Invalid("grant max_sends"))?;
        let expires_ms = args["expires_ms"]
            .as_i64()
            .filter(|ms| *ms > 0)
            .ok_or(Error::Invalid("grant expires_ms"))?;

        let authority = &args["authority"];
        let authority_kind = string(&authority["kind"])?;
        let frame = state.frame(step.path)?;
        let Some(exec) = exec else {
            return Err(Error::Invalid(
                "grant requires verified execution authority",
            ));
        };
        let trust = exec.host.trust();
        for target in &targets {
            if !trust.allows_workflow_operation(&exec.run.workflow, &exec.run.repository, target)? {
                return Err(Error::Invalid("grant target outside signed workflow scope"));
            }
            trust.check_execution_operation(target)?;
        }
        let delegation = trust.grant_delegation(&exec.run.workflow, grant_name);
        if matches!(authority_kind, "owner_group" | "all_of") {
            let group = string(&authority["group"])?;
            if trust
                .groups()
                .get(group)
                .is_none_or(|members| members.is_empty())
            {
                return Err(Error::Reference(group.into()));
            }
            if let Some(delegation) = delegation {
                if delegation.authority_group != group
                    || max_sends > delegation.max_sends
                    || targets
                        .iter()
                        .any(|target| !delegation.allowed_ops.contains(target))
                    || delegation.scope_keys.len() != scope_obj.len()
                    || delegation
                        .scope_keys
                        .iter()
                        .any(|key| !scope_obj.contains_key(key))
                {
                    return Err(Error::Invalid("grant violates signed trust delegation"));
                }
            } else if authority_kind == "owner_group" {
                return Err(Error::Invalid("grant requires a signed trust delegation"));
            }
        }
        let consumer = if matches!(authority_kind, "all_of" | "receipt") {
            let typed_scope = scope_obj
                .iter()
                .map(|(name, value)| {
                    Ok((name.clone(), bindable(&args["scope"][name]["ty"], value)?))
                })
                .collect::<Result<_>>()?;
            Some(Consumer {
                frame: frame.clone(),
                op_id: afl_ir::ISSUE_GRANT_OP.into(),
                args: BTreeMap::from([
                    (
                        "targets".into(),
                        Bindable::List(targets.iter().cloned().map(Bindable::Text).collect()),
                    ),
                    ("scope".into(), Bindable::Record(typed_scope)),
                    (
                        "max_sends".into(),
                        Bindable::Int(
                            i64::try_from(max_sends)
                                .map_err(|_| Error::Invalid("grant max_sends"))?,
                        ),
                    ),
                    ("expires".into(), Bindable::Duration(expires_ms)),
                ]),
                git: None,
                memory_snapshots: Vec::new(),
            })
        } else {
            None
        };
        Ok(ValidatedGrant {
            grant_name,
            scope_val,
            targets,
            max_sends,
            expires_ms,
            authority,
            authority_kind,
            frame,
            consumer,
        })
    }

    /// Side-effect-free preflight of an uncheckpointed `grant` step, sharing
    /// exact operand, bound, trust, delegation, and authority validation with
    /// `grant_step` without mutating `Store` or querying `Host::clock`/`Host::decision`.
    pub(super) fn preflight_grant_operands(
        &self,
        step: Step<'_>,
        state: &State,
        journal: &Journal<'_, '_, '_>,
        has_unbound_step: bool,
    ) -> Result<super::decision::PreflightDecideOutcome> {
        use super::decision::PreflightDecideOutcome;
        let args = step.operands;
        if has_unbound_step {
            if let Err(Error::Reference(_)) = self.values(&args["scope"], state) {
                return Ok(PreflightDecideOutcome::Pending);
            }
            if let Err(Error::Reference(_)) = self.eval(&args["max_sends"]["expression"], state) {
                return Ok(PreflightDecideOutcome::Pending);
            }
        }
        let validated = self.validate_grant_operands(step, state, journal.execution)?;
        let exec = journal
            .execution
            .expect("validate_grant_operands requires execution");
        let trust = exec.host.trust();
        let outcome = match validated.authority_kind {
            "owner_group" => PreflightDecideOutcome::Pending,
            "all_of" => {
                let policy = trust.workflow(&exec.run.workflow, &exec.run.repository)?;
                let mut all_of_groups = policy.all_of_groups.clone();
                all_of_groups.insert(string(&validated.authority["group"])?.into());
                let spec = DecisionSpec {
                    run_id: exec.run.run_id.clone(),
                    frame: validated.frame.clone(),
                    step_id: validated.grant_name.into(),
                    expires_at_ms: 0,
                    choices: ["approve".into(), "deny".into()].into(),
                    authorized_choices: ["approve".into()].into(),
                    quorum: Quorum {
                        group: policy.quorum_group.clone(),
                        k: policy.minimum_quorum,
                    },
                    require_groups: policy.required_groups.clone(),
                    all_of_groups,
                    exclude_principals: Default::default(),
                    prompt_digest: hash(&canonical(&json!(["issue_grant", validated.grant_name]))?),
                    consumer: validated.consumer.clone().expect("all_of grant consumer"),
                };
                let _ = spec.consumer.binding(&exec.run)?;
                let existing = journal.store.with(|store| {
                    store
                        .current_decision_key(&spec.run_id, &spec.frame, &spec.step_id)
                        .map_err(Error::from)
                })?;
                if let Some(key) = existing {
                    let _ = journal
                        .store
                        .with(|store| approval::inspect(store, &key).map_err(Error::from))?;
                    PreflightDecideOutcome::Pending
                } else {
                    let revoked = exec.host.revoked()?;
                    let admission = approval::Admission {
                        trust,
                        revoked: &revoked,
                        now_ms: 0,
                    };
                    match approval::check_spec_quorum(&spec, &exec.run, &admission) {
                        Ok(()) => PreflightDecideOutcome::Pending,
                        Err(approval::Error::Unsatisfiable) => {
                            PreflightDecideOutcome::Unsatisfiable
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            "receipt" => {
                let expression = &validated.authority["receipt"];
                let path = string(&expression["ref"])?;
                let value = match self.eval(expression, state) {
                    Ok(value) => value,
                    Err(Error::Reference(_)) if has_unbound_step => {
                        return Ok(PreflightDecideOutcome::Pending);
                    }
                    Err(err) => return Err(err),
                };
                let key = DecisionKey {
                    run_id: exec.run.run_id.clone(),
                    frame: state.frame(path)?,
                    step_id: path
                        .rsplit('/')
                        .next()
                        .ok_or(Error::Invalid("grant decision step"))?
                        .into(),
                    nonce: string(&value["$nonce"])?.into(),
                };
                let _ = string(&value["choice"])?;
                let consumer = validated.consumer.as_ref().expect("receipt grant consumer");
                journal.store.with(|store| -> Result<()> {
                    if store
                        .current_decision_key(&key.run_id, &key.frame, &key.step_id)?
                        .as_ref()
                        != Some(&key)
                    {
                        return Err(
                            if store.checkpoint(&key.run_id, &validated.frame)?.is_some() {
                                crate::storage::Error::StaleDecision.into()
                            } else {
                                Error::Invalid("grant receipt is not the current decision")
                            },
                        );
                    }
                    let (prepared, _status) = approval::inspect(store, &key)?;
                    prepared.check_consumer(consumer, &exec.run, trust)?;
                    Ok(())
                })?;
                PreflightDecideOutcome::Pending
            }
            _ => return Err(Error::Invalid("grant authority kind")),
        };
        let _ = canonical(validated.authority)?;
        let _ = canonical(&validated.scope_val)?;
        let _ = canonical(&json!(validated.targets))?;
        Ok(outcome)
    }

    pub(super) fn grant_step(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let start = journal
            .as_ref()
            .map_or((0, 0, 0), Journal::registration_counts);
        let writes_start = journal.as_ref().and_then(Journal::outbox_counts);
        let exec_ref = journal.as_ref().and_then(|j| j.execution);
        let ValidatedGrant {
            grant_name,
            scope_val,
            targets,
            max_sends,
            expires_ms,
            authority,
            authority_kind,
            frame,
            consumer,
        } = self.validate_grant_operands(step, state, exec_ref)?;
        let exec = exec_ref.expect("validate_grant_operands requires execution");
        let trust = exec.host.trust();
        let (key, bound_choice) = match authority_kind {
            "owner_group" => (None, None),
            "all_of" => {
                let policy = trust.workflow(&exec.run.workflow, &exec.run.repository)?;
                let mut all_of_groups = policy.all_of_groups.clone();
                all_of_groups.insert(string(&authority["group"])?.into());
                let spec = DecisionSpec {
                    run_id: exec.run.run_id.clone(),
                    frame: frame.clone(),
                    step_id: grant_name.into(),
                    expires_at_ms: 0,
                    choices: ["approve".into(), "deny".into()].into(),
                    authorized_choices: ["approve".into()].into(),
                    quorum: Quorum {
                        group: policy.quorum_group.clone(),
                        k: policy.minimum_quorum,
                    },
                    require_groups: policy.required_groups.clone(),
                    all_of_groups,
                    exclude_principals: Default::default(),
                    prompt_digest: hash(&canonical(&json!(["issue_grant", grant_name]))?),
                    consumer: consumer.clone().expect("all_of grant consumer"),
                };
                let Some(prepared) =
                    self.request_decision(ops, &spec, expires_ms, journal, |_, _| None)?
                else {
                    return Ok(super::decision::unsatisfiable());
                };
                (Some(prepared.key()?), None)
            }
            "receipt" => {
                let expression = &authority["receipt"];
                let path = string(&expression["ref"])?;
                let value = self.eval(expression, state)?;
                (
                    Some(DecisionKey {
                        run_id: exec.run.run_id.clone(),
                        frame: state.frame(path)?,
                        step_id: path
                            .rsplit('/')
                            .next()
                            .ok_or(Error::Invalid("grant decision step"))?
                            .into(),
                        nonce: string(&value["$nonce"])?.into(),
                    }),
                    Some(string(&value["choice"])?.to_owned()),
                )
            }
            _ => return Err(Error::Invalid("grant authority kind")),
        };
        // The atomic checkpoint must equal the one `frame` writes for this step.
        let registrations = {
            let entry = journal
                .as_ref()
                .ok_or(Error::Invalid("grant execution journal"))?;
            Checkpoint {
                deferred_writes: entry.deferred_writes(writes_start),
                ..entry.registrations(start)
            }
        };
        let Some(Journal {
            store,
            execution: Some(exec),
            ..
        }) = journal.as_mut()
        else {
            return Err(Error::Invalid("grant execution journal"));
        };
        let store = *store;
        let exec = *exec;
        let inspect = |store: &crate::storage::Store,
                       key: &DecisionKey,
                       consumer: &Consumer,
                       admission: &approval::Admission<'_>| {
            if store
                .current_decision_key(&key.run_id, &key.frame, &key.step_id)?
                .as_ref()
                != Some(key)
            {
                // Another process settled this grant, for example by its expiry. Replay that.
                return Err(if store.checkpoint(&key.run_id, &frame)?.is_some() {
                    crate::storage::Error::StaleDecision.into()
                } else {
                    Error::Invalid("grant receipt is not the current decision")
                });
            }
            let (prepared, status) = approval::inspect(store, key)?;
            prepared.check_consumer(consumer, &exec.run, admission.trust)?;
            Ok((prepared, status))
        };
        // Ask the host outside the store lock: its answer must be checked against a later admission.
        let response = match key.as_ref().zip(consumer.as_ref()) {
            Some((key, consumer)) => {
                let pending = store.with(|store| {
                    exec.with_admission(store, |store, admission, _| {
                        let (prepared, status) = inspect(store, key, consumer, admission)?;
                        prepared
                            .check_pending_expiry(&status, admission.now_ms)
                            .map_err(|error| error.at_decision(key, admission.now_ms))?;
                        if status != crate::storage::DecisionStatus::Pending {
                            return Ok(None);
                        }
                        Ok(Some((prepared, recorded_response(store, key)?)))
                    })
                })?;
                match pending {
                    Some((_prepared, Some(recorded))) => Some(recorded),
                    Some((prepared, None)) => exec.host.decision(&prepared)?,
                    None => None,
                }
            }
            None => None,
        };
        store.with(|store| {
            exec.with_admission(store, |store, admission, _| {
                let endorsement = if let Some((key, consumer)) = key.as_ref().zip(consumer.as_ref())
                {
                    let (prepared, status) = inspect(store, key, consumer, admission)?;
                    prepared
                        .check_pending_expiry(&status, admission.now_ms)
                        .map_err(|error| error.at_decision(key, admission.now_ms))?;
                    match status {
                        crate::storage::DecisionStatus::Denied => {
                            return Ok(Control::Cancelled(approval::DECLINED.into()));
                        }
                        crate::storage::DecisionStatus::Pending => {}
                        // Another process issued this grant while the host was answering.
                        crate::storage::DecisionStatus::Consumed { effect, .. }
                            if effect.effect_id == issue_id(&exec.run.run_id, &frame)?
                                && store.grant(&exec.run.run_id, &frame)?.is_some() =>
                        {
                            let bytes = store
                                .checkpoint(&exec.run.run_id, &frame)?
                                .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                            return Ok(Checkpoint::decode(&bytes)?.control);
                        }
                        _ => return Err(Error::Invalid("grant decision already settled")),
                    }
                    let Some(response) = response else {
                        return Err(Error::Waiting(key.clone()));
                    };
                    if bound_choice
                        .as_ref()
                        .is_some_and(|choice| *choice != response.choice)
                    {
                        return Err(Error::Invalid("grant decision choice changed"));
                    }
                    if !prepared.verify(
                        &response.choice,
                        &response.receipt,
                        &exec.run,
                        admission,
                    )? {
                        store.deny_decision(
                            key,
                            admission.now_ms,
                            &canonical(&response.receipt)?,
                        )?;
                        return Ok(Control::Cancelled(approval::DECLINED.into()));
                    }
                    let receipt = prepared.verified_receipt(&response.receipt, &exec.run)?;
                    let effect_id = issue_id(&exec.run.run_id, &frame)?;
                    let effect = EffectRequest {
                        key: EffectKey {
                            authority_instance_id: "afl-core".into(),
                            effect_id: effect_id.clone(),
                        },
                        run_id: exec.run.run_id.clone(),
                        frame: frame.clone(),
                        idempotency_key: effect_id,
                        consumer: receipt.consumer.clone(),
                    };
                    Some((receipt, effect))
                } else {
                    None
                };
                let expires_at_ms = admission
                    .now_ms
                    .checked_add(expires_ms)
                    .ok_or(Error::Invalid("grant expiry overflow"))?;
                let record = GrantRecord {
                    run_id: exec.run.run_id.clone(),
                    frame: frame.clone(),
                    grant_name: grant_name.to_owned(),
                    authority_json: canonical(authority)?,
                    scope_jcs: canonical(&scope_val)?,
                    targets_json: canonical(&json!(targets))?,
                    max_sends,
                    expires_at_ms,
                };
                let checkpoint = Checkpoint {
                    control: Control::Bind(json!({
                        "$grant_frame": frame.as_str(),
                        "name": grant_name,
                        "scope": scope_val,
                        "targets": targets,
                        "max_sends": max_sends,
                        "expires_at_ms": expires_at_ms,
                    })),
                    // The hooks of the decision request may have registered teardown work.
                    ..registrations
                };
                store.issue_grant(
                    &record,
                    &serde_json::to_vec(&checkpoint)?,
                    endorsement
                        .as_ref()
                        .map(|(receipt, effect)| (receipt, effect, admission.now_ms)),
                )?;
                Ok(checkpoint.control)
            })
        })
    }

    pub(super) fn enforce_grant_for_call(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        nested: &State,
        arguments: &Value,
        effect: &EffectRequest,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Option<Control>> {
        let call_frame = &effect.frame;
        let operation = &effect.consumer.op_id;
        let grant_expr = &step.operands["grant"];
        if grant_expr.is_null() {
            return Ok(None);
        }
        let grant_val = self.eval(grant_expr, nested)?;
        let grant_frame = FrameKey::new(string(&grant_val["$grant_frame"])?)?;
        let grant_name = string(&grant_val["name"])?.to_owned();

        let (now_ms, record) = {
            let entry = journal
                .as_mut()
                .ok_or(Error::Invalid("grant execution journal"))?;
            let run_id = entry.run_id.to_owned();
            entry.store.with(|store| {
                let now_ms = if let Some(exec) = &entry.execution {
                    exec.clock(store)?.0.utc_upper_ms
                } else if let Some(admission) = entry.admission {
                    admission.now_ms
                } else {
                    0
                };
                let record = store
                    .grant(&run_id, &grant_frame)?
                    .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
                Ok::<_, Error>((now_ms, record))
            })?
        };
        let targets: Vec<String> = serde_json::from_slice(&record.targets_json)?;
        if !targets.iter().any(|t| t == operation) {
            return Err(Error::Invalid("operation not authorized by grant"));
        }

        let scope: Value = serde_json::from_slice(&record.scope_jcs)?;
        let scope_obj = scope
            .as_object()
            .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
        let args_obj = arguments
            .as_object()
            .ok_or(Error::Invalid("call arguments"))?;
        for (key, expected) in scope_obj {
            if args_obj.get(key) != Some(expected) {
                return Err(Error::Invalid("call argument violates grant scope"));
            }
        }

        let identity = (step.operands["timing"]["execution_mode"] == "suspend_wait")
            .then(|| suspend_wait_identity(step, effect))
            .transpose()?;
        let charge = journal
            .as_mut()
            .ok_or(Error::Invalid("grant execution journal"))?
            .store
            .with(|store| {
                store.charge_grant_for_call(effect, &grant_frame, now_ms, identity.as_ref())
            });
        match charge {
            Ok(_) => Ok(None),
            Err(crate::storage::Error::GrantExhausted) => {
                self.fire_hooks(ops, "on_exhaust", &grant_name, call_frame, nested, journal)?;
                Ok(Some(Control::Escalated("grant_exhausted".into())))
            }
            Err(crate::storage::Error::GrantExpired) => Ok(Some(
                self.expire_grant_call(ops, step, nested, call_frame, journal)?,
            )),
            Err(err) => Err(Error::Store(err)),
        }
    }

    pub(super) fn expire_grant_call(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        frame: &FrameKey,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let grant = self.eval(&step.operands["grant"], state)?;
        self.fire_hooks(
            ops,
            "on_timeout",
            string(&grant["name"])?,
            frame,
            state,
            journal,
        )?;
        Ok(Control::Escalated("grant_expired".into()))
    }

    /// Fire registered hooks for `event` (`on_exhaust`, `on_drain`, `on_timeout`)
    /// strictly non-reentrantly at `depth == 0` (`state.hook_trigger.is_none()`).
    pub(super) fn fire_hooks(
        &self,
        ops: &[Step<'_>],
        event: &str,
        target_id: &str,
        trigger_frame: &FrameKey,
        caller_state: &State,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<()> {
        if caller_state.hook_trigger.is_some() || caller_state.decision_hook.is_some() {
            return Ok(());
        }
        let Some(entry) = journal.as_ref() else {
            return Ok(());
        };
        let hooks: Vec<_> = if event == "on_drain" {
            entry
                .drain_hooks
                .iter()
                .map(|hook| (hook.path.clone(), hook.captured.clone()))
                .collect()
        } else {
            entry
                .event_hooks
                .iter()
                .filter(|(_, kind, _)| kind == event)
                .map(|(path, _, state)| (path.clone(), state.clone()))
                .collect()
        };
        for (path, mut captured) in hooks {
            let hook = ops
                .iter()
                .find(|op| op.path == path && op.opcode == "hook" && op.operands["event"] == event)
                .ok_or(Error::Invalid("registered hook"))?;
            let args = hook.operands;
            if args["target"]
                .as_str()
                .is_some_and(|target| target != target_id)
            {
                continue;
            }
            if !args["filter"].is_null() && self.eval(&args["filter"], &captured)? != true {
                continue;
            }
            captured.hook_trigger = Some(trigger_frame.clone());
            if !matches!(
                self.block(ops, &path, &mut captured, journal)?,
                Control::Next
            ) {
                return Err(Error::Invalid("event hook exit"));
            }
        }
        Ok(())
    }

    /// Two-phase `Initiating(deadline_anchor) -> Suspended(min(deadline_anchor, suspended_at + suspend_timeout))`
    /// execution for `execution_mode = "suspend_wait"` calls with `reconcile_active_bound` Phase-2 accounting.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_suspend_wait(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        call: &mut Call<'_>,
        effect: &EffectRequest,
        approval: Option<&DecisionKey>,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let (store, exec) = {
            let entry = journal
                .as_mut()
                .ok_or(Error::Invalid("suspend_wait journal"))?;
            let exec = entry
                .execution
                .ok_or(Error::Invalid("suspend_wait execution"))?;
            (entry.store, exec)
        };
        let (adapter, declaration) = exec.host.adapter(call)?;
        if declaration != call.pin {
            return Err(Error::Invalid(
                "live adapter differs from pinned declaration",
            ));
        }
        let LoadedSuspendWait {
            mut record,
            identity,
            clock,
            suspend_timeout_ms,
            max_slew_ppm,
        } = load_or_initiate_suspend_wait(step, effect, store, exec)?;

        if record.phase == SuspendWaitPhase::Completed {
            return complete_persisted_suspend_wait(step, call, effect, &record, store);
        }

        if record.phase == SuspendWaitPhase::TimedOut {
            return self.suspend_wait_timeout(ops, step, state, call, &record, journal);
        }

        if record.phase == SuspendWaitPhase::Initiating
            && record.timeout_reconciliation.attempts == 0
            && !record.remaining(&clock).is_zero()
        {
            adapter.prepare_suspend_wait(call, &record)?;
            if let SuspendResumeOutcome::Completed(value) =
                adapter.poll_suspend_wait(call, effect, &record)?
            {
                return complete_suspend_wait_value(step, call, effect, value, store);
            }

            let initiate_timeout = call.timeout;
            if call.cancellation.load(Ordering::Acquire) {
                return Err(Error::Deadline);
            }
            exec.authorize(call)?;
            let launch = store.with(|store| {
                exec.with_admission(store, |store, _, remaining| {
                    if call.cancellation.load(Ordering::Acquire) {
                        return Err(Error::Deadline);
                    }
                    let (launch_clock, launch_remaining) = exec.clock(store)?;
                    call.timeout = initiate_timeout
                        .min(remaining)
                        .min(launch_remaining)
                        .min(record.remaining(&launch_clock));
                    if store.launch_recorded(&effect.key)? {
                        return Ok((Ok(false), launch_clock.utc_upper_ms));
                    }
                    if call.timeout.is_zero() {
                        return Err(Error::Deadline);
                    }
                    if let Some(key) = approval {
                        let (prepared, _) = crate::approval::inspect(store, key)?;
                        prepared.remaining_ms(launch_clock.utc_upper_ms)?;
                    }
                    let grant_time =
                        (!step.operands["grant"].is_null()).then_some(launch_clock.utc_upper_ms);
                    Ok((
                        store.claim_operation_launch(&effect.key, grant_time),
                        launch_clock.utc_upper_ms,
                    ))
                })
            })?;
            let launch = match launch {
                (Err(crate::storage::Error::GrantExpired), now_ms) => {
                    let grant = self.eval(&step.operands["grant"], state)?;
                    let grant_frame = FrameKey::new(string(&grant["$grant_frame"])?)?;
                    store.with(|store| {
                        store.timeout_expired_grant_wait(effect, &identity, &grant_frame, now_ms)
                    })?;
                    return self.expire_grant_call(ops, step, state, call.frame, journal);
                }
                (other, _) => other?,
            };
            if launch {
                match adapter.initiate_suspend_wait(call, effect, &record) {
                    Ok(SuspendInitiateOutcome::Completed(value)) => {
                        return complete_suspend_wait_value(step, call, effect, value, store);
                    }
                    Ok(SuspendInitiateOutcome::Suspended) => {}
                    Err(source) => {
                        if call.pin.kind == super::execution::DispatchKind::RemoteMutation
                            && (!matches!(source, Error::NotDispatched(_))
                                || matches!(&source, Error::NotDispatched(inner) if inner.stops_teardown()))
                            && let Some(entry) = journal.as_mut()
                        {
                            entry.uncertain_remote_mutation = true;
                        }
                        store.with(|store| store.note_unknown(&effect.key))?;
                        return Err(source.into_dispatch_error(call.frame, true));
                    }
                }
            } else if identity.reconcile_timeout_ms > 0 {
                // A claimed send can have escaped before a crash. Reconcile it and
                // retain its original wait identity even when the outcome is unknown.
                match reconcile_suspend_wait(
                    store,
                    exec,
                    call,
                    effect,
                    adapter,
                    &record,
                    SuspendProbePhase::Initiating,
                ) {
                    Ok(Some(Observation::Completed(value))) => {
                        return complete_suspend_wait_value(step, call, effect, value, store);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        if call.pin.kind == super::execution::DispatchKind::RemoteMutation
                            && let Some(entry) = journal.as_mut()
                        {
                            entry.uncertain_remote_mutation = true;
                        }
                        return Err(err);
                    }
                }
            }
            call.timeout = initiate_timeout;
            if call.cancellation.load(Ordering::Acquire) {
                return Err(Error::Deadline);
            }
            let err_susp_ms = err_local_ms(suspend_timeout_ms, max_slew_ppm)?;
            record = store.with(|store| {
                let (suspended_clock, _) = exec.clock(store)?;
                Ok::<_, Error>(store.mark_suspend_wait_suspended(
                    &effect.key,
                    &suspended_clock,
                    suspend_timeout_ms,
                    err_susp_ms,
                )?)
            })?;
        }

        match finish_suspend_wait_after_initiating(
            step, call, effect, adapter, store, exec, &identity, record,
        ) {
            Ok(SuspendWaitRecovery::Completed(control)) => Ok(control),
            Ok(SuspendWaitRecovery::Suspended(key)) => Err(Error::Suspended(Box::new(key))),
            Ok(SuspendWaitRecovery::TimedOut(record)) => {
                self.suspend_wait_timeout(ops, step, state, call, &record, journal)
            }
            Err(err) => {
                if call.pin.kind == super::execution::DispatchKind::RemoteMutation
                    && matches!(
                        err,
                        Error::UncertainDispatch { .. } | Error::UnknownOutcome(_)
                    )
                    && let Some(entry) = journal.as_mut()
                {
                    entry.uncertain_remote_mutation = true;
                }
                Err(err)
            }
        }
    }

    fn suspend_wait_timeout(
        &self,
        ops: &[Step<'_>],
        step: Step<'_>,
        state: &State,
        call: &Call<'_>,
        record: &SuspendWaitRecord,
        journal: &mut Option<Journal<'_, '_, '_>>,
    ) -> Result<Control> {
        let step_name = step.path.rsplit('/').next().unwrap_or(step.path);
        self.fire_hooks(ops, "on_timeout", step_name, call.frame, state, journal)?;
        if record.reconcile_active_bound_ms > 0 {
            return Err(Error::UnknownOutcome(call.frame.as_str().into()));
        }
        Ok(Control::Escalated("suspend_wait_timeout".into()))
    }
}

pub(super) enum SuspendWaitRecovery {
    Completed(Control),
    Suspended(SuspendWaitKey),
    TimedOut(SuspendWaitRecord),
}

struct LoadedSuspendWait<'a> {
    record: SuspendWaitRecord,
    identity: SuspendWaitIdentity<'a>,
    clock: super::execution::ClockEvidence,
    suspend_timeout_ms: u64,
    max_slew_ppm: u32,
}

fn load_or_initiate_suspend_wait<'a>(
    step: Step<'_>,
    effect: &'a EffectRequest,
    store: &SharedStore<'_>,
    exec: &super::execution::Execution<'_>,
) -> Result<LoadedSuspendWait<'a>> {
    let timing = &step.operands["timing"];
    let suspend_timeout_ms = timing["suspend_timeout_ms"]
        .as_u64()
        .filter(|ms| *ms > 0)
        .ok_or(Error::Invalid("suspend_timeout_ms"))?;
    let identity = suspend_wait_identity(step, effect)?;
    let initiate_active_ms = initiate_active_bound_ms(timing);
    let total_d_ms = initiate_active_ms
        .checked_add(suspend_timeout_ms)
        .ok_or(Error::Deadline)?;
    let max_slew_ppm = exec.pin.max_slew_ppm;
    let clock = store.with(|store| exec.clock(store))?.0;
    let d_err_ms = err_local_ms(total_d_ms, max_slew_ppm)?;
    let deadline_anchor_boot_ms = clock
        .boot_ms
        .checked_add(total_d_ms)
        .ok_or(Error::Deadline)?;
    let anchor_utc_delta = i64::try_from(total_d_ms.checked_add(d_err_ms).ok_or(Error::Deadline)?)
        .map_err(|_| Error::Deadline)?;
    let deadline_anchor_utc_hi_ms = clock
        .utc_upper_ms
        .checked_add(anchor_utc_delta)
        .ok_or(Error::Deadline)?;

    // Phase 1: Persist Initiating BEFORE RPC dispatch. On crash recovery,
    // validates and returns the existing durable row with original anchors and token.
    let record = store.with(|store| {
        store.initiate_suspend_wait(&InitiateSuspendWait {
            key: &effect.key,
            run_id: identity.run_id,
            frame: identity.frame,
            op_id: identity.op_id,
            host_wait_token: &identity.host_wait_token,
            boot_id: &clock.boot_id,
            deadline_anchor_boot_ms,
            deadline_anchor_utc_hi_ms,
            reconcile_active_bound_ms: identity.reconcile_active_bound_ms,
            reconcile_timeout_ms: identity.reconcile_timeout_ms,
            reconcile_cancel_grace_ms: identity.reconcile_cancel_grace_ms,
        })
    })?;
    Ok(LoadedSuspendWait {
        record,
        identity,
        clock,
        suspend_timeout_ms,
        max_slew_ppm,
    })
}

fn complete_persisted_suspend_wait(
    step: Step<'_>,
    call: &Call<'_>,
    effect: &EffectRequest,
    record: &SuspendWaitRecord,
    store: &SharedStore<'_>,
) -> Result<Control> {
    let bytes = record
        .result
        .as_deref()
        .ok_or(Error::Invalid(super::RECORDED_SHAPE))?;
    let value: Value = serde_json::from_slice(bytes)?;
    let transition = super::effects::result(step, call, value)?;
    store.with(|store| {
        if !matches!(
            store.effect(&effect.key)?,
            Some((_, EffectState::Completed(_)))
        ) {
            store.complete_operation(effect, bytes.to_vec(), None)?;
        }
        Ok::<_, Error>(())
    })?;
    Ok(transition)
}

fn complete_suspend_wait_value(
    step: Step<'_>,
    call: &Call<'_>,
    effect: &EffectRequest,
    value: Value,
    store: &SharedStore<'_>,
) -> Result<Control> {
    let bytes = canonical(&value)?;
    let transition = super::effects::result(step, call, value)?;
    store.with(|store| {
        store.complete_suspend_wait(&effect.key, bytes.clone())?;
        store.complete_operation(effect, bytes, None)?;
        Ok::<_, Error>(())
    })?;
    Ok(transition)
}

#[allow(clippy::too_many_arguments)]
fn finish_suspend_wait_after_initiating(
    step: Step<'_>,
    call: &mut Call<'_>,
    effect: &EffectRequest,
    adapter: &dyn Adapter,
    store: &SharedStore<'_>,
    exec: &super::execution::Execution<'_>,
    identity: &SuspendWaitIdentity<'_>,
    mut record: SuspendWaitRecord,
) -> Result<SuspendWaitRecovery> {
    // Callback reads are replayable and do not launch a connector process.
    if let SuspendResumeOutcome::Completed(value) =
        adapter.poll_suspend_wait(call, effect, &record)?
    {
        return complete_suspend_wait_value(step, call, effect, value, store)
            .map(SuspendWaitRecovery::Completed);
    }

    let (now, _) = store.with(|store| exec.clock(store))?;
    let suspend_deadline_boot_ms = record
        .suspend_deadline_boot_ms
        .unwrap_or(record.deadline_anchor_boot_ms);
    let suspend_deadline_utc_hi_ms = record
        .suspend_deadline_utc_hi_ms
        .unwrap_or(record.deadline_anchor_utc_hi_ms);
    if record.timeout_reconciliation.attempts == 0 && !record.remaining(&now).is_zero() {
        return Ok(SuspendWaitRecovery::Suspended(SuspendWaitKey {
            authority_instance_id: effect.key.authority_instance_id.clone(),
            effect_id: effect.key.effect_id.clone(),
            run_id: identity.run_id.to_owned(),
            frame: call.frame.clone(),
            host_wait_token: record.host_wait_token,
            suspend_deadline_boot_ms,
            suspend_deadline_utc_hi_ms,
        }));
    }

    // The final probe is independent of the elapsed suspended span.
    if record.reconcile_active_bound_ms > 0
        && store.with(|store| store.launch_recorded(&effect.key))?
    {
        if let Some(Observation::Completed(value)) = reconcile_suspend_wait(
            store,
            exec,
            call,
            effect,
            adapter,
            &record,
            SuspendProbePhase::Timeout,
        )? {
            return complete_suspend_wait_value(step, call, effect, value, store)
                .map(SuspendWaitRecovery::Completed);
        }
    }
    if call.cancellation.load(Ordering::Acquire) {
        return Err(Error::Deadline);
    }
    store.with(|store| store.timeout_suspend_wait(&effect.key))?;
    record.phase = SuspendWaitPhase::TimedOut;
    Ok(SuspendWaitRecovery::TimedOut(record))
}

/// Phase-1 recovery for an already-launched `suspend_wait` remote mutation,
/// sharing the exact `Initiating -> Suspended -> Timeout` state machine and
/// bounded reconciliation probe accounting with `execute_suspend_wait` without
/// claiming any fresh launch or advancing subsequent calls or hooks.
pub(super) fn reconcile_launched_suspend_wait(
    step: Step<'_>,
    call: &mut Call<'_>,
    effect: &EffectRequest,
    adapter: &dyn Adapter,
    store: &SharedStore<'_>,
    exec: &super::execution::Execution<'_>,
) -> Result<SuspendWaitRecovery> {
    let LoadedSuspendWait {
        mut record,
        identity,
        clock,
        suspend_timeout_ms,
        max_slew_ppm,
    } = load_or_initiate_suspend_wait(step, effect, store, exec)?;

    if record.phase == SuspendWaitPhase::Completed {
        return complete_persisted_suspend_wait(step, call, effect, &record, store)
            .map(SuspendWaitRecovery::Completed);
    }

    if record.phase == SuspendWaitPhase::TimedOut {
        return Ok(SuspendWaitRecovery::TimedOut(record));
    }

    if record.phase == SuspendWaitPhase::Initiating
        && record.timeout_reconciliation.attempts == 0
        && !record.remaining(&clock).is_zero()
    {
        adapter.prepare_suspend_wait(call, &record)?;
        if let SuspendResumeOutcome::Completed(value) =
            adapter.poll_suspend_wait(call, effect, &record)?
        {
            return complete_suspend_wait_value(step, call, effect, value, store)
                .map(SuspendWaitRecovery::Completed);
        }

        let initiate_timeout = call.timeout;
        if call.cancellation.load(Ordering::Acquire) {
            return Err(Error::Deadline);
        }
        exec.authorize(call)?;
        store.with(|store| {
            exec.with_admission(store, |store, _, remaining| {
                if call.cancellation.load(Ordering::Acquire) {
                    return Err(Error::Deadline);
                }
                let (launch_clock, launch_remaining) = exec.clock(store)?;
                call.timeout = initiate_timeout
                    .min(remaining)
                    .min(launch_remaining)
                    .min(record.remaining(&launch_clock));
                if !store.launch_recorded(&effect.key)? {
                    return Err(Error::Invalid(
                        "unlaunched suspend_wait in phase-1 reconciliation",
                    ));
                }
                Ok(())
            })
        })?;

        if identity.reconcile_timeout_ms > 0
            && let Some(Observation::Completed(value)) = reconcile_suspend_wait(
                store,
                exec,
                call,
                effect,
                adapter,
                &record,
                SuspendProbePhase::Initiating,
            )?
        {
            return complete_suspend_wait_value(step, call, effect, value, store)
                .map(SuspendWaitRecovery::Completed);
        }

        call.timeout = initiate_timeout;
        if call.cancellation.load(Ordering::Acquire) {
            return Err(Error::Deadline);
        }
        let err_susp_ms = err_local_ms(suspend_timeout_ms, max_slew_ppm)?;
        record = store.with(|store| {
            let (suspended_clock, _) = exec.clock(store)?;
            Ok::<_, Error>(store.mark_suspend_wait_suspended(
                &effect.key,
                &suspended_clock,
                suspend_timeout_ms,
                err_susp_ms,
            )?)
        })?;
    }

    finish_suspend_wait_after_initiating(
        step, call, effect, adapter, store, exec, &identity, record,
    )
}

fn reconcile_suspend_wait(
    store: &SharedStore<'_>,
    exec: &super::execution::Execution<'_>,
    call: &mut Call<'_>,
    effect: &EffectRequest,
    adapter: &dyn Adapter,
    wait: &SuspendWaitRecord,
    phase: SuspendProbePhase,
) -> Result<Option<Observation>> {
    if call.cancellation.load(Ordering::Acquire) {
        return Err(Error::Deadline);
    }
    exec.authorize(call)?;
    let timeout = store.with(|store| {
        exec.with_admission(store, |store, _, remaining| {
            if call.cancellation.load(Ordering::Acquire) {
                return Err(Error::Deadline);
            }
            let (clock, current_remaining) = exec.clock(store)?;
            let remaining = remaining.min(current_remaining);
            let remaining = match phase {
                SuspendProbePhase::Initiating => remaining.min(call.timeout),
                SuspendProbePhase::Timeout => remaining,
            };
            let Some(timeout) = store.reserve_suspend_probe(effect, phase, &clock, remaining)?
            else {
                return Ok(None);
            };
            // Store contention can consume time after admission. The committed
            // reservation is still spent if the refreshed deadline prevents entry.
            let (clock, remaining) = exec.clock(store)?;
            let remaining = match phase {
                SuspendProbePhase::Initiating => remaining.min(wait.remaining(&clock)),
                SuspendProbePhase::Timeout => remaining,
            };
            let timeout = timeout.min(remaining.saturating_sub(std::time::Duration::from_millis(
                wait.reconcile_cancel_grace_ms,
            )));
            if call.cancellation.load(Ordering::Acquire) {
                return Err(Error::Deadline);
            }
            if timeout.is_zero() {
                return Ok(None);
            }
            Ok(Some(timeout))
        })
    })?;
    let Some(timeout) = timeout else {
        return Ok(None);
    };
    let previous_timeout = std::mem::replace(&mut call.timeout, timeout);
    let observation = adapter.reconcile(call, effect);
    call.timeout = previous_timeout;
    observation
        .map(Some)
        .map_err(|source| Error::UncertainDispatch {
            frame: call.frame.as_str().into(),
            source: Box::new(source),
        })
}

/// The identity of the effect that records the use of a grant's approval.
fn issue_id(run_id: &str, frame: &FrameKey) -> Result<String> {
    Ok(hash(&canonical(&json!([
        afl_ir::ISSUE_GRANT_OP,
        run_id,
        frame.as_str()
    ]))?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{reducer::execution::ClockEvidence, storage::EffectKey};
    use std::time::Duration;

    #[test]
    fn suspend_wait_uses_persisted_clamped_deadline_on_either_clock() {
        let mut wait = SuspendWaitRecord {
            key: EffectKey {
                authority_instance_id: "authority".into(),
                effect_id: "effect".into(),
            },
            run_id: "run".into(),
            frame: FrameKey::new("fk1:wait").unwrap(),
            op_id: "fixture".into(),
            host_wait_token: "wt1-fixture".into(),
            phase: SuspendWaitPhase::Initiating,
            boot_id: "original".into(),
            deadline_anchor_boot_ms: 5_000,
            deadline_anchor_utc_hi_ms: 15_000,
            suspend_deadline_boot_ms: None,
            suspend_deadline_utc_hi_ms: None,
            reconcile_active_bound_ms: 0,
            reconcile_timeout_ms: 0,
            reconcile_cancel_grace_ms: 0,
            initiate_reconciliation: Default::default(),
            timeout_reconciliation: Default::default(),
            result: None,
        };
        let mut clock = ClockEvidence {
            boot_id: "original".into(),
            boot_ms: 1_000,
            utc_upper_ms: 11_000,
            utc_lower_ms: 11_000,
        };

        assert_eq!(wait.remaining(&clock), Duration::from_secs(4));
        wait.phase = SuspendWaitPhase::Suspended;
        wait.suspend_deadline_boot_ms = Some(3_000);
        wait.suspend_deadline_utc_hi_ms = Some(14_000);
        assert_eq!(wait.remaining(&clock), Duration::from_secs(2));

        clock.boot_id = "different".into();
        assert_eq!(wait.remaining(&clock), Duration::from_secs(3));
        clock.utc_upper_ms = 14_000;
        assert_eq!(wait.remaining(&clock), Duration::ZERO);
    }
}
