//! RC1 execution rules over compiled opcodes. The backend owns effect results and time inputs.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use afl_ir::{Ir, Opcode, Type, trust::VerifiedTrust};
use serde_json::{Value, json};

use crate::values::{self, arm_matches, arm_scope, eval, lookup, typed, within};
use crate::{
    Case, CaseReport, Counts, Event, Failure, Object, Reason, Result, Status, Suite, fail,
};

mod authority;
mod connector;
pub(crate) mod cost;
pub(super) mod cumulative_diff;
mod schedule;
mod selectors;

use authority::Receipt;
use connector::Connector;
use cost::{Ledger, ProviderCosts};
use schedule::Timeline;

pub(super) struct Plan<'a> {
    ir: &'a Ir,
    blocks: BTreeMap<&'a str, Vec<&'a Opcode>>,
    ops: BTreeMap<&'a str, &'a Opcode>,
}

impl<'a> Plan<'a> {
    pub fn new(ir: &'a Ir) -> Self {
        let mut blocks = BTreeMap::<_, Vec<_>>::new();
        let mut ops = BTreeMap::new();
        for opcode in &ir.opcodes {
            let (parent, _) = opcode.path.rsplit_once('/').unwrap_or(("", &opcode.path));
            blocks.entry(parent).or_default().push(opcode);
            ops.insert(opcode.path.as_str(), opcode);
        }
        Self { ir, blocks, ops }
    }

    pub fn run(
        &self,
        suite: &Suite,
        case: &Case,
        seed: u64,
        faults: bool,
        costs: ProviderCosts<'_>,
        trust: Option<&VerifiedTrust>,
    ) -> CaseReport {
        let shared = Rc::new(RefCell::new(Shared {
            connector: Connector::new(seed, faults),
            ledger: Ledger::default(),
            max_cost_usd: None,
            fired_budget_hooks: BTreeSet::new(),
            budget_pauses: BTreeMap::new(),
            drain_hooks: Vec::new(),
            cleanups: Vec::new(),
            receipts: BTreeMap::new(),
            used: BTreeSet::new(),
            report: CaseReport {
                name: case.name.clone(),
                seed,
                passed: false,
                status: Status::Succeeded,
                reason: None,
                error_code: None,
                detail: None,
                outputs: Object::new(),
                counts: Counts::default(),
                cost: cost::CostReport::default(),
                boot_ms: 0,
                utc_ms: 0,
                active_ms: 0,
                audited_dropped_signers: BTreeMap::new(),
                valid_quorum_count: 0,
                events: Vec::new(),
                failures: Vec::new(),
                monitor_events_observed: 0,
                grant_sends: 0,
                grant_limit_exceeded: false,
            },
        }));
        let mut run = Execution {
            plan: self,
            suite,
            case,
            trust,
            shared: shared.clone(),
            costs,
            clock: Clock::default(),
            timeline: None,
            arm_deadline: None,
            iterations: BTreeMap::new(),
            grants: BTreeMap::new(),
            hooks: Vec::new(),
            in_hook: false,
        };
        let result = Timeline::new(0).drive(run.start());
        let clock = run.clock;
        drop(run);
        let mut shared = Rc::into_inner(shared)
            .expect("all lanes joined")
            .into_inner();
        match result {
            Ok(()) => {}
            Err(Stop::Terminal {
                status,
                reason,
                detail,
                code,
            }) => {
                shared.report.status = status;
                shared.report.reason = reason;
                shared.report.detail = detail;
                shared.report.error_code = code.map(|code| match code {
                    FailureCode::Diagnostic(code)
                    | FailureCode::Connector(code)
                    | FailureCode::HookConnector(code) => code,
                    FailureCode::Budget => "E0701".into(),
                });
            }
            Err(Stop::Invalid(failure)) => {
                shared.report.status = Status::Failed;
                shared.report.error_code = Some(failure.code.into());
                shared.report.failures.push(failure);
            }
            Err(Stop::AmbiguousEffect(frame)) => {
                shared.report.status = Status::Escalated;
                shared.report.detail = Some(format!("{frame}: AmbiguousEffect"));
            }
            Err(Stop::OptionalExpired(_)) => unreachable!("parallel arm owns its deadline"),
        }
        for selector in case
            .mocks
            .keys()
            .filter(|key| !shared.used.contains(key.as_str()))
        {
            shared
                .report
                .failures
                .push(fail("E0802", format!("unused mock {selector}")));
        }
        shared.report.counts.remote_mutations = shared.connector.commits(clock.boot);
        shared.report.boot_ms = clock.boot;
        shared.report.active_ms = clock.active;
        shared.report.utc_ms = clock.utc();
        shared
            .report
            .events
            .sort_by_key(|event| (event.boot_ms, event.sequence));
        for (sequence, event) in shared.report.events.iter_mut().enumerate() {
            event.sequence = sequence;
        }
        shared.report.assert(&case.expect);
        shared.report.cost = shared.ledger.report(
            matches!(costs, ProviderCosts::Pinned(_))
                && shared.report.passed
                && shared.report.status == Status::Succeeded,
        );
        shared.report
    }
}

#[derive(Clone, Copy, Default)]
struct Clock {
    epoch: i64,
    boot: u64,
    active: u64,
}

impl Clock {
    fn advance(&mut self, elapsed: u64, active: bool) -> Result<()> {
        let overflow = || fail("E0803", "virtual clock overflow");
        self.boot = self.boot.checked_add(elapsed).ok_or_else(overflow)?;
        let delta = i64::try_from(self.boot).map_err(|_| overflow())?;
        self.epoch.checked_add(delta).ok_or_else(overflow)?;
        if active {
            self.active = self.active.checked_add(elapsed).ok_or_else(overflow)?;
        }
        Ok(())
    }

    fn utc(self) -> i64 {
        self.epoch + i64::try_from(self.boot).expect("checked by advance")
    }
}

struct Lanes(Vec<Clock>);

impl Lanes {
    fn new(clock: Clock, capacity: u64, jobs: usize) -> Self {
        let capacity = usize::try_from(capacity).unwrap_or(jobs).min(jobs);
        Self(vec![clock; capacity])
    }

    fn next(&mut self) -> &mut Clock {
        self.0
            .iter_mut()
            .min_by_key(|clock| clock.boot)
            .expect("at least one lane")
    }

    fn join(self, clock: &mut Clock) {
        if let Some(boot) = self.0.iter().map(|lane| lane.boot).max() {
            clock.boot = boot;
            clock.active = self.0.iter().map(|lane| lane.active).max().expect("lanes");
        }
    }
}

// Each lane owns its clock and lexical state. The workflow shares effect
// settlement, receipts, one-shot hooks, cleanup registration, and observations.
#[derive(Clone)]
struct Execution<'a> {
    plan: &'a Plan<'a>,
    suite: &'a Suite,
    case: &'a Case,
    trust: Option<&'a VerifiedTrust>,
    shared: Rc<RefCell<Shared<'a>>>,
    costs: ProviderCosts<'a>,
    clock: Clock,
    timeline: Option<Rc<Timeline>>,
    arm_deadline: Option<u64>,
    iterations: BTreeMap<String, selectors::Occurrence>,
    grants: Grants,
    hooks: Vec<Hook<'a>>,
    in_hook: bool,
}

type Grants = BTreeMap<String, Rc<Grant>>;

struct Grant {
    scope: Object,
    targets: BTreeSet<String>,
    max_sends: u64,
    expires_at: u64,
    sends: RefCell<BTreeSet<String>>,
}

