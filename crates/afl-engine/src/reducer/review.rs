//! Bundled review operations and their publication evidence join.

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use super::{
    CHECKPOINT_SCHEMA, Checkpoint, Control, Error, Result, State, Step,
    effects::operation_key,
    execution::{Call, Execution},
};
use crate::{
    approval::encoding::{canonical, hash},
    publication::{Check, GateEvidence, OPEN, oid},
    storage::{EffectState, Store},
};

const SUMMARY: &str = "@af/review@1.summarize_reviews@1";
const GATE: &str = "@af/review@1.evaluate_gate@1";
const VERIFY: &str = "@af/review@1.verify_goal@1";
const SEAL: &str = "@af/git@1.seal_snapshot@1";
const CHECK: &str = "@std/exec@1.run@1";
const AGENT: &str = "@std/agent@1.run@1";

pub(super) fn registered(operation: &str) -> bool {
    matches!(operation, SUMMARY | GATE | VERIFY)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report<'a> {
    blockers: i64,
    summary: &'a str,
}

impl Report<'_> {
    fn count(&self) -> Result<i64> {
        if self.blockers < 0 || self.summary.trim().is_empty() {
            return Err(Error::Invalid("review report"));
        }
        Ok(self.blockers)
    }
}

fn report(value: &Value) -> Result<Report<'_>> {
    Ok(Report::deserialize(value)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionalReport<'a> {
    #[serde(borrow)]
    some: Report<'a>,
}

fn summary(args: &Value) -> Result<Value> {
    let required = super::array(&args["findings"])?;
    if required.is_empty() {
        return Err(Error::Invalid("at least one required review report"));
    }
    let optional = Option::<OptionalReport<'_>>::deserialize(&args["optional_findings"])?;
    let blockers = required
        .iter()
        .map(report)
        .chain(optional.map(|report| Ok(report.some)))
        .try_fold(0_i64, |sum, report| {
            sum.checked_add(report?.count()?)
                .ok_or(Error::Invalid("review blocker count overflow"))
        })?;
    Ok(json!({"blocker_count": blockers}))
}

fn gate(args: &Value) -> Result<Value> {
    let bugs = report(&args["bugs_report"])?;
    let correctness = report(&args["correctness_report"])?;
    let bugs_count = bugs.count()?;
    let correctness_count = correctness.count()?;
    let checks_passed = super::boolean(&args["checks_passed"])?;
    let checks = super::string(&args["checks_summary"])?;
    if checks.trim().is_empty() {
        return Err(Error::Invalid("check summary"));
    }
    let passed = checks_passed && bugs_count == 0 && correctness_count == 0;
    let check_status = if checks_passed { "passed" } else { "failed" };
    Ok(json!({
        "passed": passed,
        "feedback": format!(
            "Checks {check_status}: {checks}\nBugs ({bugs_count} blockers): {}\nCorrectness ({correctness_count} blockers): {}",
            bugs.summary, correctness.summary,
        ),
    }))
}

pub(super) struct Receipt<'a> {
    step: Step<'a>,
    pub(super) identity: String,
    pub(super) authority: String,
    args: Value,
    pub(super) value: Value,
}

pub(super) struct Evidence<'a, 'host> {
    pub(super) ops: &'a [Step<'a>],
    pub(super) store: &'a Store,
    pub(super) exec: &'a Execution<'host>,
}

