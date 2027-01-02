//! Concurrency, scheduling-limit, barrier-outbox, budget-serialization,
//! cancellation, and replay tests for bounded concurrent execution of
//! `for_each(..., parallel: N)` and `parallel(max_concurrency: N)`.

use super::*;
use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

const WORKER_OP: &str = LOCAL;
const FETCH_PR_OP: &str = "@af/git@1.fetch_pr@1";
const MERGE_OP: &str = "@af/git@1.merge@1";

#[derive(Clone, Copy, Debug)]
enum SuspendInitiateBehavior {
    CrashInitiating,
    Suspend,
}

#[derive(Clone, Debug)]
struct Interval {
    job: String,
    start: Instant,
    end: Instant,
}

#[derive(Clone, Debug)]
enum JobBehavior {
    Normal {
        hold_ms: u64,
    },
    FailDispatch {
        hold_ms: u64,
        timeout: bool,
    },
    FailDispatchAfterCheckpoint {
        db_path: std::path::PathBuf,
        run_id: String,
        checkpoint_frame: String,
        timeout_ms: u64,
    },
    FailDispatchAfterHostCancelled {
        timeout_ms: u64,
    },
    FailAuthorizeOnce,
    HoldMsThenFailAuthorizeOnce {
        hold_ms: u64,
    },
    FailAuthorizeOnceAfterOtherFinishes {
        other_job: String,
        timeout_ms: u64,
    },
    FailAuthorizeAfterCheckpointAndOtherFinishes {
        db_path: std::path::PathBuf,
        run_id: String,
        checkpoint_frame: String,
        other_job: String,
        timeout_ms: u64,
    },
    FailAuthorizeAfterHostCancelled {
        timeout_ms: u64,
    },
    FailAuthorizeAfterOtherStarts {
        other_job: String,
        timeout_ms: u64,
    },
    AdvanceClockPastDeadlineAfterCallCancelled {
        advance_ms: i64,
        timeout_ms: u64,
    },
    FailWithTimedOutAfterCallCancelled {
        timeout_ms: u64,
    },
    FailWithIndependentDeadlineAfterCallCancelled {
        timeout_ms: u64,
    },
    FailWithAgentDiagnosticAfterCallCancelled {
        message: String,
        not_dispatched: bool,
        timeout_ms: u64,
    },
    FailAuthorizeAfterWatchPrepared {
        timeout_ms: u64,
    },
    CancelHostInAuthorizeAfterOtherFinishes {
        other_job: String,
        timeout_ms: u64,
    },
    FailAuthorizeAfterOtherReconciles {
        other_job: String,
        timeout_ms: u64,
    },
    WaitCallCancelledInAuthorize {
        timeout_ms: u64,
    },
    BlockUntilCallCancelled {
        max_wait_ms: u64,
    },
    HoldUntilOtherStarts {
        other_job: String,
        timeout_ms: u64,
    },
    CancelHostAfterBarrier {
        hold_ms: u64,
    },
    HoldUntilOtherFails {
        other_job: String,
        timeout_ms: u64,
    },
    HoldUntilOtherFinishes {
        other_job: String,
        timeout_ms: u64,
    },
    ReconcileCompleted,
    ReconcileCompletedAfterOtherReconciles {
        other_job: String,
        timeout_ms: u64,
    },
    ReconcileUnknownAfterOtherStartsReconcile {
        other_job: String,
        timeout_ms: u64,
    },
    ReconcileUnknownAfterSuspendTimedOut {
        db_path: std::path::PathBuf,
        run_id: String,
        suspend_frame: String,
        timeout_ms: u64,
    },
    HoldMsThenReconcileUnknown {
        hold_ms: u64,
    },
    FailReconcile {
        timeout: bool,
    },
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
    reconciled: Vec<String>,
    reconcile_finished: BTreeSet<String>,
    suspend_initiates: Vec<String>,
    watch_prepared_count: usize,
    dispatch_counts: BTreeMap<String, usize>,
    failed_jobs: BTreeSet<String>,
    finished_jobs: BTreeSet<String>,
    cancelled_observed: BTreeSet<String>,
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
            reconciled: Vec::new(),
            reconcile_finished: BTreeSet::new(),
            suspend_initiates: Vec::new(),
            watch_prepared_count: 0,
            dispatch_counts: BTreeMap::new(),
            failed_jobs: BTreeSet::new(),
            finished_jobs: BTreeSet::new(),
            cancelled_observed: BTreeSet::new(),
            fail_authorize_once_consumed: BTreeSet::new(),
        }
    }
}

struct DummyPublicationSink;

impl afl_engine::reducer::execution::PublicationAdapter for DummyPublicationSink {
    fn prepare(
        &self,
        store: &mut Store,
        _call: &afl_engine::reducer::execution::PublicationCall<'_>,
        mut spec: afl_engine::approval::DecisionSpec,
        admission: &Admission<'_>,
        ttl_ms: i64,
        _record: bool,
    ) -> Result<PreparedDecision> {
        spec.expires_at_ms = admission.now_ms.saturating_add(ttl_ms);
        Ok(approval::prepare(store, &spec, admission)?)
    }

    fn check_pending_consumer(
        &self,
        _pending: &afl_engine::publication::PendingConsumer<'_>,
    ) -> Result<()> {
        Ok(())
    }

    fn publish(
        &self,
        _store: &mut Store,
        _call: &afl_engine::reducer::execution::PublicationCall<'_>,
        _approval: afl_engine::publication::Approval<'_>,
        _admission: &Admission<'_>,
    ) -> Result<Value> {
        Ok(json!({ "commit_sha": SHA }))
    }
}

struct ConcurrencyHost<'a> {
    trust: VerifiedTrust,
    pin: &'a ExecutionPolicy,
    cancellation: AtomicBool,
    clock_offset_ms: AtomicI64,
    behaviors: BTreeMap<String, JobBehavior>,
    subruns: BTreeMap<String, std::path::PathBuf>,
    unavailable_providers: BTreeSet<String>,
    unavailable_operations: BTreeSet<String>,
    host_unavailable_operations: BTreeSet<String>,
    unavailable_frames: BTreeSet<String>,
    host_unavailable_frames: BTreeSet<String>,
    mismatched_operations: BTreeMap<String, OperationPin>,
    publication_operations: BTreeSet<String>,
    suspend_initiate_behaviors: BTreeMap<String, SuspendInitiateBehavior>,
    suspend_poll_completed: BTreeSet<String>,
    publication_sink: DummyPublicationSink,
    watch_prepared_wait_job: Option<String>,
    pending_decisions_after_job: Option<String>,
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
            clock_offset_ms: AtomicI64::new(0),
            behaviors,
            subruns: BTreeMap::new(),
            unavailable_providers: BTreeSet::new(),
            unavailable_operations: BTreeSet::new(),
            host_unavailable_operations: BTreeSet::new(),
            unavailable_frames: BTreeSet::new(),
            host_unavailable_frames: BTreeSet::new(),
            mismatched_operations: BTreeMap::new(),
            publication_operations: BTreeSet::new(),
            suspend_initiate_behaviors: BTreeMap::new(),
            suspend_poll_completed: BTreeSet::new(),
            publication_sink: DummyPublicationSink,
            watch_prepared_wait_job: None,
            pending_decisions_after_job: None,
            state: Mutex::new(BarrierTracker::new(barrier_target)),
            cond: Condvar::new(),
        }
    }

    fn with_pending_decisions_after(mut self, job: impl Into<String>) -> Self {
        self.pending_decisions_after_job = Some(job.into());
        self
    }

    fn with_unavailable_providers(mut self, providers: BTreeSet<String>) -> Self {
        self.unavailable_providers = providers;
        self
    }

    fn with_unavailable_operations(mut self, operations: BTreeSet<String>) -> Self {
        self.unavailable_operations = operations;
        self
    }

    fn with_host_unavailable_operations(mut self, operations: BTreeSet<String>) -> Self {
        self.host_unavailable_operations = operations;
        self
    }

    fn with_unavailable_frames(mut self, frames: BTreeSet<String>) -> Self {
        self.unavailable_frames = frames;
        self
    }

    fn with_host_unavailable_frames(mut self, frames: BTreeSet<String>) -> Self {
        self.host_unavailable_frames = frames;
        self
    }

    fn with_suspend_initiate_behaviors(
        mut self,
        behaviors: BTreeMap<String, SuspendInitiateBehavior>,
    ) -> Self {
        self.suspend_initiate_behaviors = behaviors;
        self
    }

    fn with_suspend_poll_completed(mut self, frames: BTreeSet<String>) -> Self {
        self.suspend_poll_completed = frames;
        self
    }

    fn set_clock_offset_ms(&self, offset_ms: i64) {
        self.clock_offset_ms.store(offset_ms, Ordering::Release);
    }

    fn suspend_initiates(&self) -> Vec<String> {
        self.state.lock().unwrap().suspend_initiates.clone()
    }

    fn with_mismatched_operations(mut self, operations: BTreeMap<String, OperationPin>) -> Self {
        self.mismatched_operations = operations;
        self
    }

    fn with_publication_operations(mut self, operations: BTreeSet<String>) -> Self {
        self.publication_operations = operations;
        self
    }

    fn with_watch_prepared_wait_job(mut self, job: impl Into<String>) -> Self {
        self.watch_prepared_wait_job = Some(job.into());
        self
    }

    fn cancelled_observed(&self) -> BTreeSet<String> {
        self.state.lock().unwrap().cancelled_observed.clone()
    }

    fn watch_prepared_count(&self) -> usize {
        self.state.lock().unwrap().watch_prepared_count
    }

    fn with_subruns(mut self, subruns: BTreeMap<String, std::path::PathBuf>) -> Self {
        self.subruns = subruns;
        self
    }

    fn with_barrier_timeout(self, timeout: Duration) -> Self {
        self.state.lock().unwrap().barrier_timeout = timeout;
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

    fn reconciled(&self) -> Vec<String> {
        self.state.lock().unwrap().reconciled.clone()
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
        let offset = self.clock_offset_ms.load(Ordering::Acquire);
        let boot_delta = u64::try_from(offset.max(0)).unwrap_or(0);
        let mut evidence = self.pin.origin.clone();
        evidence.boot_ms = evidence.boot_ms.saturating_add(boot_delta);
        evidence.utc_lower_ms = evidence.utc_lower_ms.saturating_add(offset);
        evidence.utc_upper_ms = evidence.utc_upper_ms.saturating_add(offset);
        Ok(ClockSample {
            evidence,
            observed_utc_ms: NOW.saturating_add(offset),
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

    fn publication(
        &self,
        call: &Call<'_>,
    ) -> Option<&dyn afl_engine::reducer::execution::PublicationAdapter> {
        self.publication_operations
            .contains(call.operation)
            .then_some(&self.publication_sink)
    }

    fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
        if let Some(provider) = call.provider {
            if self.unavailable_providers.contains(provider) {
                return Err(ReduceError::AdapterUnavailable(call.operation.into()));
            }
            let pin = self
                .pin
                .providers
                .get(provider)
                .ok_or_else(|| ReduceError::AdapterUnavailable(call.operation.into()))?;
            return Ok((self, pin));
        }
        if self.unavailable_frames.contains(call.frame.as_str()) {
            return Err(ReduceError::AdapterUnavailable(call.operation.into()));
        }
        if self.host_unavailable_frames.contains(call.frame.as_str()) {
            return Err(ReduceError::HostUnavailable(format!(
                "host unavailable for frame {}",
                call.frame.as_str()
            )));
        }
        if self.unavailable_operations.contains(call.operation) {
            return Err(ReduceError::AdapterUnavailable(call.operation.into()));
        }
        if self.host_unavailable_operations.contains(call.operation) {
            return Err(ReduceError::HostUnavailable(format!(
                "host unavailable for {}",
                call.operation
            )));
        }
        if let Some(bad_pin) = self.mismatched_operations.get(call.operation) {
            return Ok((self, bad_pin));
        }
        let pin = self
            .pin
            .operations
            .get(call.operation)
            .ok_or_else(|| ReduceError::AdapterUnavailable(call.operation.into()))?;
        Ok((self, pin))
    }

    fn clock_contract(&self, operation: &str) -> Option<afl_engine::reducer::clock::ClockContract> {
        if operation == ISSUE_READ {
            Some(afl_engine::reducer::clock::ClockContract {
                max_clock_rate_error_ppm: 50_000,
                max_skew_ms: 500,
                worst_accept_delay_ms: 250,
                timestamp_granularity_ms: 250,
                min_retention_ms: 86_400_000,
            })
        } else {
            None
        }
    }

    fn authorize(&self, _run: &RunContext, call: &Call<'_>) -> Result<()> {
        let job = job_label(call);
        if let Some(JobBehavior::FailAuthorizeAfterWatchPrepared { timeout_ms }) =
            self.behaviors.get(&job).cloned()
        {
            let mut guard = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while guard.watch_prepared_count == 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            guard.failed_jobs.insert(job.clone());
            self.cond.notify_all();
            return Err(ReduceError::Invalid(
                "outer sibling failed after inner watch prepared",
            ));
        }
        if let Some(JobBehavior::CancelHostInAuthorizeAfterOtherFinishes {
            other_job,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
        {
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
            drop(guard);
            self.cancellation.store(true, Ordering::Release);
            return Err(ReduceError::Deadline);
        }
        if let Some(JobBehavior::FailAuthorizeAfterOtherReconciles {
            other_job,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
        {
            let mut guard = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !guard.reconciled.contains(&other_job) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            return Err(ReduceError::Invalid("ordinary sibling authorize failure"));
        }
        if let Some(JobBehavior::WaitCallCancelledInAuthorize { timeout_ms }) =
            self.behaviors.get(&job).cloned()
        {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if call.cancellation.load(Ordering::Acquire) {
                self.state
                    .lock()
                    .unwrap()
                    .cancelled_observed
                    .insert(job.clone());
            }
            return Ok(());
        }
        if let Some(JobBehavior::AdvanceClockPastDeadlineAfterCallCancelled {
            advance_ms,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
        {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            self.clock_offset_ms.fetch_add(advance_ms, Ordering::AcqRel);
            return Ok(());
        }
        if let Some(JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms }) =
            self.behaviors.get(&job).cloned()
        {
            let should_fail = self
                .state
                .lock()
                .unwrap()
                .fail_authorize_once_consumed
                .insert(job.clone());
            if should_fail {
                std::thread::sleep(Duration::from_millis(hold_ms));
                return Err(ReduceError::Invalid("injected delayed pre-launch failure"));
            }
            return Ok(());
        }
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
        if let Some(JobBehavior::FailAuthorizeAfterOtherStarts {
            other_job,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
        {
            let mut guard = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !guard.dispatched.contains(&other_job) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            return Err(ReduceError::Invalid("injected mid-flight authorize error"));
        }
        let mut guard = self.state.lock().unwrap();
        if let Some(JobBehavior::FailAuthorizeOnce) = self.behaviors.get(&job)
            && guard.fail_authorize_once_consumed.insert(job.clone())
        {
            return Err(ReduceError::Invalid("injected pre-launch failure"));
        }
        if let Some(JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
            other_job,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
            && guard.fail_authorize_once_consumed.insert(job.clone())
        {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while !guard.finished_jobs.contains(&other_job) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            return Err(ReduceError::Invalid("injected pre-launch failure"));
        }
        if let Some(JobBehavior::FailAuthorizeAfterCheckpointAndOtherFinishes {
            db_path,
            run_id,
            checkpoint_frame,
            other_job,
            timeout_ms,
        }) = self.behaviors.get(&job).cloned()
        {
            drop(guard);
            let conn = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let exists = conn
                .query_row(
                    "SELECT 1 FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                    rusqlite::params![&run_id, &checkpoint_frame],
                    |_| Ok(()),
                )
                .is_ok();
            drop(conn);
            if !exists {
                return Ok(());
            }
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
            return Err(ReduceError::Invalid("injected pre-launch failure"));
        }
        Ok(())
    }

    fn decision(&self, prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
        if let Some(wait_job) = self.pending_decisions_after_job.as_deref() {
            let mut guard = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !guard.finished_jobs.contains(wait_job) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (next, timeout) = self.cond.wait_timeout(guard, rem).unwrap();
                guard = next;
                if timeout.timed_out() {
                    break;
                }
            }
            return Ok(None);
        }
        let choice = if prepared.choices().contains("approve") {
            "approve"
        } else {
            "ok"
        };
        Ok(Some(DecisionResponse {
            choice: choice.into(),
            receipt: signed(prepared, choice, |bytes| {
                vec![proof(MAINTAINER, &SigningKey::from_bytes(&[4; 32]), bytes)]
            }),
        }))
    }

    fn git_subject(&self, call: &Call<'_>) -> Result<approval::GitSubject> {
        if call.operation != MERGE_OP {
            return Err(ReduceError::Invalid("live cumulative Git subject"));
        }
        Ok(approval::GitSubject {
            repository: REPO.into(),
            base: SHA.into(),
            head: SHA.into(),
            cumulative_diff_digest: digest('e'),
            changed_paths: vec!["src/lib.rs".into()],
        })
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
            self.cond.notify_all();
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
            Some(JobBehavior::FailDispatchAfterCheckpoint {
                db_path,
                run_id,
                checkpoint_frame,
                timeout_ms,
            }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                let conn = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                loop {
                    let exists = conn
                        .query_row(
                            "SELECT 1 FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                            rusqlite::params![&run_id, &checkpoint_frame],
                            |_| Ok(()),
                        )
                        .is_ok();
                    if exists || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ReduceError::Connector(af_connector::Error::TimedOut))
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
            Some(JobBehavior::BlockUntilCallCancelled { max_wait_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
                while Instant::now() < deadline {
                    if call.cancellation.load(Ordering::Acquire) {
                        self.state
                            .lock()
                            .unwrap()
                            .cancelled_observed
                            .insert(job.clone());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                if call.cancellation.load(Ordering::Acquire) {
                    Err(ReduceError::Connector(af_connector::Error::Cancelled))
                } else {
                    Err(ReduceError::Connector(af_connector::Error::TimedOut))
                }
            }
            Some(JobBehavior::HoldUntilOtherStarts {
                other_job,
                timeout_ms,
            }) => {
                let mut guard = self.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !guard.dispatched.contains(&other_job) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
                Ok(())
            }
            Some(JobBehavior::FailWithTimedOutAfterCallCancelled { timeout_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ReduceError::Connector(af_connector::Error::TimedOut))
            }
            Some(JobBehavior::FailWithIndependentDeadlineAfterCallCancelled { timeout_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ReduceError::Deadline)
            }
            Some(JobBehavior::FailWithAgentDiagnosticAfterCallCancelled {
                message,
                not_dispatched,
                timeout_ms,
            }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                let diag = ReduceError::Connector(af_connector::Error::AgentDiagnostic(message));
                if not_dispatched {
                    Err(ReduceError::NotDispatched(Box::new(diag)))
                } else {
                    Err(diag)
                }
            }
            Some(JobBehavior::FailAuthorizeOnce)
            | Some(JobBehavior::HoldMsThenFailAuthorizeOnce { .. })
            | Some(JobBehavior::FailAuthorizeOnceAfterOtherFinishes { .. })
            | Some(JobBehavior::FailAuthorizeAfterCheckpointAndOtherFinishes { .. })
            | Some(JobBehavior::FailAuthorizeAfterHostCancelled { .. })
            | Some(JobBehavior::FailAuthorizeAfterOtherStarts { .. })
            | Some(JobBehavior::FailAuthorizeAfterWatchPrepared { .. })
            | Some(JobBehavior::AdvanceClockPastDeadlineAfterCallCancelled { .. })
            | Some(JobBehavior::CancelHostInAuthorizeAfterOtherFinishes { .. })
            | Some(JobBehavior::FailAuthorizeAfterOtherReconciles { .. })
            | Some(JobBehavior::WaitCallCancelledInAuthorize { .. })
            | Some(JobBehavior::ReconcileCompleted)
            | Some(JobBehavior::ReconcileCompletedAfterOtherReconciles { .. })
            | Some(JobBehavior::ReconcileUnknownAfterOtherStartsReconcile { .. })
            | Some(JobBehavior::ReconcileUnknownAfterSuspendTimedOut { .. })
            | Some(JobBehavior::HoldMsThenReconcileUnknown { .. })
            | Some(JobBehavior::FailReconcile { .. })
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
        } else if call.operation == FETCH_PR_OP {
            Ok(json!({
                "title": "fixture PR",
                "changed_files_summary": "src/lib.rs",
                "diff_ref": format!("artifact:{}@text/x-diff:1", digest('e')),
                "base_branch": "main",
                "base_sha": SHA,
                "diff_digest": digest('e'),
                "contributors": [OWNER],
                "touches_protected_paths": false,
            }))
        } else if call.operation == REMOTE || call.operation == MERGE_OP {
            Ok(json!({ "commit_sha": SHA }))
        } else {
            Ok(json!({}))
        }
    }

    fn watch_prepared(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.watch_prepared_count += 1;
        self.cond.notify_all();
        if let Some(wait_job) = &self.watch_prepared_wait_job {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !guard.failed_jobs.contains(wait_job) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            drop(guard);
            // Allow the outer worker to store its error + set outer batch_cancel
            // and the inner 5ms watcher loop to propagate it into inner batch_cancel
            // BEFORE claim_watch_dispatch's admission check executes.
            std::thread::sleep(Duration::from_millis(45));
        }
    }

    fn reconcile(&self, call: &Call<'_>, _effect: &EffectRequest) -> Result<Observation> {
        let job = job_label(call);
        {
            let mut guard = self.state.lock().unwrap();
            guard.reconciled.push(job.clone());
            self.cond.notify_all();
        }
        let outcome = match self.behaviors.get(&job).cloned() {
            Some(JobBehavior::BlockUntilCallCancelled { max_wait_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
                while Instant::now() < deadline {
                    if call.cancellation.load(Ordering::Acquire) {
                        self.state
                            .lock()
                            .unwrap()
                            .cancelled_observed
                            .insert(job.clone());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                if call.cancellation.load(Ordering::Acquire) {
                    Err(ReduceError::Connector(af_connector::Error::Cancelled))
                } else {
                    Err(ReduceError::Connector(af_connector::Error::TimedOut))
                }
            }
            Some(JobBehavior::FailWithIndependentDeadlineAfterCallCancelled { timeout_ms }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !call.cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(ReduceError::Deadline)
            }
            Some(JobBehavior::ReconcileCompleted) => {
                if call.operation == REMOTE || call.operation == MERGE_OP {
                    Ok(Observation::Completed(json!({ "commit_sha": SHA })))
                } else {
                    Ok(Observation::Completed(json!({})))
                }
            }
            Some(JobBehavior::ReconcileCompletedAfterOtherReconciles {
                other_job,
                timeout_ms,
            }) => {
                let mut guard = self.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !guard.reconcile_finished.contains(&other_job) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
                drop(guard);
                // Give the sibling worker a brief window to finish storing its error and
                // check whether `batch_cancel` erroneously fired.
                std::thread::sleep(Duration::from_millis(25));
                if call.cancellation.load(Ordering::Acquire) {
                    self.state
                        .lock()
                        .unwrap()
                        .cancelled_observed
                        .insert(job.clone());
                    Err(ReduceError::Connector(af_connector::Error::Cancelled))
                } else if call.operation == REMOTE || call.operation == MERGE_OP {
                    Ok(Observation::Completed(json!({ "commit_sha": SHA })))
                } else {
                    Ok(Observation::Completed(json!({})))
                }
            }
            Some(JobBehavior::ReconcileUnknownAfterOtherStartsReconcile {
                other_job,
                timeout_ms,
            }) => {
                let mut guard = self.state.lock().unwrap();
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while !guard.reconciled.contains(&other_job) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (g, _) = self.cond.wait_timeout(guard, remaining).unwrap();
                    guard = g;
                }
                Ok(Observation::Unknown)
            }
            Some(JobBehavior::ReconcileUnknownAfterSuspendTimedOut {
                db_path,
                run_id,
                suspend_frame,
                timeout_ms,
            }) => {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                while Instant::now() < deadline {
                    if let Ok(conn) = rusqlite::Connection::open_with_flags(
                        &db_path,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    ) {
                        let timed_out: bool = conn
                            .query_row(
                                "SELECT phase = 'timed_out' FROM suspend_waits WHERE run_id = ?1 AND frame_key = ?2",
                                rusqlite::params![&run_id, &suspend_frame],
                                |row| row.get(0),
                            )
                            .unwrap_or(false);
                        if timed_out {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Observation::Unknown)
            }
            Some(JobBehavior::HoldMsThenReconcileUnknown { hold_ms }) => {
                if hold_ms > 0 {
                    std::thread::sleep(Duration::from_millis(hold_ms));
                }
                Ok(Observation::Unknown)
            }
            Some(JobBehavior::FailReconcile { timeout }) => {
                if timeout {
                    Err(ReduceError::Connector(af_connector::Error::TimedOut))
                } else {
                    Err(ReduceError::Invalid("injected reconcile failure"))
                }
            }
            _ => Ok(Observation::Unknown),
        };
        {
            let mut guard = self.state.lock().unwrap();
            guard.reconcile_finished.insert(job);
            self.cond.notify_all();
        }
        outcome
    }

    fn initiate_suspend_wait(
        &self,
        call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &afl_engine::storage::SuspendWaitRecord,
    ) -> Result<afl_engine::reducer::execution::SuspendInitiateOutcome> {
        let job = job_label(call);
        {
            let mut guard = self.state.lock().unwrap();
            guard.suspend_initiates.push(job.clone());
            guard.finished_jobs.insert(job.clone());
            self.cond.notify_all();
        }
        match self.suspend_initiate_behaviors.get(&job).copied() {
            Some(SuspendInitiateBehavior::CrashInitiating) => {
                Err(ReduceError::Connector(af_connector::Error::TimedOut))
            }
            Some(SuspendInitiateBehavior::Suspend) | None => {
                Ok(afl_engine::reducer::execution::SuspendInitiateOutcome::Suspended)
            }
        }
    }

    fn poll_suspend_wait(
        &self,
        call: &Call<'_>,
        _effect: &EffectRequest,
        _wait: &afl_engine::storage::SuspendWaitRecord,
    ) -> Result<afl_engine::reducer::execution::SuspendResumeOutcome> {
        let job = job_label(call);
        if self.suspend_poll_completed.contains(&job) {
            Ok(
                afl_engine::reducer::execution::SuspendResumeOutcome::Completed(
                    json!({ "commit_sha": SHA }),
                ),
            )
        } else {
            Ok(afl_engine::reducer::execution::SuspendResumeOutcome::Pending)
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
    let host = ConcurrencyHost::new(trust, &exec_pin, 0, BTreeMap::new());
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
    assert!(
        host.dispatched().len() <= 1,
        "at most one lane may dispatch under 60+60 > 100 ceiling, got {:?}",
        host.dispatched()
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
        // Run 1: job-1 completes and checkpoints; job-2 fails pre-launch AFTER job-1
        // finishes dispatch (so job-1 settles/checkpoints cleanly while job-3 never starts).
        let behaviors = BTreeMap::from([
            ("job-1".into(), JobBehavior::Normal { hold_ms: 40 }),
            (
                "job-2".into(),
                JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                    other_job: "job-1".into(),
                    timeout_ms: 3_000,
                },
            ),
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

#[test]
fn parallel_and_for_each_unavailable_adapter_preflight_fails_fast_without_dispatching_blocking_sibling()
 {
    let count_effects = |db: &Path| -> i64 {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM effects", [], |row| row.get(0))
            .unwrap()
    };

    // 1. Mirrors review_handoff / diverse_code_review_and_merge:
    //    parallel(max_concurrency: 6, fail_fast: false) where some arms use unconfigured
    //    providers (AdapterUnavailable) while `sol` is configured and would block for 30s.
    //    Verify BOTH arm orders ([missing, blocking] and [blocking, missing]) fail in <1s
    //    with AdapterUnavailable, 0 dispatches, 0 leaked SQLite effects, and clean resume!
    for blocking_first in [false, true] {
        let arms = if blocking_first {
            r#"
    sol: agent.run(agent: sol, context: ctx_sol)
    carbon: agent.run(agent: carbon, context: ctx_carbon)
    ergo: optional(grace: 30s) agent.run(agent: ergo, context: ctx_ergo)
"#
        } else {
            r#"
    carbon: agent.run(agent: carbon, context: ctx_carbon)
    sol: agent.run(agent: sol, context: ctx_sol)
    ergo: optional(grace: 30s) agent.run(agent: ergo, context: ctx_ergo)
"#
        };
        let source = format!(
            r#"afl 1
workflow provider_call {{
  limits {{ max_active_wall: 2h, max_wall: 2h, max_cost_usd: 5 }}
  agent carbon {{
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }}
  agent sol {{
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }}
  agent ergo {{
    provider: env.pi_kimi
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_carbon {{ include: ["carbon"], max_tokens: 4, on_overflow: fail }}
  context ctx_sol {{ include: ["sol"], max_tokens: 4, on_overflow: fail }}
  context ctx_ergo {{ include: ["ergo"], max_tokens: 4, on_overflow: fail }}
  step panel = parallel(max_concurrency: 6, fail_fast: false) {{{arms}}}
  outputs {{ ok: panel.sol.summary }}
}}
"#
        );
        let dir = tempdir().unwrap();
        let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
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
        let behaviors = BTreeMap::from([(
            "sol".into(),
            JobBehavior::BlockUntilCallCancelled {
                max_wait_ms: 30_000,
            },
        )]);
        let host = ConcurrencyHost::new(trust, &pin, 0, behaviors);
        // Mirror `af lang start` (`execute_admitted`): `afl.env.toml` declares all 3 providers
        // in `env`, while `ExecutionPolicy.providers` only pins `local` (unconfigured adapters
        // for `gemini_carbon` / `pi_kimi` fail with `AdapterUnavailable`).
        let env = json!({
            "local": "local",
            "gemini_carbon": "gemini_carbon",
            "pi_kimi": "pi_kimi",
        });
        let admitted = afl_engine::reducer::execution::AdmittedExecution {
            run: &ctx,
            inputs: &json!({}),
            policy: &json!({}),
            env: &env,
            execution: &pin,
        };
        let started = Instant::now();
        let err = prog
            .execute_admitted(&mut store, admitted, &host)
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "blocking_first={blocking_first}: preflight must fail immediately without blocking on sol"
        );
        assert!(
            matches!(err, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"),
            "blocking_first={blocking_first}: expected AdapterUnavailable, got: {err:?}"
        );
        assert!(
            host.dispatched().is_empty(),
            "blocking_first={blocking_first}: blocking sibling sol must never be dispatched, got: {:?}",
            host.dispatched()
        );
        assert_eq!(
            count_effects(&dir.path().join("store.sqlite")),
            0,
            "blocking_first={blocking_first}: zero effects rows must be written"
        );

        // Resume on the exact same run_id & Store returns the exact same AdapterUnavailable cleanly.
        let started_resume = Instant::now();
        let resume_err = prog
            .execute_admitted(&mut store, admitted, &host)
            .unwrap_err();
        assert!(started_resume.elapsed() < Duration::from_secs(2));
        assert!(
            matches!(resume_err, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"),
            "blocking_first={blocking_first}: resume must return AdapterUnavailable, got: {resume_err:?}"
        );
        assert!(host.dispatched().is_empty());
        assert_eq!(count_effects(&dir.path().join("store.sqlite")), 0);
    }

    // 2. Provider IS pinned in ExecutionPolicy, but Host::adapter() returns AdapterUnavailable:
    //    preflight must still reject immediately with 0 dispatches and 0 effects.
    const PINNED_HOST_MISSING: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent sol {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing_live {
    provider: env.missing_live
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_sol { include: ["sol"], max_tokens: 4, on_overflow: fail }
  context ctx_missing { include: ["missing"], max_tokens: 4, on_overflow: fail }
  step panel = parallel(max_concurrency: 2, fail_fast: false) {
    sol: agent.run(agent: sol, context: ctx_sol)
    missing: agent.run(agent: missing_live, context: ctx_missing)
  }
  outputs { ok: panel.sol.summary }
}
"#;
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, mut pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        PINNED_HOST_MISSING,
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
    let local_pin = pin2.providers["local"].clone();
    pin2.providers.insert("missing_live".into(), local_pin);
    let host2 = ConcurrencyHost::new(
        trust2,
        &pin2,
        0,
        BTreeMap::from([(
            "sol".into(),
            JobBehavior::BlockUntilCallCancelled {
                max_wait_ms: 30_000,
            },
        )]),
    )
    .with_unavailable_providers(BTreeSet::from(["missing_live".into()]));
    let env2 = json!({
        "local": "local",
        "missing_live": "missing_live",
    });
    let started2 = Instant::now();
    let err2 = prog2
        .execute_admitted(
            &mut store2,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx2,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env2,
                execution: &pin2,
            },
            &host2,
        )
        .unwrap_err();
    assert!(started2.elapsed() < Duration::from_secs(2));
    assert!(matches!(err2, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert!(host2.dispatched().is_empty());
    assert_eq!(count_effects(&dir2.path().join("store.sqlite")), 0);

    // 3. for_each(..., parallel: 2) with unavailable provider fails fast via preflight with 0 effects.
    const FOREACH_MISSING: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each j in in.jobs with (max_items: 3, parallel: 2) {
    context ctx { include: [j], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: missing, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    let dir3 = tempdir().unwrap();
    let inputs3 = json!({"jobs": ["j1", "j2", "j3"]});
    let (prog3, mut store3, ctx3, pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        FOREACH_MISSING,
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
    let host3 = ConcurrencyHost::new(trust3, &pin3, 0, BTreeMap::new());
    let env3 = json!({
        "local": "local",
        "gemini_carbon": "gemini_carbon",
    });
    let err3 = prog3
        .execute_admitted(
            &mut store3,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx3,
                inputs: &inputs3,
                policy: &json!({}),
                env: &env3,
                execution: &pin3,
            },
            &host3,
        )
        .unwrap_err();
    assert!(matches!(err3, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert!(host3.dispatched().is_empty());
    assert_eq!(count_effects(&dir3.path().join("store.sqlite")), 0);

    // 4. for_each(..., parallel: 2) where provider IS pinned in ExecutionPolicy,
    //    inner `context ctx { include: [j] }` is bound per item, and Host::adapter()
    //    returns AdapterUnavailable -> preflight catches it with 0 dispatches & 0 effects.
    let dir4 = tempdir().unwrap();
    let (prog4, mut store4, ctx4, mut pin4, trust4) = setup_concurrency_run(
        dir4.path(),
        FOREACH_MISSING,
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
    let local_pin4 = pin4.providers["local"].clone();
    pin4.providers.insert("gemini_carbon".into(), local_pin4);
    let host4 = ConcurrencyHost::new(trust4, &pin4, 0, BTreeMap::new())
        .with_unavailable_providers(BTreeSet::from(["gemini_carbon".into()]));
    let err4 = prog4
        .execute_admitted(
            &mut store4,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx4,
                inputs: &inputs3,
                policy: &json!({}),
                env: &env3,
                execution: &pin4,
            },
            &host4,
        )
        .unwrap_err();
    assert!(matches!(err4, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert!(host4.dispatched().is_empty());
    assert_eq!(count_effects(&dir4.path().join("store.sqlite")), 0);
}

#[test]
fn parallel_and_for_each_fail_fast_cancels_in_flight_sibling_without_polluting_host_cancellation_and_runs_cleanup()
 {
    // 1. parallel(max_concurrency: 2, fail_fast: true) with cleanup(on: always):
    //    arm `b` blocks in dispatch watching call.cancellation for 30s;
    //    arm `a` waits until `b` is in dispatch then fails in authorize with Error::Invalid.
    //    Verify: completes in <2s, `b` observes call.cancellation == true, global host.cancellation()
    //    stays false, cleanup(on: always) executes, and arm `a`'s Error::Invalid is returned unmasked!
    const PARALLEL_FAIL_FAST_CLEANUP: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: agent.run(agent: worker, context: ctx_a)
    b: agent.run(agent: worker, context: ctx_b)
  }
  outputs { ok: fan.a.summary }
}
"#;
    let dir1 = tempdir().unwrap();
    let (prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        PARALLEL_FAIL_FAST_CLEANUP,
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
    let host1 = ConcurrencyHost::new(
        trust1,
        &pin1,
        0,
        BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::FailAuthorizeAfterOtherStarts {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started1 = Instant::now();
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
        started1.elapsed() < Duration::from_secs(2),
        "in-flight sibling must cancel promptly on fail_fast instead of blocking 30s"
    );
    assert!(
        matches!(
            err1,
            ReduceError::Invalid("injected mid-flight authorize error")
        ),
        "primary fail_fast error must not be masked by sibling cancel, got: {err1:?}"
    );
    assert!(
        host1.cancelled_observed().contains("arm-b"),
        "arm-b must observe batch-scoped call.cancellation == true"
    );
    assert!(
        !host1.cancellation().load(Ordering::Acquire),
        "global host.cancellation() must remain false so cleanup runs"
    );
    assert!(
        host1.dispatched().contains(&"cleanup-ran".to_string()),
        "cleanup(on: always) must execute after fail_fast sibling cancel, got: {:?}",
        host1.dispatched()
    );

    // 2. parallel(max_concurrency: 2, fail_fast: false) where arm `a` enters a dynamic branch
    //    that hits AdapterUnavailable AFTER arm `b` is already blocked in dispatch for 30s:
    //    run-fatal AdapterUnavailable must cancel in-flight `b` promptly, preserve host.cancellation()
    //    == false, run cleanup(on: always), and return AdapterUnavailable unmasked!
    const PARALLEL_DYNAMIC_UNAVAILABLE: &str = r#"afl 1
subflow dynamic_arm() -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_gate { include: ["gate-a"], max_tokens: 4, on_overflow: fail }
  context ctx_missing { include: ["missing-a"], max_tokens: 4, on_overflow: fail }
  step g = agent.run(agent: worker, context: ctx_gate)
  step picked = branch g.blockers == 0 {
    true => {
      step m = agent.run(agent: missing, context: ctx_missing)
      emit m.summary
    }
    else => { emit "skip" }
  }
  emit picked
}

workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: call dynamic_arm()
    b: agent.run(agent: worker, context: ctx_b)
  }
  outputs { ok: fan.b.summary }
}
"#;
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        PARALLEL_DYNAMIC_UNAVAILABLE,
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
    let host2 = ConcurrencyHost::new(
        trust2,
        &pin2,
        0,
        BTreeMap::from([
            (
                "gate-a".into(),
                JobBehavior::HoldUntilOtherStarts {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let env2 = json!({
        "local": "local",
        "gemini_carbon": "gemini_carbon",
    });
    let started2 = Instant::now();
    let err2 = prog2
        .execute_admitted(
            &mut store2,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx2,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env2,
                execution: &pin2,
            },
            &host2,
        )
        .unwrap_err();
    assert!(started2.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(err2, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"),
        "expected unmasked AdapterUnavailable, got: {err2:?}"
    );
    assert!(host2.cancelled_observed().contains("arm-b"));
    assert!(!host2.cancellation().load(Ordering::Acquire));
    assert!(host2.dispatched().contains(&"cleanup-ran".to_string()));

    // 3. for_each(..., parallel: 2) with cleanup(on: always):
    //    item-1 blocks in dispatch for 30s watching call.cancellation; item-0 fails mid-flight in
    //    authorize after item-1 starts; item-2 is queued and never starts.
    const FOREACH_FAIL_FAST_CLEANUP: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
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
    let inputs3 = json!({"jobs": ["item-0", "item-1", "item-2"]});
    let (prog3, mut store3, ctx3, pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        FOREACH_FAIL_FAST_CLEANUP,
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
    let host3 = ConcurrencyHost::new(
        trust3,
        &pin3,
        0,
        BTreeMap::from([
            (
                "item-0".into(),
                JobBehavior::FailAuthorizeAfterOtherStarts {
                    other_job: "item-1".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "item-1".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started3 = Instant::now();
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
    assert!(started3.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(
            err3,
            ReduceError::Invalid("injected mid-flight authorize error")
        ),
        "for_each primary error must not be masked by sibling cancel, got: {err3:?}"
    );
    assert!(host3.cancelled_observed().contains("item-1"));
    assert!(!host3.dispatched().contains(&"item-2".to_string()));
    assert!(!host3.cancellation().load(Ordering::Acquire));
    assert!(host3.dispatched().contains(&"cleanup-ran".to_string()));

    // 4. parallel(max_concurrency: 2, fail_fast: true) where arm `a` exits with Control::Cancelled
    //    after arm `b` is blocked in dispatch for 30s -> arm `b` cancels promptly, cleanup runs,
    //    and Outcome::Cancelled("arm-a-abort") is returned cleanly!
    const PARALLEL_CANCEL_EXIT_CLEANUP: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_gate { include: ["gate-a"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        step g = agent.run(agent: worker, context: ctx_gate)
        require false else cancel("arm-a-abort")
        emit g.summary
      }
      else => { emit "skip" }
    }
    b: agent.run(agent: worker, context: ctx_b)
  }
  outputs { ok: fan.b.summary }
}
"#;
    let dir4 = tempdir().unwrap();
    let (prog4, mut store4, ctx4, pin4, trust4) = setup_concurrency_run(
        dir4.path(),
        PARALLEL_CANCEL_EXIT_CLEANUP,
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
    let host4 = ConcurrencyHost::new(
        trust4,
        &pin4,
        0,
        BTreeMap::from([
            (
                "gate-a".into(),
                JobBehavior::HoldUntilOtherStarts {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started4 = Instant::now();
    let out4 = prog4
        .execute(
            &mut store4,
            &ctx4.run_id,
            &json!({}),
            &json!({}),
            &pin4,
            &host4,
        )
        .unwrap();
    assert!(started4.elapsed() < Duration::from_secs(2));
    assert_eq!(out4, RunOutcome::Cancelled("arm-a-abort".into()));
    assert!(host4.cancelled_observed().contains("arm-b"));
    assert!(!host4.cancellation().load(Ordering::Acquire));
    assert!(host4.dispatched().contains(&"cleanup-ran".to_string()));
}

#[test]
fn parallel_fail_fast_keeps_in_flight_remote_mutation_uncertain_dispatch_fail_closed() {
    // Durability negative control: if a sibling arm has ALREADY launched a
    // `DispatchKind::RemoteMutation` (`@af/git@1.tag@1`) and then observes batch-scoped
    // cancellation and returns `Connector(Cancelled)`, the reducer MUST NOT mask the
    // ambiguous remote mutation — it must fail closed with `UncertainDispatch`!
    const SOURCE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    target_sha: git.Sha
  }
  limits { max_active_wall: 2h, max_wall: 3h }
  step approve = decide(choice: ["ok", "no"], authorized_choices: ["ok"], quorum: 1 of policy.maintainers, expires: 10m, bind: [in.repo, in.target_sha])
  require approve is "ok" else cancel("declined")
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: call notify.send@1(recipient: policy.maintainers, message: "arm-a", timeout: 1m)
    b: call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 15m)
  }
  outputs { ok: fan.b.commit_sha }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"repo": REPO, "target_sha": SHA});
    let policy = json!({"allowed_repos": [REPO]});
    let fixture = Fixture::new();
    let trust = VerifiedTrust::verify(&fixture.trust_document(), &fixture.anchor(), NOW).unwrap();
    let program = pinned(dir.path(), Some(SOURCE));
    let mut exec_pin = pin(REMOTE, 100);
    exec_pin.run_ceiling = Allowance {
        cost_microusd: 1_000_000,
        tokens: 100,
    };
    exec_pin.operations.insert(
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
    );
    let mut ctx = run(&trust, false);
    ctx.workflow = program.ir().workflow_id.clone();
    let ctx = program
        .execution_context(ctx, &inputs, &policy, &exec_pin)
        .unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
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
    let host = ConcurrencyHost::new(
        trust,
        &exec_pin,
        0,
        BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::FailAuthorizeAfterOtherStarts {
                    other_job: "fk1:fan/b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "fk1:fan/b".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started = Instant::now();
    let err = program
        .execute(&mut store, &ctx.run_id, &inputs, &policy, &exec_pin, &host)
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        host.cancelled_observed().contains("fk1:fan/b"),
        "in-flight remote mutation must observe batch cancellation promptly; err={err:?}, dispatched={:?}",
        host.dispatched()
    );
    assert!(
        matches!(err, ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:fan/b"),
        "in-flight RemoteMutation cancelled mid-dispatch must fail closed as UncertainDispatch, got: {err:?}"
    );
    assert!(!host.cancellation().load(Ordering::Acquire));
}

#[test]
fn parallel_and_for_each_nested_subflow_preflight_catches_unavailable_adapter_without_sibling_dispatch()
 {
    let count_effects = |db: &Path| -> i64 {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM effects", [], |row| row.get(0))
            .unwrap()
    };

    // 1. Nested subflow (outer -> inner -> missing unpinned provider) inside parallel arm,
    //    tested in both arm orders alongside a 30s-blocking sibling `sol`.
    for blocking_first in [false, true] {
        let arms = if blocking_first {
            r#"
    sol: agent.run(agent: sol, context: ctx_sol)
    nested: call outer_flow(tag: "nested-arm")
"#
        } else {
            r#"
    nested: call outer_flow(tag: "nested-arm")
    sol: agent.run(agent: sol, context: ctx_sol)
"#
        };
        let source = format!(
            r#"afl 1
subflow inner_flow(label: Text) -> Text {{
  limits {{ max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }}
  agent missing {{
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_inner {{ include: [label], max_tokens: 4, on_overflow: fail }}
  step r = agent.run(agent: missing, context: ctx_inner)
  emit r.summary
}}

subflow outer_flow(tag: Text) -> Text {{
  limits {{ max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }}
  step sub = call inner_flow(label: tag)
  emit sub
}}

workflow provider_call {{
  limits {{ max_active_wall: 2h, max_wall: 2h, max_cost_usd: 5 }}
  agent sol {{
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }}
  context ctx_sol {{ include: ["sol"], max_tokens: 4, on_overflow: fail }}
  step panel = parallel(max_concurrency: 2, fail_fast: false) {{{arms}}}
  outputs {{ ok: panel.sol.summary }}
}}
"#
        );
        let dir = tempdir().unwrap();
        let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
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
        let host = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(
                "sol".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            )]),
        );
        let env = json!({
            "local": "local",
            "gemini_carbon": "gemini_carbon",
        });
        let admitted = afl_engine::reducer::execution::AdmittedExecution {
            run: &ctx,
            inputs: &json!({}),
            policy: &json!({}),
            env: &env,
            execution: &pin,
        };
        let started = Instant::now();
        let err = prog
            .execute_admitted(&mut store, admitted, &host)
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "blocking_first={blocking_first}: nested subflow preflight must fail without blocking on sol"
        );
        assert!(
            matches!(err, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"),
            "blocking_first={blocking_first}: expected AdapterUnavailable, got: {err:?}"
        );
        assert!(
            host.dispatched().is_empty(),
            "blocking_first={blocking_first}: zero dispatches allowed, got: {:?}",
            host.dispatched()
        );
        assert_eq!(count_effects(&dir.path().join("store.sqlite")), 0);
    }

    // 2. Nested subflow where outer runs a preceding available call `prep`, passes
    //    `prep.summary` dynamically into `inner_flow`, and `inner_flow` uses a pinned
    //    provider whose live `Host::adapter` returns `AdapterUnavailable`:
    //    neither `prep` nor blocking sibling `sol` may dispatch!
    const NESTED_DYNAMIC_LIVE_MISSING: &str = r#"afl 1
subflow inner_flow(prev: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent missing_live {
    provider: env.missing_live
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_inner { include: [prev], max_tokens: 4, on_overflow: fail }
  step bad = agent.run(agent: missing_live, context: ctx_inner)
  emit bad.summary
}

subflow outer_flow(tag: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_prep { include: [tag], max_tokens: 4, on_overflow: fail }
  step prep = agent.run(agent: worker, context: ctx_prep)
  step sub = call inner_flow(prev: prep.summary)
  emit sub
}

workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent sol {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_sol { include: ["sol"], max_tokens: 4, on_overflow: fail }
  step panel = parallel(max_concurrency: 2, fail_fast: false) {
    sol: agent.run(agent: sol, context: ctx_sol)
    nested: call outer_flow(tag: "prep-step")
  }
  outputs { ok: panel.sol.summary }
}
"#;
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, mut pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        NESTED_DYNAMIC_LIVE_MISSING,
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
    let local_pin2 = pin2.providers["local"].clone();
    pin2.providers.insert("missing_live".into(), local_pin2);
    let host2 = ConcurrencyHost::new(
        trust2,
        &pin2,
        0,
        BTreeMap::from([(
            "sol".into(),
            JobBehavior::BlockUntilCallCancelled {
                max_wait_ms: 30_000,
            },
        )]),
    )
    .with_unavailable_providers(BTreeSet::from(["missing_live".into()]));
    let env2 = json!({
        "local": "local",
        "missing_live": "missing_live",
    });
    let started2 = Instant::now();
    let err2 = prog2
        .execute_admitted(
            &mut store2,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx2,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env2,
                execution: &pin2,
            },
            &host2,
        )
        .unwrap_err();
    assert!(started2.elapsed() < Duration::from_secs(2));
    assert!(matches!(err2, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert!(
        host2.dispatched().is_empty(),
        "neither prep nor sol may dispatch when nested subflow fails preflight, got: {:?}",
        host2.dispatched()
    );
    assert_eq!(count_effects(&dir2.path().join("store.sqlite")), 0);

    // 3. Concurrent for_each invoking nested subflows (outer -> inner -> unavailable adapter).
    const FOREACH_NESTED_SUBFLOW: &str = r#"afl 1
subflow inner_flow(label: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_inner { include: [label], max_tokens: 4, on_overflow: fail }
  step bad = agent.run(agent: missing, context: ctx_inner)
  emit bad.summary
}

subflow outer_flow(item: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  step sub = call inner_flow(label: item)
  emit sub
}

workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 3h, max_wall: 3h, max_cost_usd: 5 }
  step results = for_each j in in.jobs with (max_items: 2, parallel: 2) {
    step res = call outer_flow(item: j)
    yield res
  }
  outputs { ordered: results }
}
"#;
    let dir3 = tempdir().unwrap();
    let inputs3 = json!({"jobs": ["j1", "j2"]});
    let (prog3, mut store3, ctx3, pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        FOREACH_NESTED_SUBFLOW,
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
    let host3 = ConcurrencyHost::new(trust3, &pin3, 0, BTreeMap::new());
    let env3 = json!({
        "local": "local",
        "gemini_carbon": "gemini_carbon",
    });
    let err3 = prog3
        .execute_admitted(
            &mut store3,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx3,
                inputs: &inputs3,
                policy: &json!({}),
                env: &env3,
                execution: &pin3,
            },
            &host3,
        )
        .unwrap_err();
    assert!(matches!(err3, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert!(host3.dispatched().is_empty());
    assert_eq!(count_effects(&dir3.path().join("store.sqlite")), 0);
}

#[test]
fn failed_adapter_preflight_skips_preceding_lane_calls_and_runs_cleanup_and_error_hooks() {
    let list_effect_frames = |db: &Path| -> Vec<String> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT frame_key FROM effects ORDER BY frame_key")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
    };

    // 1. Concurrent for_each body: Step 1 = available call (would block 30s if dispatched),
    //    Step 2 = unavailable adapter depending on Step 1 output.
    //    Preflight must return AdapterUnavailable immediately with ZERO dispatches of Step 1,
    //    while still running the workflow's on_error hook and cleanup(on: always).
    const FOREACH_PRECEDING_CALL: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_hook { include: ["hook-second"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  hook on_bad_step on_error(target: second) for provider_call {
    step note = agent.run(agent: available, context: ctx_hook)
  }
  cleanup(on: always) {
    step clean = agent.run(agent: available, context: ctx_clean)
  }
  step results = for_each j in in.jobs with (max_items: 2, parallel: 2) {
    context ctx1 { include: [j], max_tokens: 4, on_overflow: fail }
    step first = agent.run(agent: available, context: ctx1)
    context ctx2 { include: [first.summary], max_tokens: 4, on_overflow: fail }
    step second = agent.run(agent: missing, context: ctx2)
    yield second.summary
  }
  outputs { ordered: results }
}
"#;
    let dir1 = tempdir().unwrap();
    let inputs1 = json!({"jobs": ["job-1", "job-2"]});
    let (prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        FOREACH_PRECEDING_CALL,
        &inputs1,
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
    let host1 = ConcurrencyHost::new(
        trust1,
        &pin1,
        0,
        BTreeMap::from([
            (
                "job-1".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
            (
                "job-2".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let env = json!({
        "local": "local",
        "gemini_carbon": "gemini_carbon",
    });
    let started1 = Instant::now();
    let err1 = prog1
        .execute_admitted(
            &mut store1,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx1,
                inputs: &inputs1,
                policy: &json!({}),
                env: &env,
                execution: &pin1,
            },
            &host1,
        )
        .unwrap_err();
    assert!(
        started1.elapsed() < Duration::from_secs(2),
        "for_each preflight must fail immediately without executing preceding step `first`"
    );
    assert!(matches!(err1, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    let dispatched1 = host1.dispatched();
    assert!(
        !dispatched1.iter().any(|j| j == "job-1" || j == "job-2"),
        "preceding step `first` must NEVER dispatch on preflight failure, got: {dispatched1:?}"
    );
    assert!(
        dispatched1.contains(&"hook-second".to_string()),
        "targeted on_error hook for failing step must run, got: {dispatched1:?}"
    );
    assert!(
        dispatched1.contains(&"cleanup-ran".to_string()),
        "cleanup(on: always) must still execute, got: {dispatched1:?}"
    );
    let frames1 = list_effect_frames(&dir1.path().join("store.sqlite"));
    assert!(
        !frames1
            .iter()
            .any(|f| f.starts_with("fk1:results@") && !f.contains("/$on_error/")),
        "zero for_each iteration body effects may be written, got: {frames1:?}"
    );
    assert!(
        frames1
            .iter()
            .any(|f| f == "fk1:results@0/second/$on_error/$hook/on_bad_step/note"),
        "expected targeted on_error hook frame, got: {frames1:?}"
    );

    // 2. Concurrent parallel subflow arm: arm `a` runs a subflow with
    //    [Step 1 = available call (would block 30s), Step 2 = unavailable adapter],
    //    and sibling arm `b` would also block 30s.
    //    Neither Step 1 in arm `a` nor sibling arm `b` may dispatch, while on_error and
    //    cleanup(on: always) still run cleanly.
    const PARALLEL_SUBFLOW_PRECEDING_CALL: &str = r#"afl 1
subflow two_step(tag: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx1 { include: [tag], max_tokens: 4, on_overflow: fail }
  step first = agent.run(agent: available, context: ctx1)
  context ctx2 { include: [first.summary], max_tokens: 4, on_overflow: fail }
  step second = agent.run(agent: missing, context: ctx2)
  emit second.summary
}

workflow provider_call {
  limits { max_active_wall: 3h, max_wall: 3h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_hook { include: ["hook-second"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  hook on_bad_step on_error(target: second) for provider_call {
    step note = agent.run(agent: available, context: ctx_hook)
  }
  cleanup(on: always) {
    step clean = agent.run(agent: available, context: ctx_clean)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: call two_step(tag: "arm-a-first")
    b: agent.run(agent: available, context: ctx_b)
  }
  outputs { ok: fan.b.summary }
}
"#;
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        PARALLEL_SUBFLOW_PRECEDING_CALL,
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
    let host2 = ConcurrencyHost::new(
        trust2,
        &pin2,
        0,
        BTreeMap::from([
            (
                "arm-a-first".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started2 = Instant::now();
    let err2 = prog2
        .execute_admitted(
            &mut store2,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx2,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env,
                execution: &pin2,
            },
            &host2,
        )
        .unwrap_err();
    assert!(
        started2.elapsed() < Duration::from_secs(2),
        "parallel subflow preflight must fail immediately without running Step 1 or arm b"
    );
    assert!(matches!(err2, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    let dispatched2 = host2.dispatched();
    assert!(
        !dispatched2
            .iter()
            .any(|j| j == "arm-a-first" || j == "arm-b"),
        "neither arm-a Step 1 nor sibling arm-b may dispatch, got: {dispatched2:?}"
    );
    assert!(dispatched2.contains(&"hook-second".to_string()));
    assert!(dispatched2.contains(&"cleanup-ran".to_string()));
    let frames2 = list_effect_frames(&dir2.path().join("store.sqlite"));
    assert!(
        !frames2
            .iter()
            .any(|f| f.starts_with("fk1:fan/") && !f.contains("/$on_error/")),
        "zero parallel arm body effects may be written, got: {frames2:?}"
    );
    assert!(
        frames2
            .iter()
            .any(|f| f == "fk1:fan/a/second/$on_error/$hook/on_bad_step/note"),
        "expected targeted on_error hook frame, got: {frames2:?}"
    );

    // 3. Negative control: when an inner subflow exits early via `require false` BEFORE
    //    a later unavailable adapter call, preflight stops scanning at `require` and does
    //    NOT falsely raise AdapterUnavailable for unreachable code.
    const CONDITIONAL_UNREACHABLE_MISSING: &str = r#"afl 1
subflow guarded_inner() -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  require false else cancel("early-stop")
  emit "unreachable"
}

subflow guarded_outer() -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_bad { include: ["bad"], max_tokens: 4, on_overflow: fail }
  step g = call guarded_inner()
  step bad = agent.run(agent: missing, context: ctx_bad)
  emit bad.summary
}

workflow provider_call {
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: call guarded_outer()
    b: agent.run(agent: available, context: ctx_b)
  }
  outputs { ok: fan.b.summary }
}
"#;
    let dir3 = tempdir().unwrap();
    let (prog3, mut store3, ctx3, pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        CONDITIONAL_UNREACHABLE_MISSING,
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
    let host3 = ConcurrencyHost::new(trust3, &pin3, 0, BTreeMap::new());
    let out3 = prog3
        .execute_admitted(
            &mut store3,
            afl_engine::reducer::execution::AdmittedExecution {
                run: &ctx3,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env,
                execution: &pin3,
            },
            &host3,
        )
        .unwrap();
    assert_eq!(out3, RunOutcome::Cancelled("early-stop".into()));
}

#[test]
fn preflight_failure_preserves_preceding_cleanup_and_obligation_registrations_through_teardown_and_resume()
 {
    // 1. Concurrent for_each(..., parallel: 2) with lane-local `obligation` declared
    //    BEFORE [first = available, second = missing]:
    //    preflight fails fast without dispatching `first`, runs iteration 0's obligation
    //    with its captured state & exact replay frame identity, and never registers
    //    sibling iteration 1's obligation.
    const FOREACH_LANE_OBLIGATION: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each j in in.jobs with (max_items: 2, parallel: 2) {
    let label = j
    obligation lane_ob(on: always) {
      context ctx_o { include: [label], max_tokens: 4, on_overflow: fail }
      step ob_step = agent.run(agent: available, context: ctx_o)
    }
    context ctx1 { include: ["first"], max_tokens: 4, on_overflow: fail }
    step first = agent.run(agent: available, context: ctx1)
    context ctx2 { include: [first.summary], max_tokens: 4, on_overflow: fail }
    step second = agent.run(agent: missing, context: ctx2)
    yield second.summary
  }
  outputs { ordered: results }
}
"#;
    let dir1 = tempdir().unwrap();
    let inputs1 = json!({"jobs": ["job-alpha", "job-beta"]});
    let (prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        FOREACH_LANE_OBLIGATION,
        &inputs1,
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
    let host1 = ConcurrencyHost::new(
        trust1,
        &pin1,
        0,
        BTreeMap::from([(
            "first".into(),
            JobBehavior::BlockUntilCallCancelled {
                max_wait_ms: 30_000,
            },
        )]),
    );
    let env = json!({
        "local": "local",
        "gemini_carbon": "gemini_carbon",
    });
    let started1 = Instant::now();
    let err1 = prog1
        .execute_admitted(
            &mut store1,
            AdmittedExecution {
                run: &ctx1,
                inputs: &inputs1,
                policy: &json!({}),
                env: &env,
                execution: &pin1,
            },
            &host1,
        )
        .unwrap_err();
    assert!(started1.elapsed() < Duration::from_secs(2));
    assert!(matches!(err1, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    let dispatched1 = host1.dispatched();
    assert_eq!(
        dispatched1,
        vec!["job-alpha".to_string()],
        "only failing iteration 0's obligation must run with captured `label` (zero `first` or sibling dispatches)"
    );
    assert_eq!(
        store1
            .obligation_settled(
                &ctx1.run_id,
                &FrameKey::new("fk1:results@0/lane_ob").unwrap()
            )
            .unwrap(),
        Some(true),
        "failing iteration 0 obligation must be registered and settled at its exact replay frame"
    );
    assert_eq!(
        store1
            .obligation_settled(
                &ctx1.run_id,
                &FrameKey::new("fk1:results@1/lane_ob").unwrap()
            )
            .unwrap(),
        None,
        "sibling iteration 1 obligation must NOT be registered"
    );

    // 2. Concurrent parallel(max_concurrency: 2, fail_fast: false) with:
    //    - arm `bad` declaring `cleanup(on: always)` + nested subflow `outer -> inner`
    //      each declaring `obligation(on: always)` BEFORE [first = available, second = missing],
    //    - sibling arm `sib` declaring its own `cleanup(on: always)` + blocking body.
    //    Neither `first` nor sibling `sib` dispatches, sibling `sib`'s cleanup does NOT run,
    //    and arm `bad`'s cleanup and nested obligations run in exact teardown order!
    const PARALLEL_CLEANUP_AND_NESTED_OBLIGATIONS: &str = r#"afl 1
subflow inner_flow(tag: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent missing {
    provider: env.gemini_carbon
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  obligation ob_inner(on: always) {
    context ctx_oi { include: ["ob-inner"], max_tokens: 4, on_overflow: fail }
    step oi = agent.run(agent: available, context: ctx_oi)
  }
  context ctx1 { include: [tag], max_tokens: 4, on_overflow: fail }
  step first = agent.run(agent: available, context: ctx1)
  context ctx2 { include: [first.summary], max_tokens: 4, on_overflow: fail }
  step second = agent.run(agent: missing, context: ctx2)
  emit second.summary
}

subflow outer_flow(tag: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h, max_cost_usd: 2 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  obligation ob_outer(on: always) {
    context ctx_oo { include: ["ob-outer"], max_tokens: 4, on_overflow: fail }
    step oo = agent.run(agent: available, context: ctx_oo)
  }
  step sub = call inner_flow(tag: tag)
  emit sub
}

workflow provider_call {
  limits { max_active_wall: 3h, max_wall: 3h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    sib: branch true {
      true => {
        cleanup(on: always) {
          context ctx_cs { include: ["cleanup-sibling"], max_tokens: 4, on_overflow: fail }
          step cs = agent.run(agent: available, context: ctx_cs)
        }
        context ctx_sb { include: ["sibling-body"], max_tokens: 4, on_overflow: fail }
        step sb = agent.run(agent: available, context: ctx_sb)
        emit sb.summary
      }
      else => { emit "skip" }
    }
    bad: branch true {
      true => {
        let arm_label = "cleanup-arm-bad"
        cleanup(on: always) {
          context ctx_cb { include: [arm_label], max_tokens: 4, on_overflow: fail }
          step cb = agent.run(agent: available, context: ctx_cb)
        }
        step sub = call outer_flow(tag: "inner-first")
        emit sub
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.sib }
}
"#;
    let dir2 = tempdir().unwrap();
    let (prog2, mut store2, ctx2, pin2, trust2) = setup_concurrency_run(
        dir2.path(),
        PARALLEL_CLEANUP_AND_NESTED_OBLIGATIONS,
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
    let host2 = ConcurrencyHost::new(
        trust2,
        &pin2,
        0,
        BTreeMap::from([
            (
                "sibling-body".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
            (
                "inner-first".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    );
    let started2 = Instant::now();
    let err2 = prog2
        .execute_admitted(
            &mut store2,
            AdmittedExecution {
                run: &ctx2,
                inputs: &json!({}),
                policy: &json!({}),
                env: &env,
                execution: &pin2,
            },
            &host2,
        )
        .unwrap_err();
    assert!(started2.elapsed() < Duration::from_secs(2));
    assert!(matches!(err2, ReduceError::AdapterUnavailable(ref op) if op == "@std/agent@1.run@1"));
    assert_eq!(
        host2.dispatched(),
        vec![
            "ob-inner".to_string(),
            "ob-outer".to_string(),
            "cleanup-arm-bad".to_string(),
        ],
        "failing arm's nested obligations (LIFO) + cleanup must run in exact teardown order with zero body/sibling dispatches"
    );

    // 3. Teardown interrupt & resume after preflight failure: parallel arm cleanup is
    //    interrupted mid-teardown by host cancellation (`Error::Deadline` -> stops_teardown,
    //    persisting `BODY_FAILURE_FRAME` + registrations), then resumes in a reopened Store
    //    even after the live adapter becomes available — preserving the saved body failure
    //    and finishing the remaining cleanup step without dispatching body or sibling calls!
    const PAUSED_TEARDOWN_PREFLIGHT: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 3h, max_wall: 3h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent flaky_live {
    provider: env.flaky_live
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_sib { include: ["blocking-sibling"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    sib: agent.run(agent: available, context: ctx_sib)
    bad: branch true {
      true => {
        cleanup(on: always) {
          context ctx_c1 { include: ["cleanup-part-1"], max_tokens: 4, on_overflow: fail }
          step c1 = agent.run(agent: available, context: ctx_c1)
          context ctx_c2 { include: ["cleanup-part-2"], max_tokens: 4, on_overflow: fail }
          step c2 = agent.run(agent: available, context: ctx_c2)
        }
        context ctx1 { include: ["preceding-call"], max_tokens: 4, on_overflow: fail }
        step first = agent.run(agent: available, context: ctx1)
        context ctx2 { include: [first.summary], max_tokens: 4, on_overflow: fail }
        step second = agent.run(agent: flaky_live, context: ctx2)
        emit second.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.sib.summary }
}
"#;
    let dir3 = tempdir().unwrap();
    let inputs3 = json!({});
    let (prog3, mut store3, ctx3, mut pin3, trust3) = setup_concurrency_run(
        dir3.path(),
        PAUSED_TEARDOWN_PREFLIGHT,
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
    let local_pin3 = pin3.providers["local"].clone();
    pin3.providers.insert("flaky_live".into(), local_pin3);
    let env3 = json!({
        "local": "local",
        "flaky_live": "flaky_live",
    });
    let host3_run1 = ConcurrencyHost::new(
        trust3.clone(),
        &pin3,
        0,
        BTreeMap::from([
            (
                "preceding-call".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
            (
                "blocking-sibling".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
            (
                "cleanup-part-1".into(),
                JobBehavior::CancelHostAfterBarrier { hold_ms: 0 },
            ),
        ]),
    )
    .with_unavailable_providers(BTreeSet::from(["flaky_live".into()]));
    let admitted3 = AdmittedExecution {
        run: &ctx3,
        inputs: &inputs3,
        policy: &json!({}),
        env: &env3,
        execution: &pin3,
    };
    let err3_run1 = prog3
        .execute_admitted(&mut store3, admitted3, &host3_run1)
        .unwrap_err();
    assert!(
        matches!(err3_run1, ReduceError::Deadline),
        "host cancel after cleanup-part-1 must interrupt teardown with Deadline, got: {err3_run1:?}"
    );
    assert_eq!(
        host3_run1.dispatched(),
        vec!["cleanup-part-1".to_string()],
        "only cleanup-part-1 may run before teardown interruption (zero body/sibling calls)"
    );
    drop(store3);

    // Reopen Store and resume with `flaky_live` now AVAILABLE and cancellation cleared:
    // teardown must replay the saved body failure and restore the lane cleanup, skipping
    // checkpointed `cleanup-part-1` and running `cleanup-part-2` with zero body dispatches.
    let mut store3_resumed = Store::open(dir3.path().join("store.sqlite")).unwrap();
    let host3_run2 = ConcurrencyHost::new(trust3, &pin3, 0, BTreeMap::new());
    let err3_run2 = prog3
        .execute_admitted(&mut store3_resumed, admitted3, &host3_run2)
        .unwrap_err();
    assert!(
        matches!(
            err3_run2,
            ReduceError::TeardownFailure { ref message, .. }
                if message.contains("required AFL adapter unavailable")
        ),
        "resumed teardown must preserve original preflight body failure, got: {err3_run2:?}"
    );
    assert_eq!(
        host3_run2.dispatched(),
        vec!["cleanup-part-2".to_string()],
        "resumed teardown must finish cleanup-part-2 without re-running cleanup-part-1 or body calls"
    );
}

#[test]
fn independent_run_deadline_and_timeout_are_not_discarded_as_sibling_cancellation() {
    const PARALLEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 1m, max_wall: 1m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: agent.run(agent: worker, context: ctx_a)
    b: agent.run(agent: worker, context: ctx_b)
  }
  outputs { a: fan.a.summary, b: fan.b.summary }
}
"#;
    const FOREACH_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 1m, max_wall: 1m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each j in in.jobs with (max_items: 2, parallel: 2) {
    context ctx { include: [j], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;

    let run_case = |label: &str, is_foreach: bool, b_behavior: JobBehavior| -> ReduceError {
        let dir = tempdir().unwrap();
        let (source, inputs) = if is_foreach {
            (FOREACH_SOURCE, json!({"jobs": ["arm-a", "arm-b"]}))
        } else {
            (PARALLEL_SOURCE, json!({}))
        };
        let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
            &inputs,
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
        // arm-a fails pre-launch with ordinary Error::Invalid (prio 2) after a brief delay
        // so arm-b is already running, setting batch_cancel = true.
        let behaviors = BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 40 },
            ),
            ("arm-b".into(), b_behavior),
        ]);
        let host = ConcurrencyHost::new(trust, &pin, 0, behaviors);
        prog.execute(&mut store, &ctx.run_id, &inputs, &json!({}), &pin, &host)
            .expect_err(label)
    };

    for (mode, is_foreach) in [("parallel", false), ("for_each", true)] {
        // 1. Independent run deadline observed right AFTER sibling sets batch_cancel:
        //    Error::Deadline (prio 4) MUST win over sibling's ordinary Error::Invalid (prio 2)!
        let err_deadline = run_case(
            &format!("{mode}_independent_deadline"),
            is_foreach,
            JobBehavior::AdvanceClockPastDeadlineAfterCallCancelled {
                advance_ms: 120_000,
                timeout_ms: 3_000,
            },
        );
        assert!(
            matches!(err_deadline, ReduceError::Deadline),
            "{mode}: independent run deadline must NOT be discarded as sibling cancellation, got: {err_deadline:?}"
        );

        // 2. Independent call timeout (`Connector::TimedOut`) observed AFTER sibling sets
        //    batch_cancel: UncertainDispatch(TimedOut) (prio 5) MUST NOT be discarded!
        let err_timeout = run_case(
            &format!("{mode}_independent_timeout"),
            is_foreach,
            JobBehavior::FailWithTimedOutAfterCallCancelled { timeout_ms: 3_000 },
        );
        assert!(
            matches!(
                err_timeout,
                ReduceError::UncertainDispatch { ref source, .. }
                    if matches!(source.as_ref(), ReduceError::Connector(af_connector::Error::TimedOut))
            ),
            "{mode}: independent call timeout must NOT be discarded as sibling cancellation, got: {err_timeout:?}"
        );

        // 3. Negative control: when the run clock is NOT expired and arm-b cancels purely
        //    because of sibling batch_cancel (`Connector::Cancelled`), arm-a's ordinary
        //    Error::Invalid MUST remain the primary returned error.
        let err_consequential = run_case(
            &format!("{mode}_genuine_sibling_cancel"),
            is_foreach,
            JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
        );
        assert!(
            matches!(
                err_consequential,
                ReduceError::Invalid("injected delayed pre-launch failure")
            ),
            "{mode}: genuine sibling cancellation must still preserve primary Error::Invalid, got: {err_consequential:?}"
        );
    }
}

#[test]
fn preflight_checks_live_adapter_and_pin_for_granted_and_endorsed_remote_mutations() {
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let mismatched_pin = OperationPin {
        adapter_digest: digest('f'),
        authority_instance_id: "concurrency-git-drifted".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let list_effect_frames = |db: &Path| -> Vec<String> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT frame_key FROM effects ORDER BY frame_key")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
    };

    // 1. Endorsed remote mutation (`endorse_with: approve`) in a concurrent `parallel`
    //    arm following a preceding available call, AND as a direct `parallel` arm alongside
    //    a blocking sibling: preflight MUST reject both unavailable AND pin-mismatched live
    //    adapters with ZERO preceding or sibling dispatches!
    const ENDORSED_PARALLEL_PRECEDING: &str = r#"afl 1
import "@af/git@1" as git
workflow tag_release {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    target_sha: git.Sha
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_first { include: ["job-1"], max_tokens: 4, on_overflow: fail }
  context ctx_sib { include: ["blocking-sibling"], max_tokens: 4, on_overflow: fail }
  step approve = decide(choice: ["ok", "no"], authorized_choices: ["ok"], quorum: 1 of policy.maintainers, expires: 2m, bind: [in.repo, in.target_sha])
  require approve is "ok" else cancel("declined")
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    sib: agent.run(agent: worker, context: ctx_sib)
    tag: branch true {
      true => {
        step first = agent.run(agent: worker, context: ctx_first)
        step push_tag = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 1m)
        emit push_tag.commit_sha
      }
      else => { emit in.target_sha }
    }
  }
  outputs { commit_sha: fan.tag }
}
"#;
    const ENDORSED_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
workflow tag_release {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    target_sha: git.Sha
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_sib { include: ["blocking-sibling"], max_tokens: 4, on_overflow: fail }
  step approve = decide(choice: ["ok", "no"], authorized_choices: ["ok"], quorum: 1 of policy.maintainers, expires: 2m, bind: [in.repo, in.target_sha])
  require approve is "ok" else cancel("declined")
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    sib: agent.run(agent: worker, context: ctx_sib)
    tag: call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 1m)
  }
  outputs { commit_sha: fan.tag.commit_sha }
}
"#;

    // 2. Grant-authorized remote mutation (`grant: tag_grant`) in concurrent `for_each`
    //    following a preceding available call, AND in concurrent `parallel` alongside a
    //    blocking sibling.
    const GRANTED_FOREACH: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    job_names: List<Text>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step results = for_each j in policy.job_names with (max_items: 2, parallel: 2) {
    step first = call notify.send@1(recipient: policy.maintainers, message: j, timeout: 1m)
    step tag = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    yield tag.commit_sha
  }
  outputs { tags: results }
}
"#;
    const GRANTED_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
workflow tag_release {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_sib { include: ["blocking-sibling"], max_tokens: 4, on_overflow: fail }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    sib: agent.run(agent: worker, context: ctx_sib)
    tag: call git.tag@1(repo: in.repo, sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", grant: tag_grant, timeout: 1m)
  }
  outputs { commit_sha: fan.tag.commit_sha }
}
"#;

    let cases = [
        (
            "endorsed_parallel_preceding",
            ENDORSED_PARALLEL_PRECEDING,
            json!({"repo": REPO, "target_sha": SHA}),
            "fk1:fan/",
        ),
        (
            "endorsed_parallel",
            ENDORSED_PARALLEL,
            json!({"repo": REPO, "target_sha": SHA}),
            "fk1:fan/",
        ),
        (
            "granted_foreach",
            GRANTED_FOREACH,
            json!({"repo": REPO}),
            "fk1:results@",
        ),
        (
            "granted_parallel",
            GRANTED_PARALLEL,
            json!({"repo": REPO}),
            "fk1:fan/",
        ),
    ];

    let policy = json!({
        "allowed_repos": [REPO],
        "job_names": ["job-1", "job-2"],
        "target_sha": SHA,
    });
    let env = json!({"local": "local"});

    for (label, source, inputs, barrier_prefix) in cases {
        for mismatch in [false, true] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let scope_keys = if label == "granted_foreach" {
                r#"["repo", "sha"]"#
            } else {
                r#"["repo"]"#
            };
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/agent@1.run@1", "@std/control@1.issue_grant@1"]"#,
                )
                + &format!(
                    r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 2
scope_keys = {scope_keys}
"#
                );
            let trust_doc = fixture.sign_trust(&body);
            let trust = VerifiedTrust::verify(&trust_doc, &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::from([(
                    "local".into(),
                    OperationPin {
                        adapter_digest: digest('3'),
                        authority_instance_id: "concurrency-provider".into(),
                        kind: DispatchKind::Provider,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 10,
                        },
                    },
                )]),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let mut store = Store::create(dir.path().join("store_pinned.sqlite")).unwrap();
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

            let behaviors = BTreeMap::from([
                (
                    "job-1".into(),
                    JobBehavior::BlockUntilCallCancelled {
                        max_wait_ms: 30_000,
                    },
                ),
                (
                    "job-2".into(),
                    JobBehavior::BlockUntilCallCancelled {
                        max_wait_ms: 30_000,
                    },
                ),
                (
                    "blocking-sibling".into(),
                    JobBehavior::BlockUntilCallCancelled {
                        max_wait_ms: 30_000,
                    },
                ),
            ]);
            let host = if mismatch {
                ConcurrencyHost::new(trust, &pin, 0, behaviors).with_mismatched_operations(
                    BTreeMap::from([(REMOTE.into(), mismatched_pin.clone())]),
                )
            } else {
                ConcurrencyHost::new(trust, &pin, 0, behaviors)
                    .with_unavailable_operations(BTreeSet::from([REMOTE.into()]))
            };
            let started = Instant::now();
            let err = prog
                .execute_admitted(
                    &mut store,
                    AdmittedExecution {
                        run: &ctx,
                        inputs: &inputs,
                        policy: &policy,
                        env: &env,
                        execution: &pin,
                    },
                    &host,
                )
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{label} mismatch={mismatch}: preflight must fail fast without blocking"
            );
            if mismatch {
                assert!(
                    matches!(
                        err,
                        ReduceError::Invalid("live adapter differs from pinned declaration")
                    ),
                    "{label}: expected pin-mismatch Invalid, got: {err:?}"
                );
            } else {
                assert!(
                    matches!(err, ReduceError::AdapterUnavailable(ref op) if op == REMOTE),
                    "{label}: expected AdapterUnavailable({REMOTE}), got: {err:?}"
                );
            }
            assert!(
                host.dispatched().is_empty(),
                "{label} mismatch={mismatch}: zero preceding or sibling calls may dispatch, got: {:?}",
                host.dispatched()
            );
            let frames = list_effect_frames(&dir.path().join("store_pinned.sqlite"));
            assert!(
                !frames.iter().any(|f| f.starts_with(barrier_prefix)),
                "{label} mismatch={mismatch}: zero barrier effect rows may be written, got: {frames:?}"
            );
        }
    }

    // 3. Publication sink negative control: when `Host::publication(&call)` handles the
    //    remote mutation, preflight must NOT call `Host::adapter(&call)` even if `REMOTE`
    //    is marked unavailable on `Host::adapter`.
    let pub_dir = tempdir().unwrap();
    let pub_inputs = json!({"repo": REPO, "target_sha": SHA});
    let pub_fixture = Fixture::new();
    let pub_body = pub_fixture.trust_body_with_pr_read(false).replace(
        r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
        r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/agent@1.run@1"]"#,
    );
    let pub_trust = VerifiedTrust::verify(
        &pub_fixture.sign_trust(&pub_body),
        &pub_fixture.anchor(),
        NOW,
    )
    .unwrap();
    let pub_prog = pinned(pub_dir.path(), Some(ENDORSED_PARALLEL));
    let pub_pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "concurrency-boot".into(),
            boot_ms: 0,
            utc_lower_ms: NOW,
            utc_upper_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        operations: BTreeMap::from([(REMOTE.into(), remote_pin)]),
        providers: BTreeMap::from([(
            "local".into(),
            OperationPin {
                adapter_digest: digest('3'),
                authority_instance_id: "concurrency-provider".into(),
                kind: DispatchKind::Provider,
                ceiling: Allowance {
                    cost_microusd: 10,
                    tokens: 10,
                },
            },
        )]),
    };
    let pub_ctx = pub_prog
        .execution_context(
            {
                let mut base = run(&pub_trust, false);
                base.workflow = pub_prog.ir().workflow_id.clone();
                base
            },
            &pub_inputs,
            &policy,
            &pub_pin,
        )
        .unwrap();
    let mut pub_store = Store::create(pub_dir.path().join("store_pub.sqlite")).unwrap();
    start(
        &mut pub_store,
        &pub_fixture,
        &pub_ctx,
        &Admission {
            trust: &pub_trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let pub_host = ConcurrencyHost::new(pub_trust, &pub_pin, 0, BTreeMap::new())
        .with_unavailable_operations(BTreeSet::from([REMOTE.into()]))
        .with_publication_operations(BTreeSet::from([REMOTE.into()]));
    let pub_out = pub_prog
        .execute_admitted(
            &mut pub_store,
            AdmittedExecution {
                run: &pub_ctx,
                inputs: &pub_inputs,
                policy: &policy,
                env: &env,
                execution: &pub_pin,
            },
            &pub_host,
        )
        .unwrap();
    assert_eq!(pub_out, RunOutcome::Succeeded(json!({"commit_sha": SHA})));
    assert_eq!(pub_host.dispatched(), vec!["blocking-sibling".to_string()]);
}

#[test]
fn checkpointed_barrier_reads_are_restored_across_resume_and_reject_sibling_writes() {
    use afl_engine::storage::MemoryScopeKey;

    // 1. Direct `kv.get` arm checkpoints on Run 1 while sibling arm `b` fails BEFORE its
    //    deferred `kv.put` (barrier does not join). On Run 2 (reopened Store), arm `a`
    //    replays from its structural checkpoint and arm `b` executes `kv.put` on the same
    //    KV memory -> MUST STILL fail closed with the exact cross-lane conflict error!
    const DIRECT_KV_RESUME: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  memory kv_write : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory kv_read : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  context ctx_gate { include: ["gate-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: call kv_read.get(key: frame_key(), timeout: 1m)
    b: branch true {
      true => {
        let k = frame_key()
        step gate = agent.run(agent: worker, context: ctx_gate)
        step w = call kv_write.put(key: k, value: "from-b", timeout: 1m)
        emit gate.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.b }
}
"#;
    let dir1 = tempdir().unwrap();
    let (mut prog1, mut store1, ctx1, pin1, trust1) = setup_concurrency_run(
        dir1.path(),
        DIRECT_KV_RESUME,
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
    let get_op1 = prog1
        .ir_mut()
        .opcodes
        .iter_mut()
        .find(|op| op.operands["operation"] == "@std/memory@1.kv.get@1")
        .expect("direct kv.get");
    get_op1.operands["memory"] = json!("kv_write");

    let host1_run1 = ConcurrencyHost::new(
        trust1.clone(),
        &pin1,
        0,
        BTreeMap::from([(
            "gate-b".into(),
            JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 80 },
        )]),
    );
    let err1_run1 = prog1
        .execute(
            &mut store1,
            &ctx1.run_id,
            &json!({}),
            &json!({}),
            &pin1,
            &host1_run1,
        )
        .unwrap_err();
    assert!(
        matches!(
            err1_run1,
            ReduceError::Invalid("injected delayed pre-launch failure")
        ),
        "Run 1 must stop before arm b writes, got: {err1_run1:?}"
    );
    assert!(
        store1
            .checkpoint(&ctx1.run_id, &FrameKey::new("fk1:fan/a").unwrap())
            .unwrap()
            .is_some(),
        "arm a direct kv.get must be checkpointed after Run 1"
    );
    assert!(
        store1
            .checkpoint(&ctx1.run_id, &FrameKey::new("fk1:fan").unwrap())
            .unwrap()
            .is_none(),
        "parallel barrier must NOT be checkpointed after Run 1"
    );
    drop(store1);

    // Reopen Store on Run 2: arm `a` replays `fk1:fan/a` via `checkpointed_frame`,
    // arm `b` completes `gate-b` and writes `kv_write` -> MUST reject!
    let mut store1_run2 = Store::open(dir1.path().join("store.sqlite")).unwrap();
    let host1_run2 = ConcurrencyHost::new(trust1, &pin1, 0, BTreeMap::new());
    let err1_run2 = prog1
        .execute(
            &mut store1_run2,
            &ctx1.run_id,
            &json!({}),
            &json!({}),
            &pin1,
            &host1_run2,
        )
        .unwrap_err();
    assert!(
        matches!(
            err1_run2,
            ReduceError::Invalid(msg)
                if msg.contains("cannot read memory inside a concurrent barrier with uncommitted deferred writes")
        ),
        "Run 2 resume must still reject cross-lane KV read vs write conflict, got: {err1_run2:?}"
    );
    let scope1 = MemoryScopeKey::for_run(&ctx1.run_id).unwrap();
    assert!(
        store1_run2
            .memory_kv_entries(&scope1, "kv_write")
            .unwrap()
            .is_empty(),
        "deferred KV put must NOT commit on resumed cross-lane conflict"
    );

    // 2. Composite branch/subflow arm containing `kv.get`, `event_log.recent`, AND agent
    //    `memory` snapshot checkpoints on Run 1 while sibling fails pre-write; reopened
    //    Store Run 2 replays the composite arm from checkpoint (zero re-dispatch) and STILL
    //    rejects sibling writes across all three read categories!
    for (case_label, use_event_log, use_snapshot) in [
        ("composite_kv_read_resume", false, false),
        ("composite_event_read_resume", true, false),
        ("composite_agent_snapshot_resume", false, true),
    ] {
        let source = if use_snapshot {
            r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory mem_write : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory mem_read : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  agent snap_agent {
    provider: env.local
    read_only: true
    timeout: 30s
    memory: [mem_read]
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a-done"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["gate-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: branch true {
      true => {
        step snap = agent.run(agent: snap_agent, context: ctx_a)
        emit snap.summary
      }
      else => { emit "skip" }
    }
    b: branch true {
      true => {
        let k = frame_key()
        step gate = agent.run(agent: worker, context: ctx_b)
        step w = call mem_write.put(key: k, value: "v", timeout: 1m)
        emit gate.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.b }
}
"#
        } else if use_event_log {
            r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory mem_write : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  memory mem_read : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a-done"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["gate-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: branch true {
      true => {
        step r = call mem_read.recent(limit: 5, timeout: 1m)
        step done = agent.run(agent: worker, context: ctx_a)
        emit done.summary
      }
      else => { emit "skip" }
    }
    b: branch true {
      true => {
        step gate = agent.run(agent: worker, context: ctx_b)
        step w = call mem_write.append_entry(idempotency_key: frame_key(), entry: "e", timeout: 1m)
        emit gate.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.b }
}
"#
        } else {
            r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory mem_write : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory mem_read : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a-done"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["gate-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: branch true {
      true => {
        let k = frame_key()
        step r = call mem_read.get(key: k, timeout: 1m)
        step done = agent.run(agent: worker, context: ctx_a)
        emit done.summary
      }
      else => { emit "skip" }
    }
    b: branch true {
      true => {
        let k = frame_key()
        step gate = agent.run(agent: worker, context: ctx_b)
        step w = call mem_write.put(key: k, value: "v", timeout: 1m)
        emit gate.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { ok: fan.b }
}
"#
        };
        let dir = tempdir().unwrap();
        let (mut prog, mut store, ctx, pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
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
        if use_snapshot {
            for op in &mut prog.ir_mut().opcodes {
                if let Some(mems) = op.operands.get_mut("memory").and_then(Value::as_array_mut) {
                    for binding in mems {
                        if binding["path"] == "mem_read" {
                            binding["path"] = json!("mem_write");
                            binding["name"] = json!("mem_write");
                        }
                    }
                }
            }
        } else {
            let target_op = if use_event_log {
                "@std/memory@1.event_log.recent@1"
            } else {
                "@std/memory@1.kv.get@1"
            };
            let read_op = prog
                .ir_mut()
                .opcodes
                .iter_mut()
                .find(|op| op.operands["operation"] == target_op)
                .expect("read op");
            read_op.operands["memory"] = json!("mem_write");
        }

        let host_run1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                "gate-b".into(),
                JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                    other_job: "arm-a-done".into(),
                    timeout_ms: 3_000,
                },
            )]),
        );
        let err_run1 = prog
            .execute(
                &mut store,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &pin,
                &host_run1,
            )
            .unwrap_err();
        assert!(
            matches!(
                err_run1,
                ReduceError::Invalid("injected pre-launch failure")
            ),
            "{case_label}: Run 1 must stop before arm b writes, got: {err_run1:?}"
        );
        assert!(
            store
                .checkpoint(&ctx.run_id, &FrameKey::new("fk1:fan/a").unwrap())
                .unwrap()
                .is_some(),
            "{case_label}: arm a must be checkpointed after Run 1"
        );
        drop(store);

        // Reopen Store and resume: arm `a` replays from `fk1:fan/a` with ZERO re-dispatch
        // of `arm-a-done`, and arm `b` executes its deferred write -> MUST fail closed!
        let mut store_run2 = Store::open(dir.path().join("store.sqlite")).unwrap();
        let host_run2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
        let err_run2 = prog
            .execute(
                &mut store_run2,
                &ctx.run_id,
                &json!({}),
                &json!({}),
                &pin,
                &host_run2,
            )
            .unwrap_err();
        let expected_substr = if use_snapshot {
            "cannot snapshot memory inside a concurrent barrier with uncommitted deferred writes"
        } else {
            "cannot read memory inside a concurrent barrier with uncommitted deferred writes"
        };
        assert!(
            matches!(err_run2, ReduceError::Invalid(msg) if msg.contains(expected_substr)),
            "{case_label}: resumed Run 2 must fail closed with `{expected_substr}`, got: {err_run2:?}"
        );
        assert!(
            !host_run2.dispatched().contains(&"arm-a-done".to_string()),
            "{case_label}: arm a must replay from checkpoint without re-dispatching, got: {:?}",
            host_run2.dispatched()
        );
        let scope = MemoryScopeKey::for_run(&ctx.run_id).unwrap();
        if use_event_log {
            assert!(
                store_run2
                    .memory_event_log_ordered(&scope, "mem_write")
                    .unwrap()
                    .is_empty(),
                "{case_label}: deferred event_log append must not commit on resumed conflict"
            );
        } else {
            assert!(
                store_run2
                    .memory_kv_entries(&scope, "mem_write")
                    .unwrap()
                    .is_empty(),
                "{case_label}: deferred kv put must not commit on resumed conflict"
            );
        }
    }

    // 3. Positive control: same-lane read-then-write checkpointed across crash/resume with
    //    NO sibling write to that memory replays cleanly without a false self-conflict!
    const SAME_LANE_RESUME_OK: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 15m, max_wall: 15m, max_cost_usd: 1 }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a-done"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["gate-b"], max_tokens: 4, on_overflow: fail }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    a: branch true {
      true => {
        let k = frame_key()
        step r = call kv.get(key: k, timeout: 1m)
        step w = call kv.put(key: k, value: "self-ok", timeout: 1m)
        step done = agent.run(agent: worker, context: ctx_a)
        emit done.summary
      }
      else => { emit "skip" }
    }
    b: branch true {
      true => {
        step gate = agent.run(agent: worker, context: ctx_b)
        emit gate.summary
      }
      else => { emit "skip" }
    }
  }
  outputs { a: fan.a, b: fan.b }
}
"#;
    let dir_ok = tempdir().unwrap();
    let (prog_ok, mut store_ok, ctx_ok, pin_ok, trust_ok) = setup_concurrency_run(
        dir_ok.path(),
        SAME_LANE_RESUME_OK,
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
    let host_ok_1 = ConcurrencyHost::new(
        trust_ok.clone(),
        &pin_ok,
        0,
        BTreeMap::from([(
            "gate-b".into(),
            JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                other_job: "arm-a-done".into(),
                timeout_ms: 3_000,
            },
        )]),
    );
    assert!(
        prog_ok
            .execute(
                &mut store_ok,
                &ctx_ok.run_id,
                &json!({}),
                &json!({}),
                &pin_ok,
                &host_ok_1
            )
            .is_err()
    );
    drop(store_ok);

    let mut store_ok_2 = Store::open(dir_ok.path().join("store.sqlite")).unwrap();
    let host_ok_2 = ConcurrencyHost::new(trust_ok, &pin_ok, 0, BTreeMap::new());
    let out_ok = prog_ok
        .execute(
            &mut store_ok_2,
            &ctx_ok.run_id,
            &json!({}),
            &json!({}),
            &pin_ok,
            &host_ok_2,
        )
        .unwrap();
    assert_eq!(
        out_ok,
        RunOutcome::Succeeded(json!({"a": "arm-a-done", "b": "gate-b"}))
    );
    let scope_ok = MemoryScopeKey::for_run(&ctx_ok.run_id).unwrap();
    assert_eq!(
        store_ok_2.memory_kv_entries(&scope_ok, "kv").unwrap().len(),
        1,
        "same-lane read-then-write must commit cleanly across resume"
    );
}

#[test]
fn independent_adapter_deadline_before_call_timeout_after_batch_cancel_is_not_discarded() {
    const PARALLEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: agent.run(agent: worker, context: ctx_a)
    b: agent.run(agent: worker, context: ctx_b)
  }
  outputs { a: fan.a.summary, b: fan.b.summary }
}
"#;
    const FOREACH_SOURCE: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step results = for_each j in in.jobs with (max_items: 2, parallel: 2) {
    context ctx { include: [j], max_tokens: 4, on_overflow: fail }
    step r = agent.run(agent: worker, context: ctx)
    yield r.summary
  }
  outputs { ordered: results }
}
"#;
    const NESTED_PARALLEL_SOURCE: &str = r#"afl 1
workflow provider_call {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  agent worker {
    provider: env.local
    read_only: true
    timeout: 30s
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx_a { include: ["arm-a"], max_tokens: 4, on_overflow: fail }
  context ctx_b { include: ["arm-b"], max_tokens: 4, on_overflow: fail }
  context ctx_c { include: ["arm-c"], max_tokens: 4, on_overflow: fail }
  context ctx_clean { include: ["cleanup-ran"], max_tokens: 4, on_overflow: fail }
  cleanup(on: always) {
    step c = agent.run(agent: worker, context: ctx_clean)
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    a: agent.run(agent: worker, context: ctx_a)
    inner: parallel(max_concurrency: 2, fail_fast: true) {
      b: agent.run(agent: worker, context: ctx_b)
      c: agent.run(agent: worker, context: ctx_c)
    }
  }
  outputs { a: outer.a.summary, b: outer.inner.b.summary }
}
"#;

    // 1 & 2. Both `parallel` and `for_each`: arm-a fails pre-launch with ordinary Error::Invalid
    //    (setting batch_cancel = true); arm-b is already in dispatch with 30s timeout and clock
    //    NOT expired, and returns an independent adapter `Error::Deadline` AFTER batch_cancel is
    //    set and WELL BEFORE `call.timeout` elapses. Error::Deadline MUST NOT be classified as
    //    consequential sibling cancellation, MUST win over arm-a's Error::Invalid, and MUST stop
    //    teardown (`cleanup-ran` must NOT execute)!
    for (mode, source, inputs) in [
        ("parallel", PARALLEL_SOURCE, json!({})),
        (
            "for_each",
            FOREACH_SOURCE,
            json!({"jobs": ["arm-a", "arm-b"]}),
        ),
        ("nested_parallel", NESTED_PARALLEL_SOURCE, json!({})),
    ] {
        let dir = tempdir().unwrap();
        let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
            &inputs,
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
        let mut behaviors = BTreeMap::from([
            (
                "arm-a".into(),
                JobBehavior::FailAuthorizeAfterOtherStarts {
                    other_job: "arm-b".into(),
                    timeout_ms: 3_000,
                },
            ),
            (
                "arm-b".into(),
                JobBehavior::FailWithIndependentDeadlineAfterCallCancelled { timeout_ms: 3_000 },
            ),
        ]);
        if mode == "nested_parallel" {
            behaviors.insert(
                "arm-c".into(),
                JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
            );
        }
        let host = ConcurrencyHost::new(trust, &pin, 0, behaviors);
        let err = prog
            .execute(&mut store, &ctx.run_id, &inputs, &json!({}), &pin, &host)
            .unwrap_err();
        assert!(
            matches!(err, ReduceError::Deadline)
                || matches!(
                    err,
                    ReduceError::UncertainDispatch { ref source, .. }
                        if matches!(source.as_ref(), ReduceError::Deadline)
                ),
            "{mode}: independent adapter Error::Deadline before call.timeout must NOT be discarded as sibling cancel, got: {err:?}"
        );
        assert!(
            !host.dispatched().contains(&"cleanup-ran".to_string()),
            "{mode}: independent Error::Deadline stops teardown; cleanup must NOT run, got: {:?}",
            host.dispatched()
        );
    }
}

#[test]
fn for_each_preflight_on_resume_preserves_completed_iteration_registrations_and_excludes_unexecuted()
 {
    // Concurrent `for_each(..., parallel: 2)` over 3 items:
    //   - Run 1: `flaky_live` is AVAILABLE. Iteration 0 completes & checkpoints both `s1` and `s2`
    //     (registering `iter_ob` and `iter_drain`), while iteration 1 triggers host cancellation
    //     after iteration 0 finishes (`stops_teardown()`, simulating crash mid-for_each) so
    //     iteration 2 NEVER executes and teardown has NOT run yet!
    //   - Run 2 (reopened Store): `flaky_live` is now UNAVAILABLE!
    //     Preflight catches `flaky_live` on iteration 1 (`s2` not checkpointed), MUST carry BOTH
    //     completed iteration 0's AND failing iteration 1's obligations & drain hooks into teardown
    //     WITHOUT dispatching iteration 1's `s1` or iteration 2's `s1`, and MUST exclude unexecuted
    //     iteration 2's registrations!
    //   - Run 2 interrupts teardown after iteration 0's obligation runs (`CancelHostAfterBarrier`),
    //     then Run 3 (reopened Store, `flaky_live` available again) finishes teardown cleanly,
    //     verifying SavedBodyFailure preserved both iteration 0 & 1 registrations across interrupt!
    const FOREACH_RESUME_PREFLIGHT: &str = r#"afl 1
workflow provider_call {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  agent available {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  agent flaky_live {
    provider: env.flaky_live
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  step results = for_each j in in.jobs with (max_items: 3, parallel: 2) {
    let label = j
    obligation iter_ob(on: always) {
      context ctx_ob { include: [label], max_tokens: 4, on_overflow: fail }
      step ob = agent.run(agent: available, context: ctx_ob)
    }
    hook iter_drain on_drain() for provider_call {
      context ctx_dh { include: [label], max_tokens: 4, on_overflow: fail }
      step dh = agent.run(agent: available, context: ctx_dh)
    }
    context ctx1 { include: [j], max_tokens: 4, on_overflow: fail }
    step s1 = agent.run(agent: available, context: ctx1)
    context ctx2 { include: ["second-step"], max_tokens: 4, on_overflow: fail }
    step s2 = agent.run(agent: flaky_live, context: ctx2)
    yield s2.summary
  }
  outputs { ordered: results }
}
"#;
    let dir = tempdir().unwrap();
    let inputs = json!({"jobs": ["iter-0", "iter-1", "iter-2"]});
    let (prog, mut store, ctx, mut pin, trust) = setup_concurrency_run(
        dir.path(),
        FOREACH_RESUME_PREFLIGHT,
        &inputs,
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
    let local_pin = pin.providers["local"].clone();
    pin.providers.insert("flaky_live".into(), local_pin);
    let env = json!({
        "local": "local",
        "flaky_live": "flaky_live",
    });
    let admitted = AdmittedExecution {
        run: &ctx,
        inputs: &inputs,
        policy: &json!({}),
        env: &env,
        execution: &pin,
    };

    // Run 1: iteration 0 completes `s1` and `s2`; iteration 1 cancels host in authorize after
    // `second-step` finishes (simulating SIGTERM/crash before teardown and before iteration 2).
    let host_run1 = ConcurrencyHost::new(
        trust.clone(),
        &pin,
        0,
        BTreeMap::from([(
            "iter-1".into(),
            JobBehavior::CancelHostInAuthorizeAfterOtherFinishes {
                other_job: "second-step".into(),
                timeout_ms: 3_000,
            },
        )]),
    );
    let err1 = prog
        .execute_admitted(&mut store, admitted, &host_run1)
        .unwrap_err();
    assert!(matches!(err1, ReduceError::Deadline), "Run 1: {err1:?}");
    assert!(
        store
            .checkpoint(&ctx.run_id, &FrameKey::new("fk1:results@0/s2").unwrap())
            .unwrap()
            .is_some(),
        "iteration 0 must be fully checkpointed after Run 1"
    );
    assert!(
        store
            .checkpoint(&ctx.run_id, &FrameKey::new("fk1:results@1/s1").unwrap())
            .unwrap()
            .is_none(),
        "iteration 1 must NOT be checkpointed after Run 1"
    );
    assert!(
        store
            .checkpoint(&ctx.run_id, &FrameKey::new("fk1:results@2/s1").unwrap())
            .unwrap()
            .is_none(),
        "iteration 2 must NEVER have started on Run 1"
    );
    assert_eq!(
        store
            .obligation_settled(
                &ctx.run_id,
                &FrameKey::new("fk1:results@0/iter_ob").unwrap()
            )
            .unwrap(),
        Some(false),
        "iteration 0 obligation must be unsettled before teardown"
    );
    assert_eq!(
        store
            .obligation_settled(
                &ctx.run_id,
                &FrameKey::new("fk1:results@2/iter_ob").unwrap()
            )
            .unwrap(),
        None,
        "iteration 2 obligation must NOT be registered on Run 1"
    );
    drop(store);

    // Run 2 (reopened Store): `flaky_live` is now unavailable -> iteration 1 fails preflight.
    // Interrupt teardown mid-way (host cancel right after iteration 1's obligation runs) so
    // `SavedBodyFailure` must persist both iteration 0 and iteration 1 registrations!
    let mut store2 = Store::open(dir.path().join("store.sqlite")).unwrap();
    let host_run2 = ConcurrencyHost::new(
        trust.clone(),
        &pin,
        0,
        BTreeMap::from([
            (
                "iter-1".into(),
                JobBehavior::CancelHostAfterBarrier { hold_ms: 0 },
            ),
            (
                "iter-2".into(),
                JobBehavior::BlockUntilCallCancelled {
                    max_wait_ms: 30_000,
                },
            ),
        ]),
    )
    .with_unavailable_providers(BTreeSet::from(["flaky_live".into()]));
    let err2 = prog
        .execute_admitted(&mut store2, admitted, &host_run2)
        .unwrap_err();
    assert!(
        matches!(err2, ReduceError::Deadline),
        "Run 2 must pause teardown cleanly on Deadline, got: {err2:?}"
    );
    assert!(
        store2
            .checkpoint(&ctx.run_id, &FrameKey::new("fk1:results@1/s1").unwrap())
            .unwrap()
            .is_none(),
        "iteration 1 body step s1 must NOT execute during preflight failure"
    );
    drop(store2);

    // Run 3 (reopened Store, `flaky_live` available again): finishes resumed teardown, settling
    // BOTH completed iteration 0 AND failing iteration 1 obligations & drain hooks while NEVER
    // executing iteration 2's obligation/drain hook or body steps!
    let mut store3 = Store::open(dir.path().join("store.sqlite")).unwrap();
    let host_run3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
    let err3 = prog
        .execute_admitted(&mut store3, admitted, &host_run3)
        .unwrap_err();
    assert!(
        matches!(
            err3,
            ReduceError::TeardownFailure { ref message, .. }
                if message.contains("required AFL adapter unavailable")
        ),
        "Run 3 must replay original preflight body failure after finishing teardown, got: {err3:?}"
    );
    assert_eq!(
        store3
            .obligation_settled(
                &ctx.run_id,
                &FrameKey::new("fk1:results@0/iter_ob").unwrap()
            )
            .unwrap(),
        Some(true),
        "completed iteration 0's obligation MUST settle in teardown"
    );
    assert_eq!(
        store3
            .obligation_settled(
                &ctx.run_id,
                &FrameKey::new("fk1:results@1/iter_ob").unwrap()
            )
            .unwrap(),
        Some(true),
        "failing iteration 1's obligation MUST settle in teardown"
    );
    assert_eq!(
        store3
            .obligation_settled(
                &ctx.run_id,
                &FrameKey::new("fk1:results@2/iter_ob").unwrap()
            )
            .unwrap(),
        None,
        "unexecuted iteration 2's obligation MUST NOT be registered"
    );
    let conn = rusqlite::Connection::open(dir.path().join("store.sqlite")).unwrap();
    let mut stmt = conn
        .prepare("SELECT frame_key FROM effects ORDER BY frame_key")
        .unwrap();
    let frames: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect();
    assert!(
        frames.iter().any(|f| f.contains("results@0/iter_drain/dh")),
        "completed iteration 0's drain hook MUST execute in teardown, got: {frames:?}"
    );
    assert!(
        frames.iter().any(|f| f.contains("results@1/iter_drain/dh")),
        "failing iteration 1's drain hook MUST execute in teardown, got: {frames:?}"
    );
    assert!(
        !frames.iter().any(|f| f.contains("results@2/")),
        "unexecuted iteration 2 MUST have zero effects, got: {frames:?}"
    );
    assert!(
        !frames.iter().any(|f| f == "fk1:results@1/s1"),
        "iteration 1 preceding body step s1 must NEVER dispatch, got: {frames:?}"
    );
}

#[test]
fn reconciling_remote_mutation_cancelled_by_sibling_stays_fail_closed_in_parallel_and_for_each() {
    // Two persisted unresolved `RemoteMutation` launches (`mut_arm` and `mut_sib`)
    // reconcile concurrently in Phase 1 alongside an unlaunched 3rd sibling (`sib_arm`).
    // When `mut_sib` fails in Phase 1 authorization and sets `batch_cancel = true`
    // while `mut_arm` is reconciling (or waiting pre-reconcile in `authorize`), Phase 1
    // MUST stay fail-closed (`UncertainDispatch`), NEVER dispatch `sib_arm`, and NEVER
    // run teardown `cleanup(on: always)`.
    const PARALLEL_RECONCILE_REMOTE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: true) {
    mut_arm: call git.tag@1(repo: in.repo, sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", grant: tag_grant, timeout: 1m)
    mut_sib: call git.tag@1(repo: in.repo, sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", grant: tag_grant, timeout: 1m)
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_RECONCILE_REMOTE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step results = for_each role in policy.roles with (max_items: 3, parallel: 3) {
    step picked = branch role {
      "mut0" => {
        step t0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut0-done"
      }
      "mut1" => {
        step t1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut1-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: results }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "roles": ["mut0", "mut1", "sib"],
        "target_sha": SHA,
    });

    for (mode, source, remote_frame, sibling_remote_frame, scope_keys) in [
        (
            "parallel",
            PARALLEL_RECONCILE_REMOTE,
            "fk1:fan/mut_arm",
            "fk1:fan/mut_sib",
            r#"["repo"]"#,
        ),
        (
            "for_each",
            FOREACH_RECONCILE_REMOTE,
            "fk1:results@0/picked/$arm0/t0",
            "fk1:results@1/picked/$arm1/t1",
            r#"["repo", "sha"]"#,
        ),
    ] {
        for pre_reconcile_cancel in [false, true] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + &format!(
                    r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 2
scope_keys = {scope_keys}
"#
                );
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Both RemoteMutations meet at the pair barrier and time out inside
            // dispatch -> UncertainDispatch leaves both recorded unresolved launches in
            // SQLite while `sibling-job` stays unlaunched and no cleanup runs.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                2,
                BTreeMap::from([
                    (
                        remote_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        sibling_remote_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        "sibling-job".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: remote_frame.into(),
                            timeout_ms: 3_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { .. }),
                "{mode} pre={pre_reconcile_cancel}: Run 1 must stop with UncertainDispatch, got: {err1:?}"
            );
            assert!(
                !host1.dispatched().contains(&"cleanup-ran".to_string()),
                "{mode} pre={pre_reconcile_cancel}: Run 1 cleanup must not run while launches are unresolved"
            );
            drop(store);

            // Run 2 (reopened Store): Phase 1 reconciles `mut_arm` and `mut_sib`
            // concurrently while keeping unlaunched `sibling-job` blocked.
            // When `mut_sib` fails in authorize and cancels `mut_arm` via Phase-1
            // `batch_cancel`, Phase 1 MUST stay fail-closed (`UncertainDispatch`),
            // observe cancellation on `mut_arm`, dispatch ZERO `sibling-job`, and block
            // teardown `cleanup-ran`.
            let mut store2 = Store::open(&db_path).unwrap();
            let behaviors2 = if pre_reconcile_cancel {
                BTreeMap::from([
                    (
                        remote_frame.into(),
                        JobBehavior::WaitCallCancelledInAuthorize { timeout_ms: 3_000 },
                    ),
                    (
                        sibling_remote_frame.into(),
                        JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 30 },
                    ),
                ])
            } else {
                BTreeMap::from([
                    (
                        remote_frame.into(),
                        JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                    ),
                    (
                        sibling_remote_frame.into(),
                        JobBehavior::FailAuthorizeAfterOtherReconciles {
                            other_job: remote_frame.into(),
                            timeout_ms: 3_000,
                        },
                    ),
                ])
            };
            let host2 = ConcurrencyHost::new(trust, &pin, 0, behaviors2);
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            assert!(
                matches!(err2, ReduceError::UncertainDispatch { .. }),
                "{mode} pre={pre_reconcile_cancel}: Phase-1 reconciliation cancelled by sibling launch must stay fail-closed UncertainDispatch, got: {err2:?}"
            );
            assert!(
                host2.cancelled_observed().contains(remote_frame),
                "{mode} pre={pre_reconcile_cancel}: mut_arm must observe Phase-1 batch cancellation, got: {:?}",
                host2.cancelled_observed()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{mode} pre={pre_reconcile_cancel}: unlaunched sibling-job and teardown cleanup MUST NOT run while launches remain unresolved, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn launch_record_lookup_failure_on_cancelled_remote_mutation_fails_closed() {
    // Regression for PR #1548 Round-4 Finding 1 (`effects.rs::check_call_cancellation_for_call`
    // and `preflight_call_adapter`):
    // When a `RemoteMutation` has a persisted unresolved effect (`ambiguous`/`reserved`) and
    // reading `operation_attempts` via `store.launch_recorded(&key)` fails (simulated by removing
    // the `operation_attempts` row while the `effects` row remains `ambiguous`), neither
    // `check_call_cancellation_for_call` nor `preflight_call_adapter` may treat the lookup error
    // as proof that no launch was recorded. Even when a sibling sets `batch_cancel` and the clock
    // read succeeds, the lane MUST fail closed with `UncertainDispatch(Store(...))` and MUST NOT
    // discard its stop as consequential sibling cancellation or run teardown cleanup.
    const PARALLEL_DIRECT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
  }
  outputs { done: true }
}
"#;

    const PARALLEL_REVISE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    mut_arm: revise(initial: { done: false }, max_iterations: 1, on_exhaust: emit_state) state {
      step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
      break { done: true }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
  }
  outputs { done: true }
}
"#;

    const FOREACH_DIRECT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step results = for_each role in policy.roles with (max_items: 2, parallel: 2) {
    step picked = branch role == "mut" {
      true => {
        step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    const FOREACH_REVISE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step results = for_each role in policy.roles with (max_items: 2, parallel: 2) {
    step picked = branch role == "mut" {
      true => {
        step loop_t = revise(initial: { done: false }, max_iterations: 1, on_exhaust: emit_state) state {
          step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
          break { done: true }
        }
        emit "mut-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('4'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({ "repo": REPO });
    let policy = json!({
        "allowed_repos": [REPO],
        "roles": ["mut", "sib"],
        "target_sha": SHA,
    });

    for (label, source, remote_frame, via_revise) in [
        ("parallel_direct", PARALLEL_DIRECT, "fk1:fan/mut_arm", false),
        (
            "parallel_revise_check_cancel",
            PARALLEL_REVISE,
            "fk1:fan/mut_arm@0/t",
            true,
        ),
        (
            "for_each_direct",
            FOREACH_DIRECT,
            "fk1:results@0/picked/$arm0/t",
            false,
        ),
        (
            "for_each_revise_check_cancel",
            FOREACH_REVISE,
            "fk1:results@0/picked/$arm0/loop_t@0/t",
            true,
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1: RemoteMutation claims launch and times out -> UncertainDispatch.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    remote_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "sibling-job".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: remote_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { .. }),
            "{label}: Run 1 must stop with UncertainDispatch, got: {err1:?}"
        );
        drop(store);

        // Corrupt the launch-record lookup by removing the `operation_attempts` row
        // while keeping the `effects` row in `ambiguous` state so `store.launch_recorded(&key)`
        // returns `Err(Sqlite(QueryReturnedNoRows))`.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let deleted = conn
                .execute(
                    "DELETE FROM operation_attempts WHERE authority_id = ?1",
                    ["concurrency-git"],
                )
                .unwrap();
            assert_eq!(
                deleted, 1,
                "{label}: expected 1 recorded launch row to delete"
            );
        }

        // Run 2: sibling sets `batch_cancel = true` while `mut_arm` checks cancellation
        // (for `via_revise = true`) or preflight runs (for `via_revise = false`).
        // The launch-record lookup error MUST fail closed as `UncertainDispatch(Store(...))`
        // and MUST NOT be masked by sibling's `Error::Invalid` or trigger cleanup.
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([
                (
                    remote_frame.into(),
                    JobBehavior::WaitCallCancelledInAuthorize { timeout_ms: 3_000 },
                ),
                (
                    "sibling-job".into(),
                    JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 30 },
                ),
            ]),
        );
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(
                err2,
                ReduceError::UncertainDispatch { ref source, .. }
                    if matches!(source.as_ref(), ReduceError::Store(_))
            ),
            "{label}: launch-record lookup failure must fail closed with UncertainDispatch(Store), got: {err2:?}"
        );
        if !via_revise {
            assert!(
                host2.dispatched().is_empty(),
                "{label}: direct preflight failure must dispatch zero calls, got: {:?}",
                host2.dispatched()
            );
        }
        assert!(
            !host2.dispatched().contains(&"cleanup-ran".to_string()),
            "{label}: cleanup MUST NOT run when launch status cannot be proven false, got: {:?}",
            host2.dispatched()
        );
    }
}

#[test]
fn nested_watch_and_call_cancelled_by_outer_sibling_preserve_parent_origin() {
    // Regression for PR #1548 Round-4 Finding 2 (`effects.rs:3161`, `2061`):
    // In a nested concurrent `parallel` or `for_each`, when an inner `monitor` watch
    // (either between `claim_watch_launch` and `claim_watch_dispatch`'s `admit`, OR mid-`dispatch_watch`)
    // or an inner `call` starts BEFORE an outer sibling fails, evaluating `parent_batch_cancel`
    // LIVE at the moment cancellation is observed MUST propagate parent origin through the inner
    // join so the outer join classifies the resulting `Deadline`/`UncertainDispatch(Cancelled)`
    // as consequential sibling cancellation, returns the outer sibling's `Error::Invalid`,
    // and runs `cleanup(on: always)`.
    const OUTER_PARALLEL_INNER_WATCH_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

subflow run_watch(repo: git.RepoSlug, num: Int) -> Text {
  limits { max_active_wall: 15m, max_wall: 20m, max_cost_usd: 2 }
  monitor m1 {
    watch: github.fetch_issue@2(repo: repo, issue_number: num, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 2
    max_events: 1
    until: ev.title == "ready"
    on_exhaust: escalate("never ready")
    on_event(ev) {
      step n = call notify.send@1(recipient: policy.maintainers, message: "ev1", timeout: 10s)
    }
  }
  emit "w1"
}

workflow tag_release {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 30m, max_wall: 45m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    inner_branch: parallel(max_concurrency: 2, fail_fast: true) {
      w1: call run_watch(repo: in.repo, num: 101)
      w2: call notify.send@1(recipient: policy.maintainers, message: "inner-hold", timeout: 30s)
    }
    outer_fail: call notify.send@1(recipient: policy.maintainers, message: "outer-fail", timeout: 30s)
  }
  outputs { done: true }
}
"#;

    const OUTER_PARALLEL_INNER_WATCH_FOREACH: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    issues: List<Int>
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 30m, max_wall: 45m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    inner_branch: for_each num in policy.issues with (max_items: 4, parallel: 2) {
      monitor m1 {
        watch: github.fetch_issue@2(repo: in.repo, issue_number: num, timeout: 1m)
        mode: on_diff
        every: 10s
        max_polls: 2
        max_events: 1
        until: ev.title == "ready"
        on_exhaust: escalate("never ready")
        on_event(ev) {
          step n = call notify.send@1(recipient: policy.maintainers, message: "ev", timeout: 10s)
        }
      }
      yield "ok"
    }
    outer_fail: call notify.send@1(recipient: policy.maintainers, message: "outer-fail", timeout: 30s)
  }
  outputs { done: true }
}
"#;

    const OUTER_FOREACH_INNER_WATCH_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

subflow run_watch(repo: git.RepoSlug, num: Int) -> Text {
  limits { max_active_wall: 15m, max_wall: 20m, max_cost_usd: 2 }
  monitor m1 {
    watch: github.fetch_issue@2(repo: repo, issue_number: num, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 2
    max_events: 1
    until: ev.title == "ready"
    on_exhaust: escalate("never ready")
    on_event(ev) {
      step n = call notify.send@1(recipient: policy.maintainers, message: "ev1", timeout: 10s)
    }
  }
  emit "w1"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    lanes: List<Text>
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 30m, max_wall: 45m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step outer = for_each lane in policy.lanes with (max_items: 4, parallel: 2) {
    step picked = branch lane == "watch" {
      true => {
        step inner = parallel(max_concurrency: 2, fail_fast: true) {
          w1: call run_watch(repo: in.repo, num: 101)
          w2: call notify.send@1(recipient: policy.maintainers, message: "inner-hold", timeout: 30s)
        }
        emit "watch"
      }
      else => {
        step f = call notify.send@1(recipient: policy.maintainers, message: "outer-fail", timeout: 30s)
        emit "fail"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    const OUTER_PARALLEL_INNER_CALL_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy { allowed_repos: List<git.RepoSlug> }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 30m, max_wall: 45m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    inner_branch: parallel(max_concurrency: 2, fail_fast: true) {
      c1: call notify.send@1(recipient: policy.maintainers, message: "inner-call-1", timeout: 30s)
      c2: call notify.send@1(recipient: policy.maintainers, message: "inner-call-2", timeout: 30s)
    }
    outer_fail: call notify.send@1(recipient: policy.maintainers, message: "outer-fail", timeout: 30s)
  }
  outputs { done: true }
}
"#;

    const OUTER_FOREACH_INNER_CALL_FOREACH: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    lanes: List<Text>
    subitems: List<Text>
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 30m, max_wall: 45m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step outer = for_each lane in policy.lanes with (max_items: 4, parallel: 2) {
    step picked = branch lane == "nested" {
      true => {
        step inner = for_each sub in policy.subitems with (max_items: 4, parallel: 2) {
          step c = call notify.send@1(recipient: policy.maintainers, message: sub, timeout: 30s)
          yield sub
        }
        emit "nested"
      }
      else => {
        step f = call notify.send@1(recipient: policy.maintainers, message: "outer-fail", timeout: 30s)
        emit "fail"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    let watch_pin = OperationPin {
        adapter_digest: digest('5'),
        authority_instance_id: "concurrency-github-watch".into(),
        kind: DispatchKind::ReadOnlyObservation,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    };
    let inputs = json!({ "repo": REPO });
    let policy = json!({
        "allowed_repos": [REPO],
        "issues": [101, 102],
        "lanes": ["watch", "fail"],
    });

    // Part A: Nested watch cancelled between claim_watch_launch and claim_watch_dispatch (`admit`),
    // AND cancelled mid-`dispatch_watch` (`Connector::Cancelled`), across nested `parallel` & `for_each`.
    for (label, source, cancel_in_admit) in [
        (
            "outer_parallel_inner_watch_parallel_admit",
            OUTER_PARALLEL_INNER_WATCH_PARALLEL,
            true,
        ),
        (
            "outer_parallel_inner_watch_parallel_dispatch",
            OUTER_PARALLEL_INNER_WATCH_PARALLEL,
            false,
        ),
        (
            "outer_parallel_inner_watch_foreach_admit",
            OUTER_PARALLEL_INNER_WATCH_FOREACH,
            true,
        ),
        (
            "outer_foreach_inner_watch_parallel_admit",
            OUTER_FOREACH_INNER_WATCH_PARALLEL,
            true,
        ),
        (
            "outer_foreach_inner_watch_parallel_dispatch",
            OUTER_FOREACH_INNER_WATCH_PARALLEL,
            false,
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture.trust_body_with_pr_read(false).replace(
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@af/github@2.fetch_issue@2"]"#,
        );
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (ISSUE_READ.into(), watch_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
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

        let behaviors = if cancel_in_admit {
            BTreeMap::from([
                (
                    "issue-101".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "issue-102".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "inner-hold".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "outer-fail".into(),
                    JobBehavior::FailAuthorizeAfterWatchPrepared { timeout_ms: 3_000 },
                ),
            ])
        } else {
            BTreeMap::from([
                (
                    "issue-101".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "issue-102".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "inner-hold".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "outer-fail".into(),
                    JobBehavior::FailAuthorizeAfterOtherStarts {
                        other_job: "issue-101".into(),
                        timeout_ms: 3_000,
                    },
                ),
            ])
        };
        let mut host = ConcurrencyHost::new(trust, &pin, 0, behaviors);
        if cancel_in_admit {
            host = host.with_watch_prepared_wait_job("outer-fail");
        }
        let started = Instant::now();
        let err = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host)
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{label}: synchronization timed out ({:?})",
            started.elapsed()
        );
        if cancel_in_admit {
            assert!(
                host.watch_prepared_count() >= 1,
                "{label}: inner watch must have reached watch_prepared before outer sibling failed"
            );
            assert!(
                matches!(
                    err,
                    ReduceError::Invalid("outer sibling failed after inner watch prepared")
                ),
                "{label}: parent-origin nested watch admit cancellation MUST NOT outrank outer sibling Invalid, got: {err:?}"
            );
        } else {
            assert!(
                host.cancelled_observed().contains("issue-101"),
                "{label}: inner watch dispatch must have observed parent-origin cancellation, got: {:?}",
                host.cancelled_observed()
            );
            assert!(
                matches!(
                    err,
                    ReduceError::Invalid("injected mid-flight authorize error")
                ),
                "{label}: parent-origin nested watch dispatch cancellation MUST NOT outrank outer sibling Invalid, got: {err:?}"
            );
        }
        assert!(
            host.dispatched().contains(&"cleanup-ran".to_string()),
            "{label}: cleanup(on: always) must run after outer sibling ordinary failure, got: {:?}",
            host.dispatched()
        );
    }

    // Part B: Nested calls inside inner `parallel` and inner `for_each` where outer sibling
    // fails AFTER the inner calls have already started (in-flight dispatch cancelled by parent).
    let call_policy = json!({
        "allowed_repos": [REPO],
        "lanes": ["nested", "fail"],
        "subitems": ["inner-call-1", "inner-call-2"],
    });
    for (label, source) in [
        (
            "outer_parallel_inner_call_parallel",
            OUTER_PARALLEL_INNER_CALL_PARALLEL,
        ),
        (
            "outer_foreach_inner_call_foreach",
            OUTER_FOREACH_INNER_CALL_FOREACH,
        ),
    ] {
        let dir = tempdir().unwrap();
        let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
            dir.path(),
            source,
            &inputs,
            &call_policy,
            Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        );
        let host = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([
                (
                    "inner-call-1".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "inner-call-2".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                ),
                (
                    "outer-fail".into(),
                    JobBehavior::FailAuthorizeAfterOtherStarts {
                        other_job: "inner-call-1".into(),
                        timeout_ms: 3_000,
                    },
                ),
            ]),
        );
        let started = Instant::now();
        let err = prog
            .execute(&mut store, &ctx.run_id, &inputs, &call_policy, &pin, &host)
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{label}: synchronization timed out ({:?})",
            started.elapsed()
        );
        assert!(
            host.cancelled_observed().contains("inner-call-1"),
            "{label}: inner call must have observed parent-origin cancellation, got: {:?}",
            host.cancelled_observed()
        );
        assert!(
            matches!(
                err,
                ReduceError::Invalid("injected mid-flight authorize error")
            ),
            "{label}: parent-origin nested call cancellation MUST NOT outrank outer sibling Invalid, got: {err:?}"
        );
        assert!(
            host.dispatched().contains(&"cleanup-ran".to_string()),
            "{label}: cleanup(on: always) must run after outer sibling ordinary failure, got: {:?}",
            host.dispatched()
        );
    }
}

#[test]
fn agent_diagnostic_containing_cancel_prose_is_not_treated_as_sibling_cancellation() {
    // Regression for PR #1548 Round-4 Finding 3 (`mod.rs::is_adapter_cancel_error`):
    // `af_connector::Error::AgentDiagnostic` carries arbitrary adapter prose (e.g. a file path
    // containing `"cancel"` such as `"failed to read cancel-config.toml"`). Even when a sibling
    // fails and sets `batch_cancel` before the independent lane returns that `AgentDiagnostic`,
    // the independent failure MUST NEVER be misclassified as consequential sibling cancellation.
    const PARALLEL_DIAG: &str = r#"afl 1
import "@std/notify@1" as notify

workflow tag_release {
  inputs { dummy: Bool }
  limits { max_active_wall: 30m, max_wall: 30m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    a: call notify.send@1(recipient: policy.maintainers, message: "diag-job", timeout: 30s)
    b: call notify.send@1(recipient: policy.maintainers, message: "sibling-fail", timeout: 30s)
  }
  outputs { done: true }
}
"#;

    const FOREACH_DIAG: &str = r#"afl 1
import "@std/notify@1" as notify

workflow tag_release {
  inputs { jobs: List<Text> }
  limits { max_active_wall: 30m, max_wall: 30m, max_cost_usd: 5 }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 10s)
  }
  step results = for_each item in in.jobs with (max_items: 4, parallel: 2) {
    step s = call notify.send@1(recipient: policy.maintainers, message: item, timeout: 30s)
    yield item
  }
  outputs { done: true }
}
"#;

    let policy = json!({});
    let diag_msg = "failed to read cancel-config.toml";

    for (mode, source, inputs) in [
        ("parallel", PARALLEL_DIAG, json!({ "dummy": true })),
        (
            "for_each",
            FOREACH_DIAG,
            json!({ "jobs": ["diag-job", "sibling-fail"] }),
        ),
    ] {
        for not_dispatched in [false, true] {
            let dir = tempdir().unwrap();
            let (prog, mut store, ctx, pin, trust) = setup_concurrency_run(
                dir.path(),
                source,
                &inputs,
                &policy,
                Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            );
            let host = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([
                    (
                        "diag-job".into(),
                        JobBehavior::FailWithAgentDiagnosticAfterCallCancelled {
                            message: diag_msg.into(),
                            not_dispatched,
                            timeout_ms: 3_000,
                        },
                    ),
                    (
                        "sibling-fail".into(),
                        JobBehavior::FailAuthorizeAfterOtherStarts {
                            other_job: "diag-job".into(),
                            timeout_ms: 3_000,
                        },
                    ),
                ]),
            );
            let err = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host)
                .unwrap_err();
            if not_dispatched {
                assert!(
                    matches!(
                        err,
                        ReduceError::Connector(af_connector::Error::AgentDiagnostic(ref msg))
                            if msg == diag_msg
                    ),
                    "{mode} not_dispatched=true: AgentDiagnostic with 'cancel' prose must NOT be discarded, got: {err:?}"
                );
                assert!(
                    host.dispatched().contains(&"cleanup-ran".to_string()),
                    "{mode} not_dispatched=true: cleanup should run for ordinary Connector(AgentDiagnostic)"
                );
            } else {
                assert!(
                    matches!(
                        err,
                        ReduceError::UncertainDispatch { ref source, .. }
                            if matches!(
                                source.as_ref(),
                                ReduceError::Connector(af_connector::Error::AgentDiagnostic(msg))
                                    if msg == diag_msg
                            )
                    ),
                    "{mode} not_dispatched=false: dispatched AgentDiagnostic with 'cancel' prose must NOT be discarded, got: {err:?}"
                );
                assert!(
                    !host.dispatched().contains(&"cleanup-ran".to_string()),
                    "{mode} not_dispatched=false: UncertainDispatch must block cleanup"
                );
            }
        }
    }
}

#[test]
fn resumed_remote_mutation_adapter_loss_or_pin_drift_fails_closed_without_teardown() {
    // Regression for PR #1548 Round-4 Finding 4 (`effects.rs::preflight_call_adapter`):
    // After a concurrent `parallel` or `for_each` run launches a `RemoteMutation` (`git.tag`)
    // and stops with `UncertainDispatch` (leaving `launch_recorded == true` and no checkpoint),
    // resuming when:
    //   1. `git.tag`'s adapter is now unavailable (`AdapterUnavailable`), OR
    //   2. `git.tag`'s live adapter declaration drifts from `call.pin` (`Invalid`), OR
    //   3. `git.tag`'s adapter is healthy while a sibling lane's adapter is unavailable
    // MUST fail closed in preflight with `Error::UncertainDispatch`:
    //   - ZERO preceding calls or sibling lanes dispatch on resume;
    //   - ZERO `on_error` hooks and ZERO `cleanup(on: always)` teardown run!
    const PARALLEL_RESUME_MUT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: true) {
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
  }
  outputs { done: true }
}
"#;

    const FOREACH_RESUME_MUT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step results = for_each role in policy.roles with (max_items: 2, parallel: 2) {
    step picked = branch role == "mut" {
      true => {
        step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "sibling-job", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('4'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let mut drifted_remote_pin = remote_pin.clone();
    drifted_remote_pin.adapter_digest = digest('9');

    let inputs = json!({ "repo": REPO });
    let policy = json!({
        "allowed_repos": [REPO],
        "roles": ["sib", "mut"],
        "target_sha": SHA,
    });

    for (mode, source, remote_frame) in [
        ("parallel", PARALLEL_RESUME_MUT, "fk1:fan/mut_arm"),
        (
            "for_each",
            FOREACH_RESUME_MUT,
            "fk1:results@1/picked/$arm0/t",
        ),
    ] {
        for resume_fault in ["adapter_loss", "pin_drift", "sibling_adapter_loss"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: `mut_arm` launches `git.tag` and times out (`UncertainDispatch`),
            // while `sib_arm` does not checkpoint so it would execute on resume if allowed.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        remote_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        "sibling-job".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: remote_frame.into(),
                            timeout_ms: 3_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { .. }),
                "{mode}/{resume_fault}: Run 1 must stop with UncertainDispatch, got: {err1:?}"
            );
            drop(store);

            // Run 2 (reopened Store): inject adapter loss or pin drift (or sibling adapter loss).
            let mut store2 = Store::open(&db_path).unwrap();
            let mut host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
            match resume_fault {
                "adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([REMOTE.into()]));
                }
                "pin_drift" => {
                    host2 = host2.with_mismatched_operations(BTreeMap::from([(
                        REMOTE.into(),
                        drifted_remote_pin.clone(),
                    )]));
                }
                "sibling_adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([WORKER_OP.into()]));
                }
                _ => unreachable!(),
            }
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            match resume_fault {
                "adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == REMOTE)
                        ),
                        "{mode}/{resume_fault}: expected UncertainDispatch(AdapterUnavailable), got: {err2:?}"
                    );
                }
                "pin_drift" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(
                                        source.as_ref(),
                                        ReduceError::Invalid("live adapter differs from pinned declaration")
                                    )
                        ),
                        "{mode}/{resume_fault}: expected UncertainDispatch(pin drift), got: {err2:?}"
                    );
                }
                "sibling_adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == WORKER_OP)
                        ),
                        "{mode}/{resume_fault}: expected UncertainDispatch wrapping sibling AdapterUnavailable, got: {err2:?}"
                    );
                }
                _ => unreachable!(),
            }
            assert!(
                host2.dispatched().is_empty(),
                "{mode}/{resume_fault}: ZERO calls, ZERO error hooks, and ZERO cleanup may dispatch on resume, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn nested_container_unresolved_remote_launch_fails_closed_without_hooks_or_teardown() {
    // Regression for PR #1548 Round-5 Astra finding (`mod.rs::preflight_arm_step`,
    // `preflight_nested_for_each_step`, and `effects.rs::preflight_unresolved_remote_launches_under_barrier`):
    // Across ALL nested container shapes:
    //   1. `parallel` containing a nested `for_each` arm (both `parallel: 2` and `parallel: 1`),
    //   2. `for_each` containing a nested `parallel` step,
    //   3. `for_each` containing a nested `for_each` step,
    //   4. `parallel` containing a nested `parallel` arm,
    //   5. `parallel` containing a nested `revise` arm (uncheckpointed loop container),
    // when an inner iteration/arm has a persisted unresolved `RemoteMutation` launch and on resume:
    //   - an outer sibling's adapter is unavailable (`sibling_adapter_loss`), OR
    //   - the remote mutation's own adapter is unavailable (`adapter_loss`), OR
    //   - the remote mutation's live declaration drifts from `call.pin` (`pin_drift`),
    // outer preflight MUST detect the unresolved launch, fail closed with `UncertainDispatch`,
    // dispatch ZERO sibling/preceding calls, fire ZERO `on_error` hooks, and run ZERO teardown!
    const PARALLEL_NESTED_FOREACH_CONCURRENT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    outer_sib: call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
    nested_fe: for_each role in policy.roles with (max_items: 2, parallel: 2) {
      step picked = branch role == "mut" {
        true => {
          step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
          emit "mut-done"
        }
        else => {
          step s = call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
          emit "sib-done"
        }
      }
      yield picked
    }
  }
  outputs { done: true }
}
"#;

    const PARALLEL_NESTED_FOREACH_SEQUENTIAL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    outer_sib: call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
    nested_fe: for_each role in policy.roles with (max_items: 2, parallel: 1) {
      step picked = branch role == "mut" {
        true => {
          step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
          emit "mut-done"
        }
        else => {
          step s = call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
          emit "sib-done"
        }
      }
      yield picked
    }
  }
  outputs { done: true }
}
"#;

    const FOREACH_NESTED_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    lanes: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = for_each lane in policy.lanes with (max_items: 2, parallel: 2) {
    step picked = branch lane == "nested" {
      true => {
        step inner = parallel(max_concurrency: 2, fail_fast: true) {
          inner_sib: call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
          mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        }
        emit "nested-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    const FOREACH_NESTED_FOREACH: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    lanes: List<Text>
    roles: List<Text>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = for_each lane in policy.lanes with (max_items: 2, parallel: 2) {
    step picked = branch lane == "nested" {
      true => {
        step inner = for_each role in policy.roles with (max_items: 2, parallel: 2) {
          step chosen = branch role == "mut" {
            true => {
              step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
              emit "mut-done"
            }
            else => {
              step s = call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
              emit "sib-done"
            }
          }
          yield chosen
        }
        emit "nested-done"
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield picked
  }
  outputs { done: true }
}
"#;

    const PARALLEL_NESTED_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    outer_sib: call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
    inner_par: parallel(max_concurrency: 2, fail_fast: true) {
      inner_sib: call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
      mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    }
  }
  outputs { done: true }
}
"#;

    const PARALLEL_NESTED_REVISE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 6h, max_wall: 6h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step h = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step clean = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    outer_sib: call notify.send@1(recipient: policy.maintainers, message: "outer-sibling", timeout: 1m)
    rev_arm: revise(initial: { done: false }, max_iterations: 1, on_exhaust: emit_state) state {
      step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
      break { done: true }
    }
  }
  outputs { done: true }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('4'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let mut drifted_remote_pin = remote_pin.clone();
    drifted_remote_pin.adapter_digest = digest('9');

    let inputs = json!({ "repo": REPO });
    let policy = json!({
        "allowed_repos": [REPO],
        "lanes": ["sib", "nested"],
        "roles": ["sib", "mut"],
        "target_sha": SHA,
    });

    for (shape, source, remote_frame) in [
        (
            "parallel_nested_foreach_concurrent",
            PARALLEL_NESTED_FOREACH_CONCURRENT,
            "fk1:outer/nested_fe@1/picked/$arm0/t",
        ),
        (
            "parallel_nested_foreach_sequential",
            PARALLEL_NESTED_FOREACH_SEQUENTIAL,
            "fk1:outer/nested_fe@1/picked/$arm0/t",
        ),
        (
            "foreach_nested_parallel",
            FOREACH_NESTED_PARALLEL,
            "fk1:outer@1/picked/$arm0/inner/mut_arm",
        ),
        (
            "foreach_nested_foreach",
            FOREACH_NESTED_FOREACH,
            "fk1:outer@1/picked/$arm0/inner@1/chosen/$arm0/t",
        ),
        (
            "parallel_nested_parallel",
            PARALLEL_NESTED_PARALLEL,
            "fk1:outer/inner_par/mut_arm",
        ),
        (
            "parallel_nested_revise",
            PARALLEL_NESTED_REVISE,
            "fk1:outer/rev_arm@0/t",
        ),
    ] {
        for resume_fault in ["sibling_adapter_loss", "adapter_loss", "pin_drift"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: inner remote mutation launches and times out (`UncertainDispatch`),
            // while outer sibling blocks until batch-cancelled so it neither checkpoints
            // nor fires `on_error` / `cleanup` in Run 1.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        remote_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        "outer-sibling".into(),
                        JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { .. }),
                "{shape}/{resume_fault}: Run 1 must stop with UncertainDispatch, got: {err1:?}"
            );
            assert!(
                !host1.dispatched().contains(&"cleanup-ran".to_string())
                    && !host1.dispatched().contains(&"on-error-ran".to_string()),
                "{shape}/{resume_fault}: Run 1 must not run hooks/cleanup, got: {:?}",
                host1.dispatched()
            );
            drop(store);

            // Run 2 (reopened Store): inject outer sibling adapter loss, remote adapter loss,
            // or remote pin drift.
            let mut store2 = Store::open(&db_path).unwrap();
            let mut host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
            match resume_fault {
                "sibling_adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([WORKER_OP.into()]));
                }
                "adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([REMOTE.into()]));
                }
                "pin_drift" => {
                    host2 = host2.with_mismatched_operations(BTreeMap::from([(
                        REMOTE.into(),
                        drifted_remote_pin.clone(),
                    )]));
                }
                _ => unreachable!(),
            }
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            match resume_fault {
                "sibling_adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == WORKER_OP)
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch wrapping outer sibling AdapterUnavailable, got: {err2:?}"
                    );
                }
                "adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == REMOTE)
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch(AdapterUnavailable), got: {err2:?}"
                    );
                }
                "pin_drift" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(
                                        source.as_ref(),
                                        ReduceError::Invalid("live adapter differs from pinned declaration")
                                    )
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch(pin drift), got: {err2:?}"
                    );
                }
                _ => unreachable!(),
            }
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{resume_fault}: ZERO calls, ZERO on_error hooks, and ZERO cleanup may dispatch on resume, got: {:?}",
                host2.dispatched()
            );
        }
    }

    // Fresh-run check: `preflight_arm_step` -> `preflight_nested_for_each_step` recurses into
    // uncheckpointed `for_each` arms even when the Store has zero prior launches, catching
    // an unavailable adapter inside an iteration before dispatching any outer or inner sibling
    // (while still allowing ordinary `on_error` + `cleanup(on: always)` because no remote
    // launch exists).
    let fresh_dir = tempdir().unwrap();
    let fresh_fixture = Fixture::new();
    let fresh_body = fresh_fixture
        .trust_body_with_pr_read(false)
        .replace(
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
        )
        + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
    let fresh_trust = VerifiedTrust::verify(
        &fresh_fixture.sign_trust(&fresh_body),
        &fresh_fixture.anchor(),
        NOW,
    )
    .unwrap();
    let fresh_prog = pinned(fresh_dir.path(), Some(PARALLEL_NESTED_FOREACH_CONCURRENT));
    let fresh_pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "concurrency-boot".into(),
            boot_ms: 0,
            utc_lower_ms: NOW,
            utc_upper_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        operations: BTreeMap::from([
            (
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
            ),
            (REMOTE.into(), remote_pin),
        ]),
        providers: BTreeMap::new(),
    };
    let fresh_ctx = fresh_prog
        .execution_context(
            {
                let mut base = run(&fresh_trust, false);
                base.workflow = fresh_prog.ir().workflow_id.clone();
                base
            },
            &inputs,
            &policy,
            &fresh_pin,
        )
        .unwrap();
    let mut fresh_store = Store::create(fresh_dir.path().join("store.sqlite")).unwrap();
    start(
        &mut fresh_store,
        &fresh_fixture,
        &fresh_ctx,
        &Admission {
            trust: &fresh_trust,
            revoked: &BTreeSet::new(),
            now_ms: NOW,
        },
    );
    let fresh_host = ConcurrencyHost::new(
        fresh_trust,
        &fresh_pin,
        0,
        BTreeMap::from([
            (
                "outer-sibling".into(),
                JobBehavior::Normal { hold_ms: 30_000 },
            ),
            (
                "inner-sibling".into(),
                JobBehavior::Normal { hold_ms: 30_000 },
            ),
        ]),
    )
    .with_unavailable_operations(BTreeSet::from([REMOTE.into()]));
    let fresh_started = Instant::now();
    let fresh_err = fresh_prog
        .execute(
            &mut fresh_store,
            &fresh_ctx.run_id,
            &inputs,
            &policy,
            &fresh_pin,
            &fresh_host,
        )
        .unwrap_err();
    assert!(
        fresh_started.elapsed() < Duration::from_secs(2),
        "fresh nested for_each preflight must fail fast, took {:?}",
        fresh_started.elapsed()
    );
    assert!(
        matches!(fresh_err, ReduceError::AdapterUnavailable(ref op) if op == REMOTE),
        "fresh nested for_each preflight must return AdapterUnavailable, got: {fresh_err:?}"
    );
    assert!(
        !fresh_host
            .dispatched()
            .contains(&"outer-sibling".to_string())
            && !fresh_host
                .dispatched()
                .contains(&"inner-sibling".to_string()),
        "fresh nested for_each preflight must dispatch zero sibling calls, got: {:?}",
        fresh_host.dispatched()
    );
    assert!(
        fresh_host
            .dispatched()
            .contains(&"on-error-ran".to_string())
            && fresh_host.dispatched().contains(&"cleanup-ran".to_string()),
        "fresh run with no unresolved launch should still run ordinary on_error and cleanup, got: {:?}",
        fresh_host.dispatched()
    );
}

#[test]
fn teardown_barrier_with_saved_body_failure_runs_preflight_and_blocks_sibling_dispatch() {
    // Regression for Round-6 Finding 1: when a body failure is persisted in
    // `BODY_FAILURE_FRAME` after teardown is interrupted by an unresolved remote
    // mutation, resuming sets `saved_body_failure` while replaying teardown.
    // Concurrent `parallel` and `for_each` barriers inside teardown MUST still run
    // the durable subtree scan and adapter preflight so adapter loss, pin drift,
    // or sibling adapter loss fails closed with `UncertainDispatch` and ZERO
    // concurrent sibling dispatches.
    const TEARDOWN_PARALLEL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  cleanup(on: always) {
    step clean_fan = parallel(max_concurrency: 2, fail_fast: false) {
      mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
      sib_arm: call notify.send@1(recipient: policy.maintainers, message: "teardown-sibling", timeout: 1m)
    }
  }
  step body_fail = call notify.send@1(recipient: policy.maintainers, message: "body-fail", timeout: 1m)
  outputs { ok: "done" }
}
"#;

    const TEARDOWN_FOREACH: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  cleanup(on: always) {
    step clean_loop = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
      step item_res = branch job == "mut" {
        true => {
          step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
          emit t.commit_sha
        }
        else => {
          step s = call notify.send@1(recipient: policy.maintainers, message: "teardown-sibling", timeout: 1m)
          emit policy.target_sha
        }
      }
      yield item_res
    }
  }
  step body_fail = call notify.send@1(recipient: policy.maintainers, message: "body-fail", timeout: 1m)
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let drifted_remote_pin = OperationPin {
        adapter_digest: digest('f'),
        authority_instance_id: "concurrency-git-drifted".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, source, remote_frame) in [
        (
            "teardown_parallel",
            TEARDOWN_PARALLEL,
            "fk1:$1/clean_fan/mut_arm",
        ),
        (
            "teardown_foreach",
            TEARDOWN_FOREACH,
            "fk1:$1/clean_loop@0/item_res/$arm0/t",
        ),
    ] {
        for resume_fault in ["adapter_loss", "pin_drift", "sibling_adapter_loss"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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
            // Run 1: `body_fail` fails with ordinary Error::Invalid -> enters teardown ->
            // teardown barrier launches remote mutation which times out (`UncertainDispatch`),
            // interrupting teardown and persisting `BODY_FAILURE_FRAME` (`saved_body_failure`)!
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    ("body-fail".into(), JobBehavior::FailAuthorizeOnce),
                    (
                        remote_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        "teardown-sibling".into(),
                        JobBehavior::BlockUntilCallCancelled { max_wait_ms: 80 },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(
                    err1,
                    ReduceError::UncertainDispatch { ref frame, .. } if frame == remote_frame
                ),
                "{shape}/{resume_fault}: Run 1 must stop teardown with UncertainDispatch at {remote_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new("fk1:$teardown/$body").unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{resume_fault}: Run 1 must persist BODY_FAILURE_FRAME so Run 2 replays with saved_body_failure.is_some()"
            );
            drop(store);

            // Run 2 (reopened Store with `saved_body_failure.is_some()`): inject adapter loss,
            // pin drift, or sibling adapter loss. Teardown barrier MUST run preflight and fail
            // closed with UncertainDispatch and ZERO dispatches!
            let mut store2 = Store::open(&db_path).unwrap();
            let mut host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
            match resume_fault {
                "adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([REMOTE.into()]));
                }
                "pin_drift" => {
                    host2 = host2.with_mismatched_operations(BTreeMap::from([(
                        REMOTE.into(),
                        drifted_remote_pin.clone(),
                    )]));
                }
                "sibling_adapter_loss" => {
                    host2 = host2.with_unavailable_operations(BTreeSet::from([WORKER_OP.into()]));
                }
                _ => unreachable!(),
            }
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            match resume_fault {
                "adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == REMOTE)
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch(AdapterUnavailable REMOTE), got: {err2:?}"
                    );
                }
                "pin_drift" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(
                                        source.as_ref(),
                                        ReduceError::Invalid("live adapter differs from pinned declaration")
                                    )
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch(pin drift), got: {err2:?}"
                    );
                }
                "sibling_adapter_loss" => {
                    assert!(
                        matches!(
                            err2,
                            ReduceError::UncertainDispatch { ref frame, ref source }
                                if frame == remote_frame
                                    && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == WORKER_OP)
                        ),
                        "{shape}/{resume_fault}: expected UncertainDispatch(AdapterUnavailable WORKER_OP), got: {err2:?}"
                    );
                }
                _ => unreachable!(),
            }
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{resume_fault}: ZERO body or teardown sibling calls may dispatch on resume, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn incomplete_or_revise_sibling_arm_with_unresolved_remote_launch_dispatches_zero_siblings() {
    // Regression for Round-6 Finding 2:
    // Part A: Uncheckpointed `revise` (including multi-epoch branch/continue), `for` fold,
    // and `monitor` sibling arms with an unavailable inner adapter alongside a healthy
    // unresolved remote mutation and a 3rd dispatchable arm MUST fail during preflight
    // with `UncertainDispatch`, ZERO dispatches (3rd arm NEVER dispatches), ZERO on_error
    // hooks, and ZERO cleanup, for both `parallel` and concurrent `for_each`.
    //
    // Part B: When a sibling arm has a genuinely dynamic/incomplete (`Ok(false)`) body
    // (a branch on an unexecuted step's output) alongside a healthy unresolved remote
    // mutation (even nested inside an inner `parallel`!) and a 3rd dispatchable arm,
    // two-phase reconciliation-first resume reconciles ONLY the unresolved remote launch
    // first: when reconciliation returns `Unknown`, ZERO siblings dispatch (neither arm 1,
    // nor arm 2, nor inner siblings, nor hooks/cleanup); when reconciliation later returns
    // `Completed`, Phase 2 executes the remaining arms and succeeds cleanly!
    const PARALLEL_REVISE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent flaky_worker {
    provider: env.flaky_provider
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    rev_arm: revise(initial: { tag: "step0" }, max_iterations: 2, on_exhaust: emit_state) state {
      branch state.tag == "step0" {
        true => { continue { tag: "step1" } }
        else => {
          context ctx_bad { include: ["rev-call"], max_tokens: 4, on_overflow: fail }
          step bad = agent.run(agent: flaky_worker, context: ctx_bad)
          break { tag: bad.summary }
        }
      }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const PARALLEL_FOR_FOLD: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent flaky_worker {
    provider: env.flaky_provider
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    fold_arm: for item in policy.jobs acc kept: Text = "" with (max_items: 3) {
      context ctx_bad { include: ["fold-call"], max_tokens: 4, on_overflow: fail }
      step bad = agent.run(agent: flaky_worker, context: ctx_bad)
      emit kept + bad.summary
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const PARALLEL_MONITOR: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    watch_arm: branch true {
      true => {
        monitor issue_watch {
          watch: github.fetch_issue@2(repo: in.repo, issue_number: 7, timeout: 1m)
          mode: on_diff
          every: 10s
          max_polls: 2
          max_events: 1
          until: ev.title == "ready"
          on_exhaust: escalate("never ready")
        }
        emit "watched"
      }
      else => { emit "skip" }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_REVISE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent flaky_worker {
    provider: env.flaky_provider
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 3, parallel: 3) {
    step item_res = branch job {
      "mut" => {
        step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-ok"
      }
      "rev" => {
        step r = revise(initial: { tag: "step0" }, max_iterations: 2, on_exhaust: emit_state) state {
          branch state.tag == "step0" {
            true => { continue { tag: "step1" } }
            else => {
              context ctx_bad { include: ["rev-call"], max_tokens: 4, on_overflow: fail }
              step bad = agent.run(agent: flaky_worker, context: ctx_bad)
              break { tag: bad.summary }
            }
          }
        }
        emit r.tag
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
        emit "sib-ok"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let issue_pin = OperationPin {
        adapter_digest: digest('e'),
        authority_instance_id: "concurrency-github".into(),
        kind: DispatchKind::ReadOnlyObservation,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    };
    let provider_pin = OperationPin {
        adapter_digest: digest('3'),
        authority_instance_id: "concurrency-provider".into(),
        kind: DispatchKind::Provider,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "rev", "sib"],
    });
    let env = json!({
        "local": "local",
        "flaky_provider": "flaky_provider",
    });

    // Part A: Structural preflight catches unavailable adapter inside `revise`,
    // `for` fold, and `monitor` before any worker starts (0 dispatches, 0 hooks, 0 cleanup).
    for (shape, source, remote_frame, block_job, missing_is_watch) in [
        (
            "parallel_revise",
            PARALLEL_REVISE,
            "fk1:fan/mut_arm",
            "rev-call",
            false,
        ),
        (
            "parallel_for_fold",
            PARALLEL_FOR_FOLD,
            "fk1:fan/mut_arm",
            "fold-call",
            false,
        ),
        (
            "parallel_monitor",
            PARALLEL_MONITOR,
            "fk1:fan/mut_arm",
            "issue-7",
            true,
        ),
        (
            "foreach_revise",
            FOREACH_REVISE,
            "fk1:loop_res@0/item_res/$arm0/t",
            "rev-call",
            false,
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/agent@1.run@1", "@af/github@2.fetch_issue@2", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let mut operations = BTreeMap::from([
            (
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
            ),
            (REMOTE.into(), remote_pin.clone()),
        ]);
        if missing_is_watch {
            operations.insert(ISSUE_READ.into(), issue_pin.clone());
        }
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations,
            providers: BTreeMap::from([
                ("local".into(), provider_pin.clone()),
                ("flaky_provider".into(), provider_pin.clone()),
            ]),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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
        let admitted = AdmittedExecution {
            run: &ctx,
            inputs: &inputs,
            policy: &policy,
            env: &env,
            execution: &pin,
        };

        // Run 1: remote mutation launches and times out (`UncertainDispatch`), while
        // compound arm and 3rd arm block until batch-cancelled (staying uncheckpointed).
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    remote_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    block_job.into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 80 },
                ),
                (
                    "third-arm".into(),
                    JobBehavior::BlockUntilCallCancelled { max_wait_ms: 80 },
                ),
            ]),
        );
        let err1 = prog
            .execute_admitted(&mut store, admitted, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == remote_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {remote_frame}, got: {err1:?}"
        );
        drop(store);

        // Run 2 (reopened Store): remote mutation adapter and 3rd-arm adapter are HEALTHY,
        // ONLY the compound sibling arm's inner adapter is unavailable!
        let mut store2 = Store::open(&db_path).unwrap();
        let mut host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
        if missing_is_watch {
            host2 = host2.with_unavailable_operations(BTreeSet::from([ISSUE_READ.into()]));
        } else {
            host2 = host2.with_unavailable_providers(BTreeSet::from(["flaky_provider".into()]));
        }
        let err2 = prog
            .execute_admitted(&mut store2, admitted, &host2)
            .unwrap_err();
        let expected_op = if missing_is_watch {
            ISSUE_READ
        } else {
            "@std/agent@1.run@1"
        };
        assert!(
            matches!(
                err2,
                ReduceError::UncertainDispatch { ref frame, ref source }
                    if frame == remote_frame
                        && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == expected_op)
            ),
            "{shape}: Run 2 must fail closed with UncertainDispatch(AdapterUnavailable {expected_op}), got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{shape}: ZERO siblings (including third-arm), ZERO on_error hooks, and ZERO cleanup may dispatch on resume, got: {:?}",
            host2.dispatched()
        );
    }

    // Part B: Genuinely dynamic/incomplete (`Ok(false)`) sibling arm coexisting with a
    // healthy unresolved remote mutation (including nested `parallel` inside arm 0!) and
    // a 3rd dispatchable arm: two-phase reconciliation-first resume reconciles ONLY the
    // unresolved remote launch first -> 0 dispatches on `Observation::Unknown`, then
    // succeeds cleanly once reconciliation returns `Observation::Completed`!
    const PARALLEL_DYNAMIC_INCOMPLETE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent local_worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: false) {
    mut_nested: parallel(max_concurrency: 2, fail_fast: false) {
      inner_mut: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
      inner_sib: call notify.send@1(recipient: policy.maintainers, message: "inner-sibling", timeout: 1m)
    }
    dyn_arm: branch true {
      true => {
        context ctx_dyn { include: ["dyn-pre"], max_tokens: 4, on_overflow: fail }
        step pre = agent.run(agent: local_worker, context: ctx_dyn)
        step next = branch pre.summary == "dyn-pre" {
          true => { emit "dyn-done" }
          else => { emit "dyn-other" }
        }
        emit next
      }
      else => { emit "skip" }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_nested.inner_mut.commit_sha }
}
"#;

    const FOREACH_DYNAMIC_INCOMPLETE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent local_worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 3, parallel: 3) {
    step item_res = branch job {
      "mut" => {
        step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-ok"
      }
      "rev" => {
        context ctx_dyn { include: ["dyn-pre"], max_tokens: 4, on_overflow: fail }
        step pre = agent.run(agent: local_worker, context: ctx_dyn)
        step next = branch pre.summary == "dyn-pre" {
          true => { emit "dyn-done" }
          else => { emit "dyn-other" }
        }
        emit next
      }
      else => {
        step s = call notify.send@1(recipient: policy.maintainers, message: "third-arm", timeout: 1m)
        emit "sib-ok"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    for (shape, source, remote_frame) in [
        (
            "parallel_dynamic_incomplete",
            PARALLEL_DYNAMIC_INCOMPLETE,
            "fk1:fan/mut_nested/inner_mut",
        ),
        (
            "foreach_dynamic_incomplete",
            FOREACH_DYNAMIC_INCOMPLETE,
            "fk1:loop_res@0/item_res/$arm0/t",
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/agent@1.run@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::from([("local".into(), provider_pin.clone())]),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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
        let admitted = AdmittedExecution {
            run: &ctx,
            inputs: &inputs,
            policy: &policy,
            env: &env,
            execution: &pin,
        };

        // Run 1: remote mutation launches and times out (`UncertainDispatch`), while
        // all unlaunched siblings (including inner_sib, dyn-pre, third-arm) fail in
        // pre-dispatch authorization after a short hold so they stay unlaunched and
        // uncheckpointed with zero effect rows.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    remote_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "inner-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: remote_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
                (
                    "dyn-pre".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: remote_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
                (
                    "third-arm".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: remote_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute_admitted(&mut store, admitted, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == remote_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {remote_frame}, got: {err1:?}"
        );
        drop(store);

        // Run 2 (reopened Store): reconcile returns `Observation::Unknown`.
        // Phase 1 reconciles ONLY the unresolved remote launch; ZERO unlaunched siblings
        // (neither `inner-sibling`, nor `dyn-pre`, nor `third-arm`, nor hooks/cleanup) dispatch!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let err2 = prog
            .execute_admitted(&mut store2, admitted, &host2)
            .unwrap_err();
        assert!(
            matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == remote_frame),
            "{shape}: Run 2 must fail closed with UnknownOutcome({remote_frame}), got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{shape}: Run 2 must dispatch ZERO unlaunched siblings/hooks/cleanup while remote launch is unresolved, got: {:?}",
            host2.dispatched()
        );
        drop(store2);

        // Run 3 (reopened Store): reconcile returns `Observation::Completed`.
        // Phase 1 completes reconciliation with zero re-dispatch of `git.tag@1`, then
        // Phase 2 runs all remaining siblings and completes the workflow cleanly!
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(remote_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        let out3 = prog
            .execute_admitted(&mut store3, admitted, &host3)
            .unwrap();
        assert!(
            matches!(out3, RunOutcome::Succeeded(_)),
            "{shape}: Run 3 must succeed after Phase 1 reconciles Completed and Phase 2 finishes siblings, got: {out3:?}"
        );
        assert!(
            !host3.dispatched().contains(&remote_frame.to_string()),
            "{shape}: reconciled remote mutation must NOT be re-dispatched, got: {:?}",
            host3.dispatched()
        );
        assert!(
            host3.dispatched().contains(&"dyn-pre".to_string())
                && host3.dispatched().contains(&"third-arm".to_string())
                && (shape != "parallel_dynamic_incomplete"
                    || host3.dispatched().contains(&"inner-sibling".to_string())),
            "{shape}: Phase 2 must execute remaining siblings after reconciliation completes, got: {:?}",
            host3.dispatched()
        );
    }
}

#[test]
fn nested_barrier_saved_body_failure_does_not_suppress_enclosing_barrier_preflight() {
    // Regression for Round-7 Finding 1: `preflight_parallel_arms` and
    // `preflight_for_each_items` must skip preflight ONLY on an exact-frame match
    // (`&saved.frame == barrier_frame`), NEVER when `saved_body_failure` belongs to
    // a descendant nested barrier. Otherwise a saved failure inside a nested barrier
    // suppresses the enclosing barrier's durable Store scan and adapter preflight.
    const OUTER_PARALLEL_ENCLOSING_NESTED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    nested_arm: parallel(max_concurrency: 2, fail_fast: false) {
      a: call notify.send@1(recipient: policy.maintainers, message: "nested-a", timeout: 1m)
      b: call notify.send@1(recipient: policy.maintainers, message: "nested-b", timeout: 1m)
    }
  }
  outputs { commit_sha: outer.mut_arm.commit_sha }
}
"#;

    const OUTER_FOREACH_ENCLOSING_NESTED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step outer = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step t = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-ok"
      }
      else => {
        step nested = parallel(max_concurrency: 2, fail_fast: false) {
          a: call notify.send@1(recipient: policy.maintainers, message: "nested-a", timeout: 1m)
          b: call notify.send@1(recipient: policy.maintainers, message: "nested-b", timeout: 1m)
        }
        emit "nested-ok"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "nested"],
    });

    for (shape, source, remote_frame, nested_failure_frame) in [
        (
            "outer_parallel",
            OUTER_PARALLEL_ENCLOSING_NESTED,
            "fk1:outer/mut_arm",
            "fk1:outer/nested_arm",
        ),
        (
            "outer_foreach",
            OUTER_FOREACH_ENCLOSING_NESTED,
            "fk1:outer@0/item_res/$arm0/t",
            "fk1:outer@1/item_res/$arm1/nested",
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1: persist a real unresolved remote launch under `outer`'s first arm while
        // the nested arm's calls fail pre-dispatch so they stay uncheckpointed.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    remote_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "nested-a".into(),
                    JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 40 },
                ),
                (
                    "nested-b".into(),
                    JobBehavior::HoldMsThenFailAuthorizeOnce { hold_ms: 40 },
                ),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == remote_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {remote_frame}, got: {err1:?}"
        );

        // Persist a `BODY_FAILURE_FRAME` pointing at the DESCENDANT nested barrier frame
        // (NOT `fk1:outer` itself!).
        let saved_body_bytes = serde_json::to_vec(&(
            nested_failure_frame,
            "nested barrier failure",
            Option::<Vec<u8>>::None,
        ))
        .unwrap();
        store
            .record_checkpoint(
                &ctx.run_id,
                &FrameKey::new("fk1:$teardown/$body").unwrap(),
                &saved_body_bytes,
            )
            .unwrap();
        drop(store);

        // Run 2 (reopened Store): remote adapter is unavailable. Because `saved.frame`
        // is a descendant of `fk1:outer` (not exact match), `outer` MUST STILL run its
        // Store scan and preflight, failing closed with `UncertainDispatch` and ZERO
        // dispatches of `nested-a`, `nested-b`, or `cleanup-ran`!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new())
            .with_unavailable_operations(BTreeSet::from([REMOTE.into()]));
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(
                err2,
                ReduceError::UncertainDispatch { ref frame, ref source }
                    if frame == remote_frame
                        && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == REMOTE)
            ),
            "{shape}: enclosing barrier must NOT skip preflight for a descendant saved_body_failure, got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{shape}: ZERO nested calls or cleanup may dispatch when enclosing barrier runs preflight, got: {:?}",
            host2.dispatched()
        );
    }
}

#[test]
fn phase1_reconciles_only_recorded_launches_without_advancing_subsequent_calls_in_parallel_and_for_each()
 {
    // Regression for Round-7 Finding 2:
    // Phase 1 must reconcile ONLY the persisted unresolved remote launches, without
    // advancing any lane into subsequent unlaunched calls or hooks — both when an
    // incomplete dynamic sibling exists AND when EVERY lane contains an unresolved
    // remote launch!
    //
    // In every scenario below:
    // - Lane 0 has `[mut_0 (unresolved git.tag@1), next_0 (unlaunched notify.send)]`.
    // - Lane 1 has `[mut_1 (unresolved git.tag@1), next_1 (unlaunched notify.send)]`.
    // - Optional Lane 2 has a dynamic incomplete branch (`dyn-pre` -> `branch pre.summary`).
    // - Run 2: `mut_0` reconciles immediately (`ReconcileCompleted`), while `mut_1` holds
    //   for 40ms then returns `Observation::Unknown`.
    //   Assert Run 2 fails with `UnknownOutcome(mut_1_frame)` and dispatches ZERO calls
    //   (specifically `arm0-next` NEVER dispatches even though `mut_0` finished first!),
    //   ZERO `on_error` hooks, and ZERO `cleanup`!
    // - Run 3: `mut_1` now returns `ReconcileCompleted`.
    //   Assert Run 3 succeeds (`RunOutcome::Succeeded`), neither `mut_0` nor `mut_1` is
    //   re-dispatched, `mut_0` is NOT even re-reconciled (already persisted Completed in
    //   Run 2), and every subsequent call (`arm0-next`, `arm1-next`, and `dyn-pre` if
    //   present) executes cleanly!
    const PARALLEL_MULTI_WITH_INCOMPLETE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent local_worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step fan = parallel(max_concurrency: 3, fail_fast: false) {
    arm0: branch true {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "arm0-next", timeout: 1m)
        emit mut0.commit_sha
      }
      else => { emit policy.target_sha }
    }
    arm1: branch true {
      true => {
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next1 = call notify.send@1(recipient: policy.maintainers, message: "arm1-next", timeout: 1m)
        emit mut1.commit_sha
      }
      else => { emit policy.target_sha }
    }
    dyn_arm: branch true {
      true => {
        context ctx_dyn { include: ["dyn-pre"], max_tokens: 4, on_overflow: fail }
        step pre = agent.run(agent: local_worker, context: ctx_dyn)
        step next = branch pre.summary == "dyn-pre" {
          true => { emit "dyn-done" }
          else => { emit "dyn-other" }
        }
        emit next
      }
      else => { emit "skip" }
    }
  }
  outputs { commit_sha: fan.arm0 }
}
"#;

    const PARALLEL_ALL_UNRESOLVED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    arm0: branch true {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "arm0-next", timeout: 1m)
        emit mut0.commit_sha
      }
      else => { emit policy.target_sha }
    }
    arm1: branch true {
      true => {
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next1 = call notify.send@1(recipient: policy.maintainers, message: "arm1-next", timeout: 1m)
        emit mut1.commit_sha
      }
      else => { emit policy.target_sha }
    }
  }
  outputs { commit_sha: fan.arm0 }
}
"#;

    const FOREACH_MULTI_WITH_INCOMPLETE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  agent local_worker {
    provider: env.local
    read_only: true
    timeout: 15m
    result_schema: "@std/agent@1/ReviewReport"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 3, parallel: 3) {
    step item_res = branch job {
      "m0" => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "arm0-next", timeout: 1m)
        emit "m0-done"
      }
      "m1" => {
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next1 = call notify.send@1(recipient: policy.maintainers, message: "arm1-next", timeout: 1m)
        emit "m1-done"
      }
      else => {
        context ctx_dyn { include: ["dyn-pre"], max_tokens: 4, on_overflow: fail }
        step pre = agent.run(agent: local_worker, context: ctx_dyn)
        step next = branch pre.summary == "dyn-pre" {
          true => { emit "dyn-done" }
          else => { emit "dyn-other" }
        }
        emit next
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    const FOREACH_ALL_UNRESOLVED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job {
      "m0" => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "arm0-next", timeout: 1m)
        emit "m0-done"
      }
      else => {
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next1 = call notify.send@1(recipient: policy.maintainers, message: "arm1-next", timeout: 1m)
        emit "m1-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let provider_pin = OperationPin {
        adapter_digest: digest('3'),
        authority_instance_id: "concurrency-provider".into(),
        kind: DispatchKind::Provider,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 10,
        },
    };
    let inputs = json!({"repo": REPO});
    let env = json!({"local": "local"});

    for (shape, source, jobs, mut0_frame, mut1_frame, has_dyn) in [
        (
            "parallel_multi_with_incomplete",
            PARALLEL_MULTI_WITH_INCOMPLETE,
            json!([]),
            "fk1:fan/arm0/$arm0/mut0",
            "fk1:fan/arm1/$arm0/mut1",
            true,
        ),
        (
            "parallel_all_unresolved",
            PARALLEL_ALL_UNRESOLVED,
            json!([]),
            "fk1:fan/arm0/$arm0/mut0",
            "fk1:fan/arm1/$arm0/mut1",
            false,
        ),
        (
            "foreach_multi_with_incomplete",
            FOREACH_MULTI_WITH_INCOMPLETE,
            json!(["m0", "m1", "dyn"]),
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/mut1",
            true,
        ),
        (
            "foreach_all_unresolved",
            FOREACH_ALL_UNRESOLVED,
            json!(["m0", "m1"]),
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/mut1",
            false,
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/agent@1.run@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 2
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
            "jobs": jobs,
        });
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::from([("local".into(), provider_pin.clone())]),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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
        let admitted = AdmittedExecution {
            run: &ctx,
            inputs: &inputs,
            policy: &policy,
            env: &env,
            execution: &pin,
        };

        // Run 1: BOTH `mut0` and `mut1` meet at the pair barrier inside `dispatch` so
        // both deterministically record their remote launches before timing out
        // (`UncertainDispatch`), while `dyn-pre` (if present) fails pre-dispatch so it
        // stays unlaunched and uncheckpointed. Neither `arm0-next` nor `arm1-next` runs.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            2,
            BTreeMap::from([
                (
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    mut1_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "dyn-pre".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: mut0_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute_admitted(&mut store, admitted, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { .. }),
            "{shape}: Run 1 must stop with UncertainDispatch, got: {err1:?}"
        );
        assert!(
            host1.dispatched().contains(&mut0_frame.to_string())
                && host1.dispatched().contains(&mut1_frame.to_string()),
            "{shape}: Run 1 must launch both remote mutations, got: {:?}",
            host1.dispatched()
        );
        assert!(
            !host1.dispatched().contains(&"arm0-next".to_string())
                && !host1.dispatched().contains(&"arm1-next".to_string()),
            "{shape}: Run 1 must not dispatch subsequent calls, got: {:?}",
            host1.dispatched()
        );
        drop(store);

        // Run 2 (reopened Store): `mut0` reconciles immediately (`ReconcileCompleted`),
        // while `mut1` holds for 50ms then returns `Observation::Unknown`.
        // Phase 1 reconciles ONLY the recorded launches — `arm0-next` MUST NOT dispatch
        // even though `mut0` finished reconciling well before `mut1` failed!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (mut0_frame.into(), JobBehavior::ReconcileCompleted),
                (
                    mut1_frame.into(),
                    JobBehavior::HoldMsThenReconcileUnknown { hold_ms: 50 },
                ),
            ]),
        );
        let err2 = prog
            .execute_admitted(&mut store2, admitted, &host2)
            .unwrap_err();
        assert!(
            matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == mut1_frame),
            "{shape}: Run 2 must fail closed with UnknownOutcome({mut1_frame}), got: {err2:?}"
        );
        assert!(
            host2.reconciled().contains(&mut0_frame.to_string())
                && host2.reconciled().contains(&mut1_frame.to_string()),
            "{shape}: Phase 1 must reconcile both recorded launches, got: {:?}",
            host2.reconciled()
        );
        assert!(
            host2.dispatched().is_empty(),
            "{shape}: Run 2 must dispatch ZERO subsequent calls (`arm0-next`, `arm1-next`), ZERO siblings (`dyn-pre`), ZERO hooks, and ZERO cleanup, got: {:?}",
            host2.dispatched()
        );
        drop(store2);

        // Run 3 (reopened Store): `mut1` now reconciles `Completed`.
        // `mut0` was already durably persisted as `Completed` in Run 2 (not re-reconciled
        // or re-dispatched); once `mut1` reconciles `Completed`, Phase 2 runs all lanes,
        // dispatching `arm0-next`, `arm1-next` (and `dyn-pre` if present) cleanly!
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(mut1_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        let out3 = prog
            .execute_admitted(&mut store3, admitted, &host3)
            .unwrap();
        assert!(
            matches!(out3, RunOutcome::Succeeded(_)),
            "{shape}: Run 3 must succeed after all unresolved launches reconcile Completed, got: {out3:?}"
        );
        assert!(
            !host3.reconciled().contains(&mut0_frame.to_string())
                && host3.reconciled().contains(&mut1_frame.to_string()),
            "{shape}: Run 3 must reconcile only still-unresolved mut1 (mut0 already Completed in Run 2), got: {:?}",
            host3.reconciled()
        );
        assert!(
            !host3.dispatched().contains(&mut0_frame.to_string())
                && !host3.dispatched().contains(&mut1_frame.to_string()),
            "{shape}: Run 3 must NOT re-dispatch either reconciled remote mutation, got: {:?}",
            host3.dispatched()
        );
        assert!(
            host3.dispatched().contains(&"arm0-next".to_string())
                && host3.dispatched().contains(&"arm1-next".to_string())
                && (!has_dyn || host3.dispatched().contains(&"dyn-pre".to_string())),
            "{shape}: Run 3 must dispatch all subsequent/sibling calls cleanly after reconciliation succeeds, got: {:?}",
            host3.dispatched()
        );
    }
}

#[test]
fn single_unresolved_remote_launch_reconciles_before_preflightable_sibling_in_parallel_and_for_each()
 {
    // Regression for Round-8 Finding: when a concurrent `parallel` or `for_each` barrier
    // has EXACTLY ONE persisted unresolved `RemoteMutation` launch and every other arm/item
    // passes adapter preflight completely (`Ok(true)`), Phase 1 MUST STILL run first and
    // reconcile that launch before any unlaunched sibling or subsequent call can dispatch.
    const PARALLEL_SINGLE_UNRESOLVED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: branch true {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit mut0.commit_sha
      }
      else => { emit policy.target_sha }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "preflightable-sibling", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm }
}
"#;

    const FOREACH_SINGLE_UNRESOLVED: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call notify.send@1(recipient: policy.maintainers, message: "preflightable-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, source, mut0_frame) in [
        (
            "parallel_single_unresolved",
            PARALLEL_SINGLE_UNRESOLVED,
            "fk1:fan/mut_arm/$arm0/mut0",
        ),
        (
            "foreach_single_unresolved",
            FOREACH_SINGLE_UNRESOLVED,
            "fk1:loop_res@0/item_res/$arm0/mut0",
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1: single RemoteMutation launches and times out (`UncertainDispatch`),
        // while the directly preflightable sibling fails in pre-dispatch authorize so
        // it stays unlaunched and uncheckpointed.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "preflightable-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: mut0_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
        );
        drop(store);

        // Run 2a: single unresolved launch reconciles to `Observation::Unknown`.
        // Phase 1 MUST run unconditionally despite `any_incomplete == false` and `len == 1`:
        // ZERO dispatches of `preflightable-sibling`, `lane0-next`, `on-error-ran`, or `cleanup-ran`!
        let mut store2a = Store::open(&db_path).unwrap();
        let host2a = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let err2a = prog
            .execute(&mut store2a, &ctx.run_id, &inputs, &policy, &pin, &host2a)
            .unwrap_err();
        assert!(
            matches!(err2a, ReduceError::UnknownOutcome(ref frame) if frame == mut0_frame),
            "{shape}: Run 2a must fail closed with UnknownOutcome({mut0_frame}), got: {err2a:?}"
        );
        assert_eq!(
            host2a.reconciled(),
            vec![mut0_frame.to_string()],
            "{shape}: Run 2a must reconcile mut0 in Phase 1"
        );
        assert!(
            host2a.dispatched().is_empty(),
            "{shape}: Run 2a must dispatch ZERO siblings, subsequent calls, hooks, or cleanup, got: {:?}",
            host2a.dispatched()
        );
        drop(store2a);

        // Run 2b: single unresolved launch fails reconciliation (`Connector::TimedOut`).
        // Must stay fail-closed with UncertainDispatch(TimedOut) and ZERO dispatches!
        let mut store2b = Store::open(&db_path).unwrap();
        let host2b = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                mut0_frame.into(),
                JobBehavior::FailReconcile { timeout: true },
            )]),
        );
        let err2b = prog
            .execute(&mut store2b, &ctx.run_id, &inputs, &policy, &pin, &host2b)
            .unwrap_err();
        assert!(
            matches!(
                err2b,
                ReduceError::UncertainDispatch { ref frame, ref source }
                    if frame == mut0_frame
                        && matches!(source.as_ref(), ReduceError::Connector(af_connector::Error::TimedOut))
            ),
            "{shape}: Run 2b must fail closed with UncertainDispatch(TimedOut), got: {err2b:?}"
        );
        assert!(
            host2b.dispatched().is_empty(),
            "{shape}: Run 2b must dispatch ZERO siblings, subsequent calls, hooks, or cleanup, got: {:?}",
            host2b.dispatched()
        );
        drop(store2b);

        // Run 3: single unresolved launch reconciles `Completed`.
        // Phase 1 settles `mut0` cleanly without re-dispatch; Phase 2 runs `lane0-next`
        // and `preflightable-sibling`, completing the workflow with `RunOutcome::Succeeded`.
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        let out3 = prog
            .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
            .unwrap();
        assert!(
            matches!(out3, RunOutcome::Succeeded(_)),
            "{shape}: Run 3 must succeed once single unresolved launch reconciles Completed, got: {out3:?}"
        );
        assert!(
            !host3.dispatched().contains(&mut0_frame.to_string()),
            "{shape}: Run 3 must NOT re-dispatch mut0, got: {:?}",
            host3.dispatched()
        );
        assert!(
            host3.dispatched().contains(&"lane0-next".to_string())
                && host3
                    .dispatched()
                    .contains(&"preflightable-sibling".to_string()),
            "{shape}: Run 3 must dispatch both lane0-next and preflightable-sibling after Phase 1 completes, got: {:?}",
            host3.dispatched()
        );
    }
}

#[test]
fn concurrent_suspend_wait_initiating_crash_and_elapsed_deadline_recover_through_phase_one() {
    // Regression for task-2247 Finding 1: Phase-1 recovery of `suspend_wait` remote
    // mutations inside concurrent `parallel` and `for_each` barriers must share the
    // `grant.rs` state machine:
    //  (A) Crash in `Initiating` after launch -> resume runs bounded initiating
    //      reconciliation probe and advances durably to `Suspended` (or completes if
    //      initiating reconciliation confirms completion), without advancing subsequent
    //      lane calls, unlaunched siblings, hooks, or teardown.
    //  (B) `Suspended` wait whose deadline has elapsed -> resume runs final `Timeout`
    //      reconciliation probe and either records `TimedOut` durably (returning
    //      `UnknownOutcome` without re-probing on subsequent resumes) or completes
    //      cleanly when the final probe confirms completion.
    const PARALLEL_SUSPEND_WAIT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_to on_timeout(target: wait_merge) for tag_release {
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step approve = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    exclude: [pr.contributors],
    expires: 10m,
    bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
  )
  require approve is "approve" else cancel("denied")
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: branch true {
      true => {
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit wait_merge.commit_sha
      }
      else => { emit policy.target_sha }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm }
}
"#;

    const FOREACH_SUSPEND_WAIT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_to on_timeout(target: wait_merge) for tag_release {
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step approve = decide(
          choice: ["approve", "deny"],
          authorized_choices: ["approve"],
          quorum: 1 of policy.maintainers,
          exclude: [pr.contributors],
          expires: 10m,
          bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
        )
        require approve is "approve" else cancel("denied")
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let setup_suspend_fixture = |source: &str, dir: &Path| {
        let fixture = Fixture::new();
        let body = fixture.trust_body_with_pr_read(true).replace(
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
            r#"allowed_ops = ["@af/git@1.fetch_pr@1", "@af/git@1.merge@1", "@std/notify@1.send@1"]"#,
        );
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir, Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    FETCH_PR_OP.into(),
                    OperationPin {
                        adapter_digest: digest('3'),
                        authority_instance_id: "concurrency-git-read".into(),
                        kind: DispatchKind::ReadOnlyObservation,
                        ceiling: Allowance {
                            cost_microusd: 0,
                            tokens: 0,
                        },
                    },
                ),
                (
                    MERGE_OP.into(),
                    OperationPin {
                        adapter_digest: digest('a'),
                        authority_instance_id: "concurrency-git".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
            ]),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"repo": REPO});
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
            "jobs": ["mut", "sib"],
        });
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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
        (prog, store, db_path, ctx, pin, trust, inputs, policy)
    };

    let find_merge_effect_key = |store: &Store, run_id: &str| {
        store
            .effect_requests(run_id, "concurrency-git", true)
            .unwrap()
            .into_iter()
            .find(|req| req.consumer.op_id == MERGE_OP)
            .expect("expected persisted merge effect")
            .key
    };

    for (shape, source, merge_frame) in [
        (
            "parallel_suspend_wait",
            PARALLEL_SUSPEND_WAIT,
            "fk1:fan/mut_arm/$arm0/wait_merge",
        ),
        (
            "foreach_suspend_wait",
            FOREACH_SUSPEND_WAIT,
            "fk1:loop_res@0/item_res/$arm0/wait_merge",
        ),
    ] {
        // --- Case 1: Crash in Initiating -> Phase 1 initiating reconcile returns Unknown
        //     -> durably advances Initiating -> Suspended (parks cleanly, zero sibling/subsequent
        //     dispatches) -> callback arrives -> completes cleanly! ---
        {
            let dir = tempdir().unwrap();
            let (prog, mut store, db_path, ctx, pin, trust, inputs, policy) =
                setup_suspend_fixture(source, dir.path());

            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    "unlaunched-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: merge_frame.into(),
                        timeout_ms: 3_000,
                    },
                )]),
            )
            .with_suspend_initiate_behaviors(BTreeMap::from([(
                merge_frame.into(),
                SuspendInitiateBehavior::CrashInitiating,
            )]));
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == merge_frame),
                "{shape}/init-suspend: Run 1 must stop with UncertainDispatch at {merge_frame}, got: {err1:?}"
            );
            let merge_key = find_merge_effect_key(&store, &ctx.run_id);
            let wait1 = store.suspend_wait(&merge_key).unwrap().unwrap();
            assert_eq!(
                wait1.phase,
                afl_engine::storage::SuspendWaitPhase::Initiating,
                "{shape}/init-suspend: wait must remain in Initiating after crash"
            );
            assert_eq!(wait1.initiate_reconciliation.attempts, 0);
            drop(store);

            // Run 2: Resume while callback is Pending and initiating reconcile returns Unknown.
            // Phase 1 MUST perform initiating reconciliation, advance Initiating -> Suspended,
            // and return Outcome::Suspended (NOT UnknownOutcome!), with ZERO dispatches!
            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
            let out2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap();
            let RunOutcome::Suspended(parked) = out2 else {
                panic!("{shape}/init-suspend: Run 2 must park cleanly in Suspended, got: {out2:?}");
            };
            assert_eq!(parked.frame.as_str(), merge_frame);
            assert_eq!(parked.host_wait_token, wait1.host_wait_token);
            let wait2 = store2.suspend_wait(&merge_key).unwrap().unwrap();
            assert_eq!(
                wait2.phase,
                afl_engine::storage::SuspendWaitPhase::Suspended,
                "{shape}/init-suspend: Phase 1 must durably transition Initiating -> Suspended"
            );
            assert_eq!(wait2.initiate_reconciliation.attempts, 1);
            assert!(wait2.initiate_reconciliation.reserved_ms > 0);
            assert_eq!(host2.reconciled(), vec![merge_frame.to_string()]);
            assert!(host2.suspend_initiates().is_empty());
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/init-suspend: Run 2 must dispatch ZERO siblings, subsequent calls, hooks, or cleanup, got: {:?}",
                host2.dispatched()
            );
            drop(store2);

            // Run 3: Callback completes -> Phase 1 settles Completed and Phase 2 executes
            // `lane0-next` and `unlaunched-sibling` cleanly!
            let mut store3 = Store::open(&db_path).unwrap();
            let host3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new())
                .with_suspend_poll_completed(BTreeSet::from([merge_frame.into()]));
            let out3 = prog
                .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
                .unwrap();
            assert!(
                matches!(out3, RunOutcome::Succeeded(_)),
                "{shape}/init-suspend: Run 3 must succeed after callback completes, got: {out3:?}"
            );
            let wait3 = store3.suspend_wait(&merge_key).unwrap().unwrap();
            assert_eq!(
                wait3.phase,
                afl_engine::storage::SuspendWaitPhase::Completed
            );
            assert!(host3.suspend_initiates().is_empty());
            assert!(
                host3.dispatched().contains(&"lane0-next".to_string())
                    && host3
                        .dispatched()
                        .contains(&"unlaunched-sibling".to_string()),
                "{shape}/init-suspend: Run 3 must dispatch lane0-next and unlaunched-sibling, got: {:?}",
                host3.dispatched()
            );
        }

        // --- Case 2: Crash in Initiating -> Phase 1 initiating reconcile observes Completed
        //     -> settles directly and completes workflow cleanly! ---
        {
            let dir = tempdir().unwrap();
            let (prog, mut store, db_path, ctx, pin, trust, inputs, policy) =
                setup_suspend_fixture(source, dir.path());

            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    "unlaunched-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: merge_frame.into(),
                        timeout_ms: 3_000,
                    },
                )]),
            )
            .with_suspend_initiate_behaviors(BTreeMap::from([(
                merge_frame.into(),
                SuspendInitiateBehavior::CrashInitiating,
            )]));
            assert!(matches!(
                prog.execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1),
                Err(ReduceError::UncertainDispatch { ref frame, .. }) if frame == merge_frame
            ));
            let merge_key = find_merge_effect_key(&store, &ctx.run_id);
            drop(store);

            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(merge_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let out2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap();
            assert!(
                matches!(out2, RunOutcome::Succeeded(_)),
                "{shape}/init-complete: Run 2 must succeed when initiating reconcile confirms completion, got: {out2:?}"
            );
            let wait2 = store2.suspend_wait(&merge_key).unwrap().unwrap();
            assert_eq!(
                wait2.phase,
                afl_engine::storage::SuspendWaitPhase::Completed
            );
            assert_eq!(wait2.initiate_reconciliation.attempts, 1);
            assert!(host2.suspend_initiates().is_empty());
            assert!(
                host2.dispatched().contains(&"lane0-next".to_string())
                    && host2
                        .dispatched()
                        .contains(&"unlaunched-sibling".to_string())
            );
        }

        // --- Case 3: Suspended wait whose deadline elapses -> Phase 1 performs final
        //     Timeout reconciliation probe:
        //      (3a) Probe returns Unknown -> durably records `TimedOut`, returns `UnknownOutcome`,
        //           zero dispatches, and subsequent resume does NOT re-probe.
        //      (3b) Probe returns Completed -> settles `Completed` and finishes cleanly. ---
        for probe_completes in [false, true] {
            let dir = tempdir().unwrap();
            let (prog, mut store, db_path, ctx, pin, trust, inputs, policy) =
                setup_suspend_fixture(source, dir.path());

            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    "unlaunched-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: merge_frame.into(),
                        timeout_ms: 3_000,
                    },
                )]),
            )
            .with_suspend_initiate_behaviors(BTreeMap::from([(
                merge_frame.into(),
                SuspendInitiateBehavior::Suspend,
            )]));
            // Note: sibling fails authorize on Run 1 while `wait_merge` parks in `Suspended`;
            // let's make sure `wait_merge` cleanly reached `Suspended` in Store!
            let _run1 = prog.execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1);
            let merge_key = find_merge_effect_key(&store, &ctx.run_id);
            let wait1 = store.suspend_wait(&merge_key).unwrap().unwrap();
            assert_eq!(
                wait1.phase,
                afl_engine::storage::SuspendWaitPhase::Suspended,
                "{shape}/timeout-{probe_completes}: wait must be in Suspended after Run 1"
            );
            let deadline_utc = wait1
                .suspend_deadline_utc_hi_ms
                .unwrap_or(wait1.deadline_anchor_utc_hi_ms);
            let past_deadline_offset = (deadline_utc - NOW) + 5_000;
            drop(store);

            let mut store2 = Store::open(&db_path).unwrap();
            let mut behaviors2 = BTreeMap::new();
            if probe_completes {
                behaviors2.insert(merge_frame.into(), JobBehavior::ReconcileCompleted);
            }
            let host2 = ConcurrencyHost::new(trust.clone(), &pin, 0, behaviors2);
            host2.set_clock_offset_ms(past_deadline_offset);
            let res2 = prog.execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2);

            if probe_completes {
                assert!(
                    matches!(res2, Ok(RunOutcome::Succeeded(_))),
                    "{shape}/timeout-complete: final timeout reconcile Completed must recover run, got: {res2:?}"
                );
                let wait2 = store2.suspend_wait(&merge_key).unwrap().unwrap();
                assert_eq!(
                    wait2.phase,
                    afl_engine::storage::SuspendWaitPhase::Completed
                );
                assert_eq!(wait2.timeout_reconciliation.attempts, 1);
                assert_eq!(host2.reconciled(), vec![merge_frame.to_string()]);
                assert!(host2.suspend_initiates().is_empty());
                assert!(
                    host2.dispatched().contains(&"lane0-next".to_string())
                        && host2
                            .dispatched()
                            .contains(&"unlaunched-sibling".to_string())
                );
            } else {
                let err2 = res2.unwrap_err();
                assert!(
                    matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == merge_frame),
                    "{shape}/timeout-unknown: elapsed wait must return UnknownOutcome({merge_frame}), got: {err2:?}"
                );
                let wait2 = store2.suspend_wait(&merge_key).unwrap().unwrap();
                assert_eq!(
                    wait2.phase,
                    afl_engine::storage::SuspendWaitPhase::TimedOut,
                    "{shape}/timeout-unknown: Phase 1 must durably record TimedOut after final probe"
                );
                assert_eq!(wait2.timeout_reconciliation.attempts, 1);
                assert!(wait2.timeout_reconciliation.reserved_ms > 0);
                assert_eq!(
                    store2.effect(&merge_key).unwrap().unwrap().1,
                    EffectState::Ambiguous
                );
                assert_eq!(host2.reconciled(), vec![merge_frame.to_string()]);
                assert!(host2.suspend_initiates().is_empty());
                assert_eq!(
                    host2.dispatched(),
                    vec!["on-timeout-ran".to_string()],
                    "{shape}/timeout-unknown: reconcile_active_bound > 0 must run on_timeout hook ONLY (zero sibling/subsequent/teardown dispatches), got: {:?}",
                    host2.dispatched()
                );
                drop(store2);

                // Run 3: Resuming an already-TimedOut wait must NOT re-probe, NOT re-dispatch
                // the checkpointed on_timeout hook, and NOT dispatch siblings.
                let mut store3 = Store::open(&db_path).unwrap();
                let host3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
                host3.set_clock_offset_ms(past_deadline_offset + 1_000);
                let err3 = prog
                    .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
                    .unwrap_err();
                assert!(
                    matches!(err3, ReduceError::UnknownOutcome(ref frame) if frame == merge_frame),
                    "{shape}/timeout-unknown: Run 3 must still return UnknownOutcome, got: {err3:?}"
                );
                assert!(
                    host3.reconciled().is_empty(),
                    "{shape}/timeout-unknown: already-TimedOut wait must not re-probe, got: {:?}",
                    host3.reconciled()
                );
                assert!(host3.dispatched().is_empty());
            }
        }

        // --- Case 4: `reconcile_active_bound_ms == 0` (`git.tag@1` non-reconcilable
        //     `suspend_wait`) elapsed-deadline inside concurrent barrier:
        //      (4a) Normal elapsed deadline -> Phase 1 records `TimedOut` (0 probes),
        //           advances to lane replay -> executes `on_timeout` hook and escalates
        //           `RunOutcome::Escalated("suspend_wait_timeout")` (NOT `UnknownOutcome`!)
        //           with zero re-launch / re-probe / `lane0-next`.
        //      (4b) Transient failure during `on_timeout` on Run 2 -> Run 3 skips Phase 1
        //           for the durable `TimedOut` wait (zero re-launch, zero re-probe!),
        //           completes `on_timeout`, and escalates `suspend_wait_timeout`. ---
        const PARALLEL_SUSPEND_ZERO_BOUND: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_to on_timeout(target: wait_tag) for tag_release {
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: branch true {
      true => {
        step wait_tag = call git.tag@1(
          repo: in.repo
          sha: policy.target_sha
          grant: tag_grant
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit wait_tag.commit_sha
      }
      else => { emit policy.target_sha }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm }
}
"#;
        const FOREACH_SUSPEND_ZERO_BOUND: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_to on_timeout(target: wait_tag) for tag_release {
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step wait_tag = call git.tag@1(
          repo: in.repo
          sha: policy.target_sha
          grant: tag_grant
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;
        let (zero_bound_source, tag_frame) = if shape == "parallel_suspend_wait" {
            (
                PARALLEL_SUSPEND_ZERO_BOUND,
                "fk1:fan/mut_arm/$arm0/wait_tag",
            )
        } else {
            (
                FOREACH_SUSPEND_ZERO_BOUND,
                "fk1:loop_res@0/item_res/$arm0/wait_tag",
            )
        };
        for transient_hook_failure in [false, true] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(zero_bound_source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (
                        REMOTE.into(),
                        OperationPin {
                            adapter_digest: digest('a'),
                            authority_instance_id: "concurrency-git".into(),
                            kind: DispatchKind::RemoteMutation,
                            ceiling: Allowance {
                                cost_microusd: 10,
                                tokens: 2,
                            },
                        },
                    ),
                ]),
                providers: BTreeMap::new(),
            };
            let inputs = json!({"repo": REPO});
            let policy = json!({
                "allowed_repos": [REPO],
                "target_sha": SHA,
                "jobs": ["mut", "sib"],
            });
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    "unlaunched-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: tag_frame.into(),
                        timeout_ms: 5_000,
                    },
                )]),
            )
            .with_suspend_initiate_behaviors(BTreeMap::from([(
                tag_frame.into(),
                SuspendInitiateBehavior::Suspend,
            )]));
            let _run1 = prog.execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1);
            let tag_key = store
                .effect_requests(&ctx.run_id, "concurrency-git", true)
                .unwrap()
                .into_iter()
                .find(|req| req.consumer.op_id == REMOTE)
                .expect("expected persisted tag effect")
                .key;
            let wait1 = store.suspend_wait(&tag_key).unwrap().unwrap();
            assert_eq!(
                wait1.phase,
                afl_engine::storage::SuspendWaitPhase::Suspended,
                "{shape}/zero-bound-{transient_hook_failure}: wait must be Suspended after Run 1"
            );
            assert_eq!(wait1.reconcile_active_bound_ms, 0);
            let deadline_utc = wait1
                .suspend_deadline_utc_hi_ms
                .unwrap_or(wait1.deadline_anchor_utc_hi_ms);
            let past_deadline_offset = (deadline_utc - NOW) + 5_000;
            drop(store);

            let mut store2 = Store::open(&db_path).unwrap();
            let mut behaviors2 = BTreeMap::new();
            if transient_hook_failure {
                behaviors2.insert("on-timeout-ran".into(), JobBehavior::FailAuthorizeOnce);
            }
            let host2 = ConcurrencyHost::new(trust.clone(), &pin, 0, behaviors2);
            host2.set_clock_offset_ms(past_deadline_offset);
            let res2 = prog.execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2);

            if !transient_hook_failure {
                assert_eq!(
                    res2.unwrap(),
                    RunOutcome::Escalated("suspend_wait_timeout".into()),
                    "{shape}/zero-bound: must escalate suspend_wait_timeout (not UnknownOutcome)"
                );
                let wait2 = store2.suspend_wait(&tag_key).unwrap().unwrap();
                assert_eq!(wait2.phase, afl_engine::storage::SuspendWaitPhase::TimedOut);
                assert_eq!(wait2.timeout_reconciliation.attempts, 0);
                assert!(host2.reconciled().is_empty());
                assert!(host2.suspend_initiates().is_empty());
                assert!(
                    host2.dispatched().contains(&"on-timeout-ran".to_string()),
                    "{shape}/zero-bound: on_timeout hook must execute, got: {:?}",
                    host2.dispatched()
                );
                assert!(
                    !host2.dispatched().contains(&"lane0-next".to_string()),
                    "{shape}/zero-bound: lane0-next must NOT execute after timeout escalation, got: {:?}",
                    host2.dispatched()
                );
            } else {
                assert!(
                    res2.is_err(),
                    "{shape}/zero-bound-retry: transient on_timeout authorize failure must stop Run 2"
                );
                let wait2 = store2.suspend_wait(&tag_key).unwrap().unwrap();
                assert_eq!(wait2.phase, afl_engine::storage::SuspendWaitPhase::TimedOut);
                assert!(host2.reconciled().is_empty());
                assert!(host2.suspend_initiates().is_empty());
                drop(store2);

                let mut store3 = Store::open(&db_path).unwrap();
                let host3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new());
                host3.set_clock_offset_ms(past_deadline_offset + 1_000);
                let out3 = prog
                    .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
                    .unwrap();
                assert_eq!(
                    out3,
                    RunOutcome::Escalated("suspend_wait_timeout".into()),
                    "{shape}/zero-bound-retry: Run 3 must resume durable TimedOut without re-probing and escalate suspend_wait_timeout"
                );
                assert!(host3.reconciled().is_empty());
                assert!(host3.suspend_initiates().is_empty());
                assert!(host3.dispatched().contains(&"on-timeout-ran".to_string()));
                assert!(!host3.dispatched().contains(&"lane0-next".to_string()));
            }
        }
    }
}

#[test]
fn stopping_sibling_preflight_error_does_not_mask_unresolved_remote_launch_in_parallel_and_for_each()
 {
    // Regression for task-2247 Finding 2: when a concurrent `parallel` or `for_each`
    // barrier has a persisted unresolved `RemoteMutation` launch and a sibling preflight
    // returns a stopping error (`HostUnavailable`), preflight MUST wrap that error in
    // `Error::UncertainDispatch { frame: unresolved_frame, source: HostUnavailable(..) }`
    // instead of returning the raw stopping error and masking the unresolved launch.
    const PARALLEL_STOPPING_SIBLING: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as gh
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    host_err_arm: call notify.send@1(recipient: policy.maintainers, message: "host-err-sibling", timeout: 1m)
    read_arm: call gh.fetch_issue@2(repo: in.repo, issue_number: 7, timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_STOPPING_SIBLING: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as gh
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 3, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sub = branch job == "host_err" {
          true => {
            step bad = call notify.send@1(recipient: policy.maintainers, message: "host-err-sibling", timeout: 1m)
            emit "host-err"
          }
          else => {
            step read = call gh.fetch_issue@2(repo: in.repo, issue_number: 7, timeout: 1m)
            emit read.title
          }
        }
        emit sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "host_err", "read"],
    });

    for (shape, source, mut0_frame) in [
        (
            "parallel_stopping_sibling",
            PARALLEL_STOPPING_SIBLING,
            "fk1:fan/mut_arm",
        ),
        (
            "foreach_stopping_sibling",
            FOREACH_STOPPING_SIBLING,
            "fk1:loop_res@0/item_res/$arm0/mut0",
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@af/github@2.fetch_issue@2", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    ISSUE_READ.into(),
                    OperationPin {
                        adapter_digest: digest('4'),
                        authority_instance_id: "concurrency-gh".into(),
                        kind: DispatchKind::ReadOnlyObservation,
                        ceiling: Allowance {
                            cost_microusd: 0,
                            tokens: 0,
                        },
                    },
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1: RemoteMutation launches and times out (`UncertainDispatch`), while
        // `host-err-sibling` fails authorize once so neither sibling completes.
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "host-err-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: mut0_frame.into(),
                        timeout_ms: 3_000,
                    },
                ),
                ("issue-7".into(), JobBehavior::FailAuthorizeOnce),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
        );
        drop(store);

        // Run 2: On resume, `WORKER_OP` (`host_err_arm` / `host_err` item) returns
        // `ReduceError::HostUnavailable` (which has `stops_teardown() == true`).
        // Preflight MUST wrap that stopping error in `UncertainDispatch` pointing at
        // `mut0_frame` (preserving `HostUnavailable` as `source`), with ZERO dispatches!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new())
            .with_host_unavailable_operations(BTreeSet::from([WORKER_OP.into()]));
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(
                err2,
                ReduceError::UncertainDispatch { ref frame, ref source }
                    if frame == mut0_frame
                        && matches!(source.as_ref(), ReduceError::HostUnavailable(_))
            ),
            "{shape}: Run 2 must wrap stopping sibling error in UncertainDispatch({mut0_frame}, HostUnavailable), got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{shape}: Run 2 must dispatch ZERO siblings, hooks, or cleanup, got: {:?}",
            host2.dispatched()
        );
        assert!(
            host2.reconciled().is_empty(),
            "{shape}: Run 2 must fail closed in preflight without launching Phase 1 or Phase 2, got: {:?}",
            host2.reconciled()
        );
    }
}

#[test]
fn sequential_barrier_max_concurrency_1_runs_unresolved_launch_preflight_and_phase_one() {
    // Regression for sequential barrier bypass (`max_concurrency: 1` / `parallel: 1` +
    // `fail_fast: false`): unresolved-launch preflight and reconciliation-only Phase 1 MUST
    // run BEFORE selecting sequential vs concurrent execution so:
    //  1. A failing sibling preflight (`HostUnavailable`) fails closed with `UncertainDispatch`
    //     and ZERO dispatches / ZERO reconciliation;
    //  2. A persisted `Initiating` or `Suspended` remote-mutation launch recovers via Phase 1
    //     and parks cleanly in `Outcome::Suspended` WITHOUT dispatching arm/item 1 (even under
    //     `fail_fast: false`);
    //  3. Once the callback completes, Phase 1 settles `Completed` and sequential execution
    //     finishes both lanes cleanly.
    const PARALLEL_SEQ: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step approve = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    exclude: [pr.contributors],
    expires: 10m,
    bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
  )
  require approve is "approve" else cancel("denied")
  step fan = parallel(max_concurrency: 1, fail_fast: false) {
    mut_arm: branch true {
      true => {
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit wait_merge.commit_sha
      }
      else => { emit policy.target_sha }
    }
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "seq-sibling", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm }
}
"#;

    const FOREACH_SEQ: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 1) {
    step item_res = branch job == "mut" {
      true => {
        step approve = decide(
          choice: ["approve", "deny"],
          authorized_choices: ["approve"],
          quorum: 1 of policy.maintainers,
          exclude: [pr.contributors],
          expires: 10m,
          bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
        )
        require approve is "approve" else cancel("denied")
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step next0 = call notify.send@1(recipient: policy.maintainers, message: "lane0-next", timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call notify.send@1(recipient: policy.maintainers, message: "seq-sibling", timeout: 1m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    for (shape, source, merge_frame) in [
        (
            "parallel_max_concurrency_1",
            PARALLEL_SEQ,
            "fk1:fan/mut_arm/$arm0/wait_merge",
        ),
        (
            "foreach_parallel_1",
            FOREACH_SEQ,
            "fk1:loop_res@0/item_res/$arm0/wait_merge",
        ),
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture.trust_body_with_pr_read(true).replace(
            r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
            r#"allowed_ops = ["@af/git@1.fetch_pr@1", "@af/git@1.merge@1", "@std/notify@1.send@1"]"#,
        );
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    FETCH_PR_OP.into(),
                    OperationPin {
                        adapter_digest: digest('3'),
                        authority_instance_id: "concurrency-git-read".into(),
                        kind: DispatchKind::ReadOnlyObservation,
                        ceiling: Allowance {
                            cost_microusd: 0,
                            tokens: 0,
                        },
                    },
                ),
                (
                    MERGE_OP.into(),
                    OperationPin {
                        adapter_digest: digest('a'),
                        authority_instance_id: "concurrency-git".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
            ]),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"repo": REPO});
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
            "jobs": ["mut", "sib"],
        });
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1: Crash during `Initiating` on arm/item 0 (`UncertainDispatch`).
        // Even under `fail_fast: false` + `max_concurrency: 1`, `seq-sibling` MUST NOT dispatch!
        let host1 = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new())
            .with_suspend_initiate_behaviors(BTreeMap::from([(
                merge_frame.into(),
                SuspendInitiateBehavior::CrashInitiating,
            )]));
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == merge_frame),
            "{shape}: Run 1 must stop with UncertainDispatch at {merge_frame}, got: {err1:?}"
        );
        assert!(
            !host1.dispatched().contains(&"seq-sibling".to_string()),
            "{shape}: Run 1 must NOT dispatch seq-sibling after UncertainDispatch, got: {:?}",
            host1.dispatched()
        );
        let merge_key = store
            .effect_requests(&ctx.run_id, "concurrency-git", true)
            .unwrap()
            .into_iter()
            .find(|req| req.consumer.op_id == MERGE_OP)
            .expect("persisted merge effect")
            .key;
        drop(store);

        // Run 2a: Sibling preflight fails (`HostUnavailable`) while arm/item 0 has a persisted
        // unresolved launch -> MUST fail closed with `UncertainDispatch(merge_frame, HostUnavailable)`
        // BEFORE sequential execution or Phase 1 reconciliation!
        let mut store2a = Store::open(&db_path).unwrap();
        let host2a = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new())
            .with_host_unavailable_operations(BTreeSet::from([WORKER_OP.into()]));
        let err2a = prog
            .execute(&mut store2a, &ctx.run_id, &inputs, &policy, &pin, &host2a)
            .unwrap_err();
        assert!(
            matches!(
                err2a,
                ReduceError::UncertainDispatch { ref frame, ref source }
                    if frame == merge_frame
                        && matches!(source.as_ref(), ReduceError::HostUnavailable(_))
            ),
            "{shape}: Run 2a must wrap sibling preflight failure in UncertainDispatch({merge_frame}, HostUnavailable), got: {err2a:?}"
        );
        assert!(host2a.dispatched().is_empty());
        assert!(host2a.reconciled().is_empty());
        drop(store2a);

        // Run 2b: Resume with healthy host while callback is Pending -> Phase 1 runs initiating
        // reconciliation, advances `Initiating -> Suspended`, and returns `Outcome::Suspended`
        // BEFORE the sequential loop runs -> `seq-sibling` MUST NOT dispatch!
        let mut store2b = Store::open(&db_path).unwrap();
        let host2b = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let out2b = prog
            .execute(&mut store2b, &ctx.run_id, &inputs, &policy, &pin, &host2b)
            .unwrap();
        assert!(
            matches!(out2b, RunOutcome::Suspended(ref key) if key.frame.as_str() == merge_frame),
            "{shape}: Run 2b must park cleanly in Suspended, got: {out2b:?}"
        );
        let wait2b = store2b.suspend_wait(&merge_key).unwrap().unwrap();
        assert_eq!(
            wait2b.phase,
            afl_engine::storage::SuspendWaitPhase::Suspended
        );
        assert_eq!(wait2b.initiate_reconciliation.attempts, 1);
        assert!(
            host2b.dispatched().is_empty(),
            "{shape}: Run 2b must NOT dispatch seq-sibling, lane0-next, hooks, or cleanup, got: {:?}",
            host2b.dispatched()
        );
        drop(store2b);

        // Run 2c: Resume again while `Suspended` and still `Pending` -> Phase 1 MUST STILL return
        // `Outcome::Suspended` without entering the sequential loop or dispatching `seq-sibling`!
        let mut store2c = Store::open(&db_path).unwrap();
        let host2c = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let out2c = prog
            .execute(&mut store2c, &ctx.run_id, &inputs, &policy, &pin, &host2c)
            .unwrap();
        assert!(
            matches!(out2c, RunOutcome::Suspended(ref key) if key.frame.as_str() == merge_frame),
            "{shape}: Run 2c must stay parked in Suspended, got: {out2c:?}"
        );
        assert!(
            host2c.dispatched().is_empty(),
            "{shape}: Run 2c must NOT dispatch seq-sibling while arm 0 is Suspended, got: {:?}",
            host2c.dispatched()
        );
        drop(store2c);

        // Run 3: Callback completes -> Phase 1 settles `Completed` and sequential execution
        // finishes `lane0-next` and `seq-sibling` cleanly with peak concurrency 1.
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new())
            .with_suspend_poll_completed(BTreeSet::from([merge_frame.into()]));
        let out3 = prog
            .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
            .unwrap();
        assert!(
            matches!(out3, RunOutcome::Succeeded(_)),
            "{shape}: Run 3 must succeed after callback completes, got: {out3:?}"
        );
        assert!(host3.peak_concurrency() <= 1);
        assert!(
            host3.dispatched().contains(&"lane0-next".to_string())
                && host3.dispatched().contains(&"seq-sibling".to_string()),
            "{shape}: Run 3 must dispatch lane0-next and seq-sibling, got: {:?}",
            host3.dispatched()
        );
    }
}

#[test]
fn corrupt_sibling_checkpoint_or_store_error_in_subflow_fails_closed_with_uncertain_dispatch() {
    // Regression for Astra evaluate_goal Point 2: `preflight_subflow_step` (and all other
    // `preflight_*` helpers) MUST propagate `Checkpoint::decode` and `Store` lookup errors
    // instead of swallowing them as `Ok(true)`. When another arm/item holds a persisted
    // unresolved remote launch, the error must immediately fail closed with
    // `UncertainDispatch { frame: unresolved_frame, source }` WITHOUT admitting Phase 1!
    const PARALLEL_SUBFLOW_CORRUPT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow sibling_work(msg: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h }
  step note = call notify.send@1(recipient: policy.maintainers, message: msg, timeout: 1m)
  emit msg
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sub_arm: call sibling_work(msg: "subflow-sibling")
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_SUBFLOW_CORRUPT: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow sibling_work(msg: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h }
  step note = call notify.send@1(recipient: policy.maintainers, message: msg, timeout: 1m)
  emit msg
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sub = call sibling_work(msg: "subflow-sibling")
        emit sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sub"],
    });

    for (shape, source, mut0_frame, sub_frame) in [
        (
            "parallel_subflow",
            PARALLEL_SUBFLOW_CORRUPT,
            "fk1:fan/mut_arm",
            "fk1:fan/sub_arm",
        ),
        (
            "foreach_subflow",
            FOREACH_SUBFLOW_CORRUPT,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/sub",
        ),
    ] {
        for fault in ["corrupt_json", "bad_schema", "store_error"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Persist unresolved RemoteMutation launch while sibling subflow fails authorize
            // before checkpointing.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        mut0_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    ),
                    (
                        "subflow-sibling".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: mut0_frame.into(),
                            timeout_ms: 3_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{fault}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            drop(store);

            // Inject corrupt checkpoint or SQLite Store lookup error at sibling subflow frame.
            let mut store2 = Store::open(&db_path).unwrap();
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            match fault {
                "corrupt_json" => {
                    conn.execute(
                        "INSERT OR REPLACE INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
                        rusqlite::params![&ctx.run_id, sub_frame, b"{not-json".as_slice()],
                    )
                    .unwrap();
                }
                "bad_schema" => {
                    conn.execute(
                        "INSERT OR REPLACE INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
                        rusqlite::params![
                            &ctx.run_id,
                            sub_frame,
                            br#"{"schema":"wrong","control":{"transition":"next"}}"#.as_slice()
                        ],
                    )
                    .unwrap();
                }
                "store_error" => {
                    conn.execute(
                        "INSERT OR REPLACE INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
                        rusqlite::params![&ctx.run_id, sub_frame, b"placeholder".as_slice()],
                    )
                    .unwrap();
                    conn.execute_batch(&format!(
                        "ALTER TABLE checkpoints RENAME TO checkpoints_backup;
                         CREATE VIEW checkpoints AS
                           SELECT run_id, frame_key,
                             CASE WHEN frame_key = '{sub_frame}' THEN 42 ELSE checkpoint END AS checkpoint
                           FROM checkpoints_backup;"
                    ))
                    .unwrap();
                }
                _ => unreachable!(),
            }
            drop(conn);

            // Run 2: Resume MUST fail closed in preflight with `UncertainDispatch(mut0_frame, source)`
            // WITHOUT admitting Phase-1 reconciliation or dispatching any sibling/hook/cleanup!
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            let expected_source = match &err2 {
                ReduceError::UncertainDispatch { frame, source } if frame == mut0_frame => {
                    match fault {
                        "corrupt_json" => matches!(source.as_ref(), ReduceError::Json(_)),
                        "bad_schema" => {
                            matches!(source.as_ref(), ReduceError::Invalid("checkpoint schema"))
                        }
                        "store_error" => matches!(source.as_ref(), ReduceError::Store(_)),
                        _ => unreachable!(),
                    }
                }
                _ => false,
            };
            assert!(
                expected_source,
                "{shape}/{fault}: expected UncertainDispatch({mut0_frame}, {fault}), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{fault}: Phase 1 must NOT be admitted when sibling preflight fails, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{fault}: ZERO dispatches allowed on corrupt/unreadable sibling checkpoint, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn corrupt_inner_let_and_hook_checkpoints_in_sibling_fail_closed_with_uncertain_dispatch() {
    // Regression for Astra evaluate_goal finding: `preflight_unconditional_block` MUST read
    // and decode stored checkpoints for `let` (and all other checkpointed opcodes + step-hook
    // `$filter`/body checkpoints) rather than re-evaluating them. When another lane holds a
    // persisted unresolved `RemoteMutation` and a sibling's inner `let` checkpoint (inside a
    // subflow, a branch arm, or a direct `for_each` body) is corrupt or unreadable — or holds
    // a checkpointed value routing to an unavailable adapter — preflight MUST fail closed
    // immediately with `UncertainDispatch { frame: unresolved_frame, source }` with ZERO
    // Phase-1 reconciliation and ZERO dispatches.
    const PARALLEL_SUBFLOW_INNER_LET: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow sibling_work(msg: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h }
  let prep = msg
  step note = call notify.send@1(recipient: policy.maintainers, message: prep, timeout: 1m)
  emit prep
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sub_arm: call sibling_work(msg: "subflow-sibling")
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_SUBFLOW_INNER_LET: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow sibling_work(msg: Text) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h }
  let prep = msg
  step note = call notify.send@1(recipient: policy.maintainers, message: prep, timeout: 1m)
  emit prep
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    let direct_prep = job
    step item_res = branch direct_prep == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sub = call sibling_work(msg: "subflow-sibling")
        emit sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    const PARALLEL_LET_VALUE_AND_HOOK_FILTER: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow sibling_branch(repo: git.RepoSlug) -> Text {
  limits { max_active_wall: 1h, max_wall: 1h }
  let use_ok = true
  step picked = branch use_ok {
    true => {
      step note = call notify.send@1(recipient: policy.maintainers, message: "subflow-sibling", timeout: 1m)
      emit "ok"
    }
    else => {
      step missing_op = call git.fetch_pr@1(repo: repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
      emit "alt"
    }
  }
  emit picked
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook h_start on_step_start(in.repo == in.repo) for tag_release {
    let started = true
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sub_arm: call sibling_branch(repo: in.repo)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let head_sha_pin = OperationPin {
        adapter_digest: digest('b'),
        authority_instance_id: "concurrency-head-sha".into(),
        kind: DispatchKind::ReadOnlyObservation,
        ceiling: Allowance {
            cost_microusd: 0,
            tokens: 0,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sub"],
    });

    // Part 1: Corrupt JSON, bad schema, and SQLite Store lookup error at inner `let` checkpoints
    // (subflow `let` in `parallel`, subflow `let` in `for_each`, and direct `for_each` body `let`).
    for (shape, source, mut0_frame, let_frame) in [
        (
            "parallel_subflow_inner_let",
            PARALLEL_SUBFLOW_INNER_LET,
            "fk1:fan/mut_arm",
            "fk1:fan/sub_arm/prep",
        ),
        (
            "foreach_subflow_inner_let",
            FOREACH_SUBFLOW_INNER_LET,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/sub/prep",
        ),
        (
            "foreach_direct_let",
            FOREACH_SUBFLOW_INNER_LET,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/direct_prep",
        ),
    ] {
        for fault in ["corrupt_json", "bad_schema", "store_error"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Persist unresolved RemoteMutation launch while sibling executes and
            // checkpoints its inner `let` step before `notify.send@1` fails authorize.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        mut0_frame.into(),
                        JobBehavior::FailDispatchAfterCheckpoint {
                            db_path: db_path.clone(),
                            run_id: ctx.run_id.clone(),
                            checkpoint_frame: let_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                    (
                        "subflow-sibling".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: mut0_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{fault}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(let_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: Run 1 must have persisted the inner `let` checkpoint at {let_frame}"
            );
            drop(store);

            // Inject fault specifically at the inner `let` checkpoint frame.
            let mut store2 = Store::open(&db_path).unwrap();
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            match fault {
                "corrupt_json" => {
                    conn.execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![b"{not-json".as_slice(), &ctx.run_id, let_frame],
                    )
                    .unwrap();
                }
                "bad_schema" => {
                    conn.execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![
                            br#"{"schema":"wrong","control":{"transition":"bind","value":"x"}}"#
                                .as_slice(),
                            &ctx.run_id,
                            let_frame
                        ],
                    )
                    .unwrap();
                }
                "store_error" => {
                    conn.execute_batch(&format!(
                        "ALTER TABLE checkpoints RENAME TO checkpoints_backup;
                         CREATE VIEW checkpoints AS
                           SELECT run_id, frame_key,
                             CASE WHEN frame_key = '{let_frame}' THEN 42 ELSE checkpoint END AS checkpoint
                           FROM checkpoints_backup;"
                    ))
                    .unwrap();
                }
                _ => unreachable!(),
            }
            drop(conn);

            // Run 2: Preflight MUST detect the corrupt/unreadable inner `let` checkpoint and
            // fail closed immediately with `UncertainDispatch(mut0_frame, source)` BEFORE
            // admitting Phase-1 reconciliation or dispatching any sibling/hook/cleanup!
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            let expected_source = match &err2 {
                ReduceError::UncertainDispatch { frame, source } if frame == mut0_frame => {
                    match fault {
                        "corrupt_json" => matches!(source.as_ref(), ReduceError::Json(_)),
                        "bad_schema" => {
                            matches!(source.as_ref(), ReduceError::Invalid("checkpoint schema"))
                        }
                        "store_error" => matches!(source.as_ref(), ReduceError::Store(_)),
                        _ => unreachable!(),
                    }
                }
                _ => false,
            };
            assert!(
                expected_source,
                "{shape}/{fault}: expected UncertainDispatch({mut0_frame}, {fault}), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{fault}: Phase 1 must NOT be admitted on corrupt inner `let` checkpoint, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{fault}: ZERO dispatches allowed on corrupt inner `let` checkpoint, got: {:?}",
                host2.dispatched()
            );
        }
    }

    // Part 2: Stored `let` checkpoint value fidelity AND corrupt `on_step_start` `$filter`
    // checkpoint in sibling subflow both fail closed before Phase-1 reconciliation.
    for case in [
        "stored_let_routes_to_unavailable_adapter",
        "corrupt_step_hook_filter",
    ] {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(true)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@af/git@1.fetch_pr@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@af/git@1.fetch_pr@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(PARALLEL_LET_VALUE_AND_HOOK_FILTER));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
                (FETCH_PR_OP.into(), head_sha_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        let wait_frame = match case {
            "stored_let_routes_to_unavailable_adapter" => "fk1:fan/sub_arm/use_ok",
            "corrupt_step_hook_filter" => {
                "fk1:fan/sub_arm/picked/$arm0/note/$on_step_start/$hook/h_start/$filter"
            }
            _ => unreachable!(),
        };
        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    "fk1:fan/mut_arm".into(),
                    JobBehavior::FailDispatchAfterCheckpoint {
                        db_path: db_path.clone(),
                        run_id: ctx.run_id.clone(),
                        checkpoint_frame: wait_frame.into(),
                        timeout_ms: 5_000,
                    },
                ),
                (
                    "subflow-sibling".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: "fk1:fan/mut_arm".into(),
                        timeout_ms: 5_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == "fk1:fan/mut_arm"),
            "{case}: Run 1 must stop with UncertainDispatch at fk1:fan/mut_arm, got: {err1:?}"
        );
        drop(store);

        let mut store2 = Store::open(&db_path).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        match case {
            "stored_let_routes_to_unavailable_adapter" => {
                // Replace `use_ok`'s valid checkpoint (`true`) with a valid checkpoint binding
                // `false`. If preflight re-evaluated `let use_ok = true` instead of reading the
                // checkpoint, it would take the `true` branch (available) and admit Phase 1!
                let orig: Vec<u8> = conn
                    .query_row(
                        "SELECT checkpoint FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                        rusqlite::params![&ctx.run_id, "fk1:fan/sub_arm/use_ok"],
                        |row| row.get(0),
                    )
                    .unwrap();
                let mut cp_json: Value = serde_json::from_slice(&orig).unwrap();
                assert_eq!(cp_json["control"]["value"], json!(true));
                cp_json["control"]["value"] = json!(false);
                let false_cp = serde_json::to_vec(&cp_json).unwrap();
                let updated = conn
                    .execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![false_cp.as_slice(), &ctx.run_id, "fk1:fan/sub_arm/use_ok"],
                    )
                    .unwrap();
                assert_eq!(updated, 1, "use_ok checkpoint must exist from Run 1");
            }
            "corrupt_step_hook_filter" => {
                let filter_frame =
                    "fk1:fan/sub_arm/picked/$arm0/note/$on_step_start/$hook/h_start/$filter";
                let updated = conn
                    .execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![b"corrupt-bool".as_slice(), &ctx.run_id, filter_frame],
                    )
                    .unwrap();
                assert_eq!(
                    updated, 1,
                    "on_step_start $filter checkpoint must exist from Run 1"
                );
            }
            _ => unreachable!(),
        }
        drop(conn);

        let host2 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([("fk1:fan/mut_arm".into(), JobBehavior::ReconcileCompleted)]),
        );
        let host2 = if case == "stored_let_routes_to_unavailable_adapter" {
            host2.with_unavailable_operations(BTreeSet::from([FETCH_PR_OP.into()]))
        } else {
            host2
        };
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        match case {
            "stored_let_routes_to_unavailable_adapter" => {
                assert!(
                    matches!(
                        &err2,
                        ReduceError::UncertainDispatch { frame, source }
                            if frame == "fk1:fan/mut_arm"
                                && matches!(source.as_ref(), ReduceError::AdapterUnavailable(op) if op == FETCH_PR_OP)
                    ),
                    "{case}: preflight must follow checkpointed `let` value to unavailable adapter, got: {err2:?}"
                );
            }
            "corrupt_step_hook_filter" => {
                assert!(
                    matches!(
                        &err2,
                        ReduceError::UncertainDispatch { frame, source }
                            if frame == "fk1:fan/mut_arm"
                                && matches!(source.as_ref(), ReduceError::Invalid("step hook filter checkpoint"))
                    ),
                    "{case}: preflight must fail closed on corrupt step-hook `$filter` checkpoint, got: {err2:?}"
                );
            }
            _ => unreachable!(),
        }
        assert!(
            host2.reconciled().is_empty(),
            "{case}: Phase 1 must NOT run when sibling preflight fails, got: {:?}",
            host2.reconciled()
        );
        assert!(
            host2.dispatched().is_empty(),
            "{case}: ZERO dispatches allowed on preflight failure, got: {:?}",
            host2.dispatched()
        );
    }
}

#[test]
fn concurrent_phase1_publication_reconciliation_releases_store_lock_across_sink_lookup() {
    // Regression for Finding 1 (`effects.rs::reconcile_unresolved_remote_launch`):
    // When Phase 1 reconciles multiple unresolved publication mutations concurrently,
    // `reconcile_unresolved_remote_launch` MUST release the `Store` mutex before calling
    // `PublicationAdapter::lookup`. Both workers synchronize inside `lookup` via a bounded
    // Condvar wait: if either worker held the `Store` mutex across `lookup`, the second
    // worker would block inside `store.with(...)` before entering `lookup` and `peak_lookups`
    // would be 1 instead of 2!
    use afl_engine::{
        publication::{
            Approval as PubApproval, Check as PubCheck, Error as PubError, GateEvidence, GitHub,
            GitHubIo, Pin as PubPin, Publication, PublicationLookup, Publisher, Receipt, Subject,
            Target, inspect_diff,
        },
        reducer::execution::{AdmittedExecution, PublicationAdapter, PublicationCall},
    };
    use std::process::Command;

    const PUB_PAIR_WORKFLOW: &str = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as gh
import "@af/review@1" as rev

workflow publish_pair {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    base_branch: git.Branch
    base_sha: git.Sha
    head_sha: git.Sha
    tree_ref: ArtifactRef
    diff_ref: ArtifactRef
    diff_digest: Digest
    changed_paths: List<Text>
    evidence_digest: Digest
    summary: Text
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  let issue_number = 19
  step issue = call gh.fetch_issue@2(repo: in.repo, issue_number: issue_number, timeout: 1m)
  step inspect = call git.inspect_candidate@1(repo: in.repo, base_sha: in.base_sha, head_sha: in.head_sha, diff_ref: in.diff_ref, diff_digest: in.diff_digest, timeout: 1m)
  step gate = call rev.verify_goal@1(
    evaluation: { accepted: true, reason: "ok" },
    commit_sha: in.head_sha,
    diff_digest: in.diff_digest,
    checks_digest: in.evidence_digest,
    changed_paths: in.changed_paths,
    rounds_used: 1,
    timeout: 1m
  )
  step approve_a = decide(
    choice: ["open_pr", "discard"],
    authorized_choices: ["open_pr"],
    quorum: 1 of policy.maintainers,
    exclude: [issue.author, issue.editors, inspect.contributors, run.started_by],
    expires: 2m,
    bind: [in.repo, in.base_branch, in.base_sha, issue_number, in.head_sha, in.tree_ref, in.diff_ref, in.diff_digest, in.changed_paths, in.evidence_digest, in.summary]
  )
  step approve_b = decide(
    choice: ["open_pr", "discard"],
    authorized_choices: ["open_pr"],
    quorum: 1 of policy.maintainers,
    exclude: [issue.author, issue.editors, inspect.contributors, run.started_by],
    expires: 2m,
    bind: [in.repo, in.base_branch, in.base_sha, issue_number, in.head_sha, in.tree_ref, in.diff_ref, in.diff_digest, in.changed_paths, in.evidence_digest, in.summary]
  )
  require approve_a is "open_pr" else cancel("Publication A declined")
  require approve_b is "open_pr" else cancel("Publication B declined")
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    open_a: call git.open_pr@1(
      repo: in.repo,
      base_branch: in.base_branch,
      base_sha: in.base_sha,
      head_sha: in.head_sha,
      tree_ref: in.tree_ref,
      diff_ref: in.diff_ref,
      diff_digest: in.diff_digest,
      changed_paths: in.changed_paths,
      evidence_digest: in.evidence_digest,
      issue_number: issue_number,
      summary: in.summary,
      endorse_with: approve_a,
      timeout: 1m
    )
    open_b: call git.open_pr@1(
      repo: in.repo,
      base_branch: in.base_branch,
      base_sha: in.base_sha,
      head_sha: in.head_sha,
      tree_ref: in.tree_ref,
      diff_ref: in.diff_ref,
      diff_digest: in.diff_digest,
      changed_paths: in.changed_paths,
      evidence_digest: in.evidence_digest,
      issue_number: issue_number,
      summary: in.summary,
      endorse_with: approve_b,
      timeout: 1m
    )
  }
  outputs { a: fan.open_a.pr_url, b: fan.open_b.pr_url }
}
"#;

    let run_git = |repo: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    let dir = tempdir().unwrap();
    let repo_dir = dir.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-q", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Concurrency Test"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "concurrency@example.test"],
    );
    run_git(&repo_dir, &["commit", "--allow-empty", "-qm", "base"]);
    run_git(&repo_dir, &["switch", "-qc", "candidate"]);
    fs::write(repo_dir.join("first.txt"), "first\n").unwrap();
    run_git(&repo_dir, &["add", "first.txt"]);
    run_git(&repo_dir, &["commit", "-qm", "candidate"]);
    let base_sha = run_git(&repo_dir, &["rev-parse", "main"]);
    let head_sha = run_git(&repo_dir, &["rev-parse", "candidate"]);
    let subject = Subject {
        repository: REPO.into(),
        base_branch: "main".into(),
        base_sha: base_sha.clone(),
        head_sha: head_sha.clone(),
    };
    let (evidence, patch) = inspect_diff(&repo_dir, &subject).unwrap();
    let tree_bytes = Command::new("git")
        .current_dir(&repo_dir)
        .args(["cat-file", "tree", &evidence.tree_sha])
        .output()
        .unwrap()
        .stdout;
    let tree_ref = format!(
        "artifact:{}@application/vnd.af.tree:{}",
        afl_engine::approval::encoding::hash(&tree_bytes),
        tree_bytes.len()
    );
    let diff_ref = format!(
        "artifact:{}@text/x-patch:{}",
        afl_engine::approval::encoding::hash(&patch),
        patch.len()
    );
    let gate_evidence = GateEvidence {
        schema: "afl/publication-gate@1".into(),
        commit_sha: head_sha.clone(),
        diff_digest: evidence.diff_digest.clone(),
        checks: BTreeMap::from([(
            "gate".into(),
            PubCheck {
                passed: true,
                receipt_digest: digest('8'),
            },
        )]),
        review_digest: digest('9'),
        evaluation_digest: digest('9'),
    };
    let gate_bytes = afl_engine::approval::encoding::canonical(&gate_evidence).unwrap();
    let evidence_digest = gate_evidence.evidence_digest().unwrap();
    let pr_summary = gate_evidence.body(19).unwrap();

    let fixture = Fixture::new();
    let body = fixture
        .trust_body_with_pr_read(true)
        .replace(
            r#"allowed_ops = ["open_pr", "tag", "merge", "seal_snapshot", "fetch_pr"]"#,
            r#"allowed_ops = ["open_pr", "tag", "merge", "seal_snapshot", "fetch_pr", "inspect_candidate"]"#,
        )
        + &format!(
            r#"
[workflows.publish_pair]
repositories = ["{REPO}"]
allowed_ops = ["@af/github@2.fetch_issue@2", "@af/git@1.inspect_candidate@1", "@af/review@1.verify_goal@1", "@af/git@1.open_pr@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
        );
    let trust = VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
    let prog = pinned(dir.path(), Some(PUB_PAIR_WORKFLOW));
    let inputs = json!({
        "repo": REPO,
        "base_branch": "main",
        "base_sha": base_sha,
        "head_sha": head_sha,
        "tree_ref": tree_ref,
        "diff_ref": diff_ref,
        "diff_digest": evidence.diff_digest,
        "changed_paths": evidence.changed_paths,
        "evidence_digest": evidence_digest,
        "summary": pr_summary,
    });
    let policy = json!({
        "allowed_repos": [REPO],
    });
    let pin = ExecutionPolicy {
        origin: ClockEvidence {
            boot_id: "pub-concurrency-boot".into(),
            boot_ms: 0,
            utc_lower_ms: NOW,
            utc_upper_ms: NOW,
        },
        max_slew_ppm: 100_500,
        run_ceiling: Allowance {
            cost_microusd: 1_000_000,
            tokens: 100,
        },
        operations: BTreeMap::from([
            (
                "@af/github@2.fetch_issue@2".into(),
                OperationPin {
                    adapter_digest: digest('1'),
                    authority_instance_id: "pub-gh".into(),
                    kind: DispatchKind::Local,
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                },
            ),
            (
                "@af/git@1.inspect_candidate@1".into(),
                OperationPin {
                    adapter_digest: digest('2'),
                    authority_instance_id: "pub-inspect".into(),
                    kind: DispatchKind::Local,
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                },
            ),
            (
                OPEN.into(),
                OperationPin {
                    adapter_digest: digest('3'),
                    authority_instance_id: "pub-open".into(),
                    kind: DispatchKind::RemoteMutation,
                    ceiling: Allowance {
                        cost_microusd: 0,
                        tokens: 0,
                    },
                },
            ),
        ]),
        providers: BTreeMap::new(),
    };

    let source_bytes = PUB_PAIR_WORKFLOW.as_bytes();
    let ir_bytes = afl_engine::approval::encoding::canonical(prog.ir()).unwrap();
    let pub_pin = PubPin {
        source_digest: afl_engine::approval::encoding::hash(source_bytes),
        ir_digest: afl_engine::approval::encoding::hash(&ir_bytes),
        env_digest: digest('1'),
        lock_digest: digest('2'),
        trust_digest: trust.digest().into(),
        trust_serial: trust.serial(),
    };
    let pub_pin_digest = pub_pin.digest().unwrap();
    let mut ctx = prog
        .execution_context(
            {
                let mut base = run(&trust, false);
                base.workflow = prog.ir().workflow_id.clone();
                base
            },
            &inputs,
            &policy,
            &pin,
        )
        .unwrap();
    ctx.pin_digest = pub_pin_digest;
    let db_path = dir.path().join("store.sqlite");
    let mut store = Store::create(&db_path).unwrap();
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
    let gate_step_frame = FrameKey::new("fk1:gate").unwrap();
    let gate_cp = serde_json::to_vec(&json!({
        "schema": "afl/structural-checkpoint@7",
        "control": {
            "transition": "bind",
            "value": {
                "accepted": true,
                "reason": "ok",
                "pr_body": "ok",
                "evidence_digest": evidence_digest,
                "touches_protected_paths": false
            }
        }
    }))
    .unwrap();
    store
        .record_checkpoint(&ctx.run_id, &gate_step_frame, &gate_cp)
        .unwrap();
    let gate_frame = GateEvidence::review_frame(&gate_step_frame).unwrap();
    store
        .record_checkpoint(&ctx.run_id, &gate_frame, &gate_bytes)
        .unwrap();

    #[derive(Default)]
    struct RemoteState {
        next_pr: i64,
        prs: Vec<Value>,
        fail_post_ambiguous: bool,
    }

    struct RemoteView<'a> {
        base_sha: &'a str,
        head_sha: &'a str,
        state: &'a Mutex<RemoteState>,
    }

    impl GitHubIo for RemoteView<'_> {
        fn get(&mut self, endpoint: &str) -> std::result::Result<Value, PubError> {
            if let Some((_, raw_branch)) = endpoint.split_once("/git/ref/heads/") {
                let branch = raw_branch.replace("%2F", "/");
                let sha = if branch == "main" {
                    self.base_sha
                } else {
                    self.head_sha
                };
                return Ok(json!({
                    "ref": format!("refs/heads/{branch}"),
                    "object": {"type": "commit", "sha": sha}
                }));
            }
            if endpoint.contains("/pulls?") {
                let guard = self.state.lock().unwrap();
                if guard.fail_post_ambiguous {
                    return Err(PubError::AmbiguousEffect);
                }
                let found: Vec<Value> = guard
                    .prs
                    .iter()
                    .filter(|pr| {
                        let branch = pr["head"]["ref"].as_str().unwrap_or("");
                        endpoint.contains(&branch.replace('/', "%2F")) || endpoint.contains(branch)
                    })
                    .cloned()
                    .collect();
                return Ok(Value::Array(found));
            }
            if let Some((_, num_str)) = endpoint.rsplit_once("/pulls/")
                && let Ok(num) = num_str.parse::<i64>()
            {
                let guard = self.state.lock().unwrap();
                if let Some(pr) = guard
                    .prs
                    .iter()
                    .find(|pr| pr["number"].as_i64() == Some(num))
                {
                    return Ok(pr.clone());
                }
            }
            Err(PubError::AmbiguousEffect)
        }

        fn post(&mut self, endpoint: &str, body: &Value) -> std::result::Result<Value, PubError> {
            assert!(endpoint.ends_with("/pulls"), "{endpoint}");
            let mut guard = self.state.lock().unwrap();
            let number = guard.next_pr;
            guard.next_pr += 1;
            let branch = body["head"].as_str().unwrap();
            let pr = json!({
                "number": number,
                "state": "open",
                "title": body["title"],
                "body": body["body"],
                "user": {"login": "publication-bot"},
                "head": {
                    "ref": branch,
                    "sha": self.head_sha,
                    "repo": {"full_name": REPO}
                },
                "base": {
                    "ref": "main",
                    "sha": self.base_sha,
                    "repo": {"full_name": REPO}
                }
            });
            guard.prs.push(pr.clone());
            if guard.fail_post_ambiguous {
                return Err(PubError::AmbiguousEffect);
            }
            Ok(pr)
        }

        fn publisher_login(&mut self) -> std::result::Result<String, PubError> {
            Ok("publication-bot".into())
        }

        fn issue_actors(
            &mut self,
            _: &str,
            _: i64,
        ) -> std::result::Result<BTreeSet<String>, PubError> {
            Ok(BTreeSet::from(["issue-owner".into()]))
        }

        fn push_create(
            &mut self,
            _: &Subject,
            _: &str,
            authorize_send: &dyn Fn() -> std::result::Result<(), PubError>,
        ) -> std::result::Result<(), PubError> {
            authorize_send()
        }
    }

    #[derive(Default)]
    struct LookupSync {
        active: usize,
        peak: usize,
        total: usize,
    }

    struct ConcurrentPubHost<'a> {
        trust: VerifiedTrust,
        fixture: &'a Fixture,
        pin: &'a ExecutionPolicy,
        pub_pin: PubPin,
        repo_dir: std::path::PathBuf,
        subject: Subject,
        gate_frame: FrameKey,
        remote: &'a Mutex<RemoteState>,
        cancellation: AtomicBool,
        lookup_sync: Mutex<LookupSync>,
        lookup_cond: Condvar,
        require_overlap: usize,
        defer_ambiguous_to_non_stopping: bool,
        evidence_diff_digest: String,
        diff_ref: String,
    }

    impl ConcurrentPubHost<'_> {
        fn target<'a>(&'a self, frame: &'a FrameKey) -> Publication<'a> {
            Publication {
                repo: &self.repo_dir,
                subject: &self.subject,
                frame,
                target: Target::Open {
                    issue: 19,
                    gate_frame: &self.gate_frame,
                    local_tree_ref: None,
                },
            }
        }
    }

    impl Host for ConcurrentPubHost<'_> {
        fn trust(&self) -> &VerifiedTrust {
            &self.trust
        }

        fn clock(&self) -> Result<ClockSample> {
            Ok(ClockSample {
                evidence: ClockEvidence {
                    boot_id: self.pin.origin.boot_id.clone(),
                    boot_ms: 100,
                    utc_lower_ms: NOW + 100,
                    utc_upper_ms: NOW + 100,
                },
                observed_utc_ms: NOW + 100,
            })
        }

        fn revoked(&self) -> Result<BTreeSet<String>> {
            Ok(BTreeSet::new())
        }

        fn cancellation(&self) -> &AtomicBool {
            &self.cancellation
        }

        fn adapter(&self, call: &Call<'_>) -> Result<(&dyn Adapter, &OperationPin)> {
            Ok((self, &self.pin.operations[call.operation]))
        }

        fn authorize(&self, _: &RunContext, call: &Call<'_>) -> Result<()> {
            if call.operation == OPEN
                && (call.arguments["repo"] != REPO || call.arguments["base_branch"] != "main")
            {
                return Err(ReduceError::Invalid("GitHub publication host scope"));
            }
            Ok(())
        }

        fn decision(&self, prepared: &PreparedDecision) -> Result<Option<DecisionResponse>> {
            Ok(Some(DecisionResponse {
                choice: "open_pr".into(),
                receipt: signed(prepared, "open_pr", |bytes| {
                    vec![proof(MAINTAINER, &self.fixture.maintainer, bytes)]
                }),
            }))
        }

        fn publication(&self, call: &Call<'_>) -> Option<&dyn PublicationAdapter> {
            (call.operation == OPEN).then_some(self)
        }
    }

    impl Adapter for ConcurrentPubHost<'_> {
        fn dispatch(&self, call: &Call<'_>, _: &EffectRequest) -> Result<Value> {
            match call.operation {
                "@af/github@2.fetch_issue@2" => Ok(json!({
                    "author": OWNER,
                    "editors": [OWNER],
                    "title": "issue 19",
                    "requirements_ref": format!("artifact:{}@text/plain:4", digest('7')),
                })),
                "@af/git@1.inspect_candidate@1" => Ok(json!({
                    "repo": REPO,
                    "base_sha": self.subject.base_sha,
                    "head_sha": self.subject.head_sha,
                    "diff_ref": self.diff_ref,
                    "diff_digest": self.evidence_diff_digest,
                    "contributors": [OWNER],
                })),
                other => Err(ReduceError::AdapterUnavailable(other.into())),
            }
        }
    }

    impl PublicationAdapter for ConcurrentPubHost<'_> {
        fn prepare(
            &self,
            store: &mut Store,
            call: &PublicationCall<'_>,
            spec: approval::DecisionSpec,
            _: &Admission<'_>,
            ttl_ms: i64,
            record: bool,
        ) -> Result<PreparedDecision> {
            let mut remote = RemoteView {
                base_sha: &self.subject.base_sha,
                head_sha: &self.subject.head_sha,
                state: self.remote,
            };
            self.target(call.call.frame)
                .prepare_relative(
                    store,
                    spec,
                    &mut GitHub::new(REPO, &mut remote),
                    ttl_ms,
                    record,
                    call.timing,
                )
                .map_err(|err| ReduceError::Reference(err.to_string()))
        }

        fn check_pending_consumer(
            &self,
            pending: &afl_engine::publication::PendingConsumer<'_>,
        ) -> Result<()> {
            let mut remote = RemoteView {
                base_sha: &self.subject.base_sha,
                head_sha: &self.subject.head_sha,
                state: self.remote,
            };
            let target = self.target(pending.call.call.frame);
            target
                .check_pending_consumer(
                    pending.store,
                    pending.prepared,
                    &pending.admission,
                    &mut GitHub::new(REPO, &mut remote),
                )
                .map_err(|err| ReduceError::Reference(err.to_string()))
        }

        fn publish(
            &self,
            store: &mut Store,
            call: &PublicationCall<'_>,
            approval: PubApproval<'_>,
            admission: &Admission<'_>,
        ) -> Result<Value> {
            let sign = |bytes: &[u8]| -> std::result::Result<String, PubError> {
                Ok(proof(ADMIN, &self.fixture.admin, bytes).signature)
            };
            let publisher = Publisher {
                pin: &self.pub_pin,
                login: "publication-bot",
                public_key: &pubkey(&self.fixture.admin),
                sign: &sign,
            };
            let mut remote = RemoteView {
                base_sha: &self.subject.base_sha,
                head_sha: &self.subject.head_sha,
                state: self.remote,
            };
            let receipt = self
                .target(call.call.frame)
                .publish(
                    store,
                    approval,
                    admission,
                    Some(&publisher),
                    &mut GitHub::new(REPO, &mut remote),
                    call.timing,
                )
                .map_err(|err| match err {
                    PubError::AmbiguousEffect if self.defer_ambiguous_to_non_stopping => {
                        ReduceError::Reference("simulated-ambiguous-network-drop".into())
                    }
                    PubError::AmbiguousEffect => {
                        ReduceError::UnknownOutcome(call.call.frame.as_str().into())
                    }
                    other => ReduceError::Reference(other.to_string()),
                })?;
            Ok(receipt.call_result(REPO))
        }

        fn lookup(
            &self,
            call: &Call<'_>,
            lookup: &PublicationLookup<'_>,
        ) -> Result<Option<Receipt>> {
            assert_eq!(call.arguments["repo"], REPO);
            assert_eq!(call.arguments["base_branch"], "main");
            {
                let mut sync = self.lookup_sync.lock().unwrap();
                sync.active += 1;
                sync.total += 1;
                if sync.active > sync.peak {
                    sync.peak = sync.active;
                }
                self.lookup_cond.notify_all();
                let deadline = Instant::now() + Duration::from_secs(2);
                while sync.peak < self.require_overlap {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (guard, timeout) = self.lookup_cond.wait_timeout(sync, rem).unwrap();
                    sync = guard;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }
            let mut remote = RemoteView {
                base_sha: &self.subject.base_sha,
                head_sha: &self.subject.head_sha,
                state: self.remote,
            };
            let observed = lookup
                .observe(&mut GitHub::new(REPO, &mut remote))
                .map_err(|err| ReduceError::Reference(err.to_string()));
            {
                let mut sync = self.lookup_sync.lock().unwrap();
                sync.active -= 1;
            }
            observed
        }
    }

    let remote_state = Mutex::new(RemoteState {
        next_pr: 101,
        prs: Vec::new(),
        fail_post_ambiguous: true,
    });
    let host1 = ConcurrentPubHost {
        trust: trust.clone(),
        fixture: &fixture,
        pin: &pin,
        pub_pin: pub_pin.clone(),
        repo_dir: repo_dir.clone(),
        subject: subject.clone(),
        gate_frame: gate_frame.clone(),
        remote: &remote_state,
        cancellation: AtomicBool::new(false),
        lookup_sync: Mutex::new(LookupSync::default()),
        lookup_cond: Condvar::new(),
        require_overlap: 1,
        defer_ambiguous_to_non_stopping: true,
        evidence_diff_digest: evidence.diff_digest.clone(),
        diff_ref: diff_ref.clone(),
    };

    // Run 1: Both parallel `git.open_pr@1` arms persist real `afl/git-dispatch@1`
    // checkpoints and ambiguous launched effects after remote PR creation drops the reply.
    // Returning a non-stopping error under `fail_fast: false` ensures both arms deterministically
    // reach `Publication::publish` and persist their genuine `EffectState::Ambiguous` rows
    // without either arm cancelling the other mid-flight.
    let env = json!({});
    let err1 = prog
        .execute_admitted(
            &mut store,
            AdmittedExecution {
                run: &ctx,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &pin,
            },
            &host1,
        )
        .unwrap_err();
    assert!(
        matches!(err1, ReduceError::Reference(_)),
        "Run 1 must stop after both arms persist ambiguous publication effects, got: {err1:?}"
    );
    assert_eq!(
        remote_state.lock().unwrap().prs.len(),
        2,
        "Run 1 must have persisted both remote PR creations before failing"
    );
    drop(store);

    // Run 2: Reopened Store runs Phase-1 concurrent publication reconciliation across 2 workers.
    // Both workers MUST enter `PublicationAdapter::lookup` concurrently (`peak == 2`), proving
    // the `Store` mutex is released before external lookup!
    let mut store2 = Store::open(&db_path).unwrap();
    remote_state.lock().unwrap().fail_post_ambiguous = false;
    let host2 = ConcurrentPubHost {
        trust,
        fixture: &fixture,
        pin: &pin,
        pub_pin,
        repo_dir,
        subject,
        gate_frame,
        remote: &remote_state,
        cancellation: AtomicBool::new(false),
        lookup_sync: Mutex::new(LookupSync::default()),
        lookup_cond: Condvar::new(),
        require_overlap: 2,
        defer_ambiguous_to_non_stopping: false,
        evidence_diff_digest: evidence.diff_digest,
        diff_ref,
    };
    let out2 = prog
        .execute_admitted(
            &mut store2,
            AdmittedExecution {
                run: &ctx,
                inputs: &inputs,
                policy: &policy,
                env: &env,
                execution: &pin,
            },
            &host2,
        )
        .unwrap();
    let sync = host2.lookup_sync.lock().unwrap();
    assert_eq!(
        sync.peak, 2,
        "Phase-1 publication lookups MUST overlap concurrently without holding the Store lock (peak={}, total={})",
        sync.peak, sync.total
    );
    assert_eq!(sync.total, 2);
    match out2 {
        RunOutcome::Succeeded(outputs) => {
            let mut urls = vec![
                outputs["a"].as_str().unwrap().to_owned(),
                outputs["b"].as_str().unwrap().to_owned(),
            ];
            urls.sort();
            assert_eq!(
                urls,
                vec![
                    format!("https://github.com/{REPO}/pull/101"),
                    format!("https://github.com/{REPO}/pull/102"),
                ]
            );
        }
        other => panic!("Run 2 must succeed after concurrent Phase-1 reconciliation: {other:?}"),
    }
}

#[test]
fn inline_approval_child_checkpoint_and_step_hook_filter_corruption_fails_closed_before_phase1() {
    // Regression for Finding 2 (`mod.rs::preflight_inline_approval`, `preflight_arm_step`,
    // `preflight_unconditional_block`):
    // 1. When a sibling `call` with inline approval ALREADY has a stored parent checkpoint
    //    (and step hooks are registered), preflight MUST still load & decode its inline-approval
    //    child checkpoint (`.../approval`) and fail closed with `UncertainDispatch(mut0_frame, src)`
    //    BEFORE admitting Phase-1 reconciliation.
    // 2. When a sibling `call` with inline approval is unfinished (parent & approval checkpoints
    //    absent) and its inline-approval child has a corrupt `on_step_start` `$filter` checkpoint,
    //    preflight MUST fail closed with `UncertainDispatch(mut0_frame, Invalid("step hook filter checkpoint"))`
    //    BEFORE admitting Phase-1 reconciliation.
    const PARALLEL_INLINE_APPROVAL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook asked on_step_start(in.repo == in.repo) for tag_release {
    let asked_marker = true
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_INLINE_APPROVAL: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook asked on_step_start(in.repo == in.repo) for tag_release {
    let asked_marker = true
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
        step after_sib = call notify.send@1(recipient: policy.maintainers, message: "after-sib", timeout: 1m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, source, mut0_frame, parent_frame, approval_frame, filter_frame) in [
        (
            "parallel",
            PARALLEL_INLINE_APPROVAL,
            "fk1:fan/mut_arm",
            "fk1:fan/sib_arm",
            "fk1:fan/sib_arm/approval",
            "fk1:fan/sib_arm/approval/$on_step_start/$hook/asked/$filter",
        ),
        (
            "for_each",
            FOREACH_INLINE_APPROVAL,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/sib",
            "fk1:loop_res@1/item_res/$arm1/sib/approval",
            "fk1:loop_res@1/item_res/$arm1/sib/approval/$on_step_start/$hook/asked/$filter",
        ),
    ] {
        // Part A: Completed sibling `call` (parent checkpoint present) with corrupt/unreadable
        // inline-approval child checkpoint.
        for fault in ["corrupt_json", "bad_schema", "store_error"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Sibling inline-approved call completes and checkpoints BOTH parent and
            // child approval frames, while `mut_arm` (`mut0`) persists an unresolved launch
            // and waits until `parent_frame` is durably committed before returning TimedOut.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        mut0_frame.into(),
                        JobBehavior::FailDispatchAfterCheckpoint {
                            db_path: db_path.clone(),
                            run_id: ctx.run_id.clone(),
                            checkpoint_frame: parent_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                    (parent_frame.into(), JobBehavior::Normal { hold_ms: 0 }),
                    (
                        "after-sib".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: mut0_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{fault}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(parent_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: parent call checkpoint {parent_frame} must exist from Run 1"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(approval_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: child approval checkpoint {approval_frame} must exist from Run 1"
            );
            drop(store);

            // Inject fault specifically on the inline-approval child checkpoint while keeping
            // the completed parent call checkpoint intact.
            let mut store2 = Store::open(&db_path).unwrap();
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            match fault {
                "corrupt_json" => {
                    conn.execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![b"{not-json".as_slice(), &ctx.run_id, approval_frame],
                    )
                    .unwrap();
                }
                "bad_schema" => {
                    conn.execute(
                        "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                        rusqlite::params![
                            br#"{"schema":"wrong","control":{"transition":"bind","value":{"choice":"approve"}}}"#
                                .as_slice(),
                            &ctx.run_id,
                            approval_frame
                        ],
                    )
                    .unwrap();
                }
                "store_error" => {
                    conn.execute_batch(&format!(
                        "ALTER TABLE checkpoints RENAME TO checkpoints_backup;
                         CREATE VIEW checkpoints AS
                           SELECT run_id, frame_key,
                             CASE WHEN frame_key = '{approval_frame}' THEN 42 ELSE checkpoint END AS checkpoint
                           FROM checkpoints_backup;"
                    ))
                    .unwrap();
                }
                _ => unreachable!(),
            }
            drop(conn);

            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            let expected_source = match &err2 {
                ReduceError::UncertainDispatch { frame, source } if frame == mut0_frame => {
                    match fault {
                        "corrupt_json" => matches!(source.as_ref(), ReduceError::Json(_)),
                        "bad_schema" => {
                            matches!(source.as_ref(), ReduceError::Invalid("checkpoint schema"))
                        }
                        "store_error" => matches!(source.as_ref(), ReduceError::Store(_)),
                        _ => unreachable!(),
                    }
                }
                _ => false,
            };
            assert!(
                expected_source,
                "{shape}/{fault}: expected UncertainDispatch({mut0_frame}, {fault}), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{fault}: Phase 1 must NOT run when completed sibling's approval child is corrupt, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{fault}: ZERO dispatches allowed on corrupt approval child, got: {:?}",
                host2.dispatched()
            );
        }

        // Part B: Unfinished sibling `call` (approval pending, parent & approval checkpoints absent)
        // with corrupt `on_step_start` `$filter` checkpoint on the inline-approval child.
        {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Sibling inline approval stays pending (writes `approval`'s `on_step_start`
            // `$filter` checkpoint without checkpointing `approval` or parent call), while
            // `mut_arm` (`mut0`) persists an unresolved RemoteMutation launch and waits until
            // `filter_frame` is durably committed before returning TimedOut.
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    mut0_frame.into(),
                    JobBehavior::FailDispatchAfterCheckpoint {
                        db_path: db_path.clone(),
                        run_id: ctx.run_id.clone(),
                        checkpoint_frame: filter_frame.into(),
                        timeout_ms: 5_000,
                    },
                )]),
            )
            .with_pending_decisions_after(mut0_frame);
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/unfinished_filter: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(parent_frame).unwrap())
                    .unwrap()
                    .is_none(),
                "{shape}/unfinished_filter: parent call checkpoint must be absent"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(approval_frame).unwrap())
                    .unwrap()
                    .is_none(),
                "{shape}/unfinished_filter: approval child checkpoint must be absent"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(filter_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/unfinished_filter: approval child on_step_start $filter checkpoint {filter_frame} must exist"
            );
            drop(store);

            let mut store2 = Store::open(&db_path).unwrap();
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let updated = conn
                .execute(
                    "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                    rusqlite::params![b"not-bool".as_slice(), &ctx.run_id, filter_frame],
                )
                .unwrap();
            assert_eq!(updated, 1);
            drop(conn);

            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            assert!(
                matches!(
                    &err2,
                    ReduceError::UncertainDispatch { frame, source }
                        if frame == mut0_frame
                            && matches!(source.as_ref(), ReduceError::Invalid("step hook filter checkpoint"))
                ),
                "{shape}/unfinished_filter: expected UncertainDispatch({mut0_frame}, step hook filter checkpoint), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/unfinished_filter: Phase 1 must NOT run on corrupt approval child $filter, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/unfinished_filter: ZERO dispatches allowed on corrupt approval child $filter, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn phase1_reconciliation_fail_fast_false_reconciles_all_unresolved_launches_without_cancelling_siblings()
 {
    // Regression for `reconcile_unresolved_remote_launches` respecting `fail_fast`:
    // 1. Concurrent (`max_concurrency: 2, fail_fast: false`) with 3 unresolved launches
    //    `[mut0, mut1, mut2]`: `mut0` returning `UnknownOutcome` must NOT cancel in-flight
    //    `mut1` and must NOT skip queued `mut2`; BOTH `mut1` and `mut2` reconcile to
    //    `EffectState::Completed` while Run 2 still returns `UnknownOutcome(mut0)` with zero
    //    subsequent calls, unlaunched siblings, error hooks, or cleanup dispatched.
    // 2. Sequential (`max_concurrency: 1, fail_fast: false`) with 2 unresolved launches
    //    `[mut0, mut1]`: `mut0` returning `UnknownOutcome` must NOT break before reconciling
    //    `mut1` to `EffectState::Completed`, while still returning `UnknownOutcome(mut0)` with
    //    zero subsequent calls, unlaunched siblings, hooks, or cleanup.
    // 3. Positive control (`max_concurrency: 2, fail_fast: true`): `mut0` returning
    //    `UnknownOutcome` STILL cancels in-flight `mut1` and skips queued `mut2`.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
    });

    for (label, max_concurrency, fail_fast, three_launches) in [
        ("concurrent_fail_fast_false", 2u64, false, true),
        ("sequential_fail_fast_false", 1u64, false, false),
        ("concurrent_fail_fast_true", 2u64, true, true),
    ] {
        let arm2_entry = if three_launches {
            r#"
    arm2: branch true {
      true => {
        step mut2 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step after2 = call notify.send@1(recipient: policy.maintainers, message: "after-mut2", timeout: 1m)
        emit "arm2-done"
      }
      else => { emit "arm2-skip" }
    }"#
        } else {
            ""
        };
        let max_sends = if three_launches { 3 } else { 2 };
        let source = format!(
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: {max_sends}
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {max_concurrency}, fail_fast: {fail_fast}) {{
    arm0: branch true {{
      true => {{
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step after0 = call notify.send@1(recipient: policy.maintainers, message: "after-mut0", timeout: 1m)
        emit "arm0-done"
      }}
      else => {{ emit "arm0-skip" }}
    }}
    arm1: branch true {{
      true => {{
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step after1 = call notify.send@1(recipient: policy.maintainers, message: "after-mut1", timeout: 1m)
        emit "arm1-done"
      }}
      else => {{ emit "arm1-skip" }}
    }}{arm2_entry}
    sib: call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
  }}
  outputs {{ ok: fan.arm0 }}
}}
"#
        );

        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + &format!(
                r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = {max_sends}
scope_keys = ["repo", "sha"]
"#
            );
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(&source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        let mut0_frame = "fk1:fan/arm0/$arm0/mut0";
        let mut1_frame = "fk1:fan/arm1/$arm0/mut1";
        let mut2_frame = "fk1:fan/arm2/$arm0/mut2";

        // Run 1: Persist genuine `effects` + `operation_attempts` launch rows for all target
        // `mut*` frames while keeping `after*`, `arm*`, and `unlaunched-sibling` uncheckpointed
        // and unlaunched. Let `mut0` (and `mut1` in the 3-launch case) complete in Run 1 while
        // `after0`/`after1` fail authorize and the last `mut` fails dispatch with TimedOut; then
        // reset the earlier `mut*` effect rows to `reserved` and remove their checkpoints to
        // represent an in-flight crash across all target launches cleanly and deterministically.
        let last_mut = if three_launches {
            mut2_frame
        } else {
            mut1_frame
        };
        let mut run1_behaviors: BTreeMap<String, JobBehavior> = BTreeMap::from([
            (mut0_frame.into(), JobBehavior::Normal { hold_ms: 0 }),
            ("after-mut0".into(), JobBehavior::FailAuthorizeOnce),
            ("after-mut1".into(), JobBehavior::FailAuthorizeOnce),
            ("after-mut2".into(), JobBehavior::FailAuthorizeOnce),
            (
                "unlaunched-sibling".into(),
                JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                    other_job: last_mut.into(),
                    timeout_ms: 5_000,
                },
            ),
        ]);
        if three_launches {
            run1_behaviors.insert(
                mut1_frame.into(),
                JobBehavior::HoldUntilOtherFinishes {
                    other_job: mut0_frame.into(),
                    timeout_ms: 5_000,
                },
            );
            if fail_fast {
                // Under `fail_fast: true`, let `after-mut0` and `after-mut1` succeed in Run 1 so
                // arm0 finishes and frees a worker to dequeue arm2 while arm1 finishes `mut1`,
                // then `mut2` waits for `mut1`'s checkpoint before timing out.
                run1_behaviors.insert("after-mut0".into(), JobBehavior::Normal { hold_ms: 0 });
                run1_behaviors.insert("after-mut1".into(), JobBehavior::Normal { hold_ms: 0 });
            }
            run1_behaviors.insert(
                mut2_frame.into(),
                JobBehavior::FailDispatchAfterCheckpoint {
                    db_path: db_path.clone(),
                    run_id: ctx.run_id.clone(),
                    checkpoint_frame: mut1_frame.into(),
                    timeout_ms: 5_000,
                },
            );
        } else {
            run1_behaviors.insert(
                mut1_frame.into(),
                JobBehavior::FailDispatch {
                    hold_ms: 0,
                    timeout: true,
                },
            );
        }
        let host1 = ConcurrencyHost::new(trust.clone(), &pin, 0, run1_behaviors);
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == last_mut),
            "{label}: Run 1 must stop with UncertainDispatch at {last_mut}, got: {err1:?}"
        );
        drop(store);

        // Simulate crash before `mut0` (and `mut1` in 3-launch case) settled: mark their real
        // launched `effects` rows back to `reserved` and clear arm/call checkpoints so Phase 1
        // observes all target unresolved launches durably in SQLite.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let reset_frames: &[&str] = if three_launches {
            &[mut0_frame, mut1_frame]
        } else {
            &[mut0_frame]
        };
        for f in reset_frames {
            let updated = conn
                .execute(
                    "UPDATE effects SET state = 'reserved', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
                    rusqlite::params![&ctx.run_id, f],
                )
                .unwrap();
            assert_eq!(
                updated, 1,
                "{label}: Run 1 must have persisted effect row for {f}"
            );
        }
        conn.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key LIKE 'fk1:fan%'",
            rusqlite::params![&ctx.run_id],
        )
        .unwrap();
        drop(conn);

        // Verify all target unresolved launches exist with `launch_recorded == true` and
        // non-completed state before Run 2.
        let mut store2 = Store::open(&db_path).unwrap();
        let all_reqs = store2
            .effect_requests(&ctx.run_id, "concurrency-git", true)
            .unwrap();
        let expected_launch_count = if three_launches { 3 } else { 2 };
        assert_eq!(
            all_reqs.len(),
            expected_launch_count,
            "{label}: expected {expected_launch_count} launched effects before Run 2"
        );
        let req_by_frame: BTreeMap<String, afl_engine::storage::EffectRequest> = all_reqs
            .into_iter()
            .map(|req| (req.frame.as_str().to_owned(), req))
            .collect();

        // Run 2: `mut0` returns `Observation::Unknown`.
        let mut run2_behaviors: BTreeMap<String, JobBehavior> = BTreeMap::new();
        if !fail_fast && three_launches {
            run2_behaviors.insert(
                mut0_frame.into(),
                JobBehavior::HoldMsThenReconcileUnknown { hold_ms: 0 },
            );
            run2_behaviors.insert(
                mut1_frame.into(),
                JobBehavior::ReconcileCompletedAfterOtherReconciles {
                    other_job: mut0_frame.into(),
                    timeout_ms: 5_000,
                },
            );
            run2_behaviors.insert(mut2_frame.into(), JobBehavior::ReconcileCompleted);
        } else if !fail_fast {
            run2_behaviors.insert(
                mut0_frame.into(),
                JobBehavior::HoldMsThenReconcileUnknown { hold_ms: 0 },
            );
            run2_behaviors.insert(mut1_frame.into(), JobBehavior::ReconcileCompleted);
        } else {
            run2_behaviors.insert(
                mut0_frame.into(),
                JobBehavior::ReconcileUnknownAfterOtherStartsReconcile {
                    other_job: mut1_frame.into(),
                    timeout_ms: 5_000,
                },
            );
            run2_behaviors.insert(
                mut1_frame.into(),
                JobBehavior::BlockUntilCallCancelled { max_wait_ms: 3_000 },
            );
            run2_behaviors.insert(mut2_frame.into(), JobBehavior::ReconcileCompleted);
        }

        let host2 = ConcurrencyHost::new(trust, &pin, 0, run2_behaviors);
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == mut0_frame),
            "{label}: Run 2 must fail closed with UnknownOutcome({mut0_frame}), got: {err2:?}"
        );
        // Zero subsequent calls, unlaunched siblings, error hooks, or cleanup in ALL cases!
        assert!(
            host2.dispatched().is_empty(),
            "{label}: ZERO dispatches allowed while an unresolved launch fails Phase 1, got: {:?}",
            host2.dispatched()
        );

        let reconciled = host2.reconciled();
        if !fail_fast {
            assert!(
                host2.cancelled_observed().is_empty(),
                "{label}: fail_fast=false must NOT cancel sibling reconciliations, got: {:?}",
                host2.cancelled_observed()
            );
            assert!(
                reconciled.contains(&mut0_frame.to_string())
                    && reconciled.contains(&mut1_frame.to_string()),
                "{label}: fail_fast=false must reconcile both mut0 and mut1, got: {reconciled:?}"
            );
            assert!(
                matches!(
                    store2.effect(&req_by_frame[mut1_frame].key).unwrap(),
                    Some((_, EffectState::Completed(_)))
                ),
                "{label}: mut1 must be durably settled as Completed in Store"
            );
            if three_launches {
                assert!(
                    reconciled.contains(&mut2_frame.to_string()),
                    "{label}: fail_fast=false must also dequeue and reconcile queued mut2, got: {reconciled:?}"
                );
                assert!(
                    matches!(
                        store2.effect(&req_by_frame[mut2_frame].key).unwrap(),
                        Some((_, EffectState::Completed(_)))
                    ),
                    "{label}: queued mut2 must be durably settled as Completed in Store"
                );
            }
        } else {
            assert!(
                host2.cancelled_observed().contains(mut1_frame),
                "{label}: fail_fast=true control must cancel in-flight mut1, observed={:?}",
                host2.cancelled_observed()
            );
            assert!(
                !reconciled.contains(&mut2_frame.to_string()),
                "{label}: fail_fast=true control must skip queued mut2, reconciled={reconciled:?}"
            );
        }
    }
}

#[test]
fn approved_inline_approval_sibling_live_adapter_failure_fails_closed_before_phase1() {
    // Regression for `effects.rs::preflight_call_adapter`:
    // When an inline-approval sibling `call` (`with approval(...)`) ALREADY has a persisted
    // `Approved` checkpoint (`choice == "approve"`), is NOT yet launched/checkpointed itself,
    // and its live adapter fails (`HostUnavailable` or `AdapterUnavailable`), barrier preflight
    // MUST check the live adapter and fail closed with `UncertainDispatch(mut0_frame, source)`
    // BEFORE admitting Phase-1 reconciliation on the sibling arm's unresolved remote launch.
    const PARALLEL_APPROVED_SIB: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_APPROVED_SIB: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib = call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
        emit "sib-done"
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, source, mut0_frame, parent_frame, approval_frame) in [
        (
            "parallel",
            PARALLEL_APPROVED_SIB,
            "fk1:fan/mut_arm",
            "fk1:fan/sib_arm",
            "fk1:fan/sib_arm/approval",
        ),
        (
            "for_each",
            FOREACH_APPROVED_SIB,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/sib",
            "fk1:loop_res@1/item_res/$arm1/sib/approval",
        ),
    ] {
        for fault in ["host_unavailable", "adapter_unavailable"] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Sibling inline approval completes and commits `approval_frame`
            // (`choice == "approve"`), then `sib` fails `authorize` AFTER `mut0` fails dispatch
            // so `sib` stays unlaunched and uncheckpointed while `mut0` persists an unresolved
            // launch. `mut0` waits on `approval_frame` in SQLite (zero race!).
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        mut0_frame.into(),
                        JobBehavior::FailDispatchAfterCheckpoint {
                            db_path: db_path.clone(),
                            run_id: ctx.run_id.clone(),
                            checkpoint_frame: approval_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                    (
                        parent_frame.into(),
                        JobBehavior::FailAuthorizeAfterCheckpointAndOtherFinishes {
                            db_path: db_path.clone(),
                            run_id: ctx.run_id.clone(),
                            checkpoint_frame: approval_frame.into(),
                            other_job: mut0_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{fault}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(approval_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: inline approval checkpoint {approval_frame} must exist from Run 1"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(parent_frame).unwrap())
                    .unwrap()
                    .is_none(),
                "{shape}/{fault}: sibling call checkpoint {parent_frame} must be absent from Run 1"
            );
            assert!(
                !host1.dispatched().contains(&parent_frame.to_string()),
                "{shape}/{fault}: sibling call must remain unlaunched in Run 1, got: {:?}",
                host1.dispatched()
            );
            drop(store);

            // Run 2: `mut0`'s own live adapter is healthy and ready to reconcile, while the
            // Approved-but-unlaunched inline-approval sibling's live adapter fails with
            // `HostUnavailable` / `AdapterUnavailable`. Preflight MUST catch it and return
            // `UncertainDispatch(mut0_frame, source)` BEFORE admitting Phase-1 reconciliation!
            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let host2 = match fault {
                "host_unavailable" => {
                    host2.with_host_unavailable_frames(BTreeSet::from([parent_frame.into()]))
                }
                "adapter_unavailable" => {
                    host2.with_unavailable_frames(BTreeSet::from([parent_frame.into()]))
                }
                _ => unreachable!(),
            };
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            let expected = match &err2 {
                ReduceError::UncertainDispatch { frame, source } if frame == mut0_frame => {
                    match fault {
                        "host_unavailable" => {
                            matches!(source.as_ref(), ReduceError::HostUnavailable(_))
                        }
                        "adapter_unavailable" => {
                            matches!(source.as_ref(), ReduceError::AdapterUnavailable(_))
                        }
                        _ => unreachable!(),
                    }
                }
                _ => false,
            };
            assert!(
                expected,
                "{shape}/{fault}: expected UncertainDispatch({mut0_frame}, {fault}), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{fault}: Phase 1 must NOT run when Approved sibling adapter fails, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{fault}: ZERO dispatches allowed on Approved sibling adapter failure, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn completed_sibling_corrupt_descendant_memory_checkpoint_fails_closed_before_phase1() {
    // Regression for Astra `evaluate_goal` (`mod.rs::load_preflight_checkpoint` /
    // `validate_preflight_descendant_memory_checkpoints`):
    // When a completed sibling subflow (whose own checkpoint is present and valid) has a
    // corrupt or invalid descendant `"memory"` checkpoint while another arm has a persisted
    // unresolved `RemoteMutation` launch, barrier preflight MUST decode and validate descendant
    // `"memory"` checkpoints (matching `restore_checkpointed_barrier_reads`) and fail closed
    // with `Error::UncertainDispatch { frame: mut0_frame, source }` BEFORE admitting Phase 1.
    const PARALLEL_COMPLETED_SUBFLOW_MEMORY: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow mem_subflow() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory cache : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  step read_val = call cache.get(key: "k1", timeout: 1m)
  emit "sub-done"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sub_arm: call mem_subflow()
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const FOREACH_COMPLETED_SUBFLOW_MEMORY: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow mem_subflow() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory cache : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  step read_val = call cache.get(key: "k1", timeout: 1m)
  emit "sub-done"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sub = call mem_subflow()
        step after_sib = call notify.send@1(recipient: policy.maintainers, message: "after-sib", timeout: 1m)
        emit sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#;

    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sub"],
    });

    for (shape, source, mut0_frame, sub_frame, mem_frame) in [
        (
            "parallel",
            PARALLEL_COMPLETED_SUBFLOW_MEMORY,
            "fk1:fan/mut_arm",
            "fk1:fan/sub_arm",
            "fk1:fan/sub_arm/cache",
        ),
        (
            "for_each",
            FOREACH_COMPLETED_SUBFLOW_MEMORY,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res/$arm1/sub",
            "fk1:loop_res@1/item_res/$arm1/sub/cache",
        ),
    ] {
        for fault in [
            "corrupt_json",
            "bad_schema",
            "invalid_scope_key",
            "store_error",
        ] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Sibling subflow completes and checkpoints BOTH `mem_frame` and `sub_frame`
            // while `mut0_frame` waits on `sub_frame` before returning TimedOut (`UncertainDispatch`).
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([
                    (
                        mut0_frame.into(),
                        JobBehavior::FailDispatchAfterCheckpoint {
                            db_path: db_path.clone(),
                            run_id: ctx.run_id.clone(),
                            checkpoint_frame: sub_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                    (
                        "after-sib".into(),
                        JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                            other_job: mut0_frame.into(),
                            timeout_ms: 5_000,
                        },
                    ),
                ]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{fault}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(sub_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: completed sibling subflow checkpoint {sub_frame} must exist from Run 1"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(mem_frame).unwrap())
                    .unwrap()
                    .is_some(),
                "{shape}/{fault}: descendant memory checkpoint {mem_frame} must exist from Run 1"
            );
            drop(store);

            // Inject fault specifically on the descendant `"memory"` checkpoint while keeping the
            // completed sibling subflow checkpoint intact.
            let mut store2 = Store::open(&db_path).unwrap();
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            match fault {
                "corrupt_json" => {
                    let updated = conn
                        .execute(
                            "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                            rusqlite::params![b"{not-json".as_slice(), &ctx.run_id, mem_frame],
                        )
                        .unwrap();
                    assert_eq!(updated, 1);
                }
                "bad_schema" => {
                    let updated = conn
                        .execute(
                            "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                            rusqlite::params![
                                br#"{"schema":"wrong","control":{"transition":"bind","value":{"name":"cache","scope_key":"run:x"}}}"#
                                    .as_slice(),
                                &ctx.run_id,
                                mem_frame
                            ],
                        )
                        .unwrap();
                    assert_eq!(updated, 1);
                }
                "invalid_scope_key" => {
                    let orig: Vec<u8> = conn
                        .query_row(
                            "SELECT checkpoint FROM checkpoints WHERE run_id = ?1 AND frame_key = ?2",
                            rusqlite::params![&ctx.run_id, mem_frame],
                            |row| row.get(0),
                        )
                        .unwrap();
                    let mut cp_json: Value = serde_json::from_slice(&orig).unwrap();
                    cp_json["control"]["value"]["scope_key"] = json!("not-a-valid-scope");
                    let bad_scope = serde_json::to_vec(&cp_json).unwrap();
                    let updated = conn
                        .execute(
                            "UPDATE checkpoints SET checkpoint = ?1 WHERE run_id = ?2 AND frame_key = ?3",
                            rusqlite::params![bad_scope.as_slice(), &ctx.run_id, mem_frame],
                        )
                        .unwrap();
                    assert_eq!(updated, 1);
                }
                "store_error" => {
                    conn.execute_batch(&format!(
                        "ALTER TABLE checkpoints RENAME TO checkpoints_backup;
                         CREATE VIEW checkpoints AS
                           SELECT run_id, frame_key,
                             CASE WHEN frame_key = '{mem_frame}' THEN 42 ELSE checkpoint END AS checkpoint
                           FROM checkpoints_backup;"
                    ))
                    .unwrap();
                }
                _ => unreachable!(),
            }
            drop(conn);

            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            let expected = match &err2 {
                ReduceError::UncertainDispatch { frame, source } if frame == mut0_frame => {
                    match fault {
                        "corrupt_json" => matches!(source.as_ref(), ReduceError::Json(_)),
                        "bad_schema" => {
                            matches!(source.as_ref(), ReduceError::Invalid("checkpoint schema"))
                        }
                        "invalid_scope_key" => matches!(source.as_ref(), ReduceError::Store(_)),
                        "store_error" => matches!(source.as_ref(), ReduceError::Store(_)),
                        _ => unreachable!(),
                    }
                }
                _ => false,
            };
            assert!(
                expected,
                "{shape}/{fault}: expected UncertainDispatch({mut0_frame}, {fault}), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{fault}: Phase 1 must NOT run on corrupt descendant memory checkpoint, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{fault}: ZERO dispatches allowed on corrupt descendant memory checkpoint, got: {:?}",
                host2.dispatched()
            );
        }
    }
}

#[test]
fn corrupt_inline_approval_control_transition_fails_closed_before_phase1() {
    // Regression for Astra `evaluate_goal` (`mod.rs::preflight_inline_approval` &
    // `effects.rs::preflight_call_adapter`):
    // A stored inline-approval child checkpoint with `Control::Next` (or `Control::Emit` /
    // `Control::Continue` / `Control::Break`) decodes cleanly, but `call_state` rejects it as
    // `Invalid("inline approval transition")`. Across BOTH `parallel` and `for_each`, in BOTH
    // concurrent (`max_concurrency: 2` / `parallel: 2`) and sequential (`max_concurrency: 1` /
    // `parallel: 1`) modes, with an unfinished sibling call and a persisted unresolved remote
    // mutation launch in another arm/iteration, barrier preflight MUST immediately fail closed
    // with `UncertainDispatch { frame: mut0_frame, source: Invalid("inline approval transition") }`
    // with zero Phase-1 reconciliations, zero sibling dispatches, zero `on_error` hooks, and
    // zero teardown cleanups.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, is_parallel, limit) in [
        ("parallel_concurrent", true, 2u64),
        ("parallel_sequential", true, 1u64),
        ("for_each_concurrent", false, 2u64),
        ("for_each_sequential", false, 1u64),
    ] {
        let source = if is_parallel {
            format!(
                r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
  }}
  outputs {{ commit_sha: fan.mut_arm.commit_sha }}
}}
"#
            )
        } else {
            format!(
                r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: {limit}) {{
    step item_res = branch job == "mut" {{
      true => {{
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }}
      else => {{
        step sib = call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
        emit "sib-done"
      }}
    }}
    yield item_res
  }}
  outputs {{ ok: "done" }}
}}
"#
            )
        };
        let (mut0_frame, sib_frame, approval_frame) = if is_parallel {
            (
                "fk1:fan/mut_arm",
                "fk1:fan/sib_arm",
                "fk1:fan/sib_arm/approval",
            )
        } else {
            (
                "fk1:loop_res@0/item_res/$arm0/mut0",
                "fk1:loop_res@1/item_res/$arm1/sib",
                "fk1:loop_res@1/item_res/$arm1/sib/approval",
            )
        };

        for (transition_label, bad_control) in [
            ("next", json!({"transition": "next"})),
            ("emit", json!({"transition": "emit", "value": "bogus"})),
        ] {
            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(&source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Run 1: Persist an unresolved remote launch at `mut0_frame` while keeping `sib`
            // unfinished (no sibling dispatch, no parent checkpoint).
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                )]),
            )
            .with_pending_decisions_after(mut0_frame);
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{shape}/{transition_label}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            assert!(
                store
                    .checkpoint(&ctx.run_id, &FrameKey::new(sib_frame).unwrap())
                    .unwrap()
                    .is_none(),
                "{shape}/{transition_label}: sibling call checkpoint {sib_frame} must be absent"
            );
            assert!(
                !host1.dispatched().contains(&sib_frame.to_string()),
                "{shape}/{transition_label}: sibling must NOT dispatch in Run 1, got: {:?}",
                host1.dispatched()
            );

            // Store a decodable-but-invalid `Control::Next` / `Control::Emit` checkpoint on the
            // inline-approval child frame.
            let bad_cp_bytes = serde_json::to_vec(&json!({
                "schema": "afl/structural-checkpoint@7",
                "control": bad_control,
            }))
            .unwrap();
            store
                .record_checkpoint(
                    &ctx.run_id,
                    &FrameKey::new(approval_frame).unwrap(),
                    &bad_cp_bytes,
                )
                .unwrap();
            drop(store);

            // Run 2: `mut0` is ready to reconcile cleanly, yet preflight MUST reject the corrupt
            // inline-approval transition immediately with `UncertainDispatch(mut0_frame,
            // Invalid("inline approval transition"))` BEFORE Phase 1!
            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            assert!(
                matches!(
                    &err2,
                    ReduceError::UncertainDispatch { frame, source }
                        if frame == mut0_frame
                            && matches!(source.as_ref(), ReduceError::Invalid("inline approval transition"))
                ),
                "{shape}/{transition_label}: expected UncertainDispatch({mut0_frame}, Invalid(\"inline approval transition\")), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{transition_label}: ZERO Phase-1 reconciliations allowed, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{transition_label}: ZERO sibling/hook/cleanup dispatches allowed, got: {:?}",
                host2.dispatched()
            );
            let reqs = store2
                .effect_requests(&ctx.run_id, "concurrency-git", true)
                .unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                !matches!(
                    store2.effect(&reqs[0].key).unwrap(),
                    Some((_, EffectState::Completed(_)))
                ),
                "{shape}/{transition_label}: unresolved launch must remain unsettled in Store"
            );
        }
    }
}

#[test]
fn corrupt_sibling_invalid_control_transitions_fail_closed_before_phase1() {
    // Parity-audit regression across all remaining runtime `Control` exit validators in preflight:
    // 1. `for_each` (`parallel: 2` and `parallel: 1`): sibling iteration checkpoint with
    //    `Control::Break` -> immediate `UncertainDispatch(mut0_frame, Invalid("for_each exit"))`.
    // 2. `parallel` step hook (`on_step_start`): hook body checkpoint with `Control::Emit`
    //    -> immediate `UncertainDispatch(mut0_frame, Invalid("step hook exit"))`.
    // 3. `parallel` `revise` arm: iteration `$exit` checkpoint corrupted to `Control::Next`
    //    -> immediate `UncertainDispatch(mut0_frame, Invalid("revise exit"))`.
    // In every case, ZERO Phase-1 reconciliations, ZERO sibling dispatches, ZERO `on_error`
    // hooks, and ZERO teardown cleanups may execute.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    let foreach_source = |parallel: u64| {
        format!(
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: {parallel}) {{
    step item_res = branch job == "mut" {{
      true => {{
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }}
      else => {{
        step sib = call notify.send@1(recipient: policy.maintainers, message: "sib-dispatched", timeout: 1m)
        emit "sib-done"
      }}
    }}
    yield item_res
  }}
  outputs {{ ok: "done" }}
}}
"#
        )
    };

    const STEP_HOOK_SOURCE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook start_sib on_step_start(target: sib_arm) for tag_release {
    let hook_note = "started"
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "sib-dispatched", timeout: 1m)
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    const REVISE_ARM_SOURCE: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    rev_arm: revise(initial: { done: false }, max_iterations: 1, on_exhaust: emit_state) state {
      break { done: true }
    }
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#;

    let cases: Vec<(&str, String, &str, &str, Value, &'static str)> = vec![
        (
            "for_each_concurrent_break",
            foreach_source(2),
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res",
            json!({"transition": "break", "value": "bad"}),
            "for_each exit",
        ),
        (
            "for_each_sequential_break",
            foreach_source(1),
            "fk1:loop_res@0/item_res/$arm0/mut0",
            "fk1:loop_res@1/item_res",
            json!({"transition": "break", "value": "bad"}),
            "for_each exit",
        ),
        (
            "step_hook_emit",
            STEP_HOOK_SOURCE.to_owned(),
            "fk1:fan/mut_arm",
            "fk1:fan/sib_arm/$on_step_start/$hook/start_sib/hook_note",
            json!({"transition": "emit", "value": "bad"}),
            "step hook exit",
        ),
        (
            "revise_next_exit",
            REVISE_ARM_SOURCE.to_owned(),
            "fk1:fan/mut_arm",
            "fk1:fan/rev_arm@0/$exit",
            json!({"transition": "next"}),
            "revise exit",
        ),
    ];

    for (label, source, mut0_frame, corrupt_frame, bad_control, expected_invalid) in cases {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(&source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        let host1 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([
                (
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                ),
                (
                    "sib-dispatched".into(),
                    JobBehavior::FailAuthorizeOnceAfterOtherFinishes {
                        other_job: mut0_frame.into(),
                        timeout_ms: 5_000,
                    },
                ),
            ]),
        );
        let err1 = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
            .unwrap_err();
        assert!(
            matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
            "{label}: Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
        );
        drop(store);

        // Clear any sibling checkpoints from Run 1 and inject ONLY the exact target corrupt
        // Control transition checkpoint so Run 2 deterministically exercises preflight parity.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND (frame_key LIKE 'fk1:fan%' OR frame_key LIKE 'fk1:loop_res%')",
            rusqlite::params![&ctx.run_id],
        )
        .unwrap();
        let bad_cp_bytes = serde_json::to_vec(&json!({
            "schema": "afl/structural-checkpoint@7",
            "control": bad_control,
        }))
        .unwrap();
        conn.execute(
            "INSERT INTO checkpoints (run_id, frame_key, checkpoint) VALUES (?1, ?2, ?3)",
            rusqlite::params![&ctx.run_id, corrupt_frame, bad_cp_bytes.as_slice()],
        )
        .unwrap();
        drop(conn);

        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(
                &err2,
                ReduceError::UncertainDispatch { frame, source }
                    if frame == mut0_frame
                        && matches!(source.as_ref(), ReduceError::Invalid(msg) if *msg == expected_invalid)
            ),
            "{label}: expected UncertainDispatch({mut0_frame}, Invalid({expected_invalid:?})), got: {err2:?}"
        );
        assert!(
            host2.reconciled().is_empty(),
            "{label}: ZERO Phase-1 reconciliations allowed, got: {:?}",
            host2.reconciled()
        );
        assert!(
            host2.dispatched().is_empty(),
            "{label}: ZERO sibling/hook/cleanup dispatches allowed, got: {:?}",
            host2.dispatched()
        );
    }
}

#[test]
fn phase1_defers_on_timeout_hooks_until_all_other_remote_launches_settle() {
    // Regression for `mod.rs::reconcile_unresolved_remote_launches` (sequential & concurrent):
    // When a `fail_fast: false` barrier has two persisted remote launches and Lane A
    // (`suspend_wait`) reaches `TimedOut` while Lane B remains unsettled (`UnknownOutcome` or
    // `Suspended`), Phase 1 MUST NOT fire Lane A's `on_timeout` hook until Lane B settles!
    // Lane A's timed-out state remains durable in `Store`; on a later resume once Lane B
    // settles, Lane A's deferred `on_timeout` hook runs cleanly (zero re-launch, zero
    // re-probe) and produces:
    //  - `UnknownOutcome(lane_a)` BEFORE normal lane execution when `reconcile_active_bound_ms > 0`,
    //  - `RunOutcome::Escalated("suspend_wait_timeout")` when `reconcile_active_bound_ms == 0`.
    const FETCH_PR_OP: &str = "@af/git@1.fetch_pr@1";
    const MERGE_OP: &str = "@af/git@1.merge@1";
    let past_deadline_offset: i64 = 30_000;

    // Part A: `reconcile_active_bound_ms > 0` (`git.merge@1` `suspend_wait`) alongside an
    // unsettled sibling remote launch (`git.tag@1` returning `UnknownOutcome` on Resume 1 and
    // `ReconcileCompleted` on Resume 2) across BOTH `parallel` and `for_each`, in BOTH
    // concurrent (`2`) and sequential (`1`) modes.
    for (label, is_parallel, limit) in [
        ("parallel_concurrent_bound_pos", true, 2u64),
        ("parallel_sequential_bound_pos", true, 1u64),
        ("for_each_concurrent_bound_pos", false, 2u64),
        ("for_each_sequential_bound_pos", false, 1u64),
    ] {
        let source = if is_parallel {
            format!(
                r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_to on_timeout(target: wait_merge) for tag_release {{
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step approve = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    exclude: [pr.contributors],
    expires: 10m,
    bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
  )
  require approve is "approve" else cancel("denied")
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    arm0: branch true {{
      true => {{
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step after0 = call notify.send@1(recipient: policy.maintainers, message: "after-wait-merge", timeout: 1m)
        emit wait_merge.commit_sha
      }}
      else => {{ emit policy.target_sha }}
    }}
    arm1: branch true {{
      true => {{
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step after1 = call notify.send@1(recipient: policy.maintainers, message: "after-mut1", timeout: 1m)
        emit mut1.commit_sha
      }}
      else => {{ emit policy.target_sha }}
    }}
    sib_arm: call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
  }}
  outputs {{ commit_sha: fan.arm0 }}
}}
"#
            )
        } else {
            format!(
                r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_to on_timeout(target: wait_merge) for tag_release {{
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step loop_res = for_each job in policy.jobs with (max_items: 3, parallel: {limit}) {{
    step item_res = branch job {{
      "merge" => {{
        step approve = decide(
          choice: ["approve", "deny"],
          authorized_choices: ["approve"],
          quorum: 1 of policy.maintainers,
          exclude: [pr.contributors],
          expires: 10m,
          bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
        )
        require approve is "approve" else cancel("denied")
        step wait_merge = call git.merge@1(
          repo: in.repo
          pr_number: 1
          base_branch: pr.base_branch
          base_sha: pr.base_sha
          head_sha: policy.target_sha
          diff_digest: pr.diff_digest
          endorse_with: approve
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          reconcile_timeout: 2s
          retries: 1
          cancel_grace: 200ms
          timeout: 10s
        )
        step after0 = call notify.send@1(recipient: policy.maintainers, message: "after-wait-merge", timeout: 1m)
        emit "merge-done"
      }}
      "tag" => {{
        step mut1 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        step after1 = call notify.send@1(recipient: policy.maintainers, message: "after-mut1", timeout: 1m)
        emit "tag-done"
      }}
      else => {{
        step sib = call notify.send@1(recipient: policy.maintainers, message: "unlaunched-sibling", timeout: 1m)
        emit "sib-done"
      }}
    }}
    yield item_res
  }}
  outputs {{ ok: "done" }}
}}
"#
            )
        };
        let (merge_frame, tag_frame) = if is_parallel {
            ("fk1:fan/arm0/$arm0/wait_merge", "fk1:fan/arm1/$arm0/mut1")
        } else {
            (
                "fk1:loop_res@0/item_res/$arm0/wait_merge",
                "fk1:loop_res@1/item_res/$arm1/mut1",
            )
        };

        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(true)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.fetch_pr@1", "@af/git@1.merge@1", "@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(&source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    FETCH_PR_OP.into(),
                    OperationPin {
                        adapter_digest: digest('3'),
                        authority_instance_id: "concurrency-git-read".into(),
                        kind: DispatchKind::ReadOnlyObservation,
                        ceiling: Allowance {
                            cost_microusd: 0,
                            tokens: 0,
                        },
                    },
                ),
                (
                    MERGE_OP.into(),
                    OperationPin {
                        adapter_digest: digest('a'),
                        authority_instance_id: "concurrency-git".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
                (
                    REMOTE.into(),
                    OperationPin {
                        adapter_digest: digest('b'),
                        authority_instance_id: "concurrency-git-tag".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
            ]),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"repo": REPO});
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
            "jobs": ["merge", "tag", "sib"],
        });
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1a: Initiate `wait_merge` so its real `effects` + `suspend_waits` + launch rows are
        // durably committed in SQLite (`SuspendWaitPhase::Suspended`, `launch_recorded = true`).
        let host1a = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let out1a = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1a)
            .unwrap();
        assert!(
            matches!(out1a, RunOutcome::Suspended(ref k) if k.frame.as_str() == merge_frame),
            "{label}: Run 1a must initiate and park wait_merge at {merge_frame}, got: {out1a:?}"
        );

        // Run 1b: Complete `wait_merge` via callback so `mut1` also executes and persists its real
        // launch row (`launch_recorded = true`) even in sequential (`limit == 1`) mode.
        let host1b = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                tag_frame.into(),
                JobBehavior::FailDispatch {
                    hold_ms: 0,
                    timeout: true,
                },
            )]),
        )
        .with_suspend_poll_completed(BTreeSet::from([merge_frame.into()]));
        let _ = prog.execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1b);

        let merge_req = store
            .effect_requests(&ctx.run_id, "concurrency-git", false)
            .unwrap()
            .into_iter()
            .find(|r| r.frame.as_str() == merge_frame)
            .expect("persisted wait_merge effect");
        let tag_req = store
            .effect_requests(&ctx.run_id, "concurrency-git-tag", false)
            .unwrap()
            .into_iter()
            .find(|r| r.frame.as_str() == tag_frame)
            .expect("persisted mut1 effect");
        drop(store);

        // Reset both real launched effects to unresolved (`wait_merge` back to `Suspended`,
        // `mut1` back to `reserved`) and clear barrier checkpoints so Resume 1 deterministically
        // observes BOTH unresolved launches in SQLite.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for frame in [merge_frame, tag_frame] {
            let updated_eff = conn
                .execute(
                    "UPDATE effects SET state = 'reserved', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
                    rusqlite::params![&ctx.run_id, frame],
                )
                .unwrap();
            assert_eq!(updated_eff, 1);
        }
        let updated_sw = conn
            .execute(
                "UPDATE suspend_waits SET phase = 'suspended', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
                rusqlite::params![&ctx.run_id, merge_frame],
            )
            .unwrap();
        assert_eq!(updated_sw, 1);
        conn.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND (frame_key LIKE 'fk1:fan%' OR frame_key LIKE 'fk1:loop_res%' OR frame_key LIKE 'fk1:$teardown%')",
            rusqlite::params![&ctx.run_id],
        )
        .unwrap();
        drop(conn);

        // Resume 1: Clock is past `wait_merge`'s deadline (so `wait_merge` runs its final
        // timeout reconciliation probe and durably records `SuspendWaitPhase::TimedOut`), while
        // `mut1` returns `Observation::Unknown` (`UnknownOutcome`). Because `mut1` has NOT
        // settled, `wait_merge`'s `on_timeout` hook MUST be deferred (ZERO dispatches!).
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                tag_frame.into(),
                if !is_parallel && limit > 1 {
                    JobBehavior::ReconcileUnknownAfterSuspendTimedOut {
                        db_path: db_path.clone(),
                        run_id: ctx.run_id.clone(),
                        suspend_frame: merge_frame.into(),
                        timeout_ms: 5_000,
                    }
                } else {
                    JobBehavior::HoldMsThenReconcileUnknown { hold_ms: 0 }
                },
            )]),
        );
        host2.set_clock_offset_ms(past_deadline_offset);
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == tag_frame),
            "{label}: Resume 1 must return UnknownOutcome({tag_frame}), got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{label}: Resume 1 must defer on_timeout hook while {tag_frame} is unsettled (ZERO dispatches), got: {:?}",
            host2.dispatched()
        );
        let wait_after_r1 = store2.suspend_wait(&merge_req.key).unwrap().unwrap();
        assert_eq!(
            wait_after_r1.phase,
            afl_engine::storage::SuspendWaitPhase::TimedOut,
            "{label}: wait_merge TimedOut state must be persisted durably on Resume 1"
        );
        let probe_attempts_r1 = wait_after_r1.timeout_reconciliation.attempts;
        assert_eq!(probe_attempts_r1, 1);
        drop(store2);

        // Resume 2: `mut1` settles to `Completed`! Now EVERY OTHER recorded launch has settled,
        // so `wait_merge`'s deferred `on_timeout` hook MUST run cleanly (ZERO re-probe of
        // `wait_merge`!) and return `UnknownOutcome(merge_frame)` BEFORE any normal lane
        // execution (`after-wait-merge`, `after-mut1`, `unlaunched-sibling` get ZERO dispatches).
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(tag_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        host3.set_clock_offset_ms(past_deadline_offset + 1_000);
        let err3 = prog
            .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
            .unwrap_err();
        assert!(
            matches!(err3, ReduceError::UnknownOutcome(ref frame) if frame == merge_frame),
            "{label}: Resume 2 must return UnknownOutcome({merge_frame}) after firing deferred on_timeout, got: {err3:?}"
        );
        assert!(
            matches!(
                store3.effect(&tag_req.key).unwrap(),
                Some((_, EffectState::Completed(_)))
            ),
            "{label}: mut1 must be settled Completed in Store before deferred on_timeout runs"
        );
        assert_eq!(
            host3.dispatched(),
            vec!["on-timeout-ran".to_string()],
            "{label}: Resume 2 must dispatch ONLY deferred on-timeout-ran (zero normal lane/sibling/teardown dispatches), got: {:?}",
            host3.dispatched()
        );
        assert_eq!(
            host3.reconciled(),
            vec![tag_frame.to_string()],
            "{label}: Resume 2 must reconcile ONLY mut1 and NOT re-probe already-TimedOut wait_merge, got: {:?}",
            host3.reconciled()
        );
        let wait_after_r2 = store3.suspend_wait(&merge_req.key).unwrap().unwrap();
        assert_eq!(
            wait_after_r2.timeout_reconciliation.attempts,
            probe_attempts_r1
        );
    }

    // Part B: `reconcile_active_bound_ms > 0` (`wait_merge` timing out) alongside a sibling
    // `suspend_wait` (`wait_tag` with longer 60s timeout) that remains `Suspended` on Resume 1
    // and completes via callback on Resume 2.
    {
        const TWO_SUSPEND_WAITS: &str = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_to on_timeout(target: arm0) for tag_release {
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }
  step pr = call git.fetch_pr@1(repo: in.repo, pr_number: 1, head_sha: policy.target_sha, timeout: 1m)
  step approve = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.maintainers,
    exclude: [pr.contributors],
    expires: 10m,
    bind: [in.repo, 1, pr.base_branch, pr.base_sha, policy.target_sha, pr.diff_digest]
  )
  require approve is "approve" else cancel("denied")
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 5m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    arm0: call git.merge@1(
      repo: in.repo
      pr_number: 1
      base_branch: pr.base_branch
      base_sha: pr.base_sha
      head_sha: policy.target_sha
      diff_digest: pr.diff_digest
      endorse_with: approve
      execution_mode: "suspend_wait"
      suspend_timeout: 5s
      reconcile_timeout: 2s
      retries: 1
      cancel_grace: 200ms
      timeout: 10s
    )
    arm1: call git.tag@1(
      repo: in.repo
      sha: policy.target_sha
      grant: tag_grant
      execution_mode: "suspend_wait"
      suspend_timeout: 120s
      timeout: 10s
    )
  }
  outputs { commit_sha: fan.arm0.commit_sha }
}
"#;
        let merge_frame = "fk1:fan/arm0";
        let tag_frame = "fk1:fan/arm1";
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(true)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.fetch_pr@1", "@af/git@1.merge@1", "@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(TWO_SUSPEND_WAITS));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    FETCH_PR_OP.into(),
                    OperationPin {
                        adapter_digest: digest('3'),
                        authority_instance_id: "concurrency-git-read".into(),
                        kind: DispatchKind::ReadOnlyObservation,
                        ceiling: Allowance {
                            cost_microusd: 0,
                            tokens: 0,
                        },
                    },
                ),
                (
                    MERGE_OP.into(),
                    OperationPin {
                        adapter_digest: digest('a'),
                        authority_instance_id: "concurrency-git".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
                (
                    REMOTE.into(),
                    OperationPin {
                        adapter_digest: digest('b'),
                        authority_instance_id: "concurrency-git-tag".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
            ]),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"repo": REPO});
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
        });
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1a: Initiate `arm0` (and possibly `arm1`) so `arm0` records its real launch.
        let host1a = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let out1a = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1a)
            .unwrap();
        assert!(
            matches!(out1a, RunOutcome::Suspended(_)),
            "two_suspend_waits: Run 1a must park in Suspended, got: {out1a:?}"
        );

        // Run 1b: Complete `arm0` via callback so `arm1` is guaranteed to initiate and park too.
        let host1b = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new())
            .with_suspend_poll_completed(BTreeSet::from([merge_frame.into()]));
        let out1b = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1b)
            .unwrap();
        assert!(
            matches!(out1b, RunOutcome::Suspended(ref k) if k.frame.as_str() == tag_frame),
            "two_suspend_waits: Run 1b must park on {tag_frame}, got: {out1b:?}"
        );
        drop(store);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE effects SET state = 'reserved', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
            rusqlite::params![&ctx.run_id, merge_frame],
        )
        .unwrap();
        conn.execute(
            "UPDATE suspend_waits SET phase = 'suspended', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
            rusqlite::params![&ctx.run_id, merge_frame],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key LIKE 'fk1:fan%'",
            rusqlite::params![&ctx.run_id],
        )
        .unwrap();
        drop(conn);

        // Resume 1: Clock is at +30s (past `arm0`'s 5s deadline, before `arm1`'s 120s deadline).
        // `arm0` runs its final probe and transitions to `TimedOut`; `arm1` remains `Suspended`.
        // Phase 1 MUST defer `arm0`'s `on_timeout` hook and return `RunOutcome::Suspended(arm1)`!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        host2.set_clock_offset_ms(past_deadline_offset);
        let out2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap();
        assert!(
            matches!(out2, RunOutcome::Suspended(ref k) if k.frame.as_str() == tag_frame),
            "two_suspend_waits: Resume 1 must remain Suspended on {tag_frame}, got: {out2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "two_suspend_waits: Resume 1 must defer on_timeout hook while {tag_frame} is Suspended, got: {:?}",
            host2.dispatched()
        );
        drop(store2);

        // Resume 2: `arm1`'s callback completes -> Phase 1 settles `arm1`, then fires `arm0`'s
        // deferred `on_timeout` hook and returns `UnknownOutcome(merge_frame)`!
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(trust, &pin, 0, BTreeMap::new())
            .with_suspend_poll_completed(BTreeSet::from([tag_frame.into()]));
        host3.set_clock_offset_ms(past_deadline_offset + 1_000);
        let err3 = prog
            .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
            .unwrap_err();
        assert!(
            matches!(err3, ReduceError::UnknownOutcome(ref frame) if frame == merge_frame),
            "two_suspend_waits: Resume 2 must return UnknownOutcome({merge_frame}), got: {err3:?}"
        );
        assert_eq!(host3.dispatched(), vec!["on-timeout-ran".to_string()]);
    }

    // Part C: `reconcile_active_bound_ms == 0` (`git.tag@1` `suspend_wait`) alongside an
    // unsettled sibling (`git.tag@1` returning `UnknownOutcome` on Resume 1 and
    // `ReconcileCompleted` on Resume 2) across BOTH concurrent (`2`) and sequential (`1`) modes:
    //  - Resume 1: ZERO `on_timeout` hooks dispatch while `mut1` is unsettled; `wait_tag` persists
    //    `TimedOut` durably.
    //  - Resume 2: `mut1` settles, then `wait_tag` fires deferred `on_timeout` and escalates
    //    `RunOutcome::Escalated("suspend_wait_timeout")` with zero re-launch!
    for (label, limit) in [
        ("parallel_concurrent_bound_zero", 2u64),
        ("parallel_sequential_bound_zero", 1u64),
    ] {
        let source = format!(
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_to on_timeout(target: wait_tag) for tag_release {{
    step to_alert = call notify.send@1(recipient: policy.maintainers, message: "on-timeout-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 2
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    arm0: branch true {{
      true => {{
        step wait_tag = call git.tag@1(
          repo: in.repo
          sha: policy.target_sha
          grant: tag_grant
          execution_mode: "suspend_wait"
          suspend_timeout: 5s
          timeout: 10s
        )
        step after0 = call notify.send@1(recipient: policy.maintainers, message: "after-wait-tag", timeout: 1m)
        emit wait_tag.commit_sha
      }}
      else => {{ emit policy.target_sha }}
    }}
    arm1: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
  }}
  outputs {{ commit_sha: fan.arm0 }}
}}
"#
        );
        let wait_frame = "fk1:fan/arm0/$arm0/wait_tag";
        let tag_frame = "fk1:fan/arm1";
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 2
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(&source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (
                    REMOTE.into(),
                    OperationPin {
                        adapter_digest: digest('b'),
                        authority_instance_id: "concurrency-git-tag".into(),
                        kind: DispatchKind::RemoteMutation,
                        ceiling: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                    },
                ),
            ]),
            providers: BTreeMap::new(),
        };
        let inputs = json!({"repo": REPO});
        let policy = json!({
            "allowed_repos": [REPO],
            "target_sha": SHA,
        });
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        // Run 1a: Initiate `wait_tag` so it records a real launch + `Suspended` row in SQLite.
        let host1a = ConcurrencyHost::new(trust.clone(), &pin, 0, BTreeMap::new());
        let out1a = prog
            .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1a)
            .unwrap();
        assert!(
            matches!(out1a, RunOutcome::Suspended(ref k) if k.frame.as_str() == wait_frame),
            "{label}: Run 1a must park wait_tag at {wait_frame}, got: {out1a:?}"
        );

        // Run 1b: Complete `wait_tag` via callback so `arm1` also records its real launch row.
        let host1b = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                tag_frame.into(),
                JobBehavior::FailDispatch {
                    hold_ms: 0,
                    timeout: true,
                },
            )]),
        )
        .with_suspend_poll_completed(BTreeSet::from([wait_frame.into()]));
        let _ = prog.execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1b);

        let wait_req = store
            .effect_requests(&ctx.run_id, "concurrency-git-tag", false)
            .unwrap()
            .into_iter()
            .find(|r| r.frame.as_str() == wait_frame)
            .expect("persisted wait_tag effect");
        drop(store);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for frame in [wait_frame, tag_frame] {
            let updated = conn
                .execute(
                    "UPDATE effects SET state = 'reserved', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
                    rusqlite::params![&ctx.run_id, frame],
                )
                .unwrap();
            assert_eq!(updated, 1);
        }
        conn.execute(
            "UPDATE suspend_waits SET phase = 'suspended', result = NULL WHERE run_id = ?1 AND frame_key = ?2",
            rusqlite::params![&ctx.run_id, wait_frame],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM checkpoints WHERE run_id = ?1 AND (frame_key LIKE 'fk1:fan%' OR frame_key LIKE 'fk1:$teardown%')",
            rusqlite::params![&ctx.run_id],
        )
        .unwrap();
        drop(conn);

        // Resume 1: `wait_tag` times out durably (`reconcile_active_bound_ms == 0`) while `arm1`
        // returns `UnknownOutcome`. ZERO `on_timeout` hooks may dispatch!
        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust.clone(),
            &pin,
            0,
            BTreeMap::from([(
                tag_frame.into(),
                JobBehavior::HoldMsThenReconcileUnknown { hold_ms: 0 },
            )]),
        );
        host2.set_clock_offset_ms(past_deadline_offset);
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(err2, ReduceError::UnknownOutcome(ref frame) if frame == tag_frame),
            "{label}: Resume 1 must return UnknownOutcome({tag_frame}), got: {err2:?}"
        );
        assert!(
            host2.dispatched().is_empty(),
            "{label}: Resume 1 must NOT dispatch on_timeout hook while {tag_frame} is unsettled, got: {:?}",
            host2.dispatched()
        );
        let wait_r1 = store2.suspend_wait(&wait_req.key).unwrap().unwrap();
        assert_eq!(
            wait_r1.phase,
            afl_engine::storage::SuspendWaitPhase::TimedOut
        );
        assert_eq!(wait_r1.reconcile_active_bound_ms, 0);
        drop(store2);

        // Resume 2: `arm1` settles `Completed` -> deferred `on_timeout` runs cleanly and escalates
        // `suspend_wait_timeout` with zero re-launch of `wait_tag` and zero `after-wait-tag`!
        let mut store3 = Store::open(&db_path).unwrap();
        let host3 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(tag_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        host3.set_clock_offset_ms(past_deadline_offset + 1_000);
        let out3 = prog
            .execute(&mut store3, &ctx.run_id, &inputs, &policy, &pin, &host3)
            .unwrap();
        assert_eq!(
            out3,
            RunOutcome::Escalated("suspend_wait_timeout".into()),
            "{label}: Resume 2 must escalate suspend_wait_timeout after settling {tag_frame}"
        );
        assert!(host3.suspend_initiates().is_empty());
        assert_eq!(
            host3.dispatched(),
            vec!["on-timeout-ran".to_string()],
            "{label}: Resume 2 must dispatch ONLY on-timeout-ran, got: {:?}",
            host3.dispatched()
        );
    }
}

#[test]
fn concrete_hook_filter_and_eval_errors_fail_closed_before_phase1() {
    // Regression for Astra `evaluate_goal` (`mod.rs::preflight_step_hooks`,
    // `mod.rs::preflight_decision_hooks`, and concrete-env `eval` audit):
    // When a sibling lane hits a concrete runtime evaluation error (such as division by zero in a
    // step-hook `$filter`, decision-hook `$filter`, or `let` binding) before any unexecuted call,
    // preflight MUST NOT convert that error into `Incomplete` or `false` and start Phase-1
    // reconciliation on another lane's persisted unresolved `RemoteMutation`. Instead, across
    // BOTH `parallel` and `for_each` in BOTH concurrent (`2`) and sequential (`1`) modes,
    // preflight MUST immediately return `UncertainDispatch { frame: mut0_frame, source:
    // Invalid("arithmetic overflow or division by zero") }` with ZERO Phase-1 reconciliations,
    // ZERO sibling dispatches, ZERO `on_error` hooks, and ZERO teardown cleanups.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO, "zero": 0});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    for (shape, is_parallel, limit) in [
        ("parallel_concurrent", true, 2u64),
        ("parallel_sequential", true, 1u64),
        ("for_each_concurrent", false, 2u64),
        ("for_each_sequential", false, 1u64),
    ] {
        for kind in [
            "step_hook_filter_div_zero",
            "decision_hook_filter_div_zero",
            "sibling_let_div_zero",
        ] {
            let (workflow_hook, sib_body) = match kind {
                "step_hook_filter_div_zero" => (
                    "",
                    r#"hook bad_start on_step_start(1 / in.zero == 0) for tag_release {
          let noted = true
        }
        step sib = call notify.send@1(recipient: policy.maintainers, message: "sib-dispatched", timeout: 1m)
        emit "sib-done""#,
                ),
                "decision_hook_filter_div_zero" => (
                    r#"  hook bad_dec on_decision_requested(1 / in.zero == 0) for tag_release {
    let noted = true
  }
"#,
                    r#"step sib = call git.tag@1(repo: in.repo, sha: policy.target_sha, timeout: 1m) with approval(policy.maintainers, quorum: 1, expires: 2m)
        emit "sib-done""#,
                ),
                "sibling_let_div_zero" => (
                    "",
                    r#"let boom = 1 / in.zero
        step sib = call notify.send@1(recipient: policy.maintainers, message: "sib-dispatched", timeout: 1m)
        emit "sib-done""#,
                ),
                _ => unreachable!(),
            };

            let source = if is_parallel {
                format!(
                    r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
{workflow_hook}  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: branch true {{
      true => {{
        {sib_body}
      }}
      else => {{ emit "sib-skip" }}
    }}
  }}
  outputs {{ commit_sha: fan.mut_arm.commit_sha }}
}}
"#
                )
            } else {
                format!(
                    r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
{workflow_hook}  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: {limit}) {{
    step item_res = branch job == "mut" {{
      true => {{
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }}
      else => {{
        {sib_body}
      }}
    }}
    yield item_res
  }}
  outputs {{ ok: "done" }}
}}
"#
                )
            };

            let mut0_frame = if is_parallel {
                "fk1:fan/mut_arm"
            } else {
                "fk1:loop_res@0/item_res/$arm0/mut0"
            };

            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let prog = pinned(dir.path(), Some(&source));
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            // Seed a persisted unresolved `RemoteMutation` launch at `mut0_frame` cleanly:
            // Run 1 with `zero = 1` persists `mut0_frame`'s real launched effect (stopping via
            // `UncertainDispatch`), then we re-seed with `zero = 0` — or even simpler, run
            // `mut0` directly on a fresh run with `inputs.zero = 0` where `mut0` fails dispatch
            // (priority 5 `UncertainDispatch`) before `preflight` rejects in concurrent mode?
            // Note: in Run 1, concurrent mode ALREADY runs preflight BEFORE launching `mut0`!
            // That proves our fix ALREADY blocks Run 1 too! To exercise the exact resume-with-
            // persisted-unresolved-launch scenario, seed Run 1 using a sibling that succeeds
            // (or seed the real Run 1 with `zero = 1`? No — RunHeader binds `inputs`!).
            // Instead, run sequential Run 1? No, we want the exact `source` with `zero = 0`!
            // Wait: in `parallel_concurrent` / `for_each_concurrent` with `zero = 0`, Run 1
            // preflight catches `1 / in.zero` BEFORE `mut0` can even launch! So to test resume
            // with an already-persisted unresolved remote launch at `mut0_frame`, verify Run 1
            // catches it cleanly in concurrent mode AND ALSO seed a persisted unresolved launch
            // row via a `parallel(max_concurrency: 1)` / `for_each(parallel: 1)` run (or direct
            // `Store` reservation + launch attempt using the exact `mut0` effect key) so Run 2
            // exercises resume preflight across ALL 4 shapes!
            let _ = (&db_path, &mut store);
            if limit == 1 {
                // In sequential mode, Run 1 skips clean preflight and launches `mut0` first,
                // persisting the genuine unresolved launch row before reaching arm/item 1.
                let host1 = ConcurrencyHost::new(
                    trust.clone(),
                    &pin,
                    0,
                    BTreeMap::from([(
                        mut0_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    )]),
                );
                let err1 = prog
                    .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                    .unwrap_err();
                assert!(
                    matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                    "{shape}/{kind}: sequential Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
                );
                drop(store);
            } else {
                // In concurrent mode, verify Run 1 fails closed in preflight BEFORE launching
                // `mut0` (zero dispatches!), then record a real launched `mut0` effect row for
                // this exact run (simulating a launch persisted prior to the failing condition
                // or from an earlier run/resume) to verify Run 2 resume preflight also returns
                // `UncertainDispatch(mut0_frame, Invalid("arithmetic overflow or division by zero"))`
                // with ZERO Phase-1 reconciliations!
                let host1 = ConcurrencyHost::new(
                    trust.clone(),
                    &pin,
                    0,
                    BTreeMap::from([(
                        mut0_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    )]),
                );
                let err1 = prog
                    .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                    .unwrap_err();
                assert!(
                    matches!(
                        err1,
                        ReduceError::Invalid("arithmetic overflow or division by zero")
                    ),
                    "{shape}/{kind}: concurrent Run 1 preflight must fail closed with division by zero before launching mut0, got: {err1:?}"
                );
                assert!(
                    !host1.dispatched().contains(&mut0_frame.to_string())
                        && !host1.dispatched().contains(&"sib-dispatched".to_string()),
                    "{shape}/{kind}: concurrent Run 1 must NOT dispatch mut0 or sibling, got: {:?}",
                    host1.dispatched()
                );

                // Clear any Run 1 failure/teardown checkpoints and record a genuine
                // unresolved `RemoteMutation` launch at `mut0_frame` so Run 2 exercises resume
                // preflight with an existing unresolved remote launch in SQLite!
                let frame_key = FrameKey::new(mut0_frame).unwrap();
                let effect_id = format!("eff-{shape}-{kind}");
                let effect_req = afl_engine::storage::EffectRequest {
                    key: afl_engine::storage::EffectKey {
                        authority_instance_id: "concurrency-git".into(),
                        effect_id: effect_id.clone(),
                    },
                    run_id: ctx.run_id.clone(),
                    frame: frame_key,
                    idempotency_key: effect_id,
                    consumer: afl_engine::storage::ConsumerBinding {
                        op_id: REMOTE.into(),
                        args_jcs: br#"{"business_args":{}}"#.to_vec(),
                    },
                };
                let grant_frame = FrameKey::new("fk1:tag_grant").unwrap();
                let _ = store
                    .charge_grant(&afl_engine::storage::GrantChargeRequest {
                        key: &effect_req.key,
                        run_id: &effect_req.run_id,
                        grant_frame: &grant_frame,
                        call_frame: &effect_req.frame,
                        op_id: &effect_req.consumer.op_id,
                        now_ms: NOW,
                    })
                    .unwrap();
                let _ = store
                    .reserve_granted_operation(
                        &effect_req,
                        afl_engine::storage::AttemptBudget {
                            attempt: Allowance {
                                cost_microusd: 10,
                                tokens: 2,
                            },
                            run: Allowance {
                                cost_microusd: 1_000_000,
                                tokens: 100,
                            },
                        },
                    )
                    .unwrap();
                assert!(store.claim_operation_launch(&effect_req.key, None).unwrap());
                drop(store);

                let conn = rusqlite::Connection::open(&db_path).unwrap();
                conn.execute(
                    "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key != 'fk1:tag_grant'",
                    rusqlite::params![&ctx.run_id],
                )
                .unwrap();
                drop(conn);
            }

            // Resume (Run 2): `mut0` has a persisted unresolved launch AND its live adapter is
            // healthy (`ReconcileCompleted`). Preflight MUST reject the concrete filter/eval error
            // immediately with `UncertainDispatch(mut0_frame, Invalid("arithmetic overflow or
            // division by zero"))` BEFORE Phase 1!
            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            assert!(
                matches!(
                    &err2,
                    ReduceError::UncertainDispatch { frame, source }
                        if frame == mut0_frame
                            && matches!(
                                source.as_ref(),
                                ReduceError::Invalid("arithmetic overflow or division by zero")
                            )
                ),
                "{shape}/{kind}: expected UncertainDispatch({mut0_frame}, division by zero), got: {err2:?}"
            );
            assert!(
                host2.reconciled().is_empty(),
                "{shape}/{kind}: ZERO Phase-1 reconciliations allowed, got: {:?}",
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{shape}/{kind}: ZERO sibling/hook/cleanup dispatches allowed, got: {:?}",
                host2.dispatched()
            );
            let reqs = store2
                .effect_requests(&ctx.run_id, "concurrency-git", true)
                .unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                !matches!(
                    store2.effect(&reqs[0].key).unwrap(),
                    Some((_, EffectState::Completed(_)))
                ),
                "{shape}/{kind}: unresolved launch must remain unsettled in Store"
            );
        }
    }
}

#[test]
fn uncheckpointed_grant_and_decide_concrete_errors_fail_closed_before_phase1() {
    // Regression for converged `correctness` + Astra `evaluate_goal` finding
    // (`mod.rs::preflight_arm_step` and `mod.rs::preflight_unconditional_block`):
    // Uncheckpointed `decide` (both structural and compiled inline approval) and `grant` steps
    // MUST evaluate and validate their concrete operands in preflight BEFORE Phase 1 reconciles
    // any persisted unresolved `RemoteMutation` in a sibling lane. Across direct `parallel` arms,
    // nested `parallel` blocks, and `for_each` bodies — in BOTH concurrent (`2`) and sequential
    // (`1`) modes — concrete evaluation/validation failures MUST immediately return
    // `UncertainDispatch { frame: mut0_frame, source: <exact original error> }` with ZERO
    // Phase-1 reconciliations, ZERO sibling dispatches, ZERO `on_error` hooks, and ZERO
    // teardown cleanups.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({
        "repo": REPO,
        "zero": 0,
    });
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
        "zero": 0,
        "unknown_principal": "principal:unknown@example.test",
    });

    #[derive(Clone, Copy)]
    enum Shape {
        ParallelDirectConcurrent,
        ParallelDirectSequential,
        ParallelBranchConcurrent,
        ParallelBranchSequential,
        ParallelSubflowConcurrent,
        ParallelSubflowSequential,
        ForEachConcurrent,
        ForEachSequential,
    }

    impl Shape {
        fn label(self) -> &'static str {
            match self {
                Self::ParallelDirectConcurrent => "parallel_direct_concurrent",
                Self::ParallelDirectSequential => "parallel_direct_sequential",
                Self::ParallelBranchConcurrent => "parallel_branch_concurrent",
                Self::ParallelBranchSequential => "parallel_branch_sequential",
                Self::ParallelSubflowConcurrent => "parallel_subflow_concurrent",
                Self::ParallelSubflowSequential => "parallel_subflow_sequential",
                Self::ForEachConcurrent => "for_each_concurrent",
                Self::ForEachSequential => "for_each_sequential",
            }
        }

        fn limit(self) -> u64 {
            match self {
                Self::ParallelDirectConcurrent
                | Self::ParallelBranchConcurrent
                | Self::ParallelSubflowConcurrent
                | Self::ForEachConcurrent => 2,
                Self::ParallelDirectSequential
                | Self::ParallelBranchSequential
                | Self::ParallelSubflowSequential
                | Self::ForEachSequential => 1,
            }
        }

        fn mut0_frame(self) -> &'static str {
            match self {
                Self::ParallelDirectConcurrent
                | Self::ParallelDirectSequential
                | Self::ParallelBranchConcurrent
                | Self::ParallelBranchSequential
                | Self::ParallelSubflowConcurrent
                | Self::ParallelSubflowSequential => "fk1:fan/mut_arm",
                Self::ForEachConcurrent | Self::ForEachSequential => {
                    "fk1:loop_res@0/item_res/$arm0/mut0"
                }
            }
        }

        fn is_direct_parallel_arm(self) -> bool {
            matches!(
                self,
                Self::ParallelDirectConcurrent | Self::ParallelDirectSequential
            )
        }
    }

    #[derive(Clone, Copy)]
    enum Case {
        GrantMaxSendsZero,
        GrantDelegationViolation,
        GrantScopeDivZero,
        DecideBindDivZero,
        DecideUnknownExclude,
        InlineApprovalUnknownExclude,
    }

    impl Case {
        fn is_authority_handle(self) -> bool {
            !matches!(self, Self::InlineApprovalUnknownExclude)
        }

        fn label(self) -> &'static str {
            match self {
                Self::GrantMaxSendsZero => "grant_max_sends_zero",
                Self::GrantDelegationViolation => "grant_delegation_violation",
                Self::GrantScopeDivZero => "grant_scope_div_zero",
                Self::DecideBindDivZero => "decide_bind_div_zero",
                Self::DecideUnknownExclude => "decide_unknown_exclude",
                Self::InlineApprovalUnknownExclude => "inline_approval_unknown_exclude",
            }
        }

        fn matches_source(self, err: &ReduceError) -> bool {
            match self {
                Self::GrantMaxSendsZero => matches!(err, ReduceError::Invalid("grant max_sends")),
                Self::GrantDelegationViolation => {
                    matches!(
                        err,
                        ReduceError::Invalid("grant violates signed trust delegation")
                    )
                }
                Self::GrantScopeDivZero | Self::DecideBindDivZero => {
                    matches!(
                        err,
                        ReduceError::Invalid("arithmetic overflow or division by zero")
                    )
                }
                Self::DecideUnknownExclude | Self::InlineApprovalUnknownExclude => matches!(
                    err,
                    ReduceError::Approval(afl_engine::approval::Error::Trust(
                        "decision does not satisfy signed workflow scope"
                    ))
                ),
            }
        }

        fn step_expr(self, in_subflow: bool) -> String {
            let (repo, sha, zero) = if in_subflow {
                ("repo", "sha", "zero")
            } else {
                ("in.repo", "policy.target_sha", "in.zero")
            };
            match self {
                Self::GrantMaxSendsZero => format!(
                    r#"grant(policy.owner) {{
      scope: {{ repo: {repo}, sha: {sha} }}
      targets: [git.tag@1]
      max_sends: 1
      expires: 2m
    }}"#
                ),
                Self::GrantDelegationViolation => format!(
                    r#"grant(policy.owner) {{
      scope: {{ repo: {repo}, sha: {sha} }}
      targets: [git.tag@1]
      max_sends: 2
      expires: 2m
    }}"#
                ),
                Self::GrantScopeDivZero => format!(
                    r#"grant(policy.owner) {{
      scope: {{ repo: {repo}, count: 1 / policy.zero }}
      targets: [git.tag@1]
      max_sends: 1
      expires: 2m
    }}"#
                ),
                Self::DecideBindDivZero => format!(
                    r#"decide(
      choice: ["approve", "reject"],
      authorized_choices: ["approve"],
      quorum: 1 of policy.maintainers,
      expires: 2m,
      bind: [1 / {zero}]
    )"#
                ),
                Self::DecideUnknownExclude => format!(
                    r#"decide(
      choice: ["approve", "reject"],
      authorized_choices: ["approve"],
      quorum: 1 of policy.maintainers,
      exclude: [policy.unknown_principal],
      expires: 2m,
      bind: [{repo}]
    )"#
                ),
                Self::InlineApprovalUnknownExclude => format!(
                    r#"call git.tag@1(repo: {repo}, sha: {sha}, timeout: 1m) with approval(policy.maintainers, quorum: 1, exclude: [policy.unknown_principal], expires: 2m)"#
                ),
            }
        }
    }

    for shape in [
        Shape::ParallelDirectConcurrent,
        Shape::ParallelDirectSequential,
        Shape::ParallelBranchConcurrent,
        Shape::ParallelBranchSequential,
        Shape::ParallelSubflowConcurrent,
        Shape::ParallelSubflowSequential,
        Shape::ForEachConcurrent,
        Shape::ForEachSequential,
    ] {
        let limit = shape.limit();
        let mut0_frame = shape.mut0_frame();

        for case in [
            Case::GrantMaxSendsZero,
            Case::GrantDelegationViolation,
            Case::GrantScopeDivZero,
            Case::DecideBindDivZero,
            Case::DecideUnknownExclude,
            Case::InlineApprovalUnknownExclude,
        ] {
            let in_subflow = matches!(
                shape,
                Shape::ParallelSubflowConcurrent | Shape::ParallelSubflowSequential
            );
            let step_expr = case.step_expr(in_subflow);
            let promote_direct_arm = shape.is_direct_parallel_arm() && case.is_authority_handle();
            let source = match shape {
                Shape::ParallelDirectConcurrent | Shape::ParallelDirectSequential
                    if !promote_direct_arm =>
                {
                    format!(
                        r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    zero: Int
    unknown_principal: Principal
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: {step_expr}
  }}
  outputs {{ commit_sha: fan.mut_arm.commit_sha }}
}}
"#
                    )
                }
                Shape::ParallelDirectConcurrent
                | Shape::ParallelDirectSequential
                | Shape::ParallelBranchConcurrent
                | Shape::ParallelBranchSequential => format!(
                    r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    zero: Int
    unknown_principal: Principal
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: branch true {{
      true => {{
        step sib_step = {step_expr}
        emit "sib-done"
      }}
      else => {{ emit "sib-skip" }}
    }}
  }}
  outputs {{ commit_sha: fan.mut_arm.commit_sha }}
}}
"#
                ),
                Shape::ParallelSubflowConcurrent | Shape::ParallelSubflowSequential => format!(
                    r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow run_sib(repo: git.RepoSlug, sha: git.Sha, zero: Int) -> Text {{
  limits {{ max_active_wall: 1h, max_wall: 2h, max_cost_usd: 2 }}
  step sib_step = {step_expr}
  emit "sib-done"
}}

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    zero: Int
    unknown_principal: Principal
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step fan = parallel(max_concurrency: {limit}, fail_fast: false) {{
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call run_sib(repo: in.repo, sha: policy.target_sha, zero: in.zero)
  }}
  outputs {{ commit_sha: fan.mut_arm.commit_sha }}
}}
"#
                ),
                Shape::ForEachConcurrent | Shape::ForEachSequential => format!(
                    r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {{
  policy {{
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
    zero: Int
    unknown_principal: Principal
  }}
  inputs {{
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }}
  limits {{ max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }}
  hook on_err on_error() for tag_release {{
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }}
  cleanup(on: always) {{
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }}
  step tag_grant = grant(policy.owner) {{
    scope: {{ repo: in.repo, sha: policy.target_sha }}
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }}
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: {limit}) {{
    step item_res = branch job == "mut" {{
      true => {{
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }}
      else => {{
        step sib_step = {step_expr}
        emit "sib-done"
      }}
    }}
    yield item_res
  }}
  outputs {{ ok: "done" }}
}}
"#
                ),
            };

            let dir = tempdir().unwrap();
            let fixture = Fixture::new();
            let body = fixture
                .trust_body_with_pr_read(false)
                .replace(
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                    r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1", "@std/control@1.decide@1"]"#,
                )
                + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]

[grants.tag_release.sib_arm]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]

[grants.tag_release.sib_step]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
            let trust =
                VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
            let mut prog = pinned(dir.path(), Some(&source));
            if promote_direct_arm {
                // Point `fan`'s `sib_arm` directly at the `decide` / `grant` opcode in IR so
                // `preflight_arm_step` is exercised directly for authority-handle opcodes too.
                let mut promoted = false;
                let direct_path = prog
                    .ir()
                    .opcodes
                    .iter()
                    .find(|op| (op.op == "decide" || op.op == "grant") && op.path != "tag_grant")
                    .map(|op| op.path.clone())
                    .expect("sibling decide/grant opcode");
                for op in &mut prog.ir_mut().opcodes {
                    if op.op == "parallel" {
                        for arm in op.operands["arms"].as_array_mut().unwrap() {
                            if arm["path"]
                                .as_str()
                                .is_some_and(|p| p.ends_with("/sib_arm"))
                            {
                                arm["path"] = json!(direct_path);
                                promoted = true;
                            }
                        }
                    }
                }
                assert!(
                    promoted,
                    "{}/{}: expected to promote direct parallel arm",
                    shape.label(),
                    case.label()
                );
            }
            if matches!(case, Case::GrantMaxSendsZero) {
                // Wire the sibling grant's `max_sends` expression to input `in.zero` (`0`) so
                // runtime `grant_step` rejects it with `Invalid("grant max_sends")`.
                let mut patched = false;
                for op in &mut prog.ir_mut().opcodes {
                    if op.op == "grant" && op.path != "tag_grant" {
                        op.operands["max_sends"]["expression"] = json!({"ref": "in.zero"});
                        patched = true;
                    }
                }
                assert!(
                    patched,
                    "{}/{}: expected sibling grant opcode to patch",
                    shape.label(),
                    case.label()
                );
            }
            let pin = ExecutionPolicy {
                origin: ClockEvidence {
                    boot_id: "concurrency-boot".into(),
                    boot_ms: 0,
                    utc_lower_ms: NOW,
                    utc_upper_ms: NOW,
                },
                max_slew_ppm: 100_500,
                run_ceiling: Allowance {
                    cost_microusd: 1_000_000,
                    tokens: 100,
                },
                operations: BTreeMap::from([
                    (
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
                    ),
                    (REMOTE.into(), remote_pin.clone()),
                ]),
                providers: BTreeMap::new(),
            };
            let ctx = prog
                .execution_context(
                    {
                        let mut base = run(&trust, false);
                        base.workflow = prog.ir().workflow_id.clone();
                        base
                    },
                    &inputs,
                    &policy,
                    &pin,
                )
                .unwrap();
            let db_path = dir.path().join("store.sqlite");
            let mut store = Store::create(&db_path).unwrap();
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

            if limit == 1 {
                // Sequential Run 1 launches `mut0` directly and persists its unresolved launch row.
                let host1 = ConcurrencyHost::new(
                    trust.clone(),
                    &pin,
                    0,
                    BTreeMap::from([(
                        mut0_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    )]),
                );
                let err1 = prog
                    .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                    .unwrap_err();
                assert!(
                    matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                    "{}/{}: sequential Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}",
                    shape.label(),
                    case.label()
                );
                drop(store);
            } else {
                // Concurrent Run 1 MUST fail closed in preflight BEFORE dispatching `mut0`.
                let host1 = ConcurrencyHost::new(
                    trust.clone(),
                    &pin,
                    0,
                    BTreeMap::from([(
                        mut0_frame.into(),
                        JobBehavior::FailDispatch {
                            hold_ms: 0,
                            timeout: true,
                        },
                    )]),
                );
                let err1 = prog
                    .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                    .unwrap_err();
                assert!(
                    case.matches_source(&err1),
                    "{}/{}: concurrent Run 1 preflight must fail closed with expected source error, got: {err1:?}",
                    shape.label(),
                    case.label()
                );
                assert!(
                    !host1.dispatched().contains(&mut0_frame.to_string()),
                    "{}/{}: concurrent Run 1 must NOT dispatch mut0, got: {:?}",
                    shape.label(),
                    case.label(),
                    host1.dispatched()
                );

                // Seed a genuine unresolved `RemoteMutation` launch at `mut0_frame` so Run 2
                // exercises resume preflight with a persisted unresolved launch in SQLite.
                let frame_key = FrameKey::new(mut0_frame).unwrap();
                let effect_id = format!("eff-{}-{}", shape.label(), case.label());
                let effect_req = afl_engine::storage::EffectRequest {
                    key: afl_engine::storage::EffectKey {
                        authority_instance_id: "concurrency-git".into(),
                        effect_id: effect_id.clone(),
                    },
                    run_id: ctx.run_id.clone(),
                    frame: frame_key,
                    idempotency_key: effect_id,
                    consumer: afl_engine::storage::ConsumerBinding {
                        op_id: REMOTE.into(),
                        args_jcs: br#"{"business_args":{}}"#.to_vec(),
                    },
                };
                let grant_frame = FrameKey::new("fk1:tag_grant").unwrap();
                let _ = store
                    .charge_grant(&afl_engine::storage::GrantChargeRequest {
                        key: &effect_req.key,
                        run_id: &effect_req.run_id,
                        grant_frame: &grant_frame,
                        call_frame: &effect_req.frame,
                        op_id: &effect_req.consumer.op_id,
                        now_ms: NOW,
                    })
                    .unwrap();
                let _ = store
                    .reserve_granted_operation(
                        &effect_req,
                        afl_engine::storage::AttemptBudget {
                            attempt: Allowance {
                                cost_microusd: 10,
                                tokens: 2,
                            },
                            run: Allowance {
                                cost_microusd: 1_000_000,
                                tokens: 100,
                            },
                        },
                    )
                    .unwrap();
                assert!(store.claim_operation_launch(&effect_req.key, None).unwrap());
                drop(store);

                let conn = rusqlite::Connection::open(&db_path).unwrap();
                conn.execute(
                    "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key != 'fk1:tag_grant'",
                    rusqlite::params![&ctx.run_id],
                )
                .unwrap();
                drop(conn);
            }

            // Resume (Run 2): `mut0` has a persisted unresolved launch and is ready to reconcile
            // cleanly (`ReconcileCompleted`). Preflight MUST fail closed immediately with
            // `UncertainDispatch { frame: mut0_frame, source: <original error> }`, with ZERO
            // Phase-1 reconciliations, ZERO sibling/hook/cleanup dispatches, and `mut0` left
            // unsettled in Store.
            let mut store2 = Store::open(&db_path).unwrap();
            let host2 = ConcurrencyHost::new(
                trust,
                &pin,
                0,
                BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
            );
            let err2 = prog
                .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
                .unwrap_err();
            assert!(
                matches!(
                    &err2,
                    ReduceError::UncertainDispatch { frame, source }
                        if frame == mut0_frame && case.matches_source(source.as_ref())
                ),
                "{}/{}: expected UncertainDispatch({mut0_frame}, expected source), got: {err2:?}",
                shape.label(),
                case.label()
            );
            assert!(
                host2.reconciled().is_empty(),
                "{}/{}: ZERO Phase-1 reconciliations allowed, got: {:?}",
                shape.label(),
                case.label(),
                host2.reconciled()
            );
            assert!(
                host2.dispatched().is_empty(),
                "{}/{}: ZERO sibling/hook/cleanup dispatches allowed, got: {:?}",
                shape.label(),
                case.label(),
                host2.dispatched()
            );
            let reqs = store2
                .effect_requests(&ctx.run_id, "concurrency-git", true)
                .unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                !matches!(
                    store2.effect(&reqs[0].key).unwrap(),
                    Some((_, EffectState::Completed(_)))
                ),
                "{}/{}: unresolved launch must remain unsettled in Store",
                shape.label(),
                case.label()
            );
        }
    }
}

#[test]
fn uncheckpointed_completing_steps_fire_on_step_complete_and_on_exhaust_hooks_before_phase1() {
    // Regression for Astra `evaluate_goal` (`mod.rs::preflight_arm_step`,
    // `mod.rs::preflight_unconditional_block`, and `mod.rs::preflight_revise_exhaustion`):
    // When an uncheckpointed step completes synchronously without a pending unexecuted call
    // (such as a literal-emitting subflow arm, a pure branch arm, a pure revise arm, or a pure
    // step inside a `for_each` body), runtime `frame()` fires `on_step_complete` (and `revise`
    // fires `on_exhaust` on exhaustion). If such a hook has a concrete filter error or body error
    // (e.g. `1 / in.zero`) while another lane has a persisted unresolved `RemoteMutation`,
    // barrier preflight MUST fail closed immediately with `UncertainDispatch(mut0_frame,
    // Invalid("arithmetic overflow or division by zero"))` with ZERO Phase-1 reconciliations and
    // ZERO sibling/hook/cleanup dispatches.
    let remote_pin = OperationPin {
        adapter_digest: digest('a'),
        authority_instance_id: "concurrency-git".into(),
        kind: DispatchKind::RemoteMutation,
        ceiling: Allowance {
            cost_microusd: 10,
            tokens: 2,
        },
    };
    let inputs = json!({"repo": REPO, "zero": 0});
    let policy = json!({
        "allowed_repos": [REPO],
        "target_sha": SHA,
        "jobs": ["mut", "sib"],
    });

    let cases: Vec<(&str, u64, &str, String)> = vec![
        (
            "parallel_2_subflow_on_step_complete_filter",
            2,
            "fk1:fan/mut_arm",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow pure_literal() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m }
  emit "ok"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  hook bad_done on_step_complete(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call pure_literal()
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#
            .to_owned(),
        ),
        (
            "parallel_1_subflow_on_step_complete_filter",
            1,
            "fk1:fan/mut_arm",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow pure_literal() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m }
  emit "ok"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  hook bad_done on_step_complete(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  step fan = parallel(max_concurrency: 1, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: call pure_literal()
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#
            .to_owned(),
        ),
        (
            "parallel_2_branch_on_step_complete_body",
            2,
            "fk1:fan/mut_arm",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook bad_done on_step_complete(target: sib_arm) for tag_release {
    let boom = 1 / in.zero
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: branch true {
      true => { emit "ok" }
      else => { emit "no" }
    }
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#
            .to_owned(),
        ),
        (
            "parallel_2_revise_on_exhaust_filter",
            2,
            "fk1:fan/mut_arm",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook bad_exh on_exhaust(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: revise(initial: { n: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
      continue { n: 1 }
    }
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#
            .to_owned(),
        ),
        (
            "parallel_2_revise_on_step_complete_filter",
            2,
            "fk1:fan/mut_arm",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  hook bad_done on_step_complete(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  step fan = parallel(max_concurrency: 2, fail_fast: false) {
    mut_arm: call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
    sib_arm: revise(initial: { n: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
      continue { n: 1 }
    }
  }
  outputs { commit_sha: fan.mut_arm.commit_sha }
}
"#
            .to_owned(),
        ),
        (
            "for_each_2_subflow_on_step_complete_filter",
            2,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow pure_literal() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m }
  emit "sib-done"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  hook bad_done on_step_complete(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 2) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib_sub = call pure_literal()
        emit sib_sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#
            .to_owned(),
        ),
        (
            "for_each_1_subflow_on_step_complete_filter",
            1,
            "fk1:loop_res@0/item_res/$arm0/mut0",
            r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

subflow pure_literal() -> Text {
  limits { max_active_wall: 5m, max_wall: 5m }
  emit "sib-done"
}

workflow tag_release {
  policy {
    allowed_repos: List<git.RepoSlug>
    target_sha: git.Sha
    jobs: List<Text>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    zero: Int
  }
  limits { max_active_wall: 2h, max_wall: 3h, max_cost_usd: 5 }
  hook on_err on_error() for tag_release {
    step hook_call = call notify.send@1(recipient: policy.maintainers, message: "on-error-ran", timeout: 1m)
  }
  cleanup(on: always) {
    step cleanup_call = call notify.send@1(recipient: policy.maintainers, message: "cleanup-ran", timeout: 1m)
  }
  step tag_grant = grant(policy.owner) {
    scope: { repo: in.repo, sha: policy.target_sha }
    targets: [git.tag@1]
    max_sends: 1
    expires: 2m
  }
  hook bad_done on_step_complete(1 / in.zero == 0) for tag_release {
    let noted = true
  }
  step loop_res = for_each job in policy.jobs with (max_items: 2, parallel: 1) {
    step item_res = branch job == "mut" {
      true => {
        step mut0 = call git.tag@1(repo: in.repo, sha: policy.target_sha, grant: tag_grant, timeout: 1m)
        emit "mut-done"
      }
      else => {
        step sib_sub = call pure_literal()
        emit sib_sub
      }
    }
    yield item_res
  }
  outputs { ok: "done" }
}
"#
            .to_owned(),
        ),
    ];

    for (label, limit, mut0_frame, source) in cases {
        let dir = tempdir().unwrap();
        let fixture = Fixture::new();
        let body = fixture
            .trust_body_with_pr_read(false)
            .replace(
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1"]"#,
                r#"allowed_ops = ["@af/git@1.tag@1", "@std/notify@1.send@1", "@std/control@1.issue_grant@1"]"#,
            )
            + r#"
[grants.tag_release.tag_grant]
authority_group = "owner"
allowed_ops = ["@af/git@1.tag@1"]
max_sends = 1
scope_keys = ["repo", "sha"]
"#;
        let trust =
            VerifiedTrust::verify(&fixture.sign_trust(&body), &fixture.anchor(), NOW).unwrap();
        let prog = pinned(dir.path(), Some(&source));
        let pin = ExecutionPolicy {
            origin: ClockEvidence {
                boot_id: "concurrency-boot".into(),
                boot_ms: 0,
                utc_lower_ms: NOW,
                utc_upper_ms: NOW,
            },
            max_slew_ppm: 100_500,
            run_ceiling: Allowance {
                cost_microusd: 1_000_000,
                tokens: 100,
            },
            operations: BTreeMap::from([
                (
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
                ),
                (REMOTE.into(), remote_pin.clone()),
            ]),
            providers: BTreeMap::new(),
        };
        let ctx = prog
            .execution_context(
                {
                    let mut base = run(&trust, false);
                    base.workflow = prog.ir().workflow_id.clone();
                    base
                },
                &inputs,
                &policy,
                &pin,
            )
            .unwrap();
        let db_path = dir.path().join("store.sqlite");
        let mut store = Store::create(&db_path).unwrap();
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

        if limit == 1 {
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                )]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(err1, ReduceError::UncertainDispatch { ref frame, .. } if frame == mut0_frame),
                "{label}: sequential Run 1 must stop with UncertainDispatch at {mut0_frame}, got: {err1:?}"
            );
            drop(store);
        } else {
            let host1 = ConcurrencyHost::new(
                trust.clone(),
                &pin,
                0,
                BTreeMap::from([(
                    mut0_frame.into(),
                    JobBehavior::FailDispatch {
                        hold_ms: 0,
                        timeout: true,
                    },
                )]),
            );
            let err1 = prog
                .execute(&mut store, &ctx.run_id, &inputs, &policy, &pin, &host1)
                .unwrap_err();
            assert!(
                matches!(
                    err1,
                    ReduceError::Invalid("arithmetic overflow or division by zero")
                ),
                "{label}: concurrent Run 1 preflight must fail closed with division by zero before launching mut0, got: {err1:?}"
            );
            assert!(
                !host1.dispatched().contains(&mut0_frame.to_string()),
                "{label}: concurrent Run 1 must NOT dispatch mut0, got: {:?}",
                host1.dispatched()
            );

            let frame_key = FrameKey::new(mut0_frame).unwrap();
            let effect_id = format!("eff-{label}");
            let effect_req = afl_engine::storage::EffectRequest {
                key: afl_engine::storage::EffectKey {
                    authority_instance_id: "concurrency-git".into(),
                    effect_id: effect_id.clone(),
                },
                run_id: ctx.run_id.clone(),
                frame: frame_key,
                idempotency_key: effect_id,
                consumer: afl_engine::storage::ConsumerBinding {
                    op_id: REMOTE.into(),
                    args_jcs: br#"{"business_args":{}}"#.to_vec(),
                },
            };
            let grant_frame = FrameKey::new("fk1:tag_grant").unwrap();
            let _ = store
                .charge_grant(&afl_engine::storage::GrantChargeRequest {
                    key: &effect_req.key,
                    run_id: &effect_req.run_id,
                    grant_frame: &grant_frame,
                    call_frame: &effect_req.frame,
                    op_id: &effect_req.consumer.op_id,
                    now_ms: NOW,
                })
                .unwrap();
            let _ = store
                .reserve_granted_operation(
                    &effect_req,
                    afl_engine::storage::AttemptBudget {
                        attempt: Allowance {
                            cost_microusd: 10,
                            tokens: 2,
                        },
                        run: Allowance {
                            cost_microusd: 1_000_000,
                            tokens: 100,
                        },
                    },
                )
                .unwrap();
            assert!(store.claim_operation_launch(&effect_req.key, None).unwrap());
            drop(store);

            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "DELETE FROM checkpoints WHERE run_id = ?1 AND frame_key != 'fk1:tag_grant'",
                rusqlite::params![&ctx.run_id],
            )
            .unwrap();
            drop(conn);
        }

        let mut store2 = Store::open(&db_path).unwrap();
        let host2 = ConcurrencyHost::new(
            trust,
            &pin,
            0,
            BTreeMap::from([(mut0_frame.into(), JobBehavior::ReconcileCompleted)]),
        );
        let err2 = prog
            .execute(&mut store2, &ctx.run_id, &inputs, &policy, &pin, &host2)
            .unwrap_err();
        assert!(
            matches!(
                &err2,
                ReduceError::UncertainDispatch { frame, source }
                    if frame == mut0_frame
                        && matches!(
                            source.as_ref(),
                            ReduceError::Invalid("arithmetic overflow or division by zero")
                        )
            ),
            "{label}: expected UncertainDispatch({mut0_frame}, division by zero), got: {err2:?}"
        );
        assert!(
            host2.reconciled().is_empty(),
            "{label}: ZERO Phase-1 reconciliations allowed, got: {:?}",
            host2.reconciled()
        );
        assert!(
            host2.dispatched().is_empty(),
            "{label}: ZERO sibling/hook/cleanup dispatches allowed, got: {:?}",
            host2.dispatched()
        );
        let reqs = store2
            .effect_requests(&ctx.run_id, "concurrency-git", true)
            .unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(
            !matches!(
                store2.effect(&reqs[0].key).unwrap(),
                Some((_, EffectState::Completed(_)))
            ),
            "{label}: unresolved launch must remain unsettled in Store"
        );
    }
}