#[derive(Clone)]
struct Hook<'a> {
    op: &'a Opcode,
    scope: Object,
    grants: Grants,
    iterations: Option<BTreeMap<String, selectors::Occurrence>>,
}

struct Shared<'a> {
    connector: Connector,
    ledger: Ledger,
    max_cost_usd: Option<u64>,
    fired_budget_hooks: BTreeSet<&'a str>,
    budget_pauses: BTreeMap<String, u64>,
    drain_hooks: Vec<Hook<'a>>,
    cleanups: Vec<Cleanup<'a>>,
    receipts: BTreeMap<String, Receipt>,
    used: BTreeSet<&'a str>,
    report: CaseReport,
}

struct Cleanup<'a> {
    op: &'a Opcode,
    scope: Object,
    iterations: BTreeMap<String, selectors::Occurrence>,
    grants: Grants,
    in_hook: bool,
}

enum Stop {
    Terminal {
        status: Status,
        reason: Option<Reason>,
        detail: Option<String>,
        code: Option<FailureCode>,
    },
    Invalid(Failure),
    AmbiguousEffect(String),
    OptionalExpired(u64),
}

impl Stop {
    fn outranks(&self, earlier: &Self) -> bool {
        self.priority() > earlier.priority()
    }

    fn priority(&self) -> u8 {
        match self {
            Self::AmbiguousEffect(_) => 3,
            Self::Terminal {
                code: Some(FailureCode::Budget),
                ..
            } => 2,
            Self::OptionalExpired(_)
            | Self::Terminal {
                code: Some(FailureCode::Connector(_)),
                ..
            } => 0,
            Self::Terminal { .. } | Self::Invalid(_) => 1,
        }
    }
}

enum FailureCode {
    Diagnostic(String),
    Connector(String),
    HookConnector(String),
    Budget,
}

type StepResult<T> = std::result::Result<T, Stop>;

fn select_result<T>(first: StepResult<T>, later: StepResult<()>) -> StepResult<T> {
    match (first, later) {
        (Err(first), Err(later)) if later.outranks(&first) => Err(later),
        (Err(first), _) => Err(first),
        (Ok(value), later) => later.map(|()| value),
    }
}

impl From<Failure> for Stop {
    fn from(value: Failure) -> Self {
        Self::Invalid(value)
    }
}

fn terminal(status: Status, reason: Option<Reason>, detail: Option<String>) -> Stop {
    Stop::Terminal {
        status,
        reason,
        detail,
        code: None,
    }
}

fn denied(code: &str, detail: impl Into<String>) -> Stop {
    let code = match code {
        "E0701" => FailureCode::Budget,
        code => FailureCode::Diagnostic(code.into()),
    };
    failed(code, detail)
}

fn failed(code: FailureCode, detail: impl Into<String>) -> Stop {
    Stop::Terminal {
        status: Status::Failed,
        reason: None,
        detail: Some(detail.into()),
        code: Some(code),
    }
}

enum Flow {
    Next,
    Emit(Value),
    Continue(Value),
    Break(Value),
}

impl Flow {
    fn emitted(self) -> StepResult<Value> {
        if let Self::Emit(value) = self {
            return Ok(value);
        }
        Err(fail("E0803", "expected a block value").into())
    }
}

impl<'a> Execution<'a> {
    fn owners(&self) -> &afl_ir::OwnerGroups {
        self.trust
            .map_or(&self.suite.trust.owners, VerifiedTrust::owners)
    }

    async fn start(&mut self) -> StepResult<()> {
        selectors::validate(self.plan, self.case)?;
        if self.case.cumulative_diff_proofs.is_some() && self.trust.is_none() {
            return Err(fail(
                "E0801",
                "cumulative diff fixtures require authenticated trust",
            )
            .into());
        }
        let meta = &self.case.run_meta;
        self.clock.epoch = chrono::DateTime::parse_from_rfc3339(&meta.start_time)
            .map_err(|e| fail("E0801", format!("invalid start_time: {e}")))?
            .timestamp_millis();
        if !values::principal(&meta.started_by) {
            return Err(fail("E0801", "invalid starter principal").into());
        }
        if meta.requested_by.is_some() || meta.requester_attestation.is_some() {
            let attested = meta
                .requester_attestation
                .as_ref()
                .is_some_and(|attestation| {
                    attestation.verified
                        && !attestation.nonce.is_empty()
                        && attestation
                            .status
                            .as_ref()
                            .is_none_or(|s| *s == crate::AttestationStatus::Ok)
                });
            if !attested || !meta.requested_by.as_deref().is_some_and(values::principal) {
                return Err(denied("E0507", "requester attestation failed"));
            }
        }

        let mut scope = Object::from([
            (
                "run".into(),
                json!({
                    "id": "sim_run",
                    "started_by": meta.started_by,
                    "requested_by": meta.requested_by,
                }),
            ),
            ("$owners".into(), json!(self.owners())),
            ("policy".into(), json!(self.suite.policy)),
        ]);
        let policy_decls = self
            .plan
            .ops
            .get("$policy")
            .map_or(&[][..], |op| list(&op.operands));
        if !policy_decls.is_empty() {
            let fields = fields(
                policy_decls,
                self.suite.policy.clone(),
                &scope,
                true,
                policy_decls,
            )?;
            scope.insert("policy".into(), json!(fields));
        }
        let inputs = fields(
            &self.plan.ir.inputs,
            self.case.inputs.clone(),
            &scope,
            false,
            policy_decls,
        )?;
        scope.insert("in".into(), json!(inputs));
        let max_cost_usd = self.resolve_cost_limit(self.limits(), &scope)?;
        self.shared.borrow_mut().max_cost_usd = max_cost_usd;
        let mut result = self.block("", &mut scope).await.map(|_| ());
        self.hooks.clear();
        let limits_before_drain = self.check_limits().is_ok();
        let mut drain_exceeded_limits = false;
        loop {
            self.in_hook = false;
            let drain_hooks = std::mem::take(&mut self.shared.borrow_mut().drain_hooks);
            for hook in drain_hooks {
                self.hooks.push(hook);
                let drain = self
                    .fire_hooks("on_drain", &self.plan.ir.workflow_id, None)
                    .await;
                self.hooks.clear();
                if let Err(error) = drain {
                    self.record_drain_failure(&mut result, error);
                }
                if limits_before_drain
                    && !drain_exceeded_limits
                    && let Err(error) = self.check_limits()
                {
                    drain_exceeded_limits = true;
                    self.record_drain_failure(&mut result, error);
                }
            }
            let cleanup = self.shared.borrow_mut().cleanups.pop();
            let Some(mut cleanup) = cleanup else { break };
            self.in_hook = cleanup.in_hook;
            self.iterations = cleanup.iterations;
            self.grants = cleanup.grants;
            let outcome = self.block(&cleanup.op.path, &mut cleanup.scope).await;
            result = select_result(result, outcome.map(|_| ()));
        }
        self.in_hook = false;
        // A wall limit crossed during drain has already been recorded.
        if drain_exceeded_limits {
            result?;
        } else {
            select_result(result, self.check_limits())?;
        }
        self.shared.borrow_mut().report.outputs =
            scope.remove("$outputs").map_or_else(Object::new, object);
        Ok(())
    }

