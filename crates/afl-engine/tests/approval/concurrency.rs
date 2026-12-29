//! Concurrency, scheduling-limit, barrier-outbox, budget-serialization,
//! cancellation, and replay tests for bounded concurrent execution of
//! `for_each(..., parallel: N)` and `parallel(max_concurrency: N)`.

use super::*;
use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

const WORKER_OP: &str = LOCAL;

#[derive(Clone, Debug)]
struct Interval {
    job: String,
    start: Instant,
    end: Instant,
}

#[derive(Clone, Debug)]
enum JobBehavior {
    Normal { hold_ms: u64 },
    FailDispatch { hold_ms: u64, timeout: bool },
    FailDispatchAfterHostCancelled { timeout_ms: u64 },
    FailAuthorizeOnce,
    FailAuthorizeAfterHostCancelled { timeout_ms: u64 },
    CancelHostAfterBarrier { hold_ms: u64 },
    HoldUntilOtherFails { other_job: String, timeout_ms: u64 },
    HoldUntilOtherFinishes { other_job: String, timeout_ms: u64 },
}

struct BarrierTracker {
    barrier_target: usize,
    barrier_timeout: Duration,
    overlap_hold: Duration,
    slot_hold: Duration,
    in_flight: usize,
    peak_concurrency: usize,
    arrivals: Vec<String>,
    barrier_satisfied: bool,
    barrier_exhausted: bool,
    intervals: Vec<Interval>,
    dispatched: Vec<String>,
    dispatch_counts: BTreeMap<String, usize>,
    failed_jobs: BTreeSet<String>,
    finished_jobs: BTreeSet<String>,
    authorize_barrier_target: usize,
    authorize_arrivals: usize,
    fail_authorize_once_consumed: BTreeSet<String>,
}

impl BarrierTracker {
    fn new(barrier_target: usize) -> Self {
        Self {
            barrier_target,
            barrier_timeout: Duration::from_secs(5),
            overlap_hold: Duration::from_millis(25),
            slot_hold: Duration::from_millis(90),
            in_flight: 0,
            peak_concurrency: 0,
            arrivals: Vec::new(),
            barrier_satisfied: false,
            barrier_exhausted: false,
            intervals: Vec::new(),
            dispatched: Vec::new(),
            dispatch_counts: BTreeMap::new(),
            failed_jobs: BTreeSet::new(),
            finished_jobs: BTreeSet::new(),
            authorize_barrier_target: 0,
            authorize_arrivals: 0,
            fail_authorize_once_consumed: BTreeSet::new(),
        }
    }
}

struct ConcurrencyHost<'a> {
    trust: VerifiedTrust,
    pin: &'a ExecutionPolicy,
    cancellation: AtomicBool,
    behaviors: BTreeMap<String, JobBehavior>,
    subruns: BTreeMap<String, std::path::PathBuf>,
    state: Mutex<BarrierTracker>,
    cond: Condvar,
}

impl<'a> ConcurrencyHost<'a> {
    fn new(
        trust: VerifiedTrust,
        pin: &'a ExecutionPolicy,
        barrier_target: usize,
        behaviors: BTreeMap<String, JobBehavior>,
    ) -> Self {
        Self {
            trust,
            pin,
            cancellation: AtomicBool::new(false),
            behaviors,
            subruns: BTreeMap::new(),
            state: Mutex::new(BarrierTracker::new(barrier_target)),
            cond: Condvar::new(),
        }
    }

    fn with_subruns(mut self, subruns: BTreeMap<String, std::path::PathBuf>) -> Self {
        self.subruns = subruns;
        self
    }

    fn with_barrier_timeout(self, timeout: Duration) -> Self {
        self.state.lock().unwrap().barrier_timeout = timeout;
        self
    }

    fn with_authorize_barrier(self, target: usize) -> Self {
        self.state.lock().unwrap().authorize_barrier_target = target;
        self
    }

    fn peak_concurrency(&self) -> usize {
        self.state.lock().unwrap().peak_concurrency
    }

    fn intervals(&self) -> Vec<Interval> {
        self.state.lock().unwrap().intervals.clone()
    }

    fn dispatched(&self) -> Vec<String> {
        self.state.lock().unwrap().dispatched.clone()
    }

    fn dispatch_counts(&self) -> BTreeMap<String, usize> {
        self.state.lock().unwrap().dispatch_counts.clone()
    }

    fn barrier_satisfied(&self) -> bool {
        self.state.lock().unwrap().barrier_satisfied
    }

    fn wait_pair_barrier(&self, job: &str) -> Duration {
        let mut guard = self.state.lock().unwrap();
        if guard.barrier_target < 2 || guard.barrier_exhausted {
            return Duration::ZERO;
        }
        guard.arrivals.push(job.to_owned());
        if guard.arrivals.len() >= guard.barrier_target {
            guard.barrier_satisfied = true;
            guard.barrier_exhausted = true;
            self.cond.notify_all();
            // Second arrival exits earlier than first arrival so slot handoff
            // and reverse completion order are exercised deterministically.
            return guard.overlap_hold;
        }
        let deadline = Instant::now() + guard.barrier_timeout;
        while !guard.barrier_satisfied && !guard.barrier_exhausted {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                guard.barrier_exhausted = true;
                self.cond.notify_all();
                return Duration::ZERO;
            }
            let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
            guard = g;
        }
        if guard.barrier_satisfied {
            guard.slot_hold
        } else {
            Duration::ZERO
        }
    }
}

fn job_label(call: &Call<'_>) -> String {
    if let Some(num) = call.arguments.get("issue_number").and_then(Value::as_i64) {
        return format!("issue-{num}");
    }
    call.arguments
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| {
            call.arguments
                .get("context")
                .and_then(|c| c.get("include"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
        })
        .unwrap_or_else(|| call.frame.as_str())
        .to_owned()
}

impl Host for ConcurrencyHost<'_> {
    fn trust(&self) -> &VerifiedTrust {
        &self.trust
    }

    fn clock(&self) -> Result<ClockSample> {
        Ok(ClockSample {
            evidence: self.pin.origin.clone(),
            observed_utc_ms: NOW,
        })
    }

    fn revoked(&self) -> Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }

    fn cancellation(&self) -> &AtomicBool {
        &self.cancellation
    }

    fn subrun(&self, pin_digest: &str) -> Result<PinnedSubrun> {
        let dir = self
            .subruns
            .get(pin_digest)
            .ok_or(ReduceError::PinMismatch)?;
        Ok(PinnedSubrun {
            program: pinned(dir, None),
            policy: json!({}),
            env: json!({}),
        })
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        if let Some(provider) = call.provider {
            return Ok((self, &self.pin.providers[provider]));
        }
        let pin = self
            .pin
            .operations
            .get(call.operation)
            .ok_or_else(|| ReduceError::AdapterUnavailable(call.operation.into()))?;
        Ok((self, pin))
    }

    fn authorize(&self, _run: &RunContext, call: &Call<'_>) -> Result<()> {
        let job = job_label(call);
        if let Some(JobBehavior::FailAuthorizeAfterHostCancelled { timeout_ms }) =
            self.behaviors.get(&job).cloned()
        {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !self.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            return Err(ReduceError::Invalid(
                "injected pre-launch failure after cancel",
            ));
        }
        let mut guard = self.state.lock().unwrap();
        if let Some(JobBehavior::FailAuthorizeOnce) = self.behaviors.get(&job)
            && guard.fail_authorize_once_consumed.insert(job.clone())
        {
            return Err(ReduceError::Invalid("injected pre-launch failure"));
        }
        if guard.authorize_barrier_target >= 2
            && guard.authorize_arrivals < guard.authorize_barrier_target
        {
            guard.authorize_arrivals += 1;
            if guard.authorize_arrivals >= guard.authorize_barrier_target {
                self.cond.notify_all();
            } else {
                let target = guard.authorize_barrier_target;
                let deadline = Instant::now() + Duration::from_secs(5);
                while guard.authorize_arrivals < target {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
            }
        }
        Ok(())
    }
}

