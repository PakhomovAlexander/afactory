use std::collections::BTreeSet;

use afl_ir::{Opcode, OwnerGroups, distinct_signers};
use serde_json::{Value, json};

use crate::{Object, Reason, Result, Status, fail, values};

use super::{Execution, StepResult, denied, list, number, terminal, text};

pub(super) struct Receipt {
    authorized: bool,
    op: Option<String>,
    args: Object,
    consumed: bool,
}

impl Receipt {
    pub(super) fn consume(&mut self, operation: &str, args: &Object) -> StepResult<()> {
        if self.consumed
            || !self.authorized
            || self.op.as_deref() != Some(operation)
            || self.args != *args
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
        let groups = &self.suite.trust.owners;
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
        let hooks: Vec<_> = self
            .hooks
            .iter()
            .copied()
            .filter(|hook| hook.operands["target"].as_str() == op.path.rsplit('/').next())
            .collect();
        let requested = self.clock.boot;
        for hook in hooks {
            self.block(&hook.path, &mut scope.clone())?;
        }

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
        let signers: BTreeSet<_> = mock
            .signers
            .as_ref()
            .into_iter()
            .flatten()
            .cloned()
            .collect();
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
        let choice = mock.decision.as_deref();
        if choice.is_some_and(|choice| !list(&args["choice"]).iter().any(|v| v == choice)) {
            return Err(fail("E0803", format!("{frame}: choice is not offered")).into());
        }
        let expired = latency >= expires || self.clock.boot - requested >= expires;
        if expired || choice.is_none() || !satisfies(authority, groups, &voting)? {
            self.clock
                .advance(expires.saturating_sub(self.clock.boot - requested), false)?;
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
        self.clock
            .advance(latency.saturating_sub(self.clock.boot - requested), false)?;
        let choice = choice.expect("choice checked before admission");
        let authorized = list(&args["authorized_choices"])
            .iter()
            .any(|v| v == choice);
        let binding = &args["consumer_binding"];
        let bound_args = if binding.is_null() {
            Object::new()
        } else {
            self.values(&binding["args"], scope, &op.path)?
        };
        self.receipts.insert(
            frame.into(),
            Receipt {
                authorized,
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