    fn record_drain_failure(&self, result: &mut StepResult<()>, error: Stop) {
        if result.is_ok() {
            *result = Err(match error {
                Stop::Invalid(failure) => {
                    let code = FailureCode::Diagnostic(failure.code.into());
                    self.shared.borrow_mut().report.failures.push(failure);
                    Stop::Terminal {
                        status: Status::Failed,
                        reason: None,
                        detail: None,
                        code: Some(code),
                    }
                }
                error => error,
            });
            return;
        }
        let failure = match error {
            Stop::Invalid(failure) => failure,
            Stop::Terminal {
                code: Some(FailureCode::Budget),
                detail,
                ..
            } => fail("E0701", detail.unwrap_or_default()),
            Stop::Terminal {
                code:
                    Some(
                        FailureCode::Diagnostic(code)
                        | FailureCode::Connector(code)
                        | FailureCode::HookConnector(code),
                    ),
                detail,
                ..
            } => fail(
                "E0804",
                format!("drain hook failed ({code}): {}", detail.unwrap_or_default()),
            ),
            Stop::AmbiguousEffect(frame) => fail("E0804", format!("{frame}: AmbiguousEffect")),
            Stop::Terminal { code: None, .. } | Stop::OptionalExpired(_) => return,
        };
        self.shared.borrow_mut().report.failures.push(failure);
    }

    fn finish_hook<T>(
        &self,
        primary: StepResult<T>,
        hook: StepResult<()>,
        event: &str,
    ) -> StepResult<T> {
        match (primary, hook) {
            (Ok(value), hook) => hook.map(|()| value),
            (Err(primary), Ok(())) => Err(primary),
            (Err(primary), Err(error)) => {
                let failure = match error {
                    Stop::Invalid(failure) => failure,
                    Stop::Terminal {
                        code: Some(FailureCode::Budget),
                        detail,
                        ..
                    } => fail("E0701", detail.unwrap_or_default()),
                    Stop::Terminal { detail, .. } => fail(
                        "E0804",
                        format!("{event} stopped: {}", detail.unwrap_or_default()),
                    ),
                    Stop::AmbiguousEffect(frame) => {
                        fail("E0804", format!("{frame}: AmbiguousEffect"))
                    }
                    Stop::OptionalExpired(deadline) => fail(
                        "E0804",
                        format!("{event} reached the arm deadline at {deadline}ms"),
                    ),
                };
                self.shared.borrow_mut().report.failures.push(failure);
                Err(primary)
            }
        }
    }

    // Gate 6 permits no limits opcode only for a zero-bound workflow.
    fn limits(&self) -> &Value {
        self.plan
            .ops
            .get("$limits")
            .map_or(&Value::Null, |op| &op.operands)
    }

    pub(super) fn max_cost_usd(&self) -> Option<u64> {
        self.shared.borrow().max_cost_usd
    }

    pub(super) fn resolve_cost_limit(
        &self,
        operands: &Value,
        scope: &Object,
    ) -> StepResult<Option<u64>> {
        if let Some(expr) = operands.get("max_cost_usd_expr").filter(|v| !v.is_null()) {
            let value = eval(expr, scope, "$limits")?;
            let Some(usd) = value
                .as_i64()
                .and_then(|n| (n > 0).then(|| u64::try_from(n).ok()).flatten())
            else {
                return Err(denied(
                    "E0701",
                    "evaluated max_cost_usd_expr must be a positive integer",
                ));
            };
            if let Some(static_max) = operands["max_cost_usd"].as_u64()
                && usd > static_max
            {
                return Err(denied(
                    "E0701",
                    "evaluated max_cost_usd_expr exceeds compiled static ceiling",
                ));
            }
            return Ok(Some(usd));
        }
        Ok(operands["max_cost_usd"].as_u64())
    }

    fn agent_attempt_limit(&self) -> u64 {
        self.limits()["bound"]["agent_attempts"]
            .as_u64()
            .unwrap_or(0)
    }

    fn check_limits(&self) -> StepResult<()> {
        let limits = self.limits();
        for (key, actual) in [
            ("max_wall_ms", self.clock.boot),
            ("max_active_wall_ms", self.clock.active),
        ] {
            if actual > limits[key].as_u64().unwrap_or(0) {
                return Err(self.wall_limit_exceeded(key));
            }
        }
        if self.shared.borrow().report.counts.agent_attempts > self.agent_attempt_limit() {
            return Err(denied("E0701", "agent attempt bound exceeded"));
        }
        Ok(())
    }

    fn wall_limit_exceeded(&self, key: &str) -> Stop {
        let limits = self.limits();
        let active = limits["max_active_wall_ms"].as_u64().unwrap_or(0);
        let wall = limits["max_wall_ms"].as_u64().unwrap_or(0);
        denied(
            "E0701",
            format!("{key} exceeded with max_active_wall {active}ms and max_wall {wall}ms"),
        )
    }

    fn event(&mut self, step: &str, kind: &'static str) {
        self.event_at(step, kind, self.clock.boot);
    }

    fn event_at(&mut self, step: &str, kind: &'static str, boot_ms: u64) {
        let mut shared = self.shared.borrow_mut();
        let sequence = shared.report.events.len();
        shared.report.events.push(Event {
            sequence,
            boot_ms,
            step: step.into(),
            kind,
        });
    }

    fn value(&self, value: &Value, scope: &Object, path: &str) -> Result<Value> {
        eval(
            &value["expression"],
            scope,
            &selectors::frame(path, &self.iterations),
        )
    }

    fn values(&self, values: &Value, scope: &Object, path: &str) -> Result<Object> {
        values
            .as_object()
            .expect("compiled record")
            .iter()
            .map(|(key, value)| Ok((key.clone(), self.value(value, scope, path)?)))
            .collect()
    }