impl Adapter for ConcurrencyHost<'_> {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Value> {
        let job = job_label(call);
        let start = Instant::now();
        {
            let mut guard = self.state.lock().unwrap();
            guard.in_flight += 1;
            if guard.in_flight > guard.peak_concurrency {
                guard.peak_concurrency = guard.in_flight;
            }
            guard.dispatched.push(job.clone());
            *guard.dispatch_counts.entry(job.clone()).or_insert(0) += 1;
        }

        let barrier_hold = self.wait_pair_barrier(&job);
        let outcome = match self.behaviors.get(&job).cloned() {
            Some(JobBehavior::FailDispatch { hold_ms, timeout }) => {
                if hold_ms > 0 {
                    std::thread::sleep(Duration::from_millis(hold_ms));
                }
                if timeout {
                    Err(ReduceError::Connector(af_connector::Error::TimedOut))
                } else {
                    Err(ReduceError::Invalid("injected dispatch error"))
                }
            }
            Some(JobBehavior::FailDispatchAfterHostCancelled { timeout_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !self.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ReduceError::Invalid("injected dispatch error after cancel"))
            }
            Some(JobBehavior::CancelHostAfterBarrier { hold_ms }) => {
                self.cancellation.store(true, Ordering::Release);
                if hold_ms > 0 {
                    std::thread::sleep(Duration::from_millis(hold_ms));
                }
                Ok(())
            }
            Some(JobBehavior::HoldUntilOtherFails {
                other_job,
                timeout_ms,
            }) => {
                let mut guard = self.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !guard.failed_jobs.contains(&other_job) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
                drop(guard);
                // Small grace so the failing worker thread records its slot and sets abort.
                std::thread::sleep(Duration::from_millis(35));
                Ok(())
            }
            Some(JobBehavior::HoldUntilOtherFinishes {
                other_job,
                timeout_ms,
            }) => {
                let mut guard = self.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !guard.finished_jobs.contains(&other_job) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
                Ok(())
            }
            Some(JobBehavior::Normal { hold_ms }) => {
                let hold = if barrier_hold > Duration::ZERO {
                    barrier_hold
                } else {
                    Duration::from_millis(hold_ms)
                };
                if hold > Duration::ZERO {
                    std::thread::sleep(hold);
                }
                Ok(())
            }
            Some(JobBehavior::FailAuthorizeOnce)
            | Some(JobBehavior::FailAuthorizeAfterHostCancelled { .. })
            | None => {
                if barrier_hold > Duration::ZERO {
                    std::thread::sleep(barrier_hold);
                }
                Ok(())
            }
        };

        let end = Instant::now();
        {
            let mut guard = self.state.lock().unwrap();
            guard.in_flight -= 1;
            guard.intervals.push(Interval {
                job: job.clone(),
                start,
                end,
            });
            if outcome.is_err() {
                guard.failed_jobs.insert(job.clone());
            }
            guard.finished_jobs.insert(job.clone());
            self.cond.notify_all();
        }

        outcome?;
        if call.provider.is_some() {
            Ok(json!({ "blockers": 0, "summary": job }))
        } else if call.operation == ISSUE_READ {
            Ok(json!({
                "author": OWNER,
                "editors": [],
                "title": job,
                "requirements_ref": format!("artifact:{}@text/markdown:1", digest('a')),
            }))
        } else {
            Ok(json!({}))
        }
    }
}

fn setup_concurrency_run(
    dir: &Path,
    source: &str,
    inputs: &Value,
    policy: &Value,
    run_ceiling: Allowance,
    provider_ceiling: Allowance,
) -> (Program, Store, RunContext, ExecutionPolicy, VerifiedTrust) {
    let fixture = Fixture::new();
    let trust_doc = fixture.trust_document();
    let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW).unwrap();
    let program = pinned(dir, Some(source));
    let mut exec_pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "concurrency-boot".into(),
            boot_ms: 0,
            utc_lower_ms: NOW,
            utc_upper_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling,
        operations: BTreeMap::from([(
            WORKER_OP.into(),
            OperationPin {
                adapter_digest: digest('2'),
                authority_instance_id: "concurrency-notify".into(),
                kind: DispatchKind::Local,
                ceiling: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            },
        )]),
        providers: BTreeMap::from([(
            "local".into(),
            OperationPin {
                adapter_digest: digest('3'),
                authority_instance_id: "concurrency-provider".into(),
                kind: DispatchKind::Provider,
                ceiling: provider_ceiling,
            },
        )]),
    };
    if exec_pin.run_ceiling.tokens == 0 && provider_ceiling.tokens > 0 {
        exec_pin.run_ceiling.tokens = provider_ceiling.tokens * 10;
    }
    let mut ctx = run(&trust, false);
    ctx.workflow = program.ir().workflow_id.clone();
    let ctx = program
        .execution_context(ctx, inputs, policy, &exec_pin)
        .unwrap();
    let mut store = Store::create(dir.join("store.sqlite")).unwrap();
    start(
        &mut store,
        &fixture,
        &ctx,
        &Admission {
            trust: &trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    (program, store, ctx, exec_pin, trust)
}

fn assert_sqlite_integrity_ok(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let status: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "ok");
}

#[test]
fn for_each_parallel_2_overlaps_first_pair_bounds_third_and_preserves_index_order() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs {
    items: List<Text>
  }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"items": ["job-1", "job-2", "job-3"]});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, BTreeMap::new());
    let outcome = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap();

    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2", "job-3"]}))
    );
    assert!(host.barrier_satisfied(), "first pair must meet at barrier");
    assert_eq!(host.peak_concurrency(), 2);

    let mut intervals = host.intervals();
    assert_eq!(intervals.len(), 3);
    intervals.sort_by_key(|iv| iv.start);
    let first = &intervals[0];
    let second = &intervals[1];
    let third = &intervals[2];
    assert!(
        first.start.max(second.start) < first.end.min(second.end),
        "first pair must strictly overlap"
    );
    assert!(
        third.start >= first.end.min(second.end),
        "third item must not start before one of the first two slots completes"
    );
    // Verify second arrival finished strictly before first arrival yet output order stayed index-ordered.
    let job1 = intervals.iter().find(|iv| iv.job == "job-1").unwrap();
    let job2 = intervals.iter().find(|iv| iv.job == "job-2").unwrap();
    assert_ne!(
        job1.end, job2.end,
        "asymmetric holds verify index-ordered join"
    );
}

#[test]
fn for_each_parallel_2_handles_next_exit_without_yield_under_concurrency() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs {
    items: List<Text>
  }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
  }
  outputs { ordered: results }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"items": ["job-1", "job-2", "job-3"]});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors = BTreeMap::from([(
        "job-1".into(),
        JobBehavior::HoldUntilOtherFinishes {
            other_job: "job-3".into(),
            timeout_ms: 2_000,
        },
    )]);
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
    let outcome = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap();

    assert_eq!(outcome, RunOutcome::Succeeded(json!({"ordered": []})));
    assert_eq!(host.peak_concurrency(), 2);
    assert_eq!(host.dispatched().len(), 3);
}

#[test]
fn parallel_max_concurrency_2_overlaps_first_pair_bounds_third_and_supports_optional_arm() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c1 { include: ["job-1"], max_tokens: 4, on_overflow: fail }
  context c2 { include: ["job-2"], max_tokens: 4, on_overflow: fail }
  context c3 { include: ["job-3"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a1: agent.run(agent: worker, context: c1)
    a2: optional(grace: 2s) agent.run(agent: worker, context: c2)
    a3: agent.run(agent: worker, context: c3)
  }
  step opt = match fan.a2 {
    some(v) => { emit v.summary },
    none => { emit "none" }
  }
  outputs {
    ordered: [fan.a1.summary, opt, fan.a3.summary]
  }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, BTreeMap::new());
    let outcome = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap();

    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2", "job-3"]}))
    );
    assert!(host.barrier_satisfied());
    assert_eq!(host.peak_concurrency(), 2);

    let mut intervals = host.intervals();
    assert_eq!(intervals.len(), 3);
    intervals.sort_by_key(|iv| iv.start);
    assert!(intervals[0].start.max(intervals[1].start) < intervals[0].end.min(intervals[1].end));
    assert!(intervals[2].start >= intervals[0].end.min(intervals[1].end));
}

#[test]
fn limit_1_for_each_and_parallel_execute_strictly_sequentially_with_zero_overlap() {
    const FOR_EACH_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { items: List<Text> }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 1) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    const PARALLEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c1 { include: ["job-1"], max_tokens: 4, on_overflow: fail }
  context c2 { include: ["job-2"], max_tokens: 4, on_overflow: fail }
  context c3 { include: ["job-3"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 1, fail_fast: false) {
    a1: agent.run(agent: worker, context: c1)
    a2: agent.run(agent: worker, context: c2)
    a3: agent.run(agent: worker, context: c3)
  }
  outputs { ordered: [fan.a1.summary, fan.a2.summary, fan.a3.summary] }
}
"#;

    for (label, source, inputs) in [
        (
            "for_each_limit_1",
            FOR_EACH_SOURCE,
            json!({"items": ["job-1", "job-2", "job-3"]}),
        ),
        ("parallel_limit_1", PARALLEL_SOURCE, json!({})),
    ] {
        let dir = tempdir().unwrap();
        let policy = json!({});
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
            &inputs,
            &policy,
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let behaviors = BTreeMap::from([
            ("job-1".into(), JobBehavior::Normal { hold_ms: 20 }),
            ("job-2".into(), JobBehavior::Normal { hold_ms: 20 }),
            ("job-3".into(), JobBehavior::Normal { hold_ms: 20 }),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 0, behaviors);
        let outcome = program
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
            .unwrap();
        assert_eq!(
            outcome,
            RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2", "job-3"]})),
            "{label}"
        );
        assert_eq!(host.peak_concurrency(), 1, "{label}");
        let intervals = host.intervals();
        assert_eq!(intervals.len(), 3, "{label}");
        for i in 0..intervals.len() {
            for j in (i + 1)..intervals.len() {
                assert!(
                    intervals[i].start.max(intervals[j].start)
                        >= intervals[i].end.min(intervals[j].end),
                    "{label}: unexpected overlap between {} and {}",
                    intervals[i].job,
                    intervals[j].job
                );
            }
        }
    }
}

