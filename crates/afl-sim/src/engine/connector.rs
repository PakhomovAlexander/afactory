use std::collections::{BTreeMap, BTreeSet};

use afl_ir::Opcode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Mock, Mode, Object, Result, fail, values};

use super::{
    Execution, FailureCode, Lanes, StepResult, Stop, denied, failed, list, number, object,
    select_result, text,
};

/// The remote schedules effects at dispatch, independently of the caller's receipt.
pub(super) struct Connector {
    seed: u64,
    faults: bool,
    mutations: BTreeMap<String, Vec<Mutation>>,
}

struct Mutation {
    operation: String,
    args: Object,
    response: Option<Value>,
    commit_at: u64,
}

enum Reconciliation {
    Committed { response: Option<Value>, at: u64 },
    Absent,
    AmbiguousEffect,
}

impl Connector {
    pub(super) fn new(seed: u64, faults: bool) -> Self {
        Self {
            seed,
            faults,
            mutations: BTreeMap::new(),
        }
    }

    pub(super) fn commits(&self, now: u64) -> u64 {
        self.mutations
            .values()
            .flatten()
            .filter(|mutation| mutation.commit_at <= now)
            .count() as u64
    }

    fn dispatch(&mut self, frame: &str, mutation: Mutation, timed_out: bool) {
        if timed_out && !self.allow_late_completion(frame) {
            // This remote schedule confirms cancellation before commit.
            return;
        }
        // Deliberately do not deduplicate here. A scheduler that dispatches again
        // while the first request can still commit must be visible to the oracle.
        self.mutations
            .entry(frame.into())
            .or_default()
            .push(mutation);
    }

    fn allow_late_completion(&self, frame: &str) -> bool {
        if !self.faults {
            return false;
        }
        let mut hash = Sha256::new();
        hash.update(b"afl/sim-ambiguous-completion@1");
        hash.update(self.seed.to_be_bytes());
        hash.update(frame);
        hash.finalize()[0] < 128
    }

    fn reconcile(&self, frame: &str, operation: &str, args: &Object, now: u64) -> Reconciliation {
        match self.mutations.get(frame).map(Vec::as_slice) {
            None => Reconciliation::Absent,
            Some([mutation])
                if mutation.operation == operation
                    && mutation.args == *args
                    && mutation.commit_at <= now =>
            {
                Reconciliation::Committed {
                    response: mutation.response.clone(),
                    at: mutation.commit_at,
                }
            }
            Some(_) => Reconciliation::AmbiguousEffect,
        }
    }
}