    fn mock(&mut self, path: &str) -> Result<&'a crate::Mock> {
        let Some((key, mock)) = selectors::select(&self.case.mocks, path)? else {
            return Err(fail("E0803", format!("missing mock {path}")));
        };
        self.shared.borrow_mut().used.insert(key);
        Ok(mock)
    }

    async fn block(&mut self, path: &str, scope: &mut Object) -> StepResult<Flow> {
        let registered = self.hooks.len();
        let result = self.block_inner(path, scope).await;
        self.hooks.truncate(registered);
        result
    }

    async fn block_inner(&mut self, path: &str, scope: &mut Object) -> StepResult<Flow> {
        for op in self.plan.blocks.get(path).into_iter().flatten().copied() {
            match self.step(op, scope).await? {
                Flow::Next => {}
                exit => return Ok(exit),
            }
        }
        Ok(Flow::Next)
    }

    async fn fire_hooks(
        &mut self,
        event: &str,
        target: &str,
        percent: Option<u64>,
    ) -> StepResult<()> {
        self.fire_hooks_with_scope(event, target, percent, None)
            .await
    }

    async fn fire_hooks_with_scope(
        &mut self,
        event: &str,
        target: &str,
        percent: Option<u64>,
        live_scope: Option<&Object>,
    ) -> StepResult<()> {
        if self.in_hook {
            return Ok(());
        }
        for index in 0..self.hooks.len() {
            let captured = &self.hooks[index];
            let hook = captured.op;
            let args = &hook.operands;
            if args["event"] != event
                || args["target"].as_str().is_some_and(|name| target != name)
                || self
                    .shared
                    .borrow()
                    .fired_budget_hooks
                    .contains(hook.path.as_str())
            {
                continue;
            }
            let mut scope = captured.scope.clone();
            if let Some(percent) = percent {
                if args["filter"].is_null()
                    && percent
                        < self.limits()["budget_notify_percent"]
                            .as_u64()
                            .unwrap_or(100)
                {
                    continue;
                }
                scope.insert("$hook_percent".into(), json!(percent));
            }
            let iterations = captured.iterations.as_ref().unwrap_or(&self.iterations);
            let frame = selectors::frame(&hook.path, iterations);
            if !args["filter"].is_null() {
                if !scope.contains_key("$settled") {
                    let mut settled = serde_json::Map::new();
                    for path in scope
                        .keys()
                        .chain(live_scope.into_iter().flat_map(|scope| scope.keys()))
                    {
                        if !self
                            .plan
                            .ops
                            .get(path.as_str())
                            .is_some_and(|op| op.is_step() || op.op == "decide")
                        {
                            continue;
                        }
                        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                        settled.insert(path.clone(), Value::Bool(true));
                        if parent.is_empty()
                            || hook
                                .path
                                .strip_prefix(parent)
                                .is_some_and(|suffix| suffix.starts_with('/'))
                        {
                            settled.insert(name.into(), Value::Bool(true));
                        }
                    }
                    scope.insert("$hook_settled".into(), Value::Object(settled));
                }
                let matched = eval(&args["filter"], &scope, &frame)? == true;
                scope.remove("$hook_settled");
                if !matched {
                    continue;
                }
            }
            if percent.is_some() {
                self.shared
                    .borrow_mut()
                    .fired_budget_hooks
                    .insert(&hook.path);
            }
            self.in_hook = true;
            let previous = std::mem::replace(&mut self.grants, captured.grants.clone());
            let previous_iterations = captured
                .iterations
                .as_ref()
                .map(|iterations| std::mem::replace(&mut self.iterations, iterations.clone()));
            let mut result = self.block(&hook.path, &mut scope).await;
            self.grants = previous;
            if let Some(iterations) = previous_iterations {
                self.iterations = iterations;
            }
            self.in_hook = false;
            if let Err(Stop::Terminal {
                code: Some(code), ..
            }) = &mut result
                && let FailureCode::Connector(connector_code) = code
            {
                *code = FailureCode::HookConnector(std::mem::take(connector_code));
            }
            result?;
        }
        Ok(())
    }

    fn step<'b>(
        &'b mut self,
        op: &'a Opcode,
        scope: &'b mut Object,
    ) -> Pin<Box<dyn Future<Output = StepResult<Flow>> + 'b>> {
        Box::pin(async move {
            if op.op == "call"
                && let Some(approval) = self.plan.ops.get(format!("{}/approval", op.path).as_str())
                && approval.op == "decide"
            {
                self.step(approval, scope).await?;
                if let Some(require) = self
                    .plan
                    .ops
                    .get(format!("{}/require", approval.path).as_str())
                {
                    self.step(require, scope).await?;
                }
            }
            if !op.is_step() || self.hooks.is_empty() || self.in_hook {
                return self.step_inner(op, scope).await;
            }
            let name = op.path.rsplit('/').next().expect("step has a name");
            self.fire_hooks_with_scope("on_step_start", name, None, Some(scope))
                .await?;
            let primary = match self.step_inner(op, scope).await {
                Ok(flow) => {
                    self.fire_hooks_with_scope("on_step_complete", name, None, Some(scope))
                        .await?;
                    return Ok(flow);
                }
                Err(expiry @ Stop::OptionalExpired(_)) => return Err(expiry),
                Err(exit @ Stop::AmbiguousEffect(_)) => return Err(exit),
                Err(
                    exit @ Stop::Terminal {
                        status: Status::Cancelled | Status::Escalated,
                        code: None,
                        ..
                    },
                ) => return Err(exit),
                Err(error) => error,
            };
            let hook = self
                .fire_hooks_with_scope("on_error", name, None, Some(scope))
                .await;
            self.finish_hook(Err(primary), hook, "error hook")
        })
    }

    async fn step_inner(&mut self, op: &'a Opcode, scope: &mut Object) -> StepResult<Flow> {
        let path = op.path.as_str();
        let args = &op.operands;
        let frame = selectors::path(path, &self.iterations);
        let value = match op.op.as_str() {
            "policy" | "limits" => return Ok(Flow::Next),
            "memory" => Value::Null,
            "hook" => {
                if self.in_hook {
                    return Ok(Flow::Next);
                }
                let drain = args["event"] == "on_drain";
                let hook = Hook {
                    op,
                    scope: scope.clone(),
                    grants: self.grants.clone(),
                    iterations: drain.then(|| self.iterations.clone()),
                };
                if drain {
                    self.shared.borrow_mut().drain_hooks.push(hook);
                } else {
                    self.hooks.push(hook);
                }
                return Ok(Flow::Next);
            }
            "monitor" => {
                self.monitor(op, scope).await?;
                return Ok(Flow::Next);
            }
            "cleanup" => {
                self.shared.borrow_mut().cleanups.push(Cleanup {
                    op,
                    scope: scope.clone(),
                    iterations: self.iterations.clone(),
                    grants: self.grants.clone(),
                    in_hook: self.in_hook,
                });
                return Ok(Flow::Next);
            }
            "outputs" => json!(
                list(args)
                    .iter()
                    .map(|entry| {
                        Ok((
                            text(&entry["name"]).to_owned(),
                            self.value(&entry["value"], scope, path)?,
                        ))
                    })
                    .collect::<Result<Object>>()?
            ),
            "context" => {
                let include = list(&args["include"])
                    .iter()
                    .map(|v| self.value(v, scope, path))
                    .collect::<Result<Vec<_>>>()?;
                let mut ctx = json!({"include": include, "mounts": self.value(&args["mounts"], scope, path)?});
                if let Some(fs) = args.get("filesystem") {
                    let mut entries = Object::new();
                    for (mount_path, entry) in fs["entries"].as_object().into_iter().flatten() {
                        let source = self.value(&entry["source"], scope, path)?;
                        let kind = text(&entry["kind"]);
                        if kind == "artifact_file" {
                            if let Some(parsed) =
                                source.as_str().and_then(afl_ir::value::ArtifactRef::parse)
                            {
                                if matches!(
                                    parsed.media_type,
                                    "application/vnd.afl.local-tree+json"
                                        | "application/vnd.afl.fs-dir+json"
                                ) {
                                    return Err(Stop::Invalid(fail(
                                        "E_FILESYSTEM_MOUNT_ERROR",
                                        format!(
                                            "{frame}: generic ArtifactRef mount `{mount_path}` cannot carry structured media type `{}`",
                                            parsed.media_type
                                        ),
                                    )));
                                }
                            }
                        }
                        let mut resolved = json!({
                            "kind": kind,
                            "source": source,
                            "access": entry["access"],
                        });
                        if let Some(paths) = entry.get("paths") {
                            resolved["paths"] = paths.clone();
                        }
                        entries.insert(mount_path.clone(), resolved);
                    }
                    ctx["filesystem"] = json!({
                        "cwd": fs["cwd"],
                        "entries": entries,
                    });
                }
                ctx
            }
            "let" => self.value(args, scope, path)?,
            "require" => {
                let frame = selectors::frame(path, &self.iterations);
                if eval(&args["condition"], scope, &frame)? == true {
                    return Ok(Flow::Next);
                }
                let failure = &args["failure"];
                let detail = eval(&failure["reason"], scope, &frame)?;
                let status = if failure["action"] == "escalate" {
                    Status::Escalated
                } else {
                    Status::Cancelled
                };
                return Err(terminal(status, None, detail.as_str().map(str::to_owned)));
            }
            "emit" | "yield" => return Ok(Flow::Emit(self.value(args, scope, path)?)),
            "continue" => return Ok(Flow::Continue(self.value(args, scope, path)?)),
            "break" => return Ok(Flow::Break(self.value(args, scope, path)?)),
            "abort" | "escalate" => {
                let detail = self.value(args, scope, path)?;
                let status = if op.op == "abort" {
                    Status::Cancelled
                } else {
                    Status::Escalated
                };
                return Err(terminal(status, None, detail.as_str().map(str::to_owned)));
            }
            "branch" | "match" => {
                let frame = selectors::frame(path, &self.iterations);
                match self.dispatch(op, scope, &frame).await? {
                    Flow::Emit(value) if !path.ends_with("/$exit") => value,
                    flow => return Ok(flow),
                }
            }
            "revise" | "for" | "for_each" => self.iterate(op, scope).await?,
            "subflow" => {
                let arguments = self.values(&args["args"], scope, path)?;
                let mut nested = Object::from([(format!("{path}/$args"), json!(arguments))]);
                for key in ["run", "policy", "$owners"] {
                    nested.insert(key.into(), scope[key].clone());
                }
                self.block(path, &mut nested).await?.emitted()?
            }
            "parallel" => self.parallel(op, scope).await?,
            "decide" if path.rsplit('/').next() == Some("$budget_pause") => return Ok(Flow::Next),
            "decide" => self.decide(op, scope, &frame).await?,
            "call" => self.call(op, scope, &frame).await?,
            unknown => return Err(fail("E0803", format!("unsupported opcode {unknown}")).into()),
        };
        scope.insert(path.into(), value);
        Ok(Flow::Next)
    }

    async fn monitor_watch(
        &mut self,
        watch: &Value,
        scope: &Object,
        frame: &str,
        eval_frame: &str,
    ) -> StepResult<(Value, &'a crate::Mock)> {
        let timing = &watch["timing"];
        let timeout = number(&timing["timeout_ms"]);
        let retries = number(&timing["retries"]);
        let backoff = number(&timing["retry_backoff_ms"]);
        let mut mock = self.mock(frame)?;
        for attempt in 0..=retries {
            if attempt > 0 {
                self.call_time(backoff).await?;
                let retry = format!("{frame}/attempt@{attempt}");
                if let Some((key, response)) = selectors::select(&self.case.mocks, &retry)? {
                    self.shared.borrow_mut().used.insert(key);
                    mock = response;
                }
            }
            if let Some(expected) = &mock.expect_input
                && self.values(&watch["arguments"], scope, eval_frame)? != *expected
            {
                return Err(
                    fail("E0803", format!("{frame}: monitor watch arguments differ")).into(),
                );
            }
            let latency = mock.latency_ms.unwrap_or(0);
            self.call_time(latency.min(timeout)).await?;
            if latency > timeout {
                // A missing completion does not confirm a read failure.
                return Err(failed(
                    FailureCode::Connector("E0702".into()),
                    format!("{frame}: monitor watch timed out"),
                ));
            }
            if mock.error.as_deref() == Some("read_failed") && attempt < retries {
                continue;
            }
            if let Some(code) = &mock.error {
                return Err(failed(
                    FailureCode::Connector(code.clone()),
                    format!("{frame}: monitor watch failed"),
                ));
            }
            if mock.present == Some(false) {
                return Err(failed(
                    FailureCode::Connector("E0702".into()),
                    format!("{frame}: monitor watch completion missing"),
                ));
            }
            let value = mock.value.clone().unwrap_or_else(|| json!(mock.fields));
            if !typed(
                &value,
                &watch["return_type"],
                self.suite.mocks_mode == crate::Mode::Strict,
            ) {
                return Err(fail(
                    "E0803",
                    format!("{frame}: monitor watch result does not match schema"),
                )
                .into());
            }
            return Ok((value, mock));
        }
        unreachable!("watch has at least one attempt")
    }

    async fn monitor(&mut self, op: &'a Opcode, scope: &mut Object) -> StepResult<()> {
        let path = &op.path;
        let args = &op.operands;
        let name = text(&args["name"]);
        let every_ms = number(&args["every_ms"]);
        let max_events = self
            .value(&args["max_events"], scope, path)?
            .as_u64()
            .filter(|n| *n > 0 && *n <= number(&args["max_events_upper"]))
            .ok_or_else(|| denied("E0701", format!("{path}: invalid monitor bound")))?;
        let on_diff = args["mode"] == "on_diff";
        let max_polls = if args["max_polls"].is_null() {
            max_events
        } else {
            self.value(&args["max_polls"], scope, path)?
                .as_u64()
                .filter(|n| *n > 0 && *n <= number(&args["max_polls_upper"]))
                .ok_or_else(|| denied("E0701", format!("{path}: invalid monitor poll bound")))?
        };
        let last_poll = if on_diff {
            max_polls
        } else {
            max_polls.min(max_events) - 1
        };
        let monitor_frame = selectors::path(path, &self.iterations);
        let monitor_eval_frame = selectors::frame(path, &self.iterations);
        let watch = &args["watch"];
        let ev_key = text(&args["event_binding"]);

        let issued = if !args["grant"].is_null() {
            let grant = &args["grant"];
            let grant_name = text(&grant["name"]);
            let grant_max = number(&grant["max_sends"]);
            let delegation = self
                .suite
                .trust
                .grant_delegations
                .get(grant_name)
                .ok_or_else(|| {
                    denied(
                        "E0406",
                        format!("{path}: missing delegation for grant `{grant_name}`"),
                    )
                })?;
            let auth = format!("policy.{}", text(&grant["authority"]));
            let grant_scope = self.values(&grant["scope"], scope, path)?;
            let scope_ok = delegation
                .scope_keys
                .iter()
                .all(|key| grant_scope.contains_key(key));
            let targets = list(&grant["targets"])
                .iter()
                .map(|target| text(target).to_owned())
                .collect::<BTreeSet<_>>();
            if delegation.authority_group != auth
                || delegation.max_sends < grant_max
                || !scope_ok
                || !targets.iter().all(|target| delegation.allows(target))
            {
                return Err(denied(
                    "E0406",
                    format!("{path}: grant `{grant_name}` delegation mismatch"),
                ));
            }
            let expires_at = self
                .clock
                .boot
                .checked_add(number(&grant["expires_ms"]))
                .ok_or_else(|| denied("E0701", "grant expiry overflow"))?;
            Some((
                format!("{path}/{grant_name}"),
                Rc::new(Grant {
                    scope: grant_scope,
                    targets,
                    max_sends: grant_max,
                    expires_at,
                    sends: RefCell::default(),
                }),
            ))
        } else {
            None
        };

        let anchor = self.clock.boot;
        let mut previous_value = None;
        let mut epoch = 0u64;
        for poll in 0..=last_poll {
            if !on_diff || poll != 0 {
                let elapsed = self.clock.boot - anchor;
                // Stay on the original cadence, skipping the current slot if it just elapsed.
                let wait = every_ms - elapsed % every_ms;
                self.advance(wait, false).await?;
                self.check_limits()?;
            }
            let poll_suffix = if on_diff {
                format!("#poll@{poll}")
            } else {
                format!("@{poll}")
            };
            let watch_frame = format!("{monitor_frame}{poll_suffix}");
            let watch_eval_frame = format!("{monitor_eval_frame}{poll_suffix}");
            let (value, mock) = self
                .monitor_watch(watch, scope, &watch_frame, &watch_eval_frame)
                .await?;
            let mut nested = scope.clone();
            nested.insert("$settled".into(), json!(mock.settled_observations));
            if on_diff {
                let quiet = previous_value
                    .as_ref()
                    .is_none_or(|previous| previous == &value);
                previous_value = Some(value.clone());
                if quiet {
                    if args["until_uses_event"] == false
                        && !args["until"].is_null()
                        && eval(&args["until"], &nested, &watch_eval_frame)? == true
                    {
                        return Ok(());
                    }
                    continue;
                }
            }

            let event_frame = format!("{monitor_frame}@{epoch}");
            self.shared.borrow_mut().report.monitor_events_observed += 1;
            self.event(&event_frame, "monitor_event");
            nested.insert(ev_key.to_owned(), value);
            let index =
                usize::try_from(epoch).map_err(|_| fail("E0803", "monitor epoch out of range"))?;
            self.iterations
                .insert(path.clone(), selectors::Occurrence::new(index, None));
            let previous = issued
                .as_ref()
                .map(|(name, grant)| self.grants.insert((*name).to_owned(), grant.clone()));
            let body_result = match args["handler_path"].as_str() {
                Some(handler) => self.block(handler, &mut nested).await,
                None => Ok(Flow::Next),
            };
            if let Some(((name, _), previous)) = issued.as_ref().zip(previous) {
                if let Some(grant) = previous {
                    self.grants.insert((*name).to_owned(), grant);
                } else {
                    self.grants.remove(name.as_str());
                }
            }
            self.iterations.remove(path);
            body_result?;

            if !args["until"].is_null()
                && eval(
                    &args["until"],
                    &nested,
                    &format!("{monitor_eval_frame}@{epoch}"),
                )? == true
            {
                return Ok(());
            }
            epoch += 1;
            if epoch == max_events {
                break;
            }
        }

        let hook = self.fire_exhaust_hooks(path, name, scope).await;

        let on_exhaust = &args["on_exhaust"];
        let primary = match text(&on_exhaust["action"]) {
            action @ ("escalate" | "cancel") => eval(&on_exhaust["reason"], scope, path)
                .map_err(Stop::from)
                .and_then(|detail| {
                    Err(terminal(
                        if action == "cancel" {
                            Status::Cancelled
                        } else {
                            Status::Escalated
                        },
                        Some(Reason::MonitorExhausted),
                        detail.as_str().map(str::to_owned),
                    ))
                }),
            "emit_state" => Ok(()),
            _ => Err(fail("E0803", format!("{path}: invalid monitor on_exhaust")).into()),
        };
        self.finish_hook(primary, hook, "exhaustion hook")
    }

    async fn fire_exhaust_hooks(
        &mut self,
        path: &str,
        name: &str,
        scope: &Object,
    ) -> StepResult<()> {
        if self.in_hook {
            return Ok(());
        }
        // Later hooks in the same block can fire with the trigger's current bindings.
        let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
        let registered_before = self.hooks.len();
        for sibling in self
            .plan
            .blocks
            .get(parent)
            .into_iter()
            .flatten()
            .skip_while(|sibling| sibling.path != path)
            .skip(1)
            .copied()
        {
            let target = sibling.operands["target"].as_str();
            if sibling.op == "hook"
                && sibling.operands["event"] == "on_exhaust"
                && target.is_none_or(|target| target == name)
                && Ir::exhaust_hook_captures_bound(
                    &sibling.path,
                    self.plan
                        .ops
                        .values()
                        .map(|op| (op.path.as_str(), &op.operands)),
                    |binding| scope.contains_key(binding),
                )
                && !self.hooks.iter().any(|hook| hook.op.path == sibling.path)
            {
                self.hooks.push(Hook {
                    op: sibling,
                    scope: scope.clone(),
                    grants: self.grants.clone(),
                    iterations: None,
                });
            }
        }
        let result = self
            .fire_hooks_with_scope("on_exhaust", name, None, Some(scope))
            .await;
        self.hooks.truncate(registered_before);
        result
    }

    async fn dispatch(&mut self, op: &Opcode, scope: &Object, frame: &str) -> StepResult<Flow> {
        let subject = self.value(&op.operands["subject"], scope, &op.path)?;
        for arm in list(&op.operands["arms"]) {
            let guard = &arm["guard"];
            let body = text(&arm["body"]);
            if arm_matches(guard, &subject, &op.operands["subject"]["ty"], scope, frame)? {
                return self
                    .block(body, &mut arm_scope(guard, &subject, body, scope))
                    .await;
            }
        }
        Ok(Flow::Next)
    }

    async fn iterate(&mut self, op: &Opcode, scope: &Object) -> StepResult<Value> {
        let path = &op.path;
        let args = &op.operands;
        let revise = op.op == "revise";
        let counter = if revise {
            "max_iterations"
        } else {
            "max_items"
        };
        let max = self
            .value(&args[counter], scope, path)?
            .as_u64()
            .filter(|n| *n <= number(&args["upper_bound"]))
            .ok_or_else(|| denied("E0701", format!("{path}: bound exceeded")))?;
        let mut state = if revise {
            self.value(&args["initial"], scope, path)?
        } else if op.op == "for" {
            self.value(&args["accumulator"][2], scope, path)?
        } else {
            Value::Null
        };
        let mut items = Vec::new();
        if !revise {
            let source = self.value(&args["source"], scope, path)?;
            items = list(&source).to_vec();
            if items.len() as u64 > max {
                return Err(denied("E0701", format!("{path}: item bound exceeded")));
            }
        }
        if op.op == "for_each" {
            return self.for_each(op, scope, items).await;
        }
        let count = if revise { max } else { items.len() as u64 };
        for iteration in 0..count {
            let index =
                usize::try_from(iteration).map_err(|_| fail("E0803", "iteration out of range"))?;
            self.iterations
                .insert(path.clone(), selectors::Occurrence::new(index, None));
            let mut nested = scope.clone();
            if revise {
                nested.insert(format!("{path}/$state"), state.clone());
            } else {
                nested.insert(format!("{path}/$item"), items[index].clone());
                nested.insert(format!("{path}/$acc"), state.clone());
            }
            let result = self.block(path, &mut nested).await;
            self.iterations.remove(path);
            match result? {
                Flow::Break(value) => return Ok(value),
                Flow::Continue(value) => state = value,
                Flow::Emit(value) if !revise => state = value,
                _ => return Err(fail("E0803", format!("{path}: invalid loop exit")).into()),
            }
        }
        if !revise {
            return Ok(state);
        }
        let name = path.rsplit('/').next().expect("revise has a name");
        let hook = self.fire_exhaust_hooks(path, name, scope).await;
        let exit = if let Some(exit) = self.plan.ops.get(format!("{path}/$exhaust/$exit").as_str())
        {
            self.step(exit, &mut scope.clone()).await.map(|_| ())
        } else {
            Ok(())
        };
        let primary = exit.and_then(|()| match text(&args["on_exhaust"]) {
            "emit_state" => Ok(state),
            action @ ("cancel" | "escalate") => Err(terminal(
                if action == "cancel" {
                    Status::Cancelled
                } else {
                    Status::Escalated
                },
                None,
                Some("revise exhausted".into()),
            )),
            _ => Err(fail("E0803", format!("{path}: invalid exhaustion action")).into()),
        });
        self.finish_hook(primary, hook, "exhaustion hook")
    }

    async fn for_each(
        &mut self,
        op: &Opcode,
        scope: &Object,
        items: Vec<Value>,
    ) -> StepResult<Value> {
        let path = &op.path;
        let capacity = op.operands["parallel"].as_u64().unwrap_or(1);
        let timeline = self
            .timeline
            .clone()
            .unwrap_or_else(|| Rc::new(Timeline::new(self.clock.boot)));
        let mut collected = Vec::new();
        let mut result = Ok(());
        let jobs = timeline.jobs(
            self.clock,
            capacity,
            items.into_iter().enumerate(),
            |clock, (index, item)| {
                let mut lane = self.clone();
                lane.clock = clock;
                lane.timeline = Some(timeline.clone());
                async move {
                    lane.iterations
                        .insert(path.clone(), selectors::Occurrence::new(index, Some(&item)));
                    let mut nested = scope.clone();
                    nested.insert(format!("{path}/$item"), item);
                    let outcome = match lane.block(path, &mut nested).await {
                        Ok(Flow::Next) => Ok(None),
                        Ok(Flow::Emit(value)) => Ok(Some(value)),
                        Ok(_) => Err(fail("E0803", format!("{path}: invalid loop exit")).into()),
                        Err(error) => Err(error),
                    };
                    (lane.clock, (index, outcome))
                }
            },
            |(index, outcome)| {
                match outcome {
                    Ok(Some(value)) => collected.push((index, value)),
                    Ok(None) => {}
                    Err(error) => {
                        result = select_result(std::mem::replace(&mut result, Ok(())), Err(error))
                    }
                }
                result.is_err()
            },
        );
        self.clock = if self.timeline.is_some() {
            jobs.await
        } else {
            timeline.drive(jobs)
        };
        result?;
        collected.sort_unstable_by_key(|(index, _)| *index);
        Ok(Value::Array(
            collected.into_iter().map(|(_, value)| value).collect(),
        ))
    }

    async fn advance(&mut self, elapsed: u64, active: bool) -> StepResult<()> {
        let mut clock = self.clock;
        clock.advance(elapsed, active)?;
        if let Some(timeline) = &self.timeline {
            timeline.wait(clock.boot).await;
        }
        self.clock = clock;
        Ok(())
    }
}