#[test]
fn for_each_parallel_2_error_and_timeout_prevent_queued_job_dispatch_and_keep_store_valid() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { items: List<Text> }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    for is_timeout in [false, true] {
        let dir = tempdir().unwrap();
        let inputs = json!({"items": ["job-1", "job-2", "job-3"]});
        let policy = json!({});
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            SOURCE,
            &inputs,
            &policy,
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let behaviors = BTreeMap::from([
            (
                "job-1".into(),
                JobBehavior::HoldUntilOtherFails {
                    other_job: "job-2".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "job-2".into(),
                JobBehavior::FailDispatch {
                    hold_ms: 10,
                    timeout: is_timeout,
                },
            ),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
            .unwrap_err();
        assert!(
            matches!(err, ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:results@1/r"),
            "timeout={is_timeout}: unexpected error {err:?}"
        );
        let dispatched = host.dispatched();
        assert_eq!(dispatched.len(), 2, "job-3 must not start: {dispatched:?}");
        assert!(!dispatched.contains(&"job-3".to_owned()));
        let effects = store.list_run_effects(&ctx.run_id).unwrap();
        assert_eq!(effects.len(), 2);
        assert!(
            effects
                .iter()
                .any(|e| e.request.frame.as_str() == "fk1:results@0/r"
                    && matches!(e.state, EffectState::Completed(_)))
        );
        assert!(
            effects
                .iter()
                .any(|e| e.request.frame.as_str() == "fk1:results@1/r"
                    && matches!(e.state, EffectState::Ambiguous))
        );
        drop(store);
        assert_sqlite_integrity_ok(&dir.path().join("store.sqlite"));
    }
}

#[test]
fn parallel_fail_fast_true_vs_false_and_lowest_index_error_precedence() {
    let make_source = |fail_fast: bool| {
        format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }}
  agent worker {{
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context c1 {{ include: ["arm-a"], max_tokens: 4, on_overflow: fail }}
  context c2 {{ include: ["arm-b"], max_tokens: 4, on_overflow: fail }}
  context c3 {{ include: ["arm-c"], max_tokens: 4, on_overflow: fail }}
  step fan = parallel(max_concurrency: 2, fail_fast: {fail_fast}) {{
    a: agent.run(agent: worker, context: c1)
    b: agent.run(agent: worker, context: c2)
    c: agent.run(agent: worker, context: c3)
  }}
  outputs {{ ordered: [fan.a.summary, fan.b.summary, fan.c.summary] }}
}}
"#
        )
    };

    // 1. fail_fast: true stops arm-c from starting after arm-b fails.
    {
        let dir = tempdir().unwrap();
        let source = make_source(true);
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let behaviors = BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::HoldUntilOtherFails {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::FailDispatch {
                    hold_ms: 10,
                    timeout: false,
                },
            ),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:fan/b"
        ));
        let dispatched = host.dispatched();
        assert_eq!(dispatched.len(), 2);
        assert!(!dispatched.contains(&"arm-c".to_owned()));
    }

    // 2. fail_fast: false still executes and settles arm-c after arm-b fails.
    {
        let dir = tempdir().unwrap();
        let source = make_source(false);
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let behaviors = BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::HoldUntilOtherFails {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::FailDispatch {
                    hold_ms: 10,
                    timeout: false,
                },
            ),
            ("arm-c".into(), JobBehavior::Normal { hold_ms: 10 }),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:fan/b"
        ));
        let dispatched = host.dispatched();
        assert_eq!(dispatched.len(), 3, "fail_fast=false must settle arm-c");
        assert!(dispatched.contains(&"arm-c".to_owned()));
    }

    // 3. Deterministic lowest-index error precedence when arm-b fails BEFORE arm-a.
    {
        let dir = tempdir().unwrap();
        let source = make_source(true);
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let behaviors = BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::FailDispatch {
                    hold_ms: 80,
                    timeout: false,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::FailDispatch {
                    hold_ms: 5,
                    timeout: false,
                },
            ),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(
            matches!(err, ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:fan/a"),
            "lowest arm index (fan/a) must win tie over earlier-finishing fan/b: {err:?}"
        );
        assert!(!host.dispatched().contains(&"arm-c".to_owned()));
    }
}

#[test]
fn external_cancellation_during_concurrent_dispatch_aborts_cleanly_with_deadline() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { items: List<Text> }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"items": ["job-1", "job-2", "job-3"]});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors = BTreeMap::from([
        (
            "job-1".into(),
            JobBehavior::CancelHostAfterBarrier { hold_ms: 40 },
        ),
        ("job-2".into(), JobBehavior::Normal { hold_ms: 20 }),
    ]);
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
    let err = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap_err();
    assert!(
        matches!(err, ReduceError::Deadline),
        "external cancellation must return Error::Deadline, got: {err:?}"
    );
    let dispatched = host.dispatched();
    assert_eq!(dispatched.len(), 2);
    assert!(!dispatched.contains(&"job-3".to_owned()));
    drop(store);
    assert_sqlite_integrity_ok(&dir.path().join("store.sqlite"));
}

#[test]
fn concurrent_budget_ceiling_serializes_reservations_so_lanes_cannot_over_reserve() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c1 { include: ["lane-1"], max_tokens: 4, on_overflow: fail }
  context c2 { include: ["lane-2"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: agent.run(agent: worker, context: c1)
    b: agent.run(agent: worker, context: c2)
  }
  outputs { ordered: [fan.a.summary, fan.b.summary] }
}
"#;
    let dir = tempdir().unwrap();
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 100,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 60,
            tokens: 60,
        },
    );
    // Synchronize both lanes in `authorize` right before `reserve_operation` to force contention.
    let host = ConcurrencyHost::new(trust, &exec_pin, 0, BTreeMap::new()).with_authorize_barrier(2);
    let err = program
        .execute(
            &mut store,
            &ctx.run_id,
            &json!({}),
            &json!({}),
            &exec_pin,
            &host,
        )
        .unwrap_err();
    assert!(
        matches!(err, ReduceError::Store(StoreError::Budget)),
        "second concurrent reservation must fail closed on run_ceiling: {err:?}"
    );
    assert_eq!(
        host.dispatched().len(),
        1,
        "at most one lane may reserve and dispatch under 60+60 > 100 ceiling"
    );
    let effects = store.list_run_effects(&ctx.run_id).unwrap();
    assert_eq!(effects.len(), 1);
    let total_cost: u64 = effects.iter().map(|e| e.cost_microusd).sum();
    assert!(total_cost <= 100);
    drop(store);
    let conn = rusqlite::Connection::open(dir.path().join("store.sqlite")).unwrap();
    let total_tokens: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(tokens), 0) FROM operation_attempts WHERE run_id = ?1",
            [&ctx.run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(total_tokens <= 100);
}

#[test]
fn concurrent_memory_barrier_outbox_commits_deterministically_independent_of_completion_order() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { items: List<Text> }
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step collected = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    let k = frame_key()
    step r = agent.run(agent: worker, context: ctx)
    step w_kv = call kv.put(key: k, value: r.summary, timeout: 1m)
    step w_log = call log.append_entry(idempotency_key: frame_key(), entry: r.summary, timeout: 1m)
    yield k
  }
  step hist = call log.recent(limit: 10, timeout: 1m)
  step g0 = call kv.get(key: collected[0], timeout: 1m)
  step g1 = call kv.get(key: collected[1], timeout: 1m)
  step g2 = call kv.get(key: collected[2], timeout: 1m)
  outputs {
    entries: hist.entries
    kv_values: [g0.value, g1.value, g2.value]
  }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"items": ["item-0", "item-1", "item-2"]});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    // Force item-0 to finish STRICTLY AFTER item-1 and item-2!
    let behaviors = BTreeMap::from([(
        "item-0".into(),
        JobBehavior::HoldUntilOtherFinishes {
            other_job: "item-2".into(),
            timeout_ms: 3_000,
        },
    )]);
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
    let outcome = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap();

    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({
            "entries": ["item-0", "item-1", "item-2"],
            "kv_values": [{"some": "item-0"}, {"some": "item-1"}, {"some": "item-2"}],
        }))
    );
    assert_eq!(host.peak_concurrency(), 2);
    let intervals = host.intervals();
    let iv0 = intervals.iter().find(|iv| iv.job == "item-0").unwrap();
    let iv1 = intervals.iter().find(|iv| iv.job == "item-1").unwrap();
    assert!(
        iv1.end < iv0.end,
        "item-1 finished before item-0 yet EventLog order stayed canonical"
    );
}