impl Execution<'_> {
    pub(super) async fn call(
        &mut self,
        op: &Opcode,
        scope: &Object,
        frame: &str,
    ) -> StepResult<Value> {
        let grace = self.arm_time_left()?;
        let operands = &op.operands;
        let operation = text(&operands["operation"]);
        let args = self.values(&operands["args"], scope, &op.path)?;
        let grant = if !operands["grant"].is_null() || !operands["grant_path"].is_null() {
            let name = operands["grant_path"]
                .as_str()
                .filter(|name| operands["grant"]["ref"].as_str() == Some(*name))
                .ok_or_else(|| denied("E0406", format!("{frame}: inconsistent grant handle")))?;
            let grant = self
                .grants
                .get(name)
                .ok_or_else(|| denied("E0406", format!("{frame}: no issued grant `{name}`")))?
                .clone();
            if self.clock.boot >= grant.expires_at
                || !grant.targets.contains(operation)
                || !grant
                    .scope
                    .iter()
                    .all(|(key, subject)| args.get(key) == Some(subject))
            {
                self.shared.borrow_mut().report.grant_limit_exceeded = true;
                return Err(denied(
                    "E0406",
                    format!(
                        "{frame}: grant `{name}` does not authorize `{operation}` with these arguments"
                    ),
                ));
            }
            let sends = grant.sends.borrow();
            if sends.len() as u64 >= grant.max_sends && !sends.contains(frame) {
                self.shared.borrow_mut().report.grant_limit_exceeded = true;
                return Err(denied(
                    "E0701",
                    format!("{frame}: grant `{name}` exceeded max_sends"),
                ));
            }
            drop(sends);
            Some((name, grant))
        } else {
            None
        };
        let mock = self.mock(frame)?;
        validate_call(mock, frame, &args, grace.is_some(), operation)?;
        let agent = operands["harness"] == "afl-harness@1";
        let mutable = afl_ir::is_remote_mutation(operation);
        let timing = &operands["timing"];
        let timeout = number(&timing["timeout_ms"]);
        let latency = mock.latency_ms.unwrap_or(0);
        let capped = grace.map_or(timeout, |grace| grace.min(timeout));
        // An absent mutation mock with a latency models a dispatched request
        // whose response was not observed. Without a schedule it never dispatches.
        let missing = grace.is_some() && mock.present == Some(false);
        if mutable && missing && mock.latency_ms.is_none() && mock.error.is_none() {
            return Err(self.optional_absent(frame));
        }
        let optional_read = !mutable && grace.is_some();
        let reconcile_timeout = timing["reconcile_timeout_ms"].as_u64().unwrap_or(0);
        let reconcilable = mutable && reconcile_timeout > 0;
        let cancel_grace = timing["cancel_grace_ms"].as_u64().unwrap_or(0);
        let lose_completion =
            reconcilable && self.shared.borrow().connector.allow_late_completion(frame);
        let retries = timing["retries"].as_u64().unwrap_or(0);

        // Keep the raw fixture response until the caller actually observes it.
        let response = (!missing).then(|| {
            if operation == "@std/memory@1.kv.get@1" && grace.is_none() {
                let mut fields = mock.fields.clone();
                if let Some(value) = &mock.value {
                    fields.insert("value".into(), value.clone());
                }
                json!(fields)
            } else {
                mock.value.clone().unwrap_or_else(|| json!(mock.fields))
            }
        });
        self.check_call_start(agent, latency.min(capped))?;
        let endorsed = &operands["endorse_with"];
        let verified_paths = if let Some(trust) = self.trust
            && matches!(operation, "@af/git@1.open_pr@1" | "@af/git@1.merge@1")
        {
            if endorsed.is_null() {
                return Err(denied(
                    "E0401",
                    "signed mutation requires authenticated approval",
                ));
            }
            Some(super::cumulative_diff::checked_paths(
                trust,
                self.case.cumulative_diff_proofs.as_ref(),
                &args,
            )?)
        } else if !operands["protected_path_policy"].is_null() {
            return Err(denied(
                "E0401",
                "signed path policy requires authenticated approval",
            ));
        } else {
            None
        };
        if !endorsed.is_null() {
            let receipt = super::eval(endorsed, scope, frame)?;
            let receipt_id = receipt["$receipt"]
                .as_str()
                .ok_or_else(|| denied("E0506", "invalid decision receipt"))?;
            let mut shared = self.shared.borrow_mut();
            let Some(receipt) = shared.receipts.get_mut(receipt_id) else {
                return Err(denied("E0506", "unknown decision receipt"));
            };
            if !optional_read || (!missing && latency <= capped) {
                afl_ir::trust::check_protected_paths(
                    op,
                    &receipt.authority,
                    verified_paths.as_deref(),
                )
                .map_err(|error| denied("E0401", error))?;
                if let Some(paths) = &verified_paths
                    && let Some(claimed) = args.get("changed_paths").and_then(Value::as_array)
                {
                    let claimed = claimed
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<BTreeSet<_>>();
                    if claimed.into_iter().ne(paths.iter().map(String::as_str)) {
                        return Err(denied(
                            "E0401",
                            "consumer paths differ from verified cumulative paths",
                        ));
                    }
                }
                receipt.consume(
                    operation,
                    &super::authority::consumer_arguments(&operands["args"], "ty", &args)?,
                )?;
                shared.report.counts.receipts_consumed += 1;
                drop(shared);
                self.event(frame, "receipt_consumed");
            }
        }
        for attempt in 0..=retries {
            let remaining = self.arm_time_left()?;
            let capped = remaining.map_or(timeout, |grace| grace.min(timeout));
            let timed_out = latency > capped;
            let wait = latency.min(capped);
            let optional_absent = optional_read
                && (missing || timed_out && (attempt == retries || remaining == Some(capped)));
            self.check_call_start(agent, wait)?;
            if let Some((name, grant)) = &grant
                && !optional_absent
                && self.clock.boot >= grant.expires_at
            {
                return Err(denied("E0406", format!("{frame}: grant `{name}` expired")));
            }
            let cost = if agent {
                let cost = self
                    .costs
                    .ceiling(args.get("provider").and_then(Value::as_str))?;
                let max_cost_usd = self.max_cost_usd();
                self.shared
                    .borrow_mut()
                    .ledger
                    .reserve(max_cost_usd, cost)?;
                Some(cost)
            } else {
                None
            };
            {
                let mut shared = self.shared.borrow_mut();
                if let Some((_, grant)) = &grant
                    && !optional_absent
                    && grant.sends.borrow_mut().insert(frame.to_owned())
                {
                    shared.report.grant_sends += 1;
                }
                shared.report.counts.effect_calls += 1;
                shared.report.counts.agent_attempts += u64::from(agent);
            }
            self.event(frame, "call_started");

            if mutable && !optional_absent && mock.error.is_none() {
                let commit_at = self
                    .clock
                    .boot
                    .checked_add(latency)
                    .ok_or_else(|| fail("E0803", "remote commit time overflow"))?;
                self.shared.borrow_mut().connector.dispatch(
                    frame,
                    Mutation {
                        operation: operation.into(),
                        args: args.clone(),
                        response: response.clone(),
                        commit_at,
                    },
                    timed_out,
                );
            }

            self.call_time(wait).await?;
            if let Some(cost) = cost
                && !timed_out
                && !optional_absent
            {
                self.shared.borrow_mut().ledger.settle(cost);
            }
            if cost.is_some()
                && let Some(limit) = self.max_cost_usd()
            {
                let percent = self.shared.borrow().ledger.percent(limit);
                self.pause_for_budget(&op.path, scope).await?;
                self.fire_hooks("on_budget_threshold", "", Some(percent))
                    .await?;
            }
            if optional_absent {
                return Err(self.optional_absent(frame));
            }

            let (error, needs_reconciliation) = if timed_out {
                self.event(frame, "call_timed_out");
                let cancellation = self.call_time(cancel_grace).await;
                if mutable && !reconcilable {
                    return Err(ambiguous(frame));
                }
                cancellation?;
                (
                    failed(
                        FailureCode::Connector("E0702".into()),
                        format!("{frame}: call timed out"),
                    ),
                    reconcilable,
                )
            } else if mutable && missing && mock.error.is_none() {
                self.event(frame, "remote_committed");
                self.event(frame, "completion_lost");
                if !reconcilable {
                    return Err(ambiguous(frame));
                }
                (ambiguous(frame), true)
            } else if let Some(code) = &mock.error {
                self.event(frame, "call_failed");
                let detail = format!("{frame}: mock returned an error");
                if code == "IncomparableWorkerFingerprint"
                    && matches!(
                        operation,
                        "@af/bench@1.run_patch@1" | "@af/bench@1.evaluate_delta@1"
                    )
                {
                    return Err(denied("E0605", detail));
                }
                if is_diagnostic_code(code) {
                    return Err(denied(code, detail));
                }
                let error = failed(FailureCode::Connector(code.clone()), detail);
                if code == "non_retryable" {
                    return Err(error);
                }
                (error, reconcilable && attempt < retries)
            } else {
                if mutable {
                    self.event(frame, "remote_committed");
                }
                if !lose_completion {
                    let memory_value_type = operands
                        .get("memory")
                        .and_then(Value::as_str)
                        .and_then(|path| self.plan.ops.get(path))
                        .map(|mem_op| &mem_op.operands["value_type"]);
                    let result = output(
                        response.expect("observed response"),
                        &args,
                        operands,
                        memory_value_type,
                        frame,
                        self.suite.mocks_mode,
                    )?;
                    verify_stage4b_output(operation, operands, &args, &result, frame)?;
                    self.event(frame, "call_completed");
                    return Ok(result);
                }
                self.event(frame, "completion_lost");
                (ambiguous(frame), true)
            };

            if needs_reconciliation {
                self.check_call_start(false, reconcile_timeout)?;
                self.event(frame, "reconcile_started");
                self.call_time(reconcile_timeout).await?;
                let reconciliation = self.shared.borrow().connector.reconcile(
                    frame,
                    operation,
                    &args,
                    self.clock.boot,
                );
                match reconciliation {
                    Reconciliation::Committed { response, at } => {
                        if timed_out {
                            self.event_at(frame, "remote_committed", at);
                        }
                        let Some(response) = response else {
                            self.event(frame, "remote_ambiguous");
                            return Err(ambiguous(frame));
                        };
                        let memory_value_type = operands
                            .get("memory")
                            .and_then(Value::as_str)
                            .and_then(|path| self.plan.ops.get(path))
                            .map(|mem_op| &mem_op.operands["value_type"]);
                        let result = output(
                            response,
                            &args,
                            operands,
                            memory_value_type,
                            frame,
                            self.suite.mocks_mode,
                        )?;
                        self.shared.borrow_mut().report.counts.fault_reconciliations += 1;
                        self.event(frame, "remote_reconciled");
                        return Ok(result);
                    }
                    Reconciliation::Absent => {
                        self.event(frame, "remote_absent");
                        if missing {
                            return Err(self.optional_absent(frame));
                        }
                    }
                    Reconciliation::AmbiguousEffect => {
                        self.event(frame, "reconcile_timed_out");
                        let cancellation = self.call_time(cancel_grace).await;
                        self.event(frame, "remote_ambiguous");
                        return select_result(Err(ambiguous(frame)), cancellation);
                    }
                }
            }
            if attempt == retries {
                return Err(error);
            }
            let remaining = self.arm_time_left()?;
            self.check_call_start(agent, wait)?;
            self.event(frame, "retry_backoff");
            let backoff = timing["retry_backoff_ms"].as_u64().unwrap_or(0);
            let elapsed = remaining.map_or(backoff, |grace| grace.min(backoff));
            self.call_time(elapsed).await?;
            if remaining == Some(elapsed) {
                return Err(self.optional_absent(frame));
            }
        }
        unreachable!("at least one call attempt")
    }

    fn check_call_start(&self, agent: bool, elapsed: u64) -> StepResult<()> {
        self.check_limits()?;
        if agent && self.shared.borrow().report.counts.agent_attempts >= self.agent_attempt_limit()
        {
            return Err(denied("E0701", "agent attempt bound exceeded"));
        }
        if elapsed > 0
            && let Some((0, key)) = self.call_budget()
        {
            return Err(denied("E0701", format!("{key} exceeded")));
        }
        Ok(())
    }

    fn call_budget(&self) -> Option<(u64, &'static str)> {
        let limits = self.limits();
        [
            ("max_wall_ms", self.clock.boot),
            ("max_active_wall_ms", self.clock.active),
        ]
        .into_iter()
        .map(|(key, used)| (limits[key].as_u64().unwrap_or(0).saturating_sub(used), key))
        .min_by_key(|(remaining, _)| *remaining)
    }

    pub(super) async fn call_time(&mut self, elapsed: u64) -> StepResult<()> {
        self.check_limits()?;
        if let Some((remaining, key)) = self.call_budget()
            && elapsed > remaining
        {
            self.advance(remaining, true).await?;
            return Err(denied("E0701", format!("{key} exceeded")));
        }
        self.advance(elapsed, true).await?;
        Ok(())
    }

    pub(super) fn arm_time_left(&self) -> StepResult<Option<u64>> {
        self.arm_deadline
            .map(|deadline| {
                deadline
                    .checked_sub(self.clock.boot)
                    .filter(|remaining| *remaining > 0)
                    .ok_or(Stop::OptionalExpired(deadline))
            })
            .transpose()
    }

    fn optional_absent(&mut self, frame: &str) -> Stop {
        self.event(frame, "optional_absent");
        Stop::OptionalExpired(self.arm_deadline.expect("optional arm"))
    }

    pub(super) async fn parallel(&mut self, op: &Opcode, scope: &Object) -> StepResult<Value> {
        let operands = &op.operands;
        let arms = list(&operands["arms"]);
        let capacity = number(&operands["max_concurrency"]);
        if capacity == 0 {
            return Ok(json!({}));
        }
        let mut results = ParallelResults::default();
        let fail_fast = operands["fail_fast"] == true;
        if let Some(timeline) = self.timeline.clone() {
            let joined = timeline
                .jobs(
                    self.clock,
                    capacity,
                    arms,
                    |clock, arm| {
                        let mut lane = self.clone();
                        lane.clock = clock;
                        async move {
                            let outcome = lane.parallel_arm(arm, scope).await;
                            (lane.clock, outcome)
                        }
                    },
                    |outcome| results.record_arm(outcome, fail_fast),
                )
                .await;
            self.clock = joined;
        } else {
            let mut lanes = Lanes::new(self.clock, capacity, arms.len());
            for arm in arms {
                let lane = lanes.next();
                self.clock = *lane;
                let outcome = self.parallel_arm(arm, scope).await?;
                *lane = self.clock;
                if results.record_arm(Ok(outcome), fail_fast) {
                    break;
                }
            }
            lanes.join(&mut self.clock);
        }
        results.finish()
    }

    async fn parallel_arm(&mut self, arm: &Value, scope: &Object) -> StepResult<ArmResult> {
        let path = text(&arm["path"]);
        let name = path.rsplit('/').next().expect("compiled arm").to_owned();
        let step = self.plan.ops[path];
        let grace = arm["grace_ms"].as_u64();
        let inherited = self.arm_deadline;
        let own_deadline = grace
            .map(|grace| {
                self.clock
                    .boot
                    .checked_add(grace)
                    .ok_or_else(|| fail("E0803", "optional arm deadline overflow"))
            })
            .transpose()?
            .filter(|deadline| inherited.is_none_or(|outer| *deadline < outer));
        self.arm_deadline = own_deadline.or(inherited);
        let mut nested = scope.clone();
        let outcome = self
            .step(step, &mut nested)
            .await
            .map(|_| nested.remove(path).unwrap_or(Value::Null));
        self.arm_deadline = inherited;
        Ok(ArmResult {
            name,
            outcome,
            optional: grace.is_some(),
            own_deadline,
        })
    }
}