impl<'a> Evidence<'a, '_> {
    fn receipt(
        &self,
        step: Step<'a>,
        state: &State,
        operation: &str,
    ) -> Result<Option<Receipt<'a>>> {
        let provider = step.operands["harness"] == "afl-harness@1";
        let pin = if provider {
            let alias = &step.operands["args"]["provider"]["expression"];
            alias["ref"]
                .as_str()
                .and_then(|path| path.strip_prefix("env."))
                .and_then(|id| self.exec.pin.providers.get(id))
        } else {
            self.exec.pin.operations.get(operation)
        };
        let Some(pin) = pin else { return Ok(None) };
        let frame = state.frame(step.path)?;
        let key = operation_key(self.exec, &frame, operation, pin)?;
        let Some((request, EffectState::Completed(bytes))) = self.store.effect(&key)? else {
            return Ok(None);
        };
        if !self.store.launch_recorded(&key)?
            || request.run_id != self.exec.run.run_id
            || request.frame != frame
            || request.consumer.op_id != operation
        {
            return Err(Error::Invalid("review evidence effect identity"));
        }
        let binding: Value = serde_json::from_slice(&request.consumer.args_jcs)?;
        if binding["consumer_frame"] != frame.as_str()
            || binding["repository"] != self.exec.run.repository
            || binding["workflow"] != self.exec.run.workflow
        {
            return Err(Error::Invalid("review evidence consumer binding"));
        }
        if !binding["business_args"].is_object() {
            return Err(Error::Invalid(super::RECORDED_SHAPE));
        }
        let identity = hash(&canonical(&json!([
            key.authority_instance_id,
            key.effect_id,
            binding,
            hash(&bytes)
        ]))?);
        Ok(Some(Receipt {
            step,
            identity,
            authority: key.authority_instance_id,
            args: binding["business_args"].clone(),
            value: serde_json::from_slice(&bytes)?,
        }))
    }

    pub(super) fn unique(
        &self,
        state: &State,
        operation: &str,
        matches: impl Fn(&Receipt<'_>) -> Result<bool>,
    ) -> Result<Option<Receipt<'a>>> {
        let mut found = None;
        for &step in self.ops {
            if step.opcode == "call"
                && step.operands["operation"] == operation
                && let Some(receipt) = self.receipt(step, state, operation)?
                && matches(&receipt)?
            {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(receipt);
            }
        }
        Ok(found)
    }

    pub(super) fn context(&self, state: &State, receipt: &Receipt<'_>) -> Result<Option<Value>> {
        if receipt.step.operands["read_only"] != true {
            return Ok(None);
        }
        let Some(path) = receipt.step.operands["args"]["context"]["expression"]["ref"].as_str()
        else {
            return Ok(None);
        };
        let Some(bytes) = self
            .store
            .checkpoint(&self.exec.run.run_id, &state.frame(path)?)?
        else {
            return Ok(None);
        };
        let checkpoint: Checkpoint = serde_json::from_slice(&bytes)?;
        if checkpoint.schema != CHECKPOINT_SCHEMA {
            return Err(Error::Invalid("checkpoint schema"));
        }
        let Control::Bind(context) = checkpoint.control else {
            return Ok(None);
        };
        if receipt.args["context"]["$digest"] != hash(&canonical(&context)?) {
            return Ok(None);
        }
        Ok(Some(context))
    }

    fn mounts(&self, state: &State, receipt: &Receipt<'_>) -> Result<Option<Value>> {
        Ok(self
            .context(state, receipt)?
            .map(|context| context["mounts"].clone()))
    }

    fn review_matches(&self, state: &State, receipt: &Receipt<'_>, diff: &Value) -> Result<bool> {
        const EMPTY_DIFF_DIGEST: &str =
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        Ok(self.mounts(state, receipt)?.is_some_and(|mounts| {
            if let Some(patch) = mounts.get("diff_patch") {
                return patch
                    .as_str()
                    .and_then(afl_ir::value::ArtifactRef::parse)
                    .is_some_and(|reference| {
                        reference.media_type == "text/x-patch" && diff == reference.digest
                    });
            }
            // Non-patch codebase research panels bind `worktree.empty_diff_digest`
            // alongside at least one mounted source artifact (e.g., `code_slice`).
            diff == EMPTY_DIFF_DIGEST
                && mounts.as_object().is_some_and(|map| {
                    map.values().any(|value| {
                        value
                            .as_str()
                            .and_then(afl_ir::value::ArtifactRef::parse)
                            .is_some()
                    })
                })
        }))
    }

    fn panel(&self, state: &State, args: &Value) -> Result<()> {
        let required = super::array(&args["findings"])?;
        let optional = args["optional_findings"].get("some");
        let mut reports = required.iter().chain(optional).collect::<Vec<_>>();
        for &step in self.ops {
            if step.opcode == "call"
                && step.operands["operation"] == AGENT
                && let Some(receipt) = self.receipt(step, state, AGENT)?
                && self.review_matches(state, &receipt, &args["diff_digest"])?
                && let Some(index) = reports.iter().position(|report| *report == &receipt.value)
            {
                reports.swap_remove(index);
            }
        }
        if reports.is_empty() {
            Ok(())
        } else {
            Err(Error::Invalid(
                "missing or inconsistent review panel evidence",
            ))
        }
    }

    fn development_gate(&self, state: &State, args: &Value) -> Result<()> {
        let seal = self.unique(state, SEAL, |receipt| {
            Ok(receipt.value["diff_digest"] == args["diff_digest"])
        })?;
        let check = if let Some(seal) = seal {
            self.unique(state, CHECK, |receipt| {
                Ok(
                    receipt.args["tree_ref"]["$artifact_ref"] == seal.value["tree_ref"]
                        && receipt.args["profile"] == "task"
                        && receipt.value["passed"] == args["checks_passed"]
                        && receipt.value["summary"] == args["checks_summary"]
                        && receipt.value["checks_digest"]
                            .as_str()
                            .is_some_and(af_contracts::is_digest),
                )
            })?
        } else {
            None
        };
        if check.is_none() {
            return Err(Error::Invalid(
                "missing or inconsistent development check receipt",
            ));
        }
        let mut frames = BTreeSet::new();
        for (field, focus) in [
            ("bugs_report", "bugs"),
            ("correctness_report", "correctness"),
        ] {
            let receipt = self.unique(state, AGENT, |receipt| {
                Ok(receipt.args["input"]["focus"] == focus
                    && receipt.value == args[field]
                    && self.review_matches(state, receipt, &args["diff_digest"])?)
            })?;
            if !receipt.is_some_and(|receipt| frames.insert(receipt.step.path)) {
                return Err(Error::Invalid(
                    "missing or inconsistent development review receipt",
                ));
            }
        }
        Ok(())
    }

    /// Resolve the selected round's gate. A top-level gate is a single round.
    fn gate_round(
        &self,
        state: &State,
        rounds: u64,
        diff: &Value,
    ) -> Result<Option<(State, Receipt<'a>)>> {
        let mut found = None;
        for &step in self.ops {
            if step.opcode != "call" || step.operands["operation"] != GATE {
                continue;
            }
            let mut round = state.clone();
            if let Some(owner) = self.ops.iter().find(|owner| {
                owner.opcode == "revise"
                    && step
                        .path
                        .strip_prefix(owner.path)
                        .is_some_and(|rest| rest.starts_with('/'))
            }) {
                if owner.operands["upper_bound"]
                    .as_u64()
                    .is_none_or(|max| rounds > max)
                {
                    continue;
                }
                round.epochs.push((owner.path.into(), rounds - 1));
            } else if rounds != 1 {
                continue;
            }
            if let Some(receipt) = self.receipt(step, &round, GATE)?
                && receipt.value["passed"] == true
                && &receipt.args["diff_digest"]["$digest"] == diff
            {
                if found.is_some() {
                    return Ok(None);
                }
                found = Some((round, receipt));
            }
        }
        Ok(found)
    }

    fn goal(&self, state: &State, args: &Value) -> Result<Option<GateEvidence>> {
        let diff = &args["diff_digest"];
        let commit = &args["commit_sha"];
        if !oid(super::string(commit)?) || !af_contracts::is_digest(super::string(diff)?) {
            return Ok(None);
        }
        let Some(rounds) = args["rounds_used"].as_u64().filter(|n| *n > 0) else {
            return Ok(None);
        };
        let Some((round, gate)) = self.gate_round(state, rounds, diff)? else {
            return Ok(None);
        };
        let Some(seal) = self.unique(&round, SEAL, |r| {
            Ok(&r.value["commit_sha"] == commit
                && &r.value["diff_digest"] == diff
                && r.value["changed_paths"] == args["changed_paths"])
        })?
        else {
            return Ok(None);
        };
        let tree = &seal.value["tree_ref"];
        let patch = &seal.value["diff_ref"];
        if !afl_ir::value::ArtifactRef::parse(super::string(patch)?).is_some_and(|reference| {
            reference.digest == diff && reference.media_type == "text/x-patch"
        }) || afl_ir::value::ArtifactRef::parse(super::string(tree)?).is_none_or(|reference| {
            !matches!(
                reference.media_type,
                "application/vnd.af.tree" | "application/vnd.afl.local-tree+json"
            )
        }) {
            return Ok(None);
        }
        let Some(check) = self.unique(&round, CHECK, |r| {
            Ok(&r.args["tree_ref"]["$artifact_ref"] == tree
                && r.args["profile"] == "task"
                && r.value["checks_digest"] == args["checks_digest"]
                && r.value["passed"] == true
                && gate.args["checks_passed"] == true
                && r.value["summary"] == gate.args["checks_summary"])
        })?
        else {
            return Ok(None);
        };
        let mut reviews = Vec::new();
        for field in ["bugs_report", "correctness_report"] {
            let other = reviews.first().map(|r: &Receipt<'_>| r.step.path);
            let Some(review) = self.unique(&round, AGENT, |r| {
                Ok(r.value["blockers"] == 0
                    && gate.args[field]["blockers"]["$i64"] == "0"
                    && r.value["summary"] == gate.args[field]["summary"]
                    && r.args["input"]["focus"] == field.trim_end_matches("_report")
                    && Some(r.step.path) != other
                    && self
                        .mounts(&round, r)?
                        .is_some_and(|m| &m["diff_patch"] == patch))
            })?
            else {
                return Ok(None);
            };
            reviews.push(review);
        }
        let Some(evaluation) = self.unique(state, AGENT, |r| {
            Ok(r.value == args["evaluation"]
                && &r.args["input"]["commit_sha"] == commit
                && &r.args["input"]["diff_digest"]["$digest"] == diff
                && reviews
                    .iter()
                    .all(|review| review.args["provider"] != r.args["provider"])
                && self
                    .mounts(state, r)?
                    .is_some_and(|m| &m["candidate_tree"] == tree && &m["candidate_diff"] == patch))
        })?
        else {
            return Ok(None);
        };
        let checks_digest = super::string(&check.value["checks_digest"])?;
        if !af_contracts::is_digest(checks_digest) {
            return Ok(None);
        }
        Ok(Some(GateEvidence {
            schema: "afl/publication-gate@1".into(),
            commit_sha: super::string(commit)?.into(),
            diff_digest: super::string(diff)?.into(),
            checks: BTreeMap::from([(
                "task".into(),
                Check {
                    passed: true,
                    receipt_digest: checks_digest.into(),
                },
            )]),
            review_digest: hash(&canonical(&json!([
                seal.identity,
                check.identity,
                gate.identity,
                reviews[0].identity,
                reviews[1].identity,
            ]))?),
            evaluation_digest: evaluation.identity,
        }))
    }
}