#[test]
fn replay_after_partial_concurrent_for_each_and_parallel_skips_completed_lanes() {
    const FOR_EACH_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { items: List<Text> }
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each item in in.items with (max_items: 3, parallel: 2) {
    context ctx { include: [item], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    const PARALLEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2m, max_wall: 2m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c1 { include: ["job-1"], max_tokens: 4, on_overflow: fail }
  context c2 { include: ["job-2"], max_tokens: 4, on_overflow: fail }
  context c3 { include: ["job-3"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a1: agent.run(agent: worker, context: c1)
    a2: agent.run(agent: worker, context: c2)
    a3: agent.run(agent: worker, context: c3)
  }
  outputs { ordered: [fan.a1.summary, fan.a2.summary, fan.a3.summary] }
}
"#;

    for (label, source, inputs) in [
        (
            "for_each_replay",
            FOR_EACH_SOURCE,
            json!({"items": ["job-1", "job-2", "job-3"]}),
        ),
        ("parallel_replay", PARALLEL_SOURCE, json!({})),
    ] {
        let dir = tempdir().unwrap();
        let policy = json!({});
        let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
            &inputs,
            &policy,
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        // Run 1: job-1 completes and checkpoints; job-2 fails pre-launch (so job-3 never starts).
        let behaviors = BTreeMap::from([
            ("job-1".into(), JobBehavior::Normal { hold_ms: 40 }),
            ("job-2".into(), JobBehavior::FailAuthorizeOnce),
        ]);
        let host = ConcurrencyHost::new(trust, &exec_pin, 0, behaviors);
        let first = program
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
            .unwrap_err();
        assert!(
            matches!(first, ReduceError::Invalid("injected pre-launch failure")),
            "{label}: unexpected first error {first:?}"
        );
        assert_eq!(host.dispatch_counts().get("job-1").copied(), Some(1));
        assert_eq!(host.dispatch_counts().get("job-2").copied(), None);
        assert_eq!(host.dispatch_counts().get("job-3").copied(), None);

        // Run 2 (reopened Store): job-1 must replay from checkpoint with ZERO duplicate dispatch,
        // while job-2 and job-3 execute once each.
        drop(store);
        let mut reopened = Store::open(dir.path().join("store.sqlite")).unwrap();
        let second = program
            .execute(
                &mut reopened,
                &ctx.run_id,
                &inputs,
                &policy,
                &exec_pin,
                &host,
            )
            .unwrap();
        assert_eq!(
            second,
            RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2", "job-3"]})),
            "{label}"
        );
        let counts = host.dispatch_counts();
        assert_eq!(
            counts.get("job-1").copied(),
            Some(1),
            "{label}: completed lane must NOT be re-dispatched"
        );
        assert_eq!(counts.get("job-2").copied(), Some(1), "{label}");
        assert_eq!(counts.get("job-3").copied(), Some(1), "{label}");
    }
}

#[test]
fn nested_concurrent_parallel_inside_for_each_completes_without_deadlock() {
    const SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { groups: List<Text> }
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each g in in.groups with (max_items: 3, parallel: 2) {
    context cl { include: [g + ":L"], max_tokens: 4, on_overflow: fail }
    context cr { include: [g + ":R"], max_tokens: 4, on_overflow: fail }
    step pair = parallel(max_concurrency: 2, fail_fast: true) {
      left: agent.run(agent: worker, context: cl)
      right: agent.run(agent: worker, context: cr)
    }
    yield pair.left.summary + "+" + pair.right.summary
  }
  outputs { ordered: results }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"groups": ["g1", "g2", "g3"]});
    let policy = json!({});
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &inputs,
        &policy,
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 200,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors = BTreeMap::from([
        ("g1:L".into(), JobBehavior::Normal { hold_ms: 40 }),
        ("g1:R".into(), JobBehavior::Normal { hold_ms: 20 }),
        ("g2:L".into(), JobBehavior::Normal { hold_ms: 30 }),
        ("g2:R".into(), JobBehavior::Normal { hold_ms: 15 }),
        ("g3:L".into(), JobBehavior::Normal { hold_ms: 10 }),
        ("g3:R".into(), JobBehavior::Normal { hold_ms: 10 }),
    ]);
    let host = ConcurrencyHost::new(trust, &exec_pin, 3, behaviors);
    let outcome = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap();

    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({"ordered": ["g1:L+g1:R", "g2:L+g2:R", "g3:L+g3:R"]}))
    );
    assert!(
        host.barrier_satisfied(),
        "nested concurrent lanes must run simultaneously without deadlocking"
    );
    assert!(
        host.peak_concurrency() >= 3 && host.peak_concurrency() <= 4,
        "2 outer x 2 inner lanes bounded to <=4 concurrent dispatches, got {}",
        host.peak_concurrency()
    );
    assert_eq!(host.dispatched().len(), 6);
}

#[test]
fn concurrent_parallel_memory_barrier_orders_entries_by_arm_frame_not_completion_order() {
    const SOURCE: &str = r#"afl 1
subflow run_and_log(tag: Text) -> Text {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: [tag], max_tokens: 4, on_overflow: fail }
  step r = agent.run(agent: worker, context: ctx)
  step w = call log.append_entry(idempotency_key: frame_key(), entry: r.summary, timeout: 1m)
  emit r.summary
}

workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: call run_and_log(tag: "arm-a")
    b: call run_and_log(tag: "arm-b")
  }
  step hist = call log.recent(limit: 10, timeout: 1m)
  outputs {
    pair: [fan.a, fan.b]
    entries: hist.entries
  }
}
"#;
    let dir = tempdir().unwrap();
    let (program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
        dir.path(),
        SOURCE,
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    // Force arm-a to finish STRICTLY AFTER arm-b completes.
    let behaviors = BTreeMap::from([(
        "arm-a".into(),
        JobBehavior::HoldUntilOtherFinishes {
            other_job: "arm-b".into(),
            timeout_ms: 3_000,
        },
    )]);
    let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
    let outcome = program
        .execute(
            &mut store,
            &ctx.run_id,
            &json!({}),
            &json!({}),
            &exec_pin,
            &host,
        )
        .unwrap();

    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({
            "pair": ["arm-a", "arm-b"],
            "entries": ["arm-a", "arm-b"],
        }))
    );
    assert_eq!(host.peak_concurrency(), 2);
    let intervals = host.intervals();
    let iv_a = intervals.iter().find(|iv| iv.job == "arm-a").unwrap();
    let iv_b = intervals.iter().find(|iv| iv.job == "arm-b").unwrap();
    assert!(iv_b.end < iv_a.end);
}