fn text(value: &Value) -> &str {
    value.as_str().expect("compiled text")
}
fn number(value: &Value) -> u64 {
    value.as_u64().expect("compiled number")
}
fn list(value: &Value) -> &[Value] {
    value.as_array().expect("compiled list")
}
fn object(value: Value) -> Object {
    value
        .as_object()
        .expect("compiled object")
        .clone()
        .into_iter()
        .collect()
}

fn fields(
    decls: &[Value],
    mut values: Object,
    scope: &Object,
    policy: bool,
    policy_decls: &[Value],
) -> StepResult<Object> {
    if !policy {
        for key in values.keys() {
            if !decls.iter().any(|decl| decl["name"] == key.as_str()) {
                return Err(fail("E0801", format!("unknown workflow input {key}")).into());
            }
        }
    }
    for decl in decls {
        let name = text(&decl["name"]);
        let value = if let Some(raw) = values.remove(name) {
            values::decode_input(&raw, &decl["type"])
                .map_err(|_| fail("E0803", format!("invalid value for {name}")))?
        } else if !decl["default"].is_null() {
            let default = eval(&decl["default"]["expression"], scope, "")?;
            if !afl_ir::runtime::valid_evaluated_input(
                &default,
                &decl["type"],
                values::validate_input_scalar,
            ) {
                return Err(fail("E0803", format!("invalid value for {name}")).into());
            }
            default
        } else {
            return Err(fail("E0803", format!("missing input {name}")).into());
        };
        if let Some(range) = decl["range"].as_array()
            && !value.as_i64().is_some_and(|n| {
                range[0].as_i64().expect("compiled lower bound") <= n
                    && n <= range[1].as_i64().expect("compiled upper bound")
            })
        {
            return Err(denied("E0701", format!("{name}: range exceeded")));
        }
        let normalized = values::normalize(value, &decl["type"], &decl["type"])?;
        if let Some(allowlist) = decl["within"].as_str() {
            let invalid = || fail("E0803", format!("{name}: invalid compiled allowlist"));
            let ty: Type = serde_json::from_value(decl["type"].clone()).map_err(|_| invalid())?;
            let policy_key = allowlist.strip_prefix("policy.").ok_or_else(invalid)?;
            let owner_group = scope
                .get("$owners")
                .and_then(|owners| owners.get(policy_key))
                .cloned();
            let declared = policy_decls.iter().find(|decl| decl["name"] == policy_key);
            let (allowed_type, allowed_raw) = if let Some(decl) = declared {
                (
                    serde_json::from_value(decl["type"].clone()).map_err(|_| invalid())?,
                    lookup(scope, allowlist)?,
                )
            } else if let Some(builtin) = afl_ir::policy_value_type(policy_key) {
                (builtin, lookup(scope, allowlist)?)
            } else if let Some(members) = owner_group {
                (
                    Type::List(Box::new(Type::Scalar("Principal".into()))),
                    members,
                )
            } else {
                return Err(invalid().into());
            };
            let (kind, target) = ty.within_operation(&allowed_type).ok_or_else(invalid)?;
            let comparable = values::normalize(normalized.clone(), &json!(target), &decl["type"])?;
            let allowed = if declared.is_some() {
                allowed_raw
            } else {
                values::normalize(allowed_raw, &json!(allowed_type), &Value::Null)?
            };
            if !within(&comparable, &allowed, kind) {
                return Err(denied(
                    "E0401",
                    format!("{name}: policy allowlist denied input"),
                ));
            }
        }
        values.insert(name.into(), normalized);
    }
    Ok(values)
}