pub(super) fn dispatch(
    ops: &[Step<'_>],
    state: &State,
    store: &Store,
    exec: &Execution<'_>,
    call: &Call<'_>,
) -> Result<(Value, Option<GateEvidence>)> {
    let args = call.arguments;
    let evidence = Evidence { ops, store, exec };
    match call.operation {
        op if super::report::registered(op) => Ok((
            super::report::dispatch(&evidence, state, exec.host, call)?,
            None,
        )),
        SUMMARY => {
            let value = summary(args)?;
            evidence.panel(state, args)?;
            Ok((value, None))
        }
        GATE => {
            let value = gate(args)?;
            evidence.development_gate(state, args)?;
            Ok((value, None))
        }
        VERIFY => {
            let rejected = |reason: &str| {
                (
                    json!({
                        "accepted": false, "reason": reason, "pr_body": "",
                        "evidence_digest": hash(&[]), "touches_protected_paths": false,
                    }),
                    None,
                )
            };
            let reason = super::string(&args["evaluation"]["reason"])?;
            if !super::boolean(&args["evaluation"]["accepted"])? {
                return Ok(rejected(reason));
            }
            if reason.trim().is_empty() {
                return Ok(rejected("Missing evaluation reason"));
            }
            let Some(gate) = evidence.goal(state, args)? else {
                return Ok(rejected("Missing or inconsistent gate evidence"));
            };
            let paths: Vec<String> = serde_json::from_value(args["changed_paths"].clone())?;
            if paths.is_empty()
                || paths.windows(2).any(|pair| pair[0] >= pair[1])
                || paths.iter().any(|path| {
                    let decoded = af_contracts::decode_path(path);
                    af_contracts::encode_path(&decoded) != *path
                        || decoded.contains(&0)
                        || decoded
                            .split(|b| *b == b'/')
                            .any(|part| matches!(part, b"" | b"." | b".."))
                })
            {
                return Ok(rejected("Invalid cumulative changed paths"));
            }
            let issue = super::Reducer::default()
                .eval(&json!({"ref": "in.issue_number"}), state)
                .ok()
                .and_then(|v| v.as_i64())
                .filter(|n| *n > 0);
            let Some(issue) = issue else {
                return Ok(rejected("Missing signed issue number"));
            };
            let protected = exec
                .host
                .trust()
                .protected_paths(&exec.run.workflow, OPEN, &paths)?;
            let digest = gate
                .evidence_digest()
                .map_err(|_| Error::Invalid("publication evidence digest"))?;
            let body = gate
                .body(issue)
                .map_err(|_| Error::Invalid("publication report body"))?;
            Ok((
                json!({
                    "accepted": true, "reason": reason, "pr_body": body,
                    "evidence_digest": digest, "touches_protected_paths": !protected.is_empty(),
                }),
                Some(gate),
            ))
        }
        _ => Err(Error::AdapterUnavailable(call.operation.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_counts_required_and_optional_reports_and_refuses_invalid_counts() {
        let mut args = json!({
            "findings": vec![json!({"blockers": 1, "summary": "one finding"}); 5],
            "optional_findings": null,
        });
        assert_eq!(summary(&args).unwrap(), json!({"blocker_count": 5}));
        args["optional_findings"] = json!({"some": {"blockers": 2, "summary": "two findings"}});
        assert_eq!(summary(&args).unwrap(), json!({"blocker_count": 7}));
        args["optional_findings"]["some"]["blockers"] = json!(i64::MAX);
        assert!(summary(&args).is_err());
        args["optional_findings"] = Value::Null;
        args["findings"][0]["blockers"] = json!(-1);
        assert!(summary(&args).is_err());
        let two_reports = json!({
            "findings": vec![json!({"blockers": 1, "summary": "track a"}), json!({"blockers": 2, "summary": "track b"})],
            "optional_findings": {"some": {"blockers": 0, "summary": "track c"}},
        });
        assert_eq!(summary(&two_reports).unwrap(), json!({"blocker_count": 3}));
        let empty = json!({
            "findings": [],
            "optional_findings": null,
        });
        assert!(summary(&empty).is_err());
    }

    #[test]
    fn development_gate_reports_failed_checks_and_blocking_findings() {
        let mut args = json!({
            "checks_passed": true,
            "checks_summary": "Completed task check",
            "bugs_report": {"blockers": 0, "summary": "Clean"},
            "correctness_report": {"blockers": 0, "summary": "Clean"},
        });
        assert_eq!(
            gate(&args).unwrap(),
            json!({
                "passed": true,
                "feedback": "Checks passed: Completed task check\nBugs (0 blockers): Clean\nCorrectness (0 blockers): Clean",
            })
        );
        args["checks_passed"] = json!(false);
        assert_eq!(gate(&args).unwrap()["passed"], false);
        assert!(
            gate(&args).unwrap()["feedback"]
                .as_str()
                .unwrap()
                .starts_with("Checks failed:")
        );
        args["checks_passed"] = json!(true);
        args["bugs_report"] = json!({"blockers": 2, "summary": "Two blocking defects"});
        assert_eq!(
            gate(&args).unwrap(),
            json!({
                "passed": false,
                "feedback": "Checks passed: Completed task check\nBugs (2 blockers): Two blocking defects\nCorrectness (0 blockers): Clean",
            })
        );
        args["correctness_report"] = Value::Null;
        assert!(gate(&args).is_err());
    }
}