#[test]
fn subrun_inside_parallel_for_each_and_mixed_arms_succeeds_and_child_non_subrun_parallel_stays_concurrent()
 {
    use afl_engine::reducer::execution::builtin_subrun;
    use afl_engine::subrun::SUBRUN_OP_ID;

    let dir = tempdir().unwrap();
    let leaf_a_dir = dir.path().join("leaf_a");
    fs::create_dir(&leaf_a_dir).unwrap();
    let _leaf_a_program = pinned(
        &leaf_a_dir,
        Some(&format!(
            r#"afl 1
import "@af/github@2" as gh
workflow subrun_leaf {{
  limits {{ max_active_wall: 10s, max_wall: 20s }}
  step issue = call gh.fetch_issue@2(repo: "{REPO}", issue_number: 11, timeout: 5s)
  outputs {{ title: issue.title }}
}}
"#
        )),
    );

    let leaf_b_dir = dir.path().join("leaf_b");
    fs::create_dir(&leaf_b_dir).unwrap();
    let _leaf_b_program = pinned(
        &leaf_b_dir,
        Some(&format!(
            r#"afl 1
import "@af/github@2" as gh
workflow subrun_leaf {{
  limits {{ max_active_wall: 10s, max_wall: 20s }}
  step issue = call gh.fetch_issue@2(repo: "{REPO}", issue_number: 12, timeout: 5s)
  outputs {{ title: issue.title }}
}}
"#
        )),
    );

    let child_par_dir = dir.path().join("child_par");
    fs::create_dir(&child_par_dir).unwrap();
    let _child_par_program = pinned(
        &child_par_dir,
        Some(&format!(
            r#"afl 1
import "@af/github@2" as gh
workflow subrun_leaf {{
  limits {{ max_active_wall: 10s, max_wall: 20s }}
  step fan = parallel(max_concurrency: 2, fail_fast: true) {{
    a: call gh.fetch_issue@2(repo: "{REPO}", issue_number: 101, timeout: 5s)
    b: call gh.fetch_issue@2(repo: "{REPO}", issue_number: 102, timeout: 5s)
  }}
  outputs {{
    first: fan.a.title
    second: fan.b.title
  }}
}}
"#
        )),
    );

    let leaf_pure_dir = dir.path().join("leaf_pure");
    fs::create_dir(&leaf_pure_dir).unwrap();
    let _leaf_pure_program = pinned(
        &leaf_pure_dir,
        Some(
            r#"afl 1
workflow subrun_leaf {
  limits { max_active_wall: 10s, max_wall: 20s }
  outputs { ok: true }
}
"#,
        ),
    );

    let leaf_pin_a = digest('b');
    let leaf_pin_b = digest('d');
    let leaf_pin_pure = digest('e');
    let child_par_pin = digest('c');

    let run_subrun_parent = |subdir: &str,
                             source: &str,
                             inputs: &Value,
                             policy: &Value,
                             barrier_target: usize|
     -> (RunOutcome, usize, Vec<String>, Store) {
        let pdir = dir.path().join(subdir);
        fs::create_dir(&pdir).unwrap();
        let fixture = Fixture::new();
        let trust =
            VerifiedTrust::verify(&fixture.trust_document(), &fixture.anchor(), NOW).unwrap();
        let program = pinned(&pdir, Some(source));
        let mut exec_pin = pin(ISSUE_READ, 0);
        exec_pin.operations.get_mut(ISSUE_READ).unwrap().ceiling = Allowance {
            cost_microusd: 0,
            tokens: 0,
        };
        exec_pin
            .operations
            .insert(SUBRUN_OP_ID.into(), builtin_subrun(SUBRUN_OP_ID).unwrap());
        let mut ctx = run(&trust, false);
        ctx.workflow = "subrun_parent".into();
        let ctx = program
            .execution_context(ctx, inputs, policy, &exec_pin)
            .unwrap();
        let mut store = Store::create(pdir.join("store.sqlite")).unwrap();
        start(
            &mut store,
            &fixture,
            &ctx,
            &Admission {
                trust: &trust,
                revoked: &BTreeSet::new(),
                now_ms: NOW,
            },
        );
        let host = ConcurrencyHost::new(trust, &exec_pin, barrier_target, BTreeMap::new())
            .with_barrier_timeout(Duration::from_millis(
                if subdir == "child_non_subrun_parallel_concurrent" {
                    5_000
                } else {
                    80
                },
            ))
            .with_subruns(BTreeMap::from([
                (leaf_pin_a.clone(), leaf_a_dir.clone()),
                (leaf_pin_b.clone(), leaf_b_dir.clone()),
                (leaf_pin_pure.clone(), leaf_pure_dir.clone()),
                (child_par_pin.clone(), child_par_dir.clone()),
            ]));
        let outcome = program
            .execute(&mut store, &ctx.run_id, inputs, policy, &exec_pin, &host)
            .unwrap();
        let integrity: String = rusqlite::Connection::open(pdir.join("store.sqlite"))
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        (outcome, host.peak_concurrency(), host.dispatched(), store)
    };

    // 1. parallel(max_concurrency: 2, fail_fast: false) with two spawn_subrun arms.
    let par_subruns_src = format!(
        r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 1m, max_wall: 2m, max_subrun_depth: 1 }}
  step fan = parallel(max_concurrency: 2, fail_fast: false) {{
    a: call control.spawn_subrun@1(
      target: "subrun_leaf", pin_digest: "{leaf_pin_a}", authority_ops: ["{ISSUE_READ}"],
      child_max_active_wall: 10s, child_max_wall: 20s,
      child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
    )
    b: call control.spawn_subrun@1(
      target: "subrun_leaf", pin_digest: "{leaf_pin_b}", authority_ops: ["{ISSUE_READ}"],
      child_max_active_wall: 10s, child_max_wall: 20s,
      child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
    )
  }}
  outputs {{
    a_status: fan.a.status
    b_status: fan.b.status
  }}
}}
"#
    );
    let (outcome, peak, dispatched, _store) = run_subrun_parent(
        "par_two_subruns",
        &par_subruns_src,
        &json!({}),
        &json!({}),
        2,
    );
    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({
            "a_status": "succeeded",
            "b_status": "succeeded",
        }))
    );
    assert_eq!(peak, 1);
    assert_eq!(dispatched, vec!["issue-11", "issue-12"]);

    // 2. for_each(..., parallel: 2) spawning 3 child subruns.
    let foreach_subruns_src = format!(
        r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 1m, max_wall: 2m, max_subrun_depth: 1 }}
  let items = ["a", "b", "c"]
  step statuses = for_each item in items with (max_items: 3, parallel: 2) {{
    let _tag = item
    step child = call control.spawn_subrun@1(
      target: "subrun_leaf", pin_digest: "{leaf_pin_pure}",
      child_max_active_wall: 10s, child_max_wall: 20s,
      child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
    )
    yield child.status
  }}
  outputs {{ statuses: statuses }}
}}
"#
    );
    let (outcome, peak, _dispatched, _store) = run_subrun_parent(
        "foreach_subruns",
        &foreach_subruns_src,
        &json!({}),
        &json!({}),
        2,
    );
    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({
            "statuses": ["succeeded", "succeeded", "succeeded"],
        }))
    );
    assert_eq!(peak, 0);
    let conn = rusqlite::Connection::open(dir.path().join("foreach_subruns/store.sqlite")).unwrap();
    let run_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(run_count, 4, "expected 1 parent + 3 child subrun rows");
    let subrun_effects: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM effects WHERE frame_key LIKE '%/child' AND state = 'completed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(subrun_effects, 3);

    // 3. parallel(max_concurrency: 2) mixing a spawn_subrun arm with a normal call arm.
    let mixed_src = format!(
        r#"afl 1
import "@std/control@1" as control
import "@af/github@2" as gh
workflow subrun_parent {{
  limits {{ max_active_wall: 1m, max_wall: 2m, max_subrun_depth: 1 }}
  step fan = parallel(max_concurrency: 2, fail_fast: false) {{
    sub: call control.spawn_subrun@1(
      target: "subrun_leaf", pin_digest: "{leaf_pin_a}", authority_ops: ["{ISSUE_READ}"],
      child_max_active_wall: 10s, child_max_wall: 20s,
      child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
    )
    direct: call gh.fetch_issue@2(repo: "{REPO}", issue_number: 32, timeout: 5s)
  }}
  outputs {{
    sub_status: fan.sub.status
    direct_title: fan.direct.title
  }}
}}
"#
    );
    let (outcome, peak, dispatched, _store) = run_subrun_parent(
        "mixed_subrun_and_call",
        &mixed_src,
        &json!({}),
        &json!({}),
        2,
    );
    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({
            "sub_status": "succeeded",
            "direct_title": "issue-32",
        }))
    );
    assert_eq!(peak, 1);
    assert_eq!(dispatched, vec!["issue-11", "issue-32"]);

    // 4. Non-subrun parallel(max_concurrency: 2) inside a child subrun STILL runs concurrently!
    let child_concurrent_parent_src = format!(
        r#"afl 1
import "@std/control@1" as control
workflow subrun_parent {{
  limits {{ max_active_wall: 1m, max_wall: 2m, max_subrun_depth: 1 }}
  step child = call control.spawn_subrun@1(
    target: "subrun_leaf", pin_digest: "{child_par_pin}", authority_ops: ["{ISSUE_READ}"],
    child_max_active_wall: 10s, child_max_wall: 20s,
    child_admission_wait: 1s, parent_slot_reacquire_wait: 1s
  )
  outputs {{ status: child.status }}
}}
"#
    );
    let (outcome, peak, dispatched, _store) = run_subrun_parent(
        "child_non_subrun_parallel_concurrent",
        &child_concurrent_parent_src,
        &json!({}),
        &json!({}),
        2,
    );
    assert_eq!(
        outcome,
        RunOutcome::Succeeded(json!({ "status": "succeeded" }))
    );
    assert_eq!(
        peak, 2,
        "non-subrun parallel(max_concurrency: 2) inside child subrun must remain concurrent"
    );
    assert_eq!(dispatched.len(), 2);
}

