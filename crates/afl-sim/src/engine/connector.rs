use std::collections::BTreeMap;

use afl_ir::Opcode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
use crate::{Mock, Mode, Object, Result, fail, values};

use super::{Clock, Execution, StepResult, Stop, denied, list, number, object, text};

/// A fake remote ledger survives loss of the simulated local completion receipt.
pub(super) struct Connector {
    seed: u64,
    faults: bool,
    mutations: BTreeMap<String, Mutation>,
=======
use crate::{Mock, Mode, Object, Result, Status, fail, values};

use super::{Clock, Execution, StepResult, Stop, denied, list, number, object, terminal, text};

/// The remote schedules effects at dispatch, independently of the caller's receipt.
pub(super) struct Connector {
    seed: u64,
    faults: bool,
    mutations: BTreeMap<String, Vec<Mutation>>,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

struct Mutation {
    operation: String,
    args: Object,
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    result: Value,
=======
    response: Value,
    commit_at: u64,
}

enum Reconciliation {
    Committed { response: Value, at: u64 },
    Absent,
    AmbiguousEffect,
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
}

impl Connector {
    pub(super) fn new(seed: u64, faults: bool) -> Self {
        Self {
            seed,
            faults,
            mutations: BTreeMap::new(),
        }
    }

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    pub(super) fn commits(&self) -> u64 {
        self.mutations.len() as u64
    }

    fn commit(&mut self, frame: &str, operation: &str, args: Object, result: Value) -> Result<()> {
        use std::collections::btree_map::Entry;
        match self.mutations.entry(frame.into()) {
            Entry::Vacant(entry) => {
                entry.insert(Mutation {
                    operation: operation.into(),
                    args,
                    result,
                });
            }
            Entry::Occupied(_) => {
                return Err(fail(
                    "E0803",
                    format!("{frame}: duplicate remote mutation dispatch"),
                ));
            }
        }
        Ok(())
    }