pub(super) fn scaffold(ir: &Ir) -> Object {
    let plan = Plan::new(ir);
    plan.ops
        .values()
        .filter(|op| matches!(op.op.as_str(), "decide" | "call"))
        .map(|op| {
            let fields = if op.op == "decide" {
                json!({"decision": null, "signers": []})
            } else {
                let ty = &op.operands["result_type"];
                let operation = op.operands["operation"].as_str().unwrap_or("");
                if ty.is_null() && operation.starts_with("@std/memory@1.") {
                    let deferred = op.operands["deferred"].as_bool().unwrap_or(false);
                    match operation {
                        "@std/memory@1.event_log.recent@1" => {
                            json!({"entries": [], "summary": null})
                        }
                        "@std/memory@1.event_log.append_entry@1" => {
                            if deferred {
                                json!({"handle": null})
                            } else {
                                json!({"seq": null})
                            }
                        }
                        "@std/memory@1.kv.get@1" => {
                            json!({"found": null, "value": null, "version": null})
                        }
                        "@std/memory@1.kv.put@1" => {
                            if deferred {
                                json!({"deferred": null})
                            } else {
                                json!({"version": null})
                            }
                        }
                        "@std/memory@1.kv.cas_put@1" => json!({"committed": null, "version": null}),
                        "@std/memory@1.kv.delete@1" => {
                            if deferred {
                                json!({"deferred": null})
                            } else {
                                json!({"deleted": null})
                            }
                        }
                        _ => json!({}),
                    }
                } else {
                    let record = if ty["kind"] == "schema" {
                        &ty["value"][1]
                    } else {
                        &ty["value"]
                    };
                    json!(
                        record
                            .as_object()
                            .expect("compiled result record")
                            .keys()
                            .map(|key| (key, Value::Null))
                            .collect::<BTreeMap<_, _>>()
                    )
                }
            };
            (selectors::template(&plan, op).replace("#*", ""), fields)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_result_preserves_the_first_error_at_the_highest_priority() {
        let select_result = super::select_result::<()>;
        let connector = || failed(FailureCode::Connector("transient".into()), "connector");
        let diagnostic = || denied("E0804", "primary diagnostic");
        let ambiguity = || Stop::AmbiguousEffect("cleanup frame".into());

        assert!(select_result(Ok(()), Ok(())).is_ok());
        for (primary, cleanup) in [(Ok(()), Err(connector())), (Err(connector()), Ok(()))] {
            assert!(matches!(
                select_result(primary, cleanup),
                Err(Stop::Terminal {
                    code: Some(FailureCode::Connector(code)),
                    ..
                }) if code == "transient"
            ));
        }
        for cleanup in [
            connector(),
            Stop::OptionalExpired(10),
            Stop::Invalid(fail("E0803", "cleanup error")),
        ] {
            assert!(matches!(
                select_result(Err(diagnostic()), Err(cleanup)),
                Err(Stop::Terminal {
                    code: Some(FailureCode::Diagnostic(code)),
                    detail: Some(detail),
                    ..
                }) if code == "E0804" && detail == "primary diagnostic"
            ));
        }
        assert!(matches!(
            select_result(Err(connector()), Err(diagnostic())),
            Err(Stop::Terminal {
                code: Some(FailureCode::Diagnostic(code)),
                ..
            }) if code == "E0804"
        ));
        assert!(matches!(
            select_result(Err(Stop::OptionalExpired(10)), Err(diagnostic())),
            Err(Stop::Terminal {
                code: Some(FailureCode::Diagnostic(code)),
                ..
            }) if code == "E0804"
        ));
        assert!(matches!(
            select_result(Err(connector()), Err(Stop::OptionalExpired(10))),
            Err(Stop::Terminal {
                code: Some(FailureCode::Connector(code)),
                ..
            }) if code == "transient"
        ));
        assert!(matches!(
            select_result(Err(Stop::OptionalExpired(10)), Err(connector())),
            Err(Stop::OptionalExpired(10))
        ));
        assert!(matches!(
            select_result(Err(diagnostic()), Err(denied("E0701", "budget"))),
            Err(Stop::Terminal {
                code: Some(FailureCode::Budget),
                ..
            })
        ));
        assert!(matches!(
            select_result(Err(denied("E0701", "budget")), Err(ambiguity())),
            Err(Stop::AmbiguousEffect(frame)) if frame == "cleanup frame"
        ));
        assert!(matches!(
            select_result(Err(ambiguity()), Err(denied("E0701", "budget"))),
            Err(Stop::AmbiguousEffect(frame)) if frame == "cleanup frame"
        ));
        assert!(matches!(
            select_result(
                Err(Stop::AmbiguousEffect("primary frame".into())),
                Err(ambiguity())
            ),
            Err(Stop::AmbiguousEffect(frame)) if frame == "primary frame"
        ));
    }

    #[test]
    fn scaffold_and_kv_get_non_null_value_mocks_succeed() {
        let source = r#"afl 1
workflow kv_mem_check {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory state_kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory audit_log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step read = call state_kv.get(key: "phase", timeout: 1m)
  step write = call state_kv.cas_put(
    idempotency_key: frame_key()
    key: "phase"
    expected_version: read.version
    value: "next"
    timeout: 1m
  )
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: call audit_log.append_entry(
      idempotency_key: frame_key()
      entry: "logged"
      timeout: 1m
    )
    b: call audit_log.append_entry(
      idempotency_key: frame_key()
      entry: "logged-b"
      timeout: 1m
    )
  }
  outputs {
    found: read.found
    prior_value: read.value
    prior_version: read.version
    committed: write.committed
    new_version: write.version
  }
}
"#;
        let compiled = afl_ir::compile("kv_mem_check.afl", source).expect("workflow compiles");
        let mocks = super::scaffold(&compiled.ir);
        assert_eq!(
            mocks["read"],
            json!({"found": null, "value": null, "version": null})
        );
        assert_eq!(mocks["write"], json!({"committed": null, "version": null}));
        assert_eq!(mocks["fan/a"], json!({"handle": null}));
        assert_eq!(mocks["fan/b"], json!({"handle": null}));

        let suite: crate::Suite = serde_json::from_value(json!({
            "schema": "afl/sim-suite@2",
            "scenario": "kv_mem_check.afl",
            "mocks_mode": "strict",
            "policy": {},
            "trust": { "owners": {} },
            "cases": [
                {
                    "name": "kv_get_with_non_null_value",
                    "run_meta": {
                        "started_by": "principal:tester@afactory.example",
                        "start_time": "2026-12-22T18:00:00Z"
                    },
                    "inputs": {},
                    "mocks": {
                        "read": { "found": true, "value": { "some": "Round 0 runtime" }, "version": 1 },
                        "write": { "committed": true, "version": 2 },
                        "fan/a": { "handle": "h-1" },
                        "fan/b": { "handle": "h-1b" }
                    },
                    "expect": {
                        "status": "succeeded",
                        "outputs": {
                            "found": true,
                            "prior_value": { "some": "Round 0 runtime" },
                            "prior_version": 1,
                            "committed": true,
                            "new_version": 2
                        }
                    }
                },
                {
                    "name": "kv_get_with_explicit_null_value",
                    "run_meta": {
                        "started_by": "principal:tester@afactory.example",
                        "start_time": "2026-12-22T18:00:00Z"
                    },
                    "inputs": {},
                    "mocks": {
                        "read": { "found": false, "value": null, "version": 0 },
                        "write": { "committed": true, "version": 1 },
                        "fan/a": { "handle": "h-2" },
                        "fan/b": { "handle": "h-2b" }
                    },
                    "expect": {
                        "status": "succeeded",
                        "outputs": {
                            "found": false,
                            "prior_value": null,
                            "prior_version": 0,
                            "committed": true,
                            "new_version": 1
                        }
                    }
                },
                {
                    "name": "kv_get_missing_value_fails_strict_mode",
                    "run_meta": {
                        "started_by": "principal:tester@afactory.example",
                        "start_time": "2026-12-22T18:00:00Z"
                    },
                    "inputs": {},
                    "mocks": {
                        "read": { "found": true, "version": 1 },
                        "write": { "committed": true, "version": 2 },
                        "fan/a": { "handle": "h-3" },
                        "fan/b": { "handle": "h-3b" }
                    },
                    "expect": {
                        "status": "succeeded"
                    }
                },
                {
                    "name": "kv_get_missing_version_fails_strict_mode",
                    "run_meta": {
                        "started_by": "principal:tester@afactory.example",
                        "start_time": "2026-12-22T18:00:00Z"
                    },
                    "inputs": {},
                    "mocks": {
                        "read": { "value": "x" },
                        "write": { "committed": true, "version": 2 },
                        "fan/a": { "handle": "h-4" },
                        "fan/b": { "handle": "h-4b" }
                    },
                    "expect": {
                        "status": "succeeded"
                    }
                }
            ]
        }))
        .expect("suite parses");
        let reports = suite.run(&compiled.ir, 1, false);
        assert_eq!(reports.len(), 4);
        assert!(reports[0].passed, "{:?}", reports[0].failures);
        assert!(reports[1].passed, "{:?}", reports[1].failures);
        assert!(
            !reports[2].passed,
            "missing kv.get value must fail strict mode"
        );
        assert!(
            reports[2]
                .failures
                .iter()
                .any(|failure| failure.code == "E0803"),
            "{:?}",
            reports[2].failures
        );
        assert!(
            !reports[3].passed,
            "missing kv.get version must fail strict mode"
        );
        assert!(
            reports[3]
                .failures
                .iter()
                .any(|failure| failure.code == "E0803"),
            "{:?}",
            reports[3].failures
        );
    }
}