#[test]
fn cross_lane_concurrent_kv_and_event_log_read_vs_deferred_write_fails_closed_both_orders() {
    use afl_engine::storage::MemoryScopeKey;

    // Helper: compile a valid parallel workflow that has an agent call + memory read in one arm
    // and an agent call + memory write in another arm targeting *separate* memories, then mutate
    // the IR so both arms target the SAME memory (unverified IR negative control!).
    let run_kv_case = |subdir: &str,
                       max_concurrency: u64,
                       write_first_arm: bool,
                       hold_writer_after_reader: bool| {
        let (arm_a_body, arm_b_body) = if write_first_arm {
            (
                r#"step work = agent.run(agent: worker, context: ctx_w)
        let k = frame_key()
        step w = call kv_write.put(key: k, value: "v1", timeout: 1m)
        emit "wrote""#,
                r#"step work = agent.run(agent: worker, context: ctx_r)
        let k = frame_key()
        step r = call kv_read.get(key: k, timeout: 1m)
        emit "read""#,
            )
        } else {
            (
                r#"step work = agent.run(agent: worker, context: ctx_r)
        let k = frame_key()
        step r = call kv_read.get(key: k, timeout: 1m)
        emit "read""#,
                r#"step work = agent.run(agent: worker, context: ctx_w)
        let k = frame_key()
        step w = call kv_write.put(key: k, value: "v1", timeout: 1m)
        emit "wrote""#,
            )
        };
        let source = format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }}
  memory kv_write : KeyValue<Identifier, Text> {{
    scope: run
    min_trust: Untrusted
  }}
  memory kv_read : KeyValue<Identifier, Text> {{
    scope: run
    min_trust: Untrusted
  }}
  agent worker {{
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_w {{ include: ["writer"], max_tokens: 4, on_overflow: fail }}
  context ctx_r {{ include: ["reader"], max_tokens: 4, on_overflow: fail }}
  step fan = parallel(max_concurrency: {max_concurrency}, fail_fast: true) {{
    a: branch true {{
      true => {{
        {arm_a_body}
      }}
      else => {{ emit "skip" }}
    }}
    b: branch true {{
      true => {{
        {arm_b_body}
      }}
      else => {{ emit "skip" }}
    }}
  }}
  outputs {{ a: fan.a, b: fan.b }}
}}
"#
        );
        let dir = tempdir().unwrap();
        let (mut program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        // Mutate compiled IR so kv.get targets `kv_write` (cross-lane write + read conflict).
        let get_op = program
            .ir_mut()
            .opcodes
            .iter_mut()
            .find(|op| op.operands["operation"] == "@std/memory@1.kv.get@1")
            .expect("kv.get op");
        get_op.operands["memory"] = json!("kv_write");

        let mut behaviors = BTreeMap::new();
        if max_concurrency > 1 {
            if hold_writer_after_reader {
                behaviors.insert(
                    "writer".into(),
                    JobBehavior::HoldUntilOtherFinishes {
                        other_job: "reader".into(),
                        timeout_ms: 3_000,
                    },
                );
            } else {
                behaviors.insert(
                    "reader".into(),
                    JobBehavior::HoldUntilOtherFinishes {
                        other_job: "writer".into(),
                        timeout_ms: 3_000,
                    },
                );
            }
        }
        let host = ConcurrencyHost::new(
            trust,
            &exec_pin,
            if max_concurrency > 1 { 2 } else { 0 },
            behaviors,
        );
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(
            matches!(err, ReduceError::Invalid(msg) if msg.contains("uncommitted deferred writes")),
            "{subdir}: expected fail-closed barrier read error, got: {err:?}"
        );
        if max_concurrency > 1 {
            assert_eq!(
                host.peak_concurrency(),
                2,
                "{subdir}: expected concurrent overlap"
            );
        }
        let scope = MemoryScopeKey::for_run(&ctx.run_id).unwrap();
        assert!(
            store
                .memory_kv_entries(&scope, "kv_write")
                .unwrap()
                .is_empty(),
            "{subdir}: deferred write must not commit on conflict"
        );
    };

    // KeyValue: all arm orders, concurrency limits, and schedule orderings!
    run_kv_case("kv_limit1_write_then_read", 1, true, false);
    run_kv_case("kv_limit1_read_then_write", 1, false, false);
    run_kv_case(
        "kv_limit2_write_arm_first_writer_finishes_first",
        2,
        true,
        false,
    );
    run_kv_case(
        "kv_limit2_write_arm_first_reader_finishes_first",
        2,
        true,
        true,
    );
    run_kv_case(
        "kv_limit2_read_arm_first_writer_finishes_first",
        2,
        false,
        false,
    );
    run_kv_case(
        "kv_limit2_read_arm_first_reader_finishes_first",
        2,
        false,
        true,
    );

    // EventLog: both arm orders and both finish schedules at max_concurrency: 2!
    let run_log_case = |subdir: &str, write_first_arm: bool, hold_writer_after_reader: bool| {
        let (arm_a_body, arm_b_body) = if write_first_arm {
            (
                r#"step work = agent.run(agent: worker, context: ctx_w)
        step w = call log_write.append_entry(idempotency_key: frame_key(), entry: "e1", timeout: 1m)
        emit "wrote""#,
                r#"step work = agent.run(agent: worker, context: ctx_r)
        step r = call log_read.recent(limit: 5, timeout: 1m)
        emit r.summary"#,
            )
        } else {
            (
                r#"step work = agent.run(agent: worker, context: ctx_r)
        step r = call log_read.recent(limit: 5, timeout: 1m)
        emit r.summary"#,
                r#"step work = agent.run(agent: worker, context: ctx_w)
        step w = call log_write.append_entry(idempotency_key: frame_key(), entry: "e1", timeout: 1m)
        emit "wrote""#,
            )
        };
        let source = format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }}
  memory log_write : EventLog<Text> {{
    scope: run
    min_trust: Untrusted
  }}
  memory log_read : EventLog<Text> {{
    scope: run
    min_trust: Untrusted
  }}
  agent worker {{
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_w {{ include: ["writer"], max_tokens: 4, on_overflow: fail }}
  context ctx_r {{ include: ["reader"], max_tokens: 4, on_overflow: fail }}
  step fan = parallel(max_concurrency: 2, fail_fast: true) {{
    a: branch true {{
      true => {{
        {arm_a_body}
      }}
      else => {{ emit "skip" }}
    }}
    b: branch true {{
      true => {{
        {arm_b_body}
      }}
      else => {{ emit "skip" }}
    }}
  }}
  outputs {{ a: fan.a, b: fan.b }}
}}
"#
        );
        let dir = tempdir().unwrap();
        let (mut program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        let recent_op = program
            .ir_mut()
            .opcodes
            .iter_mut()
            .find(|op| op.operands["operation"] == "@std/memory@1.event_log.recent@1")
            .expect("event_log.recent op");
        recent_op.operands["memory"] = json!("log_write");

        let behaviors = if hold_writer_after_reader {
            BTreeMap::from([(
                "writer".into(),
                JobBehavior::HoldUntilOtherFinishes {
                    other_job: "reader".into(),
                    timeout_ms: 3_000,
                },
            )])
        } else {
            BTreeMap::from([(
                "reader".into(),
                JobBehavior::HoldUntilOtherFinishes {
                    other_job: "writer".into(),
                    timeout_ms: 3_000,
                },
            )])
        };
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(
            matches!(err, ReduceError::Invalid(msg) if msg.contains("uncommitted deferred writes")),
            "{subdir}: expected fail-closed event_log barrier read error, got: {err:?}"
        );
        assert_eq!(
            host.peak_concurrency(),
            2,
            "{subdir}: expected concurrent overlap"
        );
        let scope = MemoryScopeKey::for_run(&ctx.run_id).unwrap();
        assert!(
            store
                .memory_event_log_ordered(&scope, "log_write")
                .unwrap()
                .is_empty(),
            "{subdir}: deferred event_log append must not commit on conflict"
        );
    };

    run_log_case("log_limit2_write_arm_first_writer_first", true, false);
    run_log_case("log_limit2_write_arm_first_reader_first", true, true);
    run_log_case("log_limit2_read_arm_first_writer_first", false, false);
    run_log_case("log_limit2_read_arm_first_reader_first", false, true);

    // Nested barrier read propagation: inner parallel reads `kv_write`, outer sibling writes `kv_write`.
    const NESTED_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory kv_write : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory kv_read : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    reader_arm: parallel(max_concurrency: 2, fail_fast: true) {
      r1: branch true {
        true => {
          let k = frame_key()
          step r = call kv_read.get(key: k, timeout: 1m)
          emit r.found
        }
        else => { emit false }
      }
      r2: branch true {
        true => { emit true }
        else => { emit false }
      }
    }
    writer_arm: branch true {
      true => {
        let k = frame_key()
        step w = call kv_write.put(key: k, value: "nested-conflict", timeout: 1m)
        emit true
      }
      else => { emit false }
    }
  }
  outputs { ok: outer.writer_arm }
}
"#;
    let nested_dir = tempdir().unwrap();
    let (mut nested_prog, mut nested_store, nested_ctx, nested_pin, nested_trust) =
        setup_concurrency_run(
            nested_dir.path(),
            NESTED_SOURCE,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
    let nested_get = nested_prog
        .ir_mut()
        .opcodes
        .iter_mut()
        .find(|op| op.operands["operation"] == "@std/memory@1.kv.get@1")
        .expect("nested kv.get");
    nested_get.operands["memory"] = json!("kv_write");
    let nested_host = ConcurrencyHost::new(nested_trust, &nested_pin, 0, BTreeMap::new());
    let nested_err = nested_prog
        .execute(
            &mut nested_store,
            &nested_ctx.run_id,
            &json!({}),
            &json!({}),
            &nested_pin,
            &nested_host,
        )
        .unwrap_err();
    assert!(
        matches!(nested_err, ReduceError::Invalid(msg) if msg.contains("uncommitted deferred writes")),
        "expected nested barrier read propagation conflict, got: {nested_err:?}"
    );

    // Positive sanity control: same-lane kv.get BEFORE kv.put when sibling does not write succeeds.
    const VALID_SAME_LANE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        let k = frame_key()
        step r = call kv.get(key: k, timeout: 1m)
        step w = call kv.put(key: k, value: "same-lane-ok", timeout: 1m)
        emit r.found
      }
      else => { emit true }
    }
    b: branch true {
      true => { emit false }
      else => { emit true }
    }
  }
  outputs { a: fan.a, b: fan.b }
}
"#;
    let ok_dir = tempdir().unwrap();
    let (ok_prog, mut ok_store, ok_ctx, ok_pin, ok_trust) = setup_concurrency_run(
        ok_dir.path(),
        VALID_SAME_LANE,
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let ok_host = ConcurrencyHost::new(ok_trust, &ok_pin, 0, BTreeMap::new());
    let ok_out = ok_prog
        .execute(
            &mut ok_store,
            &ok_ctx.run_id,
            &json!({}),
            &json!({}),
            &ok_pin,
            &ok_host,
        )
        .unwrap();
    assert_eq!(
        ok_out,
        RunOutcome::Succeeded(json!({ "a": false, "b": false }))
    );
}