    fn drops_completion(&self, frame: &str) -> bool {
=======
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
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        if !self.faults {
            return false;
        }
        let mut hash = Sha256::new();
        hash.update(b"afl/sim-ambiguous-completion@1");
        hash.update(self.seed.to_be_bytes());
        hash.update(frame);
        hash.finalize()[0] < 128
    }

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
    fn recover(&self, frame: &str, operation: &str, args: &Object) -> Result<Value> {
        let mutation = self
            .mutations
            .get(frame)
            .filter(|m| m.operation == operation && m.args == *args)
            .ok_or_else(|| {
                fail(
                    "E0803",
                    format!("{frame}: ambiguous mutation could not be reconciled"),
                )
            })?;
        Ok(mutation.result.clone())
=======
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
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    }
}

impl Execution<'_> {
    pub(super) fn call(
        &mut self,
        op: &Opcode,
        scope: &Object,
        frame: &str,
        grace: Option<u64>,
    ) -> StepResult<Value> {
        let operands = &op.operands;
        let operation = text(&operands["operation"]);
        let args = self.values(&operands["args"], scope, &op.path)?;
        let mock = self.mock(frame)?;
        validate_call(mock, frame, &args, grace.is_some())?;
        let agent = operands["harness"] == "afl-harness@1";
        let mutable = afl_ir::is_remote_mutation(operation);
        let timing = &operands["timing"];
        let timeout = number(&timing["timeout_ms"]);
        let latency = mock.latency_ms.unwrap_or(0);
        let capped = grace.map_or(timeout, |grace| grace.min(timeout));
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        let optional_absent = grace.is_some() && (mock.present == Some(false) || latency > capped);

        // Refuse bad output before recording a simulated external commit.
        let result = if optional_absent || mock.error.is_some() || latency > timeout {
            Value::Null
        } else {
            output(mock, operands, frame, self.suite.mocks_mode)?
        };
        self.check_limits()?;
=======
        // Grace can discard a read result. A dispatched mutation must settle
        // through the timeout path even when the optional deadline comes first.
        let optional_absent =
            grace.is_some() && (mock.present == Some(false) || !mutable && latency > capped);
        let timed_out = latency > capped;
        let wait = latency.min(capped);
        let reconcile_timeout = number(&timing["reconcile_timeout_ms"]);
        let reconcilable = mutable && reconcile_timeout > 0;
        let cancel_grace = number(&timing["cancel_grace_ms"]);
        let lose_completion = reconcilable && self.connector.allow_late_completion(frame);
        let retries = grace.map_or_else(|| number(&timing["retries"]), |_| 0);

        // Keep the raw fixture response until the caller actually observes it.
        let response = mock.value.clone().unwrap_or_else(|| json!(mock.fields));
        self.check_call_start(agent, wait)?;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
        let endorsed = &operands["endorse_with"];
        if !endorsed.is_null() {
            let receipt = super::eval(endorsed, scope, frame)?;
            let receipt_id = receipt["$receipt"]
                .as_str()
                .ok_or_else(|| denied("E0506", "invalid decision receipt"))?;
            let Some(receipt) = self.receipts.get_mut(receipt_id) else {
                return Err(denied("E0506", "unknown decision receipt"));
            };
            if !optional_absent {
                receipt.consume(operation, &args)?;
                self.report.counts.receipts_consumed += 1;
                self.event(frame, "receipt_consumed");
            }
        }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
        let timed_out = latency > timeout;
        let retries = if timed_out && grace.is_none() {
            number(&timing["retries"])
        } else {
            0
        };
        for attempt in 0..=retries {
            self.check_limits()?;
            self.report.counts.effect_calls += 1;
            self.report.counts.agent_attempts += u64::from(agent);
            self.event(frame, "call_started");
            self.clock.advance(latency.min(capped), true)?;
            self.check_limits()?;
            if !timed_out || optional_absent {
                break;
            }
            self.event(frame, "call_timed_out");
            self.clock
                .advance(number(&timing["cancel_grace_ms"]), true)?;
            if attempt == retries {
                return Err(denied("E0702", format!("{frame}: call timed out")));
            }
            self.clock
                .advance(number(&timing["retry_backoff_ms"]), true)?;
        }
        if optional_absent {
            self.event(frame, "optional_absent");
            return Ok(Value::Null);
        }
        if let Some(code) = &mock.error {
            self.event(frame, "call_failed");
            return Err(denied(code, format!("{frame}: mock returned an error")));
        }
        if mutable {
            self.connector
                .commit(frame, operation, args.clone(), result.clone())?;
            self.event(frame, "remote_committed");
            if self.connector.drops_completion(frame) {
                self.event(frame, "completion_lost");
                let recovered = self.connector.recover(frame, operation, &args)?;
                self.report.counts.fault_reconciliations += 1;
                self.event(frame, "remote_reconciled");
                return Ok(recovered);
            }
        }
        self.event(frame, "call_completed");
        Ok(result)
=======
        for attempt in 0..=retries {
            self.check_call_start(agent, wait)?;
            let cost = if agent {
                let cost = self
                    .costs
                    .ceiling(args.get("provider").and_then(Value::as_str))?;
                self.ledger.reserve(
                    self.plan.ops["$limits"].operands["max_cost_usd"].as_u64(),
                    cost,
                )?;
                Some(cost)
            } else {
                None
            };
            self.report.counts.effect_calls += 1;
            self.report.counts.agent_attempts += u64::from(agent);
            self.event(frame, "call_started");

            if mutable && !optional_absent && mock.error.is_none() {
                let commit_at = self
                    .clock
                    .boot
                    .checked_add(latency)
                    .ok_or_else(|| fail("E0803", "remote commit time overflow"))?;
                self.connector.dispatch(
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

            self.call_time(wait)?;
            if let Some(cost) = cost
                && !timed_out
                && !optional_absent
            {
                self.ledger.settle(cost);
            }
            if optional_absent {
                self.event(frame, "optional_absent");
                return Ok(Value::Null);
            }

            let (error, needs_reconciliation) = if timed_out {
                self.event(frame, "call_timed_out");
                let cancellation = self.call_time(cancel_grace);
                if mutable && !reconcilable {
                    return Err(ambiguous(frame));
                }
                cancellation?;
                (
                    denied("E0702", format!("{frame}: call timed out")),
                    reconcilable,
                )
            } else if let Some(code) = &mock.error {
                self.event(frame, "call_failed");
                let error = denied(code, format!("{frame}: mock returned an error"));
                if !retryable_error(code) {
                    return Err(error);
                }
                (error, reconcilable && attempt < retries)
            } else {
                if mutable {
                    self.event(frame, "remote_committed");
                }
                if !lose_completion {
                    let result = output(response, operands, frame, self.suite.mocks_mode)?;
                    self.event(frame, "call_completed");
                    return Ok(result);
                }
                self.event(frame, "completion_lost");
                (ambiguous(frame), true)
            };

            if needs_reconciliation {
                self.check_call_start(false, reconcile_timeout)?;
                self.event(frame, "reconcile_started");
                self.call_time(reconcile_timeout)?;
                match self
                    .connector
                    .reconcile(frame, operation, &args, self.clock.boot)
                {
                    Reconciliation::Committed { response, at } => {
                        if timed_out {
                            self.event_at(frame, "remote_committed", at);
                        }
                        let result = output(response, operands, frame, self.suite.mocks_mode)?;
                        self.report.counts.fault_reconciliations += 1;
                        self.event(frame, "remote_reconciled");
                        return Ok(result);
                    }
                    Reconciliation::Absent => self.event(frame, "remote_absent"),
                    Reconciliation::AmbiguousEffect => {
                        self.event(frame, "reconcile_timed_out");
                        self.call_time(cancel_grace)?;
                        self.event(frame, "remote_ambiguous");
                        return Err(ambiguous(frame));
                    }
                }
            }
            if attempt == retries {
                return Err(error);
            }
            self.check_call_start(agent, wait)?;
            self.event(frame, "retry_backoff");
            self.call_time(number(&timing["retry_backoff_ms"]))?;
        }
        unreachable!("at least one call attempt")
    }

    fn check_call_start(&self, agent: bool, elapsed: u64) -> StepResult<()> {
        self.check_limits()?;
        let limits = &self.plan.ops["$limits"].operands;
        if agent && self.report.counts.agent_attempts >= number(&limits["bound"]["agent_attempts"])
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
        let limits = &self.plan.ops["$limits"].operands;
        [
            ("max_wall_ms", self.clock.boot),
            ("max_active_wall_ms", self.clock.active),
        ]
        .into_iter()
        .filter_map(|(key, used)| Some((limits[key].as_u64()?.saturating_sub(used), key)))
        .min_by_key(|(remaining, _)| *remaining)
    }

    fn call_time(&mut self, elapsed: u64) -> StepResult<()> {
        self.check_limits()?;
        if let Some((remaining, key)) = self.call_budget()
            && elapsed > remaining
        {
            self.clock.advance(remaining, true)?;
            return Err(denied("E0701", format!("{key} exceeded")));
        }
        self.clock.advance(elapsed, true)?;
        Ok(())
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
    }

    pub(super) fn parallel(&mut self, op: &Opcode, scope: &Object) -> StepResult<Value> {
        let operands = &op.operands;
        let arms = list(&operands["arms"]);
        let capacity = usize::try_from(number(&operands["max_concurrency"]))
            .unwrap_or(arms.len())
            .min(arms.len());
        if capacity == 0 {
            return Ok(json!({}));
        }
        let mut lanes = vec![self.clock; capacity];
        let mut first_error = None;
        let mut result = Object::new();
        for arm in arms {
            let lane = lanes
                .iter_mut()
                .min_by_key(|clock| clock.boot)
                .expect("at least one lane");
            self.clock = *lane;
            let path = text(&arm["path"]);
            let name = path.rsplit('/').next().expect("compiled arm").to_owned();
            let step = self.plan.ops[path];
            let grace = arm["grace_ms"].as_u64();
            let mut nested = scope.clone();
            let outcome = if step.op == "call" && grace.is_some() {
                let frame = super::selectors::path(path, &self.iterations);
                self.call(step, scope, &frame, grace)
            } else {
                self.step(step, &mut nested)
                    .map(|_| nested.remove(path).unwrap_or(Value::Null))
            };
            *lane = self.clock;
            match outcome {
                Ok(value) => {
                    result.insert(name, value);
                }
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
                Err(Stop::Terminal { .. }) if operands["fail_fast"] == false && grace.is_some() => {
                    result.insert(name, Value::Null);
                }
=======
                Err(Stop::Terminal {
                    status: Status::Failed,
                    ref code,
                    ..
                }) if operands["fail_fast"] == false
                    && grace.is_some()
                    && code.as_deref() != Some("E0701") =>
                {
                    result.insert(name, Value::Null);
                }
                Err(error) if matches!(&error, Stop::Terminal { code, .. } if code.as_deref() == Some("E0701")) =>
                {
                    first_error = Some(error);
                    break;
                }
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
                Err(error) => {
                    first_error.get_or_insert(error);
                    if operands["fail_fast"] == true {
                        break;
                    }
                }
            }
        }
        self.clock.boot = lanes.iter().map(|clock| clock.boot).max().expect("lanes");
        self.clock.active = lanes
            .iter()
            .map(|clock: &Clock| clock.active)
            .max()
            .expect("lanes");
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(json!(result))
    }
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======
fn ambiguous(frame: &str) -> Stop {
    terminal(
        Status::Escalated,
        None,
        Some(format!("{frame}: AmbiguousEffect")),
    )
}

fn retryable_error(code: &str) -> bool {
    // AFL diagnostics are terminal refusals. Other connector errors are
    // retryable unless the mock marks the error as non-retryable.
    code != "non_retryable"
        && !code.strip_prefix("E0").is_some_and(|digits| {
            digits.len() == 3 && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
fn validate_call(mock: &Mock, frame: &str, args: &Object, optional: bool) -> Result<()> {
    if mock.decision.is_some()
        || mock.signers.is_some()
        || mock.bound_payload_digest.is_some()
        || !optional && (mock.present.is_some() || mock.value.is_some())
        || mock.present == Some(false) && (mock.value.is_some() || !mock.fields.is_empty())
        || mock.value.is_some() && !mock.fields.is_empty()
        || mock.error.is_some() && (mock.value.is_some() || !mock.fields.is_empty())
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
    Ok(())
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
fn output(mock: &Mock, operands: &Value, frame: &str, mode: Mode) -> Result<Value> {
    let ty = &operands["result_type"];
    let operation = text(&operands["operation"]);
    let mut fields = match &mock.value {
        Some(value) if value.is_object() => object(value.clone()),
        Some(_) => {
            return Err(fail(
                "E0803",
                format!("{frame}: optional value must be a record"),
            ));
        }
        None => mock.fields.clone(),
    };
=======
fn output(response: Value, operands: &Value, frame: &str, mode: Mode) -> Result<Value> {
    let ty = &operands["result_type"];
    let operation = text(&operands["operation"]);
    if !response.is_object() {
        return Err(fail(
            "E0803",
            format!("{frame}: optional value must be a record"),
        ));
    }
    let mut fields = object(response);
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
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
    let output = json!(fields);
    if !values::typed(&output, ty, mode == Mode::Strict) {
        return Err(fail(
            "E0803",
            format!("{frame}: missing, unknown or invalid mock output field"),
        ));
    }
    Ok(output)
}
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
=======

#[cfg(test)]
mod tests;
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