struct ArmResult {
    name: String,
    outcome: StepResult<Value>,
    optional: bool,
    own_deadline: Option<u64>,
}

#[derive(Default)]
struct ParallelResults {
    values: Object,
    error: Option<Stop>,
}

impl ParallelResults {
    fn record_arm(&mut self, arm: StepResult<ArmResult>, fail_fast: bool) -> bool {
        match arm {
            Ok(arm) => self.record(
                arm.name,
                arm.outcome,
                arm.optional,
                arm.own_deadline,
                fail_fast,
            ),
            Err(error) => self.record(String::new(), Err(error), false, None, true),
        }
    }

    /// Returns whether to stop scheduling arms.
    fn record(
        &mut self,
        name: String,
        outcome: StepResult<Value>,
        optional: bool,
        own_deadline: Option<u64>,
        fail_fast: bool,
    ) -> bool {
        let value = match outcome {
            Ok(value) => {
                if optional {
                    json!({ "some": value })
                } else {
                    value
                }
            }
            Err(Stop::OptionalExpired(deadline)) if own_deadline == Some(deadline) => Value::Null,
            Err(Stop::Terminal {
                code: Some(FailureCode::Connector(_)),
                ..
            }) if optional && !fail_fast => Value::Null,
            Err(error) => {
                let stop_scheduling = match &error {
                    Stop::OptionalExpired(_) => false,
                    Stop::Terminal {
                        code: Some(FailureCode::Budget),
                        ..
                    } => true,
                    _ => fail_fast,
                };
                if self
                    .error
                    .as_ref()
                    .is_none_or(|previous| error.outranks(previous))
                {
                    self.error = Some(error);
                }
                return stop_scheduling;
            }
        };
        self.values.insert(name, value);
        false
    }