#[test]
fn cross_lane_agent_memory_snapshot_vs_deferred_write_fails_closed_both_orders() {
    use afl_engine::storage::MemoryScopeKey;

    let run_snapshot_case = |label: &str,
                             use_event_log: bool,
                             write_first_arm: bool,
                             snapshot_finishes_first: bool| {
        let mem_decl = if use_event_log {
            r#"memory mem_write : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  memory mem_snap : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }"#
        } else {
            r#"memory mem_write : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory mem_snap : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }"#
        };
        let write_stmt = if use_event_log {
            r#"step w = call mem_write.append_entry(idempotency_key: frame_key(), entry: "ev", timeout: 1m)"#
        } else {
            r#"let k = frame_key()
        step w = call mem_write.put(key: k, value: "val", timeout: 1m)"#
        };
        let writer_body = if snapshot_finishes_first {
            // Writer runs agent first (holding until snapshotter finishes), then writes.
            format!(
                r#"step gate = agent.run(agent: plain_worker, context: ctx_w)
        {write_stmt}
        emit "wrote""#
            )
        } else {
            // Writer writes FIRST, then runs agent; snapshotter runs after writer wrote!
            format!(
                r#"{write_stmt}
        step gate = agent.run(agent: plain_worker, context: ctx_w)
        emit "wrote""#
            )
        };
        let snap_body = if snapshot_finishes_first {
            r#"step r = agent.run(agent: snap_reader, context: ctx_s)
        emit r.summary"#
                .to_string()
        } else {
            r#"step gate = agent.run(agent: plain_worker, context: ctx_s_gate)
        step r = agent.run(agent: snap_reader, context: ctx_s)
        emit r.summary"#
                .to_string()
        };
        let (arm_a, arm_b) = if write_first_arm {
            (writer_body, snap_body)
        } else {
            (snap_body, writer_body)
        };
        let source = format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }}
  {mem_decl}
  agent plain_worker {{
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  agent snap_reader {{
    provider: env.local
    read_only: true
    memory: [mem_snap]
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_w {{ include: ["writer"], max_tokens: 4, on_overflow: fail }}
  context ctx_s_gate {{ include: ["snap-gate"], max_tokens: 4, on_overflow: fail }}
  context ctx_s {{ include: ["snapshotter"], max_tokens: 4, on_overflow: fail }}
  step fan = parallel(max_concurrency: 2, fail_fast: true) {{
    a: branch true {{
      true => {{
        {arm_a}
      }}
      else => {{ emit "skip" }}
    }}
    b: branch true {{
      true => {{
        {arm_b}
      }}
      else => {{ emit "skip" }}
    }}
  }}
  outputs {{ a: fan.a, b: fan.b }}
}}
"#
        );
        let dir = tempdir().unwrap();
        let (mut program, mut store, ctx, exec_pin, trust) = setup_concurrency_run(
            dir.path(),
            &source,
            &json!({}),
            &json!({}),
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 10,
                tokens: 10,
            },
        );
        // Mutate compiled IR so `snap_reader` binds `mem_write` instead of `mem_snap`.
        let mut mutated = 0usize;
        for op in &mut program.ir_mut().opcodes {
            if let Some(mems) = op.operands.get_mut("memory").and_then(Value::as_array_mut) {
                for binding in mems {
                    if binding["path"] == "mem_snap" || binding["name"] == "mem_snap" {
                        binding["path"] = json!("mem_write");
                        binding["name"] = json!("mem_write");
                        mutated += 1;
                    }
                }
            }
        }
        assert!(
            mutated >= 1,
            "{label}: expected at least one agent memory binding to be mutated"
        );

        let behaviors = if snapshot_finishes_first {
            BTreeMap::from([(
                "writer".into(),
                JobBehavior::HoldUntilOtherFinishes {
                    other_job: "snapshotter".into(),
                    timeout_ms: 3_000,
                },
            )])
        } else {
            BTreeMap::from([(
                "snap-gate".into(),
                JobBehavior::HoldUntilOtherFinishes {
                    other_job: "writer".into(),
                    timeout_ms: 3_000,
                },
            )])
        };
        let host = ConcurrencyHost::new(trust, &exec_pin, 2, behaviors);
        let err = program
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &exec_pin,
                &host,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                ReduceError::Invalid(msg)
                    if msg.contains("cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes")
            ),
            "{label}: expected fail-closed agent snapshot barrier error, got: {err:?}"
        );
        assert_eq!(
            host.peak_concurrency(),
            2,
            "{label}: expected concurrent overlap"
        );
        let scope = MemoryScopeKey::for_run(&ctx.run_id).unwrap();
        if use_event_log {
            assert!(
                store
                    .memory_event_log_ordered(&scope, "mem_write")
                    .unwrap()
                    .is_empty(),
                "{label}: deferred event_log append must not commit on snapshot conflict"
            );
        } else {
            assert!(
                store
                    .memory_kv_entries(&scope, "mem_write")
                    .unwrap()
                    .is_empty(),
                "{label}: deferred kv put must not commit on snapshot conflict"
            );
        }
    };

    // KV + agent snapshot: both arm orders and both live-reject & join-reject schedules.
    run_snapshot_case("snap_kv_write_first_live_reject", false, true, false);
    run_snapshot_case("snap_kv_write_first_join_reject", false, true, true);
    run_snapshot_case("snap_kv_snap_first_live_reject", false, false, false);
    run_snapshot_case("snap_kv_snap_first_join_reject", false, false, true);

    // EventLog + agent snapshot: both arm orders and both live-reject & join-reject schedules.
    run_snapshot_case("snap_log_write_first_live_reject", true, true, false);
    run_snapshot_case("snap_log_write_first_join_reject", true, true, true);
    run_snapshot_case("snap_log_snap_first_live_reject", true, false, false);
    run_snapshot_case("snap_log_snap_first_join_reject", true, false, true);
}

