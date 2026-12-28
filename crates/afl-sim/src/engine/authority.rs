use std::collections::BTreeSet;

use afl_ir::{
    Opcode, OwnerGroups,
    binding::{self, DecisionAuthority, SignedDecision},
    distinct_signers, source_digest,
};
use serde_json::{Value, json};

use crate::{Object, Reason, Result, Status, fail, values};

use super::{Execution, StepResult, Stop, denied, list, number, terminal, text};

pub(super) struct Receipt {
    authorized: bool,
    pub(super) authority: Value,
    op: Option<String>,
    args: String,
    consumed: bool,
}

impl Receipt {
    pub(super) fn consume(&mut self, operation: &str, args: &str) -> StepResult<()> {
        if self.consumed
            || !self.authorized
            || self.op.as_deref() != Some(operation)
            || self.args != args
        {
            return Err(denied(
                "E0506",
                "decision receipt is spent, unauthorized, or bound to different consumer arguments",
            ));
        }
        self.consumed = true;
        Ok(())
    }
}

impl Execution<'_> {
    pub(super) async fn pause_for_budget(&mut self, path: &str, scope: &Object) -> StepResult<()> {
        let mut parent = path;
        loop {
            let prefix = parent.rsplit_once('/').map_or("", |(prefix, _)| prefix);
            let pause = if prefix.is_empty() {
                self.plan.ops.get("$budget_pause")
            } else {
                self.plan
                    .ops
                    .get(format!("{prefix}/$budget_pause").as_str())
            };
            if let Some(&pause) = pause {
                let operands = &pause.operands;
                let limit = self
                    .resolve_cost_limit(operands, scope)?
                    .unwrap_or_else(|| number(&operands["max_cost_usd"]));
                let percent = self.shared.borrow().ledger.percent(limit);
                if percent >= number(&operands["percent"]) {
                    let selector = super::selectors::path(&pause.path, &self.iterations);
                    let frame = {
                        let mut shared = self.shared.borrow_mut();
                        let used = shared.budget_pauses.entry(selector.clone()).or_default();
                        (*used < number(&operands["max_pauses"])).then(|| {
                            let frame = format!("{selector}@{used}");
                            *used += 1;
                            frame
                        })
                    };
                    if let Some(frame) = frame {
                        match self.decide(pause, scope, &frame).await {
                            Ok(_) => {
                                self.shared.borrow_mut().receipts.remove(&frame);
                            }
                            Err(Stop::OptionalExpired(_)) => {
                                return Err(terminal(
                                    Status::Cancelled,
                                    Some(Reason::DecideExpired),
                                    None,
                                ));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
            if prefix.is_empty() {
                return Ok(());
            }
            parent = prefix;
        }
    }

    pub(super) async fn decide(
        &mut self,
        op: &Opcode,
        scope: &Object,
        frame: &str,
    ) -> StepResult<Value> {
        self.arm_time_left()?;
        let args = &op.operands;
        let authority = &args["authority"];
        let mut excluded = BTreeSet::new();
        for expr in list(&authority["exclude"]) {
            let value = self.value(expr, scope, &op.path)?;
            let principals = value
                .as_array()
                .map_or_else(|| vec![&value], |items| items.iter().collect());
            for principal in principals {
                if principal.is_null() {
                    continue;
                } // Optional simulated requester omitted.
                let resolved = principal.as_str().and_then(|value| {
                    if values::principal(value) {
                        Some(value.to_owned())
                    } else {
                        self.suite
                            .trust
                            .payee_directory
                            .get(value)
                            .filter(|mapped| values::principal(mapped))
                            .cloned()
                    }
                });
                let Some(principal) = resolved else {
                    self.event(frame, "decide_unsatisfiable_escalated");
                    return Err(terminal(
                        Status::Escalated,
                        Some(Reason::DecideUnsatisfiableEscalated),
                        Some("unresolved excluded principal".into()),
                    ));
                };
                excluded.insert(principal);
            }
        }
        let groups = self.trust.map_or(
            &self.suite.trust.owners,
            afl_ir::trust::VerifiedTrust::owners,
        );
        let eligible = filtered(groups, |p| !excluded.contains(p));
        let quorum_name = text(&authority["quorum"]["group"]);
        let quorum_min = number(&authority["quorum"]["k"]);
        if !satisfies(authority, groups, &eligible)? {
            self.event(frame, "decide_unsatisfiable_escalated");
            return Err(terminal(
                Status::Escalated,
                Some(Reason::DecideUnsatisfiableEscalated),
                None,
            ));
        }

        self.event(frame, "decision_requested");
        let requested = self.clock.boot;
        let requested_utc = self.clock.utc();
        self.fire_hooks(
            "on_decision_requested",
            op.path.rsplit('/').next().expect("decision has a name"),
            None,
        )
        .await?;

        let mock = self.mock(frame)?;
        if !mock.fields.is_empty()
            || mock.expect_input.is_some()
            || mock.expect_mounts.is_some()
            || mock.expect_filesystem.is_some()
            || mock.present.is_some()
            || mock.value.is_some()
            || mock.error.is_some()
        {
            return Err(fail("E0803", format!("{frame}: unexpected decision mock fields")).into());
        }
        if let Some(digest) = &mock.bound_payload_digest {
            if !values::digest(digest)
                || args["payload_digest"].is_null()
                || self.value(&args["payload_digest"], scope, &op.path)? != digest.as_str()
            {
                self.event(frame, "decision_binding_mismatch");
                return Err(denied(
                    "E0506",
                    "mock signature has a different bound payload digest",
                ));
            }
        }
        let choice = mock.decision.as_deref();
        if choice.is_some_and(|choice| !list(&args["choice"]).iter().any(|v| v == choice)) {
            return Err(fail("E0803", format!("{frame}: choice is not offered")).into());
        }
        if choice.is_none() && mock.decision_proof.is_some() {
            return Err(denied("E0506", "decision signatures require a choice"));
        }
        let binding = &args["consumer_binding"];
        let bound_args = if binding.is_null() || choice.is_none() {
            "{}".to_owned()
        } else {
            consumer_arguments(
                &binding["args"],
                "type",
                &self.values(&binding["args"], scope, &op.path)?,
            )?
        };
        let mut resolved_authority = authority.clone();
        resolved_authority["exclude"] = json!(excluded);
        let signers: BTreeSet<_> = if let Some(trust) = self.trust {
            if mock.signers.is_some() {
                return Err(denied(
                    "E0506",
                    "signed simulation requires decision signatures",
                ));
            }
            if let Some(choice) = choice {
                let proof = mock
                    .decision_proof
                    .as_ref()
                    .ok_or_else(|| denied("E0506", "missing decision signatures"))?;
                let crate::DecisionProofSchema::V2 = proof.schema;
                if proof.signatures.is_empty() {
                    return Err(denied("E0506", "missing decision signatures"));
                }
                let digest = |value: &Value| {
                    binding::canonical(value)
                        .map(|bytes| source_digest(&bytes))
                        .map_err(|detail| denied("E0506", detail))
                };
                let pin = &self.plan.ir.ir_digest;
                let meta = &self.case.run_meta;
                let run_digest = digest(&json!({
                    "domain": "afl/sim-run@1", "pin_digest": pin,
                    "scenario": self.suite.scenario, "case": self.case.name,
                    "started_by": meta.started_by, "requested_by": meta.requested_by,
                    "start_time": meta.start_time, "inputs": self.case.inputs,
                    "seed": self.shared.borrow().report.seed,
                }))?;
                let run_id = format!("run_{}", &run_digest["sha256:".len()..]);
                let frame_key = format!("fk1:{frame}");
                let nonce_digest =
                    digest(&json!([run_id, frame_key, op.path, requested.to_string()]))?;
                let nonce = format!("n_{}", &nonce_digest["sha256:".len()..]);
                let expires = args["expires_ms"]
                    .as_i64()
                    .and_then(|ttl| requested_utc.checked_add(ttl))
                    .ok_or_else(|| denied("E0506", "decision expiry exceeds signed i64"))?;
                let evaluate = |key: &str| {
                    if args[key].is_null() {
                        Ok(Value::Null)
                    } else {
                        self.value(&args[key], scope, &op.path)
                    }
                };
                let prompt_digest = digest(&json!({
                    "prompt": evaluate("prompt")?,
                    "payload_digest": evaluate("payload_digest")?,
                }))?;
                let standalone_args;
                let (op_id, args_jcs) = if let Some(op_id) = binding["op_id"].as_str() {
                    (op_id, bound_args.as_str())
                } else {
                    let values = list(&args["bind"])
                        .iter()
                        .map(|arg| {
                            let value = self.value(arg, scope, &op.path)?;
                            binding::encode_v3(&arg["type"], &value)
                                .map_err(|detail| fail("E0506", detail))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    standalone_args = binding::canonical(&json!({"bindings": values}))
                        .map_err(|detail| denied("E0506", detail))?;
                    ("@std/control@1.decide@1", standalone_args.as_str())
                };
                let bytes = SignedDecision {
                    pin_digest: pin,
                    run_id: &run_id,
                    frame_key: &frame_key,
                    decide_step_id: op.path.rsplit('/').next().expect("decision has a name"),
                    nonce: &nonce,
                    expires_at_ms: expires,
                    authority: DecisionAuthority {
                        group: quorum_name,
                        quorum: authority["quorum"]["k"]
                            .as_i64()
                            .ok_or_else(|| denied("E0506", "decision quorum exceeds signed i64"))?,
                        require_groups: &authority["require_groups"],
                        all_of_groups: &authority["all_of_groups"],
                        exclude: &excluded,
                        allow_self_approval: authority["allow_self_approval"] == true,
                    },
                    authorized_choices: &args["authorized_choices"],
                    choice,
                    prompt_digest: &prompt_digest,
                    op_id,
                    args_jcs,
                }
                .canonical_v3()
                .map_err(|detail| denied("E0506", detail))?;
                for (signer, signature) in &proof.signatures {
                    trust
                        .verify_simulated_decision_signature(signer, signature, bytes.as_bytes())
                        .map_err(|error| denied("E0506", error))?;
                }
                proof.signatures.keys().cloned().collect()
            } else {
                BTreeSet::new()
            }
        } else {
            if mock.decision_proof.is_some() {
                return Err(denied(
                    "E0506",
                    "decision signatures require authenticated trust",
                ));
            }
            mock.signers.iter().flatten().cloned().collect()
        };
        if signers.iter().any(|p| !values::principal(p)) {
            return Err(fail("E0803", format!("{frame}: invalid signer identity")).into());
        }
        let dropped: Vec<_> = signers.intersection(&excluded).cloned().collect();
        if !dropped.is_empty() {
            self.shared
                .borrow_mut()
                .report
                .audited_dropped_signers
                .insert(frame.into(), dropped.clone());
        }
        let voting = filtered(&eligible, |p| signers.contains(p));
        let count = voting[quorum_name].len() as u64;
        self.shared.borrow_mut().report.valid_quorum_count = count;
        let expires = number(&args["expires_ms"]);
        let latency = mock.latency_ms.unwrap_or(0);
        let expired = latency >= expires || self.clock.boot - requested >= expires;
        if expired || choice.is_none() || !satisfies(authority, groups, &voting)? {
            self.wait_for_decision(expires.saturating_sub(self.clock.boot - requested))
                .await?;
            let reason = if !dropped.is_empty() && count == 0 {
                Reason::DecideExcludedAndExpired
            } else if !signers.is_empty()
                && (count < quorum_min || !satisfies(authority, groups, &voting)?)
            {
                Reason::DecideExpiredShortQuorum
            } else {
                Reason::DecideExpired
            };
            self.event(
                frame,
                match reason {
                    Reason::DecideExcludedAndExpired => "decide_excluded_and_expired",
                    Reason::DecideExpiredShortQuorum => "decide_expired_short_quorum",
                    _ => "decide_expired",
                },
            );
            return Err(terminal(Status::Cancelled, Some(reason), None));
        }
        self.wait_for_decision(latency.saturating_sub(self.clock.boot - requested))
            .await?;
        let choice = choice.expect("choice checked before admission");
        let authorized = list(&args["authorized_choices"])
            .iter()
            .any(|v| v == choice);
        if !authorized && binding.is_null() {
            self.event(frame, "decision_denied");
            return Err(terminal(Status::Cancelled, None, None));
        }
        self.shared.borrow_mut().receipts.insert(
            frame.into(),
            Receipt {
                authorized,
                authority: resolved_authority,
                op: binding["op_id"].as_str().map(str::to_owned),
                args: bound_args,
                consumed: false,
            },
        );
        self.event(
            frame,
            if authorized {
                "decision_authorized"
            } else {
                "decision_denied"
            },
        );
        Ok(json!({"choice": choice, "$receipt": frame}))
    }

    async fn wait_for_decision(&mut self, elapsed: u64) -> StepResult<()> {
        if let Some(remaining) = self.arm_time_left()?
            && elapsed >= remaining
        {
            self.advance(remaining, false).await?;
            return Err(Stop::OptionalExpired(
                self.arm_deadline.expect("optional arm"),
            ));
        }
        self.advance(elapsed, false).await?;
        Ok(())
    }
}

pub(super) fn consumer_arguments(
    arguments: &Value,
    type_key: &str,
    values: &Object,
) -> Result<String> {
    let typed = values
        .iter()
        .map(|(name, value)| {
            let ty = &arguments[name][type_key];
            Ok((
                name.clone(),
                afl_ir::binding::encode_v3(
                    ty,
                    &values::normalize(value.clone(), ty, &Value::Null)?,
                )
                .map_err(|detail| fail("E0803", detail))?,
            ))
        })
        .collect::<Result<serde_json::Map<_, _>>>()?;
    afl_ir::binding::canonical(&Value::Object(typed)).map_err(|detail| fail("E0803", detail))
}

fn filtered(groups: &OwnerGroups, test: impl Fn(&str) -> bool) -> OwnerGroups {
    groups
        .iter()
        .map(|(name, members)| {
            (
                name.clone(),
                members.iter().filter(|p| test(p)).cloned().collect(),
            )
        })
        .collect()
}

fn satisfies(authority: &Value, owners: &OwnerGroups, eligible: &OwnerGroups) -> Result<bool> {
    let members = |group: &Value| {
        eligible
            .get(text(group))
            .ok_or_else(|| fail("E0801", format!("unknown owner group {group}")))
    };
    let quorum = &authority["quorum"];
    let voters = members(&quorum["group"])?;
    let count = number(&quorum["k"]);
    if count > voters.len() as u64 {
        return Ok(false);
    }
    let mut slots = vec![voters; count as usize];
    for group in list(&authority["require_groups"]) {
        slots.push(members(group)?);
    }
    let mut reserved = BTreeSet::new();
    for group in list(&authority["all_of_groups"]) {
        let members = members(group)?;
        if members.is_empty()
            || members != &owners[text(group)]
            || members.iter().any(|p| !reserved.insert(p.clone()))
        {
            return Ok(false);
        }
    }
    Ok(distinct_signers(&slots, &reserved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_consume_canonical_typed_arguments_once() {
        for (scalar, spelling) in [("Principal", "principal:alice"), ("Identifier", "same")] {
            let scalar = json!({"kind": "scalar", "value": scalar});
            let text = json!({"kind": "scalar", "value": "Text"});
            let union = json!({"kind": "union", "value": [scalar, text]});
            let decision = json!({"target": {"type": union}});
            let call = json!({"target": {"ty": union}});
            let arguments = |ty| {
                Object::from([(
                    "target".into(),
                    afl_ir::binding::tagged(ty, json!(spelling)),
                )])
            };
            let bound = consumer_arguments(&decision, "type", &arguments(&scalar)).unwrap();
            let actual = consumer_arguments(&call, "ty", &arguments(&scalar)).unwrap();
            let different = consumer_arguments(&call, "ty", &arguments(&text)).unwrap();
            let wrapper = if scalar["value"] == "Principal" {
                "$principal"
            } else {
                "$ident"
            };
            assert_eq!(
                bound,
                format!(r#"{{"target":{{"{wrapper}":"{spelling}"}}}}"#)
            );
            assert_eq!(
                consumer_arguments(
                    &call,
                    "ty",
                    &Object::from([("target".into(), json!(spelling))])
                )
                .unwrap(),
                different
            );
            let mut receipt = Receipt {
                authorized: false,
                authority: Value::Null,
                op: Some("operation".into()),
                args: bound,
                consumed: false,
            };
            assert!(receipt.consume("operation", &actual).is_err());
            receipt.authorized = true;
            assert!(receipt.consume("operation", &different).is_err());
            assert!(receipt.consume("operation", &actual).is_ok());
            assert!(receipt.consume("operation", &actual).is_err());
        }
    }
}