    fn finish(self) -> StepResult<Value> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(json!(self.values)),
        }
    }
}

fn ambiguous(frame: &str) -> Stop {
    Stop::AmbiguousEffect(frame.into())
}

fn is_diagnostic_code(code: &str) -> bool {
    // Classify the mock's untyped code at the connector boundary.
    code.strip_prefix("E0")
        .is_some_and(|digits| digits.len() == 3 && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

fn validate_call(
    mock: &Mock,
    frame: &str,
    args: &Object,
    optional: bool,
    operation: &str,
) -> Result<()> {
    let allowed_error_fields = mock.error.as_deref() == Some("IncomparableWorkerFingerprint")
        && mock.fields.len() == 1
        && mock
            .fields
            .get("worker_fingerprint")
            .is_some_and(Value::is_string);
    // `@std/memory@1.kv.get@1` returns a record with a field literally named `value`,
    // which serde captures into `Mock.value` (normally reserved for optional-call wrappers).
    let kv_get_value = !optional && operation == "@std/memory@1.kv.get@1" && mock.present.is_none();
    if mock.decision.is_some()
        || mock.signers.is_some()
        || mock.bound_payload_digest.is_some()
        || mock.decision_proof.is_some()
        || !optional && (mock.present.is_some() || (!kv_get_value && mock.value.is_some()))
        || mock.present == Some(false) && (mock.value.is_some() || !mock.fields.is_empty())
        || !kv_get_value && mock.value.is_some() && !mock.fields.is_empty()
        || mock.error.is_some()
            && (mock.value.is_some() || (!mock.fields.is_empty() && !allowed_error_fields))
    {
        return Err(fail(
            "E0803",
            format!("{frame}: incompatible call mock fields"),
        ));
    }
    if mock
        .expect_input
        .as_ref()
        .is_some_and(|expected| !values::subset(expected, args))
    {
        return Err(fail(
            "E0805",
            format!("{frame}: expect_input differs from evaluated arguments"),
        ));
    }
    if let Some(expected) = &mock.expect_mounts {
        let actual = args
            .get("context")
            .and_then(|context| context["mounts"].as_object());
        if !actual.is_some_and(|actual| {
            expected
                .iter()
                .all(|(key, value)| actual.get(key) == Some(value))
        }) {
            return Err(fail(
                "E0805",
                format!("{frame}: expect_mounts differs from evaluated mounts"),
            ));
        }
    }
    if let Some(expected) = &mock.expect_filesystem {
        let actual = args
            .get("context")
            .and_then(|context| context.get("filesystem"))
            .and_then(Value::as_object);
        let matches = actual.is_some_and(|actual| {
            actual.len() == expected.len()
                && expected
                    .iter()
                    .all(|(key, value)| actual.get(key) == Some(value))
        });
        if !matches {
            return Err(fail(
                "E0805",
                format!("{frame}: expect_filesystem differs from evaluated filesystem"),
            ));
        }
    }
    Ok(())
}

fn output(
    response: Value,
    args: &Object,
    operands: &Value,
    memory_value_type: Option<&Value>,
    frame: &str,
    mode: Mode,
) -> Result<Value> {
    let ty = &operands["result_type"];
    let operation = text(&operands["operation"]);
    if !response.is_object() {
        return Err(fail(
            "E0803",
            format!("{frame}: optional value must be a record"),
        ));
    }
    if operation == afl_ir::INSPECT_CANDIDATE
        && !afl_ir::candidate_observation_matches(&json!(args), &response)
    {
        return Err(fail(
            "E0803",
            format!("{frame}: missing or mismatched Git candidate contributor evidence"),
        ));
    }
    let mut fields = object(response);
    // Wire observations in the normative fixtures include these connector
    // acknowledgments. Their projections are intentionally absent from the IR result.
    let extra = match operation {
        "@std/notify@1.send@1" => Some(("sent", "Bool")),
        "@af/git@1.release_worktree@1" => Some(("released", "Bool")),
        "@af/git@1.fetch_pr@1" => Some(("sponsor_receipt_ref", "Digest")),
        _ => None,
    };
    if let Some((name, scalar)) = extra
        && let Some(value) = fields.remove(name)
        && !values::typed(&value, &json!({"kind": "scalar", "value": scalar}), true)
    {
        return Err(fail(
            "E0803",
            format!("{frame}: invalid {name} observation"),
        ));
    }
    // The supplied harness fixture uses its wire verdict, which the compiler
    // exposes as the typed EvalVerdict record.
    if ty["kind"] == "schema"
        && ty["value"][0] == "@std/agent@1/EvalVerdict"
        && let Some(verdict) = fields.remove("verdict")
    {
        let Some(accepted) = verdict.as_str().and_then(|verdict| match verdict {
            "pass" => Some(true),
            "fail" => Some(false),
            _ => None,
        }) else {
            return Err(fail("E0803", format!("{frame}: invalid evaluator verdict")));
        };
        let notes = fields
            .remove("notes")
            .ok_or_else(|| fail("E0803", format!("{frame}: missing evaluator notes")))?;
        if fields.insert("accepted".into(), json!(accepted)).is_some()
            || fields.insert("reason".into(), notes).is_some()
        {
            return Err(fail(
                "E0803",
                format!("{frame}: duplicate evaluator result"),
            ));
        }
    }
    if ty.is_null() && operation.starts_with("@std/memory@1.") {
        let strict = mode == Mode::Strict;
        let deferred = operands["deferred"].as_bool().unwrap_or(false);
        let valid = match operation {
            "@std/memory@1.event_log.recent@1" => {
                // In strict mode, `entries` is required (matching the runtime result shape) and
                // every item must match the declared memory `value_type`.
                let entries_ok = match fields.get("entries") {
                    Some(Value::Array(items)) => items.iter().all(|item| {
                        memory_value_type.is_none_or(|vt| values::typed(item, vt, strict))
                    }),
                    Some(_) => false,
                    None => !strict,
                };
                fields.get("summary").is_some_and(Value::is_string)
                    && entries_ok
                    && fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "summary" | "entries"))
            }
            "@std/memory@1.event_log.append_entry@1" => {
                if deferred {
                    fields.len() == 1
                        && fields
                            .get("handle")
                            .and_then(Value::as_str)
                            .is_some_and(|h| !h.is_empty())
                } else {
                    fields.len() == 1
                        && fields
                            .get("seq")
                            .and_then(Value::as_i64)
                            .is_some_and(|s| s >= 0)
                }
            }
            "@std/memory@1.kv.get@1" => {
                let version_ok = fields
                    .get("version")
                    .and_then(Value::as_i64)
                    .is_some_and(|v| v >= 0);
                // Validate populated `value` against `Optional<value_type>`. In strict mode,
                // require the runtime's outer `{"some": inner}` wrapper so nested `Optional`
                // values (e.g. `{"some": {"some": "x"}}`, `{"some": null}`) cannot silently drop
                // an optional layer. In permissive mode, check both wrapped and bare
                // interpretations against `value_type` so a bare record whose sole field is
                // named `some` is not misclassified as an invalid wrapper.
                let value_matches = |v: &Value| -> bool {
                    if v.is_null() {
                        return false;
                    }
                    let wrapped_ok = values::unwrap_some(v).is_some_and(|inner| {
                        memory_value_type.is_none_or(|vt| values::typed(inner, vt, strict))
                    });
                    let bare_ok =
                        !strict && memory_value_type.is_none_or(|vt| values::typed(v, vt, strict));
                    wrapped_ok || bare_ok
                };
                let found_ok = match fields.get("found") {
                    Some(Value::Bool(true)) => fields.get("value").is_some_and(value_matches),
                    Some(Value::Bool(false)) => {
                        if strict {
                            fields.get("value").is_some_and(Value::is_null)
                        } else {
                            fields.get("value").is_none_or(Value::is_null)
                        }
                    }
                    Some(_) => false,
                    None => {
                        !strict
                            && match fields.get("value") {
                                None | Some(Value::Null) => true,
                                Some(v) => value_matches(v),
                            }
                    }
                };
                version_ok
                    && found_ok
                    && fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "version" | "value" | "found"))
            }
            "@std/memory@1.kv.put@1" => {
                if deferred {
                    fields.len() == 1 && fields.get("deferred") == Some(&Value::Bool(true))
                } else {
                    fields.len() == 1
                        && fields
                            .get("version")
                            .and_then(Value::as_i64)
                            .is_some_and(|v| v >= 0)
                }
            }
            "@std/memory@1.kv.cas_put@1" => {
                fields.len() == 2
                    && fields.get("committed").is_some_and(Value::is_boolean)
                    && fields
                        .get("version")
                        .and_then(Value::as_i64)
                        .is_some_and(|v| v >= 0)
            }
            "@std/memory@1.kv.delete@1" => {
                if deferred {
                    fields.len() == 1 && fields.get("deferred") == Some(&Value::Bool(true))
                } else {
                    fields.len() == 1 && fields.get("deleted").is_some_and(Value::is_boolean)
                }
            }
            _ => false,
        };
        if !valid {
            return Err(fail(
                "E0803",
                format!("{frame}: missing, unknown or invalid mock output field"),
            ));
        }
        if operation == "@std/memory@1.kv.get@1" {
            if !strict {
                if let Some(val) = fields.remove("value") {
                    let normalized = if val.is_null() {
                        Value::Null
                    } else {
                        // Deterministic ambiguity rule: treat `{"some": inner}` as an explicit
                        // outer `Optional` wrapper only when `inner` matches `value_type`;
                        // otherwise treat `val` as a bare `value_type` (e.g. a record with sole
                        // field `some`).
                        let inner = match values::unwrap_some(&val) {
                            Some(inner)
                                if memory_value_type
                                    .is_none_or(|vt| values::typed(inner, vt, false)) =>
                            {
                                inner.clone()
                            }
                            _ => val,
                        };
                        let normalized_inner = match memory_value_type {
                            Some(vt) => values::normalize_permissive(inner, vt),
                            None => inner,
                        };
                        json!({ "some": normalized_inner })
                    };
                    fields.insert("value".into(), normalized);
                } else {
                    fields.insert("value".into(), Value::Null);
                }
                if !fields.contains_key("found") {
                    let is_found = !fields.get("value").is_none_or(Value::is_null);
                    fields.insert("found".into(), Value::Bool(is_found));
                }
            } else if let Some(vt) = memory_value_type
                && let Some(val) = fields.remove("value")
            {
                let normalized = match values::unwrap_some(&val) {
                    Some(inner) => {
                        json!({ "some": values::normalize(inner.clone(), vt, &Value::Null)? })
                    }
                    None => val,
                };
                fields.insert("value".into(), normalized);
            }
        } else if operation == "@std/memory@1.event_log.recent@1" {
            if !strict {
                match fields.remove("entries") {
                    Some(Value::Array(items)) => {
                        let normalized: Vec<Value> = match memory_value_type {
                            Some(vt) => items
                                .into_iter()
                                .map(|item| values::normalize_permissive(item, vt))
                                .collect(),
                            None => items,
                        };
                        fields.insert("entries".into(), Value::Array(normalized));
                    }
                    None => {
                        fields.insert("entries".into(), Value::Array(Vec::new()));
                    }
                    Some(other) => {
                        fields.insert("entries".into(), other);
                    }
                }
            } else if let Some(vt) = memory_value_type
                && let Some(Value::Array(items)) = fields.remove("entries")
            {
                let normalized = items
                    .into_iter()
                    .map(|item| values::normalize(item, vt, &Value::Null))
                    .collect::<Result<Vec<_>>>()?;
                fields.insert("entries".into(), Value::Array(normalized));
            }
        }
        return Ok(json!(fields));
    }
    let output = json!(fields);
    if !values::typed(&output, ty, mode == Mode::Strict) {
        return Err(fail(
            "E0803",
            format!("{frame}: missing, unknown or invalid mock output field"),
        ));
    }
    if operation == "@std/agent@1.triage_untrusted@1" {
        return values::normalize(output, ty, &Value::Null);
    }
    Ok(output)
}

