use std::collections::BTreeSet;

use afl_ir::{Opcode, OwnerGroups, distinct_signers};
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
    pub(super) fn decide(&mut self, op: &Opcode, scope: &Object, frame: &str) -> StepResult<Value> {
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
                let Some(principal) = principal.as_str().filter(|p| values::principal(p)) else {
                    self.event(frame, "decide_unsatisfiable_escalated");
                    return Err(terminal(
                        Status::Escalated,
                        Some(Reason::DecideUnsatisfiableEscalated),
                        Some("unresolved excluded principal".into()),
                    ));
                };
                excluded.insert(principal.to_owned());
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
        self.fire_hooks(
            "on_decision_requested",
            op.path.rsplit('/').next().expect("decision has a name"),
            None,
        )?;

        let mock = self.mock(frame)?;
        if !mock.fields.is_empty()
            || mock.expect_input.is_some()
            || mock.expect_mounts.is_some()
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
                let crate::DecisionProofSchema::V1 = proof.schema;
                if proof.signatures.is_empty() {
                    return Err(denied("E0506", "missing decision signatures"));
                }
                let wire = json!({
                    "schema": "afl/sim-decision-proof@1",
                    "ir_digest": self.plan.ir.ir_digest,
                    "frame": frame,
                    "started_by": self.case.run_meta.started_by,
                    "start_time": self.case.run_meta.start_time,
                    "requested_at_ms": requested,
                    "choice": choice,
                    "authority": resolved_authority,
                    "operation": binding["op_id"],
                    "arguments": serde_json::from_str::<Value>(&bound_args).expect("canonical argument JSON"),
                    "payload_digest": if args["payload_digest"].is_null() {
                        Value::Null
                    } else {
                        self.value(&args["payload_digest"], scope, &op.path)?
                    },
                });
                let bytes =
                    afl_ir::binding::canonical(&wire).map_err(|detail| denied("E0506", detail))?;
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
            self.report
                .audited_dropped_signers
                .insert(frame.into(), dropped.clone());
        }
        let voting = filtered(&eligible, |p| signers.contains(p));
        let count = voting[quorum_name].len() as u64;
        self.report.valid_quorum_count = count;
        let expires = number(&args["expires_ms"]);
        let latency = mock.latency_ms.unwrap_or(0);
        let expired = latency >= expires || self.clock.boot - requested >= expires;
        if expired || choice.is_none() || !satisfies(authority, groups, &voting)? {
            self.wait_for_decision(expires.saturating_sub(self.clock.boot - requested))?;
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
        self.wait_for_decision(latency.saturating_sub(self.clock.boot - requested))?;
        let choice = choice.expect("choice checked before admission");
        let authorized = list(&args["authorized_choices"])
            .iter()
            .any(|v| v == choice);
        self.receipts.insert(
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

    fn wait_for_decision(&mut self, elapsed: u64) -> StepResult<()> {
        if let Some(remaining) = self.arm_time_left()?
            && elapsed >= remaining
        {
            self.clock.advance(remaining, false)?;
            return Err(Stop::OptionalExpired(
                self.arm_deadline.expect("optional arm"),
            ));
        }
        self.clock.advance(elapsed, false)?;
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
                authorized: true,
                authority: Value::Null,
                op: Some("operation".into()),
                args: bound,
                consumed: false,
            };
            assert!(receipt.consume("operation", &different).is_err());
            assert!(receipt.consume("operation", &actual).is_ok());
            assert!(receipt.consume("operation", &actual).is_err());
        }
    }
}