#[test]
fn parallel_fail_fast_false_host_cancellation_deterministically_returns_deadline_and_skips_unstarted()
 {
    let make_source = |max_concurrency: u64| {
        format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }}
  agent worker {{
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_a {{ include: ["arm-a"], max_tokens: 4, on_overflow: fail }}
  context ctx_b {{ include: ["arm-b"], max_tokens: 4, on_overflow: fail }}
  context ctx_c {{ include: ["arm-c"], max_tokens: 4, on_overflow: fail }}
  step fan = parallel(max_concurrency: {max_concurrency}, fail_fast: false) {{
    a: agent.run(agent: worker, context: ctx_a)
    b: agent.run(agent: worker, context: ctx_b)
    c: agent.run(agent: worker, context: ctx_c)
  }}
  outputs {{ a: fan.a.summary, b: fan.b.summary, c: fan.c.summary }}
}}
"#
        )
    };

    // 1. Sequential path (max_concurrency: 1, fail_fast: false):
    //    arm-a fails pre-launch with Error::Invalid (prio 2); arm-b sets host.cancellation() and returns Ok;
    //    arm-c must NOT start, and the returned error MUST deterministically be Error::Deadline (prio 4).
    let dir1 = tempdir().unwrap();
    let (prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        &make_source(1),
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors1 = BTreeMap::from([
        ("arm-a".into(), JobBehavior::FailAuthorizeOnce),
        (
            "arm-b".into(),
            JobBehavior::CancelHostAfterBarrier { hold_ms: 0 },
        ),
    ]);
    let host1 = ConcurrencyHost::new(trust1, &pin1, 0, behaviors1);
    let err1 = prog1
        .execute(
            &mut store1,
            &ctx1.run_id,
            &json!({}),
            &json!({}),
            &pin1,
            &host1,
        )
        .unwrap_err();
    assert!(
        matches!(err1, ReduceError::Deadline),
        "sequential fail_fast:false with host cancel after prio-2 error must return Deadline, got: {err1:?}"
    );
    assert_eq!(host1.dispatched(), vec!["arm-b"]);
    assert!(!host1.dispatched().contains(&"arm-c".to_string()));

    // 2. Concurrent path (max_concurrency: 2, fail_fast: false):
    //    arm-a enters authorize and waits until arm-b sets host.cancellation() inside dispatch;
    //    arm-a then returns pre-launch Error::Invalid (prio 2) while arm-b completes Ok;
    //    arm-c is skipped (any_unstarted = true); returned error MUST deterministically be Error::Deadline!
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        &make_source(2),
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors2 = BTreeMap::from([
        (
            "arm-a".into(),
            JobBehavior::FailAuthorizeAfterHostCancelled { timeout_ms: 3_000 },
        ),
        (
            "arm-b".into(),
            JobBehavior::CancelHostAfterBarrier { hold_ms: 20 },
        ),
    ]);
    let host2 = ConcurrencyHost::new(trust2, &pin2, 0, behaviors2);
    let err2 = prog2
        .execute(
            &mut store2,
            &ctx2.run_id,
            &json!({}),
            &json!({}),
            &pin2,
            &host2,
        )
        .unwrap_err();
    assert!(
        matches!(err2, ReduceError::Deadline),
        "concurrent fail_fast:false with host cancel + unstarted arm must return Deadline, got: {err2:?}"
    );
    assert_eq!(host2.dispatched(), vec!["arm-b"]);
    assert!(!host2.dispatched().contains(&"arm-c".to_string()));

    // 3. Priority-5 preservation check (max_concurrency: 2, fail_fast: false):
    //    when arm-a fails AFTER launch (UncertainDispatch, prio 5) and arm-b triggers host cancellation
    //    leaving arm-c unstarted, priority-5 UncertainDispatch MUST still outrank priority-4 Deadline!
    let dir2b = tempdir().unwrap();
    let (prog2b, mut store2b, ctx2b, pin2b, trust2b) = setup_concurrency_run(
        dir2b.path(),
        &make_source(2),
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors2b = BTreeMap::from([
        (
            "arm-a".into(),
            JobBehavior::FailDispatchAfterHostCancelled { timeout_ms: 3_000 },
        ),
        (
            "arm-b".into(),
            JobBehavior::CancelHostAfterBarrier { hold_ms: 20 },
        ),
    ]);
    let host2b = ConcurrencyHost::new(trust2b, &pin2b, 2, behaviors2b);
    let err2b = prog2b
        .execute(
            &mut store2b,
            &ctx2b.run_id,
            &json!({}),
            &json!({}),
            &pin2b,
            &host2b,
        )
        .unwrap_err();
    assert!(
        matches!(err2b, ReduceError::UncertainDispatch { .. }),
        "priority-5 UncertainDispatch must still outrank priority-4 Deadline, got: {err2b:?}"
    );
    assert_eq!(host2b.peak_concurrency(), 2);
    assert!(!host2b.dispatched().contains(&"arm-c".to_string()));

    // 4. Concurrent for_each(..., parallel: 2) with prio-2 pre-launch failure + host cancellation +
    //    unstarted item 2: must likewise deterministically return Error::Deadline and skip item-2.
    const FOREACH_CANCEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs {
    jobs: List<Text>
  }
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each j in in.jobs with (max_items: 3, parallel: 2) {
    context ctx { include: [j], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    let dir3 = tempdir().unwrap();
    let inputs3 = json!({ "jobs": ["item-0", "item-1", "item-2"] });
    let (prog3, mut store3, ctx3, pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        FOREACH_CANCEL_SOURCE,
        &inputs3,
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let behaviors3 = BTreeMap::from([
        (
            "item-0".into(),
            JobBehavior::FailAuthorizeAfterHostCancelled { timeout_ms: 3_000 },
        ),
        (
            "item-1".into(),
            JobBehavior::CancelHostAfterBarrier { hold_ms: 20 },
        ),
    ]);
    let host3 = ConcurrencyHost::new(trust3, &pin3, 0, behaviors3);
    let err3 = prog3
        .execute(
            &mut store3,
            &ctx3.run_id,
            &inputs3,
            &json!({}),
            &pin3,
            &host3,
        )
        .unwrap_err();
    assert!(
        matches!(err3, ReduceError::Deadline),
        "concurrent for_each with host cancel + prio-2 error + unstarted item must return Deadline, got: {err3:?}"
    );
    assert_eq!(host3.dispatched(), vec!["item-1"]);
    assert!(!host3.dispatched().contains(&"item-2".to_string()));
}

#[test]
fn concurrent_parallel_and_for_each_run_step_hooks_and_arm_cleanup_without_deadlock() {
    // 1. Concurrent parallel(max_concurrency: 2) with on_step_start/on_step_complete hooks
    //    (with filters) AND an arm-registered cleanup(on: always) (v8 structural checkpoint):
    //    both arms overlap concurrently (peak == 2), hooks checkpoint per arm cleanly, and
    //    the arm's cleanup propagates out of the concurrent lane and executes at teardown.
    const PARALLEL_HOOK_CLEANUP_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c1 { include: ["job-1"], max_tokens: 4, on_overflow: fail }
  context c2 { include: ["job-2"], max_tokens: 4, on_overflow: fail }
  context c_clean { include: ["job-clean"], max_tokens: 4, on_overflow: fail }
  hook h_start on_step_start(target: work) for provider_call {
    let started = "ok"
  }
  hook h_done on_step_complete(frame_key() == frame_key()) for provider_call {
    let done = "ok"
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a1: branch true {
      true => {
        cleanup(on: always) {
          step clean = agent.run(agent: worker, context: c_clean)
        }
        step work = agent.run(agent: worker, context: c1)
        emit work.summary
      }
      false => { emit "skip" }
    }
    a2: branch true {
      true => {
        step work = agent.run(agent: worker, context: c2)
        emit work.summary
      }
      false => { emit "skip" }
    }
  }
  outputs {
    ordered: [fan.a1, fan.a2]
  }
}
"#;
    let dir1 = tempdir().unwrap();
    let (prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        PARALLEL_HOOK_CLEANUP_SOURCE,
        &json!({}),
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let host1 = ConcurrencyHost::new(trust1, &pin1, 2, BTreeMap::new());
    let out1 = prog1
        .execute(
            &mut store1,
            &ctx1.run_id,
            &json!({}),
            &json!({}),
            &pin1,
            &host1,
        )
        .unwrap();
    assert_eq!(
        out1,
        RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2"]}))
    );
    assert_eq!(host1.peak_concurrency(), 2);
    let dispatched1 = host1.dispatched();
    assert!(
        dispatched1.contains(&"job-clean".to_string()),
        "arm-registered cleanup(on: always) must propagate from concurrent parallel lane and execute at teardown, got: {dispatched1:?}"
    );
    assert_eq!(
        dispatched1.last().map(String::as_str),
        Some("job-clean"),
        "cleanup must run during teardown after concurrent parallel arms finish, got: {dispatched1:?}"
    );

    // 2. Concurrent for_each(..., parallel: 2) with on_step_start/on_step_complete hooks
    //    (with filters) executes cleanly with peak concurrency == 2 and preserves item order.
    const FOREACH_HOOK_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs {
    jobs: List<Text>
  }
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook h_start on_step_start(target: r) for provider_call {
    let started = "ok"
  }
  hook h_done on_step_complete(frame_key() == frame_key()) for provider_call {
    let done = "ok"
  }
  step results = for_each j in in.jobs with (max_items: 3, parallel: 2) {
    context ctx { include: [j], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    let dir2 = tempdir().unwrap();
    let inputs2 = json!({ "jobs": ["job-1", "job-2", "job-3"] });
    let (prog2, mut store2, ctx2, pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        FOREACH_HOOK_SOURCE,
        &inputs2,
        &json!({}),
        Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    );
    let host2 = ConcurrencyHost::new(trust2, &pin2, 2, BTreeMap::new());
    let out2 = prog2
        .execute(
            &mut store2,
            &ctx2.run_id,
            &inputs2,
            &json!({}),
            &pin2,
            &host2,
        )
        .unwrap();
    assert_eq!(
        out2,
        RunOutcome::Succeeded(json!({"ordered": ["job-1", "job-2", "job-3"]}))
    );
    assert_eq!(host2.peak_concurrency(), 2);
    assert_eq!(host2.dispatched().len(), 3);
}