fn verify_stage4b_output(
    operation: &str,
    operands: &Value,
    args: &Object,
    result: &Value,
    frame: &str,
) -> StepResult<()> {
    match operation {
        "@af/bench@1.run_suite@1" => {
            if !result["harness_integrity_digest"]
                .as_str()
                .is_some_and(afl_ir::value::is_sha256_digest)
            {
                return Err(denied(
                    "E0605",
                    format!("{frame}: invalid run_suite harness_integrity_digest"),
                ));
            }
            let worker_fp = result["worker_fingerprint"].as_str().unwrap_or("");
            if worker_fp.trim().is_empty() {
                return Err(denied(
                    "E0605",
                    format!("{frame}: missing run_suite worker_fingerprint"),
                ));
            }
            if args.get("repo_ref").and_then(Value::as_str) != result["verified_repo"].as_str()
                || args.get("metric").and_then(Value::as_str) != result["verified_metric"].as_str()
            {
                return Err(denied(
                    "E0605",
                    format!("{frame}: run_suite verified config disagrees with call arguments"),
                ));
            }
        }
        "@af/bench@1.run_patch@1" => {
            let independent = operands["attested_independent_of"]
                .as_array()
                .is_some_and(|list| {
                    list.iter().any(|arg| arg == "base_ref")
                        && list.iter().any(|arg| arg == "patch_ref")
                });
            if !independent || operands["attestation_backed_by"] != "harness_integrity_digest" {
                return Err(denied(
                    "E0605",
                    format!("{frame}: missing run_patch harness_integrity_digest attestation"),
                ));
            }
            let Some(harness_digest) = result["harness_integrity_digest"]
                .as_str()
                .filter(|digest| afl_ir::value::is_sha256_digest(digest))
            else {
                return Err(denied(
                    "E0605",
                    format!("{frame}: invalid harness_integrity_digest"),
                ));
            };
            if args
                .get("patch_ref")
                .and_then(Value::as_str)
                .and_then(afl_ir::value::ArtifactRef::parse)
                .is_some_and(|artifact| artifact.digest == harness_digest)
            {
                return Err(denied(
                    "E0605",
                    format!("{frame}: harness_integrity_digest must be independent of patch_ref"),
                ));
            }
            let expected_fp = args
                .get("expected_worker_fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            let actual_fp = result["worker_fingerprint"].as_str().unwrap_or("");
            if expected_fp.trim().is_empty() || actual_fp != expected_fp {
                return Err(denied(
                    "E0605",
                    format!("{frame}: IncomparableWorkerFingerprint"),
                ));
            }
        }
        "@af/bench@1.evaluate_delta@1" => {
            let valid_harness = args
                .get("harness_integrity_digest")
                .and_then(Value::as_str)
                .is_some_and(afl_ir::value::is_sha256_digest);
            if !valid_harness {
                return Err(denied(
                    "E0605",
                    format!("{frame}: invalid harness_integrity_digest"),
                ));
            }
            let expected_fp = args
                .get("expected_worker_fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            let actual_fp = args
                .get("actual_worker_fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            if expected_fp.trim().is_empty() || actual_fp != expected_fp {
                return Err(denied(
                    "E0605",
                    format!("{frame}: IncomparableWorkerFingerprint"),
                ));
            }
            let candidate_score = args
                .get("candidate_score")
                .and_then(Value::as_i64)
                .ok_or_else(|| denied("E0605", format!("{frame}: invalid candidate_score")))?;
            let best_score = args
                .get("best_score")
                .and_then(Value::as_i64)
                .ok_or_else(|| denied("E0605", format!("{frame}: invalid best_score")))?;
            if result["measured_score"].as_i64() != Some(candidate_score)
                || result["is_improvement"].as_bool() != Some(candidate_score < best_score)
            {
                return Err(denied(
                    "E0605",
                    format!("{frame}: evaluate_delta result disagrees with measured scores"),
                ));
            }
        }
        "@std/agent@1.triage_untrusted@1" => {
            if operands["endorse_with"].is_null() {
                return Err(denied(
                    "E0401",
                    format!("{frame}: triage_untrusted requires an exact decision endorsement"),
                ));
            }
            let args_map: serde_json::Map<String, Value> =
                args.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let output_map = result
                .as_object()
                .ok_or_else(|| denied("E0506", format!("{frame}: invalid triage output")))?;
            afl_ir::binding::verify_triage_promotion(
                &operands["promoted_fields"],
                &operands["args"],
                &operands["result_type"],
                &args_map,
                output_map,
            )
            .map_err(|detail| denied("E0506", format!("{frame}: {detail}")))?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
