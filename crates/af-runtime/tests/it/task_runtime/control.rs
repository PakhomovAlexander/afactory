use super::*;
use af_contracts::task::execution::{TaskAttemptResultV1, TaskExecutionRecordV1};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[test]
fn precancelled_runtime_records_no_new_invocation_or_attempt() {
    let mut f = Fixture::new(SUCCESS);
    let host = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &DocumentDomain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", 60_000)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let cancellation = AtomicBool::new(true);
    let runtime = TaskRuntime::new(&mut f.store, &f.cas, lease, &authority, &host)
        .unwrap()
        .with_cancellation(&cancellation);
    assert_eq!(
        runtime.execute().unwrap_err(),
        "Task has no execution to report"
    );
    assert!(
        runtime.projection().unwrap().execution.is_none(),
        "no invocation or budget mutation exists to report"
    );
}

#[test]
fn captured_command_cancellation_retains_both_streams_and_never_retries() {
    let markers = tempfile::tempdir().unwrap();
    let ready = markers.path().join("ready");
    let script = format!(
        "import sys,subprocess,os\nsys.stdin.read()\nchild=subprocess.Popen(['sleep','30'])\nprint('command stdout',flush=True)\nprint('command stderr',file=sys.stderr,flush=True)\nopen({:?},'w').write(str(os.getpid())+' '+str(child.pid))\nchild.wait()\n",
        ready.to_str().unwrap()
    );
    let mut f = Fixture::new(&script);
    let host = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &DocumentDomain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", 60_000)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let cancellation = AtomicBool::new(false);
    let runtime = TaskRuntime::new(&mut f.store, &f.cas, lease, &authority, &host)
        .unwrap()
        .with_cancellation(&cancellation);
    std::thread::scope(|scope| {
        let cancel = scope.spawn(|| {
            let until = Instant::now() + LOAD_SAFE_WALL;
            loop {
                if std::fs::read_to_string(&ready).is_ok_and(|s| s.split_whitespace().count() == 2)
                {
                    break;
                }
                if Instant::now() >= until {
                    cancellation.store(true, Ordering::Release);
                    panic!("command never became ready");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cancellation.store(true, Ordering::Release);
        });
        let report = runtime.execute().unwrap();
        cancel.join().unwrap();
        assert!(!report.complete());
    });
    let state = runtime.projection().unwrap();
    let execution = state.execution.unwrap();
    assert_eq!(execution.budget.begun_attempts(), 1);
    assert_eq!(execution.budget.committed_tokens(), 0);
    assert!(execution.pending_attempts().is_empty());
    assert!(!execution.outputs.contains_key("root.nodes.write"));
    assert_eq!(
        f.cas
            .get(&af_store::canonical::blob_content_id(b"command stdout\n"))
            .unwrap(),
        b"command stdout\n"
    );
    assert!(!runtime.execute().unwrap().complete());
    assert_eq!(
        runtime
            .projection()
            .unwrap()
            .execution
            .unwrap()
            .budget
            .begun_attempts(),
        1
    );
    drop(runtime);
    let run = af_store::store::task::task_run_id(&f.task.task_id).unwrap();
    let mut retained_stderr = false;
    for event in f.store.replay(&run).unwrap() {
        if af_store::store::task::is_execution_started(&event) {
            continue;
        }
        let transition = af_store::store::task::read_task_transition(&event).unwrap();
        if let af_contracts::task::event::TaskChangeV1::ExecutionRecorded { record_id } =
            transition.change
        {
            let record =
                af_store::store::task::execution::read_execution_record(&f.cas, &record_id)
                    .unwrap();
            if let TaskExecutionRecordV1::Settled {
                raw_artifact_ids, ..
            } = record.record
            {
                retained_stderr = raw_artifact_ids.iter().any(|id| {
                    String::from_utf8_lossy(&f.cas.get(id).unwrap()).contains("command stderr")
                });
            }
        }
    }
    assert!(
        retained_stderr,
        "the settled failure must reference the captured stderr"
    );
}

#[test]
fn heartbeat_detects_a_replaced_writer_even_when_its_new_lease_is_far_from_renewal() {
    let mut f = Fixture::new(SUCCESS);
    let old = f
        .store
        .open_task(&f.cas, &f.revision_id, "old", 60_000)
        .unwrap();
    f.store.release_task_lease(&f.cas, &old).unwrap();
    let new = f
        .store
        .take_task_lease(&f.cas, &f.task.task_id, "new", 60_000)
        .unwrap();
    let cancellation = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let started = Instant::now();
    let result = af_runtime::task::lease::with_heartbeat_controlled(
        &shared,
        &f.cas,
        &old,
        Some(&cancellation),
        || {
            while !cancellation.load(Ordering::Acquire)
                && started.elapsed() < Duration::from_secs(3)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert!(cancellation.load(Ordering::Acquire));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(shared.lock().unwrap().task_lease_state(&new).is_ok());
}

/// Lost authority at entry is refused before the work starts, even for work that would finish
/// before the heartbeat's first tick: nothing is run, cancellation is requested and no lease is
/// minted (ADR-0089).
#[test]
fn a_writer_that_lost_its_lease_before_entry_never_starts_its_work() {
    let mut f = Fixture::new(SUCCESS);
    let old = f
        .store
        .open_task(&f.cas, &f.revision_id, "old", 60_000)
        .unwrap();
    f.store.release_task_lease(&f.cas, &old).unwrap();
    let new = f
        .store
        .take_task_lease(&f.cas, &f.task.task_id, "new", 60_000)
        .unwrap();
    let run = af_store::store::task::task_run_id(&f.task.task_id).unwrap();
    let prefix = f.store.len(&run).unwrap();
    let cancellation = AtomicBool::new(false);
    let ran = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let result = af_runtime::task::lease::with_heartbeat_controlled(
        &shared,
        &f.cas,
        &old,
        Some(&cancellation),
        || {
            ran.store(true, Ordering::Release);
            Ok(())
        },
    );
    assert!(result.is_err(), "lost authority is an error, not a success");
    assert!(!ran.load(Ordering::Acquire), "the work never started");
    assert!(cancellation.load(Ordering::Acquire));
    let store = shared.lock().unwrap();
    assert_eq!(store.len(&run).unwrap(), prefix, "nothing was appended");
    assert!(
        store.task_lease_state(&new).is_ok(),
        "the successor keeps its lease"
    );
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// The cadence ADR-0128 measured these cases under: a 15 s lease renewed with 10 s left, a 4 s
/// reserve and a 1 s tick. Production renews a 60 s lease on the same rule (ADR-0209).
#[test]
fn adr_0128_lease_timing_matches_spec() {
    let timing = af_runtime::task::lease::LeaseTiming::for_lease(15_000);
    assert_eq!(timing.renew_below_ms(), 10_000);
}

// Issue #134: the heartbeat renewed only through the connection the work was holding, so a
// Store operation longer than the lease's remaining time fenced a live writer. With ADR-0128's
// 15 s lease, 10 s threshold and 1 s tick, the work keeps the Store from the start of its
// section until a second after that lease would have expired.
#[test]
fn a_live_writer_keeps_its_lease_while_its_work_holds_the_store_past_the_renewal_margin() {
    const LEASE_MS: u64 = 1_500;
    let timing = af_runtime::task::lease::LeaseTiming::for_test_lease(LEASE_MS, 200);
    let mut f = Fixture::new(SUCCESS);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", LEASE_MS)
        .unwrap();
    let original = f.store.task_lease_state(&lease).unwrap();
    let cancellation = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let result = af_runtime::task::lease::with_heartbeat_supervised(
        &shared,
        &f.cas,
        &lease,
        af_runtime::task::lease::HeartbeatControl {
            cancellation: Some(&cancellation),
            writer_lost: None,
            timing,
        },
        || {
            let held = shared.lock().unwrap();
            while unix_ms() < original + 200 {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(held);
            // The same writer still holds authority and can keep mutating the Task.
            let mut store = shared.lock().unwrap();
            let until = store.task_lease_state(&lease).map_err(|e| e.to_string())?;
            store
                .renew_task_lease(&f.cas, &lease, LEASE_MS)
                .map_err(|e| e.to_string())?;
            Ok(until)
        },
    );
    let until = result.expect("a live writer must not be fenced by its own long Store hold");
    assert!(
        until > original,
        "the heartbeat renewed while the work held the Store"
    );
    assert!(!cancellation.load(Ordering::Acquire));
    assert!(shared.lock().unwrap().task_lease_state(&lease).is_ok());
}

#[test]
fn a_successor_fences_the_old_writer_even_while_its_work_holds_the_store() {
    let mut f = Fixture::new(SUCCESS);
    let old = f
        .store
        .open_task(&f.cas, &f.revision_id, "old", 60_000)
        .unwrap();
    f.store.release_task_lease(&f.cas, &old).unwrap();
    let new = f
        .store
        .take_task_lease(&f.cas, &f.task.task_id, "new", 60_000)
        .unwrap();
    let run = af_store::store::task::task_run_id(&f.task.task_id).unwrap();
    let prefix = f.store.len(&run).unwrap();
    let cancellation = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let started = Instant::now();
    let result = af_runtime::task::lease::with_heartbeat_controlled(
        &shared,
        &f.cas,
        &old,
        Some(&cancellation),
        || {
            let _held = shared.lock().unwrap();
            while !cancellation.load(Ordering::Acquire)
                && started.elapsed() < Duration::from_secs(4)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert!(cancellation.load(Ordering::Acquire));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the heartbeat observes the successor without waiting for the held Store"
    );
    let store = shared.lock().unwrap();
    assert_eq!(
        store.len(&run).unwrap(),
        prefix,
        "the old writer appended nothing"
    );
    assert!(store.task_lease_state(&new).is_ok());
}

#[test]
fn an_expired_lease_is_not_revived_while_its_work_holds_the_store() {
    let mut f = Fixture::new(SUCCESS);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", 1)
        .unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let run = af_store::store::task::task_run_id(&f.task.task_id).unwrap();
    let prefix = f.store.len(&run).unwrap();
    let cancellation = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let started = Instant::now();
    let result = af_runtime::task::lease::with_heartbeat_controlled(
        &shared,
        &f.cas,
        &lease,
        Some(&cancellation),
        || {
            let _held = shared.lock().unwrap();
            while !cancellation.load(Ordering::Acquire)
                && started.elapsed() < Duration::from_secs(4)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert!(cancellation.load(Ordering::Acquire));
    assert!(started.elapsed() < Duration::from_secs(3));
    let store = shared.lock().unwrap();
    assert_eq!(
        store.len(&run).unwrap(),
        prefix,
        "no replacement lease was minted"
    );
    assert!(store.task_lease_state(&lease).is_err());
}

/// Take the database's write lock on a connection of its own, as a Store operation in its
/// append transaction does. Holding only the Rust mutex leaves this case unexercised.
fn sqlite_write_lock(path: &std::path::Path) -> rusqlite::Connection {
    let lock = rusqlite::Connection::open(path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    lock
}

fn wait_until_unix_ms(time: u64) {
    while unix_ms() < time {
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Issue #134, second half: the work holds the Store and, across the heartbeat's reserve, a
// real SQLite write lock for longer than the old 2 s reserve. The heartbeat's own connection
// waits the lock out and renews before expiry; the live writer is neither fenced nor cancelled.
#[test]
fn a_live_writer_keeps_its_lease_while_the_store_holds_the_sqlite_write_lock_past_the_old_reserve()
{
    const LEASE_MS: u64 = 2_400;
    let timing = af_runtime::task::lease::LeaseTiming::for_test_lease(LEASE_MS, 200);
    let mut f = Fixture::new(SUCCESS);
    let path = f._directory.path().join("events.sqlite");
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", LEASE_MS)
        .unwrap();
    let original = f.store.task_lease_state(&lease).unwrap();
    let cancellation = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let result = af_runtime::task::lease::with_heartbeat_supervised(
        &shared,
        &f.cas,
        &lease,
        af_runtime::task::lease::HeartbeatControl {
            cancellation: Some(&cancellation),
            writer_lost: None,
            timing,
        },
        || {
            let held = shared.lock().unwrap();
            wait_until_unix_ms(original - 900);
            let lock = sqlite_write_lock(&path);
            let locked = Instant::now();
            wait_until_unix_ms(original - 400);
            let observer = af_store::EventStore::open_read_only(&path).unwrap();
            let before_release = observer.task_lease_state(&lease).unwrap();
            let held_for = locked.elapsed();
            lock.execute_batch("ROLLBACK").unwrap();
            wait_until_unix_ms(original + 200);
            drop(held);
            let mut store = shared.lock().unwrap();
            let until = store.task_lease_state(&lease).map_err(|e| e.to_string())?;
            store
                .renew_task_lease(&f.cas, &lease, LEASE_MS)
                .map_err(|e| e.to_string())?;
            Ok((before_release, held_for, until))
        },
    );
    let (before_release, held_for, until) =
        result.expect("a live writer must not be fenced by a held SQLite write lock");
    assert!(held_for > Duration::from_millis(400), "{held_for:?}");
    assert_eq!(
        before_release, original,
        "nothing renewed while the write lock was held"
    );
    assert!(until > original, "the heartbeat renewed before expiry");
    assert!(!cancellation.load(Ordering::Acquire));
    assert!(shared.lock().unwrap().task_lease_state(&lease).is_ok());
}

// Lost authority is still fenced while the work holds the Store and the SQLite write lock:
// observation never waits for the writer, and nothing is appended for the old writer.
#[test]
fn lost_authority_is_fenced_while_the_store_holds_the_sqlite_write_lock() {
    for case in ["successor", "expired"] {
        let mut f = Fixture::new(SUCCESS);
        let path = f._directory.path().join("events.sqlite");
        let old = if case == "successor" {
            let old = f
                .store
                .open_task(&f.cas, &f.revision_id, "old", 60_000)
                .unwrap();
            f.store.release_task_lease(&f.cas, &old).unwrap();
            f.store
                .take_task_lease(&f.cas, &f.task.task_id, "new", 60_000)
                .unwrap();
            old
        } else {
            let old = f.store.open_task(&f.cas, &f.revision_id, "old", 1).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            old
        };
        let run = af_store::store::task::task_run_id(&f.task.task_id).unwrap();
        let prefix = f.store.len(&run).unwrap();
        let cancellation = AtomicBool::new(false);
        let shared = af_store::SharedEventStore::new(&mut f.store);
        let started = Instant::now();
        let result = af_runtime::task::lease::with_heartbeat_controlled(
            &shared,
            &f.cas,
            &old,
            Some(&cancellation),
            || {
                let _held = shared.lock().unwrap();
                let lock = sqlite_write_lock(&path);
                while !cancellation.load(Ordering::Acquire)
                    && started.elapsed() < Duration::from_secs(4)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                lock.execute_batch("ROLLBACK").unwrap();
                Ok(())
            },
        );
        assert!(result.is_err(), "{case}");
        assert!(cancellation.load(Ordering::Acquire), "{case}");
        assert!(started.elapsed() < Duration::from_secs(3), "{case}");
        let store = shared.lock().unwrap();
        assert_eq!(store.len(&run).unwrap(), prefix, "{case}: nothing minted");
        assert!(store.task_lease_state(&old).is_err(), "{case}");
    }
}

#[test]
fn a_host_that_cannot_honor_an_interruption_refuses_instead_of_ignoring_it() {
    // There is no forwarding default any more: every operator takes the cancellation and owes
    // an explicit refusal when one is raised. PlanningTaskDomain is one of the pure domains that
    // answer this way, so it stands here for the contract DocumentTaskDomain and the pure
    // Optimization steps keep too.
    let f = Fixture::new(SUCCESS);
    let domain = af_runtime::task::planning::PlanningTaskDomain {
        compiler: &f.compiler,
        task: &f.task,
        graph: &f.graph,
    };
    let input = TaskInvocationV1 {
        plan_id: f.plan_id.clone(),
        node: "root.nodes.work".into(),
        inputs: BTreeMap::new(),
    };
    let node = af_graph::task::CompiledNode {
        operator: af_graph::task::CompiledOperator::Select,
        contract: af_contracts::task::pipeline::PipelineContractV1 {
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
        },
        inputs: BTreeMap::new(),
        conditions: vec![],
    };
    let raised = AtomicBool::new(true);
    let refused = domain.execute(&f.cas, &input, &node, None, Some(&raised));
    assert_eq!(
        refused.outputs.unwrap_err(),
        "Task execution was cancelled by its host"
    );
    assert_eq!(
        refused.charged_tokens,
        Some(0),
        "an unhonorable interruption is refused before any work runs"
    );
    // The same call without a raised interruption reaches the operator itself, so the refusal
    // above is the cancellation check and not the domain declining the node.
    let lowered = AtomicBool::new(false);
    for cancellation in [None, Some(&lowered)] {
        let reached = domain.execute(&f.cas, &input, &node, None, cancellation);
        assert_eq!(
            reached.outputs.unwrap_err(),
            "Planning context requires its fixed input-free operator"
        );
    }
}

#[test]
fn cancellation_between_successful_work_and_selection_retains_spend_but_refuses_output() {
    struct Host<'a>(&'a dyn TaskOperatorHost);
    impl TaskOperatorHost for Host<'_> {
        fn prepare_context(
            &self,
            cas: &Cas,
            input: &TaskInvocationV1,
            definition: &af_graph::task::CompiledNode,
            attempt: &af_store::store::task::execution::ReservedTaskAttempt,
        ) -> Result<String, String> {
            self.0.prepare_context(cas, input, definition, attempt)
        }
        fn execute(
            &self,
            cas: &Cas,
            input: &TaskInvocationV1,
            definition: &af_graph::task::CompiledNode,
            attempt: Option<&PreparedTaskAttempt>,
            cancellation: Option<&AtomicBool>,
        ) -> TaskWorkOutput {
            let mut returned = self
                .0
                .execute(cas, input, definition, attempt, cancellation);
            assert!(returned.outputs.is_ok());
            returned.charged_tokens = Some(7);
            cancellation.unwrap().store(true, Ordering::Release);
            returned
        }
    }
    let mut f = Fixture::new(SUCCESS);
    let inner = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &DocumentDomain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &inner, &NoTaskDeveloper);
    let host = Host(&inner);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", 60_000)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let flag = AtomicBool::new(false);
    let runtime = TaskRuntime::new(&mut f.store, &f.cas, lease, &authority, &host)
        .unwrap()
        .with_cancellation(&flag);
    assert!(!runtime.execute().unwrap().complete());
    let execution = runtime.projection().unwrap().execution.unwrap();
    assert_eq!(execution.budget.begun_attempts(), 1);
    assert_eq!(execution.budget.committed_tokens(), 7);
    assert!(!execution.outputs.contains_key("root.nodes.write"));
    // Its host cancelled it: abandoned, with the spend it reported (ADR-0209).
    let row = &execution.attempt_accounting()[0];
    assert!(matches!(
        row.result,
        Some(TaskAttemptResultV1::Abandoned { .. })
    ));
    assert_eq!(
        row.abandoned,
        Some(af_store::store::task::execution::TaskAbandonCause::HostCancelled)
    );
}

/// Item 1 of ADR-0209: the heartbeat renews on its own thread, by its own clock, however long
/// the work blocks. Here the work blocks the main loop and every Store write, holding the shared
/// connection for three lease lengths; the lease is renewed throughout and nothing is cancelled.
#[test]
fn a_writer_keeps_its_lease_while_its_work_blocks_for_three_lease_lengths() {
    use af_runtime::task::lease::{HeartbeatControl, LeaseTiming};
    const LEASE_MS: u64 = 1_500;
    let mut f = Fixture::new(SUCCESS);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", LEASE_MS)
        .unwrap();
    let original = f.store.task_lease_state(&lease).unwrap();
    let cancellation = AtomicBool::new(false);
    let writer_lost = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);
    let result = af_runtime::task::lease::with_heartbeat_supervised(
        &shared,
        &f.cas,
        &lease,
        HeartbeatControl {
            cancellation: Some(&cancellation),
            writer_lost: Some(&writer_lost),
            timing: LeaseTiming::for_test_lease(LEASE_MS, 200),
        },
        || {
            let held = shared.lock().unwrap();
            std::thread::sleep(Duration::from_millis(3 * LEASE_MS));
            drop(held);
            let store = shared.lock().unwrap();
            store.task_lease_state(&lease).map_err(|e| e.to_string())
        },
    );
    let until = result.expect("a live writer keeps its lease however long its work blocks");
    assert!(
        until >= original + 2 * LEASE_MS,
        "renewed again and again while the work blocked: {until} against {original}"
    );
    assert!(!cancellation.load(Ordering::Acquire));
    assert!(!writer_lost.load(Ordering::Acquire));
}

/// Item 1 of ADR-0209: a writer whose renewal cannot complete stops its Worker at once, before
/// one lease length has passed since its lease was last renewed, says it lost its writer, and
/// settles nothing: the successor settles the Attempt as abandoned by a lost writer, with the
/// lost writer's last record and its lease's expiry.
#[test]
fn a_writer_that_cannot_renew_stops_its_worker_within_one_lease_and_leaves_it_to_its_successor() {
    use af_runtime::task::lease::{LeaseTiming, WRITER_LOST};
    const LEASE_MS: u64 = 9_000;
    let markers = tempfile::tempdir().unwrap();
    let ready = markers.path().join("ready");
    let script = format!(
        "import sys,subprocess,os\nsys.stdin.read()\nchild=subprocess.Popen(['sleep','60'])\nopen({:?},'w').write(str(os.getpid())+' '+str(child.pid))\nchild.wait()\n",
        ready.to_str().unwrap()
    );
    // The Worker's own deadline lies far beyond the lease, so only the lost lease stops it.
    let mut f = Fixture::with_wall(
        &script,
        false,
        "Return the checked document using the declared output contract.",
        30_000,
    );
    let path = f._directory.path().join("events.sqlite");
    let host = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &DocumentDomain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer", LEASE_MS)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let cancellation = AtomicBool::new(false);
    let runtime = TaskRuntime::new(&mut f.store, &f.cas, lease.clone(), &authority, &host)
        .unwrap()
        .with_cancellation(&cancellation)
        .with_lease_timing(LeaseTiming::for_lease(LEASE_MS));
    let (error, pids, expiry, stopped_at) = std::thread::scope(|scope| {
        let blocker = scope.spawn(|| {
            let until = Instant::now() + LOAD_SAFE_WALL;
            let pids: Vec<i32> = loop {
                if let Ok(text) = std::fs::read_to_string(&ready) {
                    let pids: Vec<i32> = text
                        .split_whitespace()
                        .filter_map(|n| n.parse().ok())
                        .collect();
                    if pids.len() == 2 {
                        break pids;
                    }
                }
                assert!(Instant::now() < until, "the Worker never became ready");
                std::thread::sleep(Duration::from_millis(10));
            };
            // Hold the database's write lock: no renewal can commit, on any connection.
            let lock = sqlite_write_lock(&path);
            let observer = af_store::EventStore::open_read_only(&path).unwrap();
            let expiry = observer.task_lease_state(&lease).unwrap();
            let alive = |pid: i32| {
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
                    && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                        s.rsplit_once(')')
                            .is_some_and(|(_, s)| s.trim_start().starts_with('Z'))
                    })
            };
            while pids.iter().any(|pid| alive(*pid)) {
                assert!(Instant::now() < until, "the Worker was never stopped");
                std::thread::sleep(Duration::from_millis(10));
            }
            let stopped_at = unix_ms();
            lock.execute_batch("ROLLBACK").unwrap();
            (pids, expiry, stopped_at)
        });
        let error = runtime.execute().unwrap_err();
        let (pids, expiry, stopped_at) = blocker.join().unwrap();
        (error, pids, expiry, stopped_at)
    });
    assert!(error.starts_with(WRITER_LOST), "{error}");
    assert!(runtime.writer_lost());
    assert!(cancellation.load(Ordering::Acquire));
    // Renewed at most once after the last expiry the observer read, the lease ran out no later
    // than one lease length after it, and the Worker was stopped before that.
    assert!(
        stopped_at < expiry + LEASE_MS,
        "stopped at {stopped_at}, lease expiry {expiry}"
    );
    assert_eq!(pids.len(), 2);
    let state = runtime.projection().unwrap();
    let execution = state.execution.as_ref().unwrap();
    assert_eq!(
        execution.pending_attempts().len(),
        1,
        "the lost writer settled nothing"
    );
    drop(runtime);

    // Its successor takes the expired lease and settles the Attempt as abandoned.
    let last = f.store.task_lease_state(&lease).err();
    let mut successor = None;
    let until = Instant::now() + LOAD_SAFE_WALL;
    while successor.is_none() {
        successor = f
            .store
            .take_task_lease(&f.cas, &f.task.task_id, "successor", 60_000)
            .ok();
        assert!(Instant::now() < until, "the lease never expired: {last:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let successor = successor.unwrap();
    f.store.recover_task_attempts(&f.cas, &successor).unwrap();
    let state = f
        .store
        .task_projection(&f.cas, &f.task.task_id)
        .unwrap()
        .unwrap();
    let execution = state.execution.unwrap();
    let row = execution
        .attempt_accounting()
        .into_iter()
        .find(|row| row.started)
        .unwrap();
    assert_eq!(
        row.abandoned,
        Some(af_store::store::task::execution::TaskAbandonCause::WriterLost)
    );
    let Some(TaskAttemptResultV1::Abandoned { diagnostic_id }) = &row.result else {
        panic!("{row:#?}");
    };
    let diagnostic = f.cas.get_json(diagnostic_id).unwrap();
    assert_eq!(diagnostic["cause"], "writer_lost");
    assert!(diagnostic["lease_expiry_unix_ms"].as_u64().unwrap() >= expiry);
    assert!(
        diagnostic["observed_unix_ms"].as_u64().unwrap()
            >= diagnostic["lease_expiry_unix_ms"].as_u64().unwrap()
    );
    assert!(execution.budget.recovery(&row.reservation.node).is_some());
}

/// Deterministic fault injection (B9): repeated SQLite write-lock contention stalls the shared
/// Store connection across multiple renewal margins while the heartbeat renews via its
/// dedicated connection without cancelling or fencing the live writer.
#[test]
fn shared_store_and_sqlite_contention_renews_via_dedicated_connection_during_execution() {
    use af_runtime::task::lease::{HeartbeatControl, LeaseTiming};

    const LEASE_MS: u64 = 3_000;
    let timing = LeaseTiming::for_test_lease(LEASE_MS, 300);
    let mut f = Fixture::new(SUCCESS);
    let path = f._directory.path().join("events.sqlite");
    let host = CapturedTaskHost::capture_with_models(
        &f.cas,
        &f.compiler,
        &f.task,
        &f.plan,
        f.graph.clone(),
        &EmptyTaskEnvironment,
        &DocumentDomain,
        &BTreeMap::new(),
    )
    .unwrap();
    let authority = CapturedTaskAuthority::new(&f.compiler, &host, &NoTaskDeveloper);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "contended-writer", LEASE_MS)
        .unwrap();
    f.store
        .propose_task_plan(&f.cas, &lease, &f.plan_id, &authority)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &lease, &authority).unwrap();
    let original = f.store.task_lease_state(&lease).unwrap();
    let cancellation = AtomicBool::new(false);
    let writer_lost = AtomicBool::new(false);
    let stop_contention = AtomicBool::new(false);
    let shared = af_store::SharedEventStore::new(&mut f.store);

    struct StopContention<'a>(&'a AtomicBool);
    impl Drop for StopContention<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let renewed = std::thread::scope(|scope| {
        let contender = scope.spawn(|| {
            while !stop_contention.load(Ordering::Acquire) {
                let lock = sqlite_write_lock(&path);
                std::thread::sleep(Duration::from_millis(100));
                lock.execute_batch("ROLLBACK").unwrap();
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let result = {
            let _stop = StopContention(&stop_contention);
            af_runtime::task::lease::with_heartbeat_supervised(
                &shared,
                &f.cas,
                &lease,
                HeartbeatControl {
                    cancellation: Some(&cancellation),
                    writer_lost: Some(&writer_lost),
                    timing,
                },
                || {
                    let held = shared.lock().unwrap();
                    wait_until_unix_ms(original + 700);
                    drop(held);
                    let store = shared.lock().unwrap();
                    store.task_lease_state(&lease).map_err(|e| e.to_string())
                },
            )
        };
        contender.join().unwrap();
        result
    })
    .expect("dedicated heartbeat connection must survive intermittent SQLite lock contention");

    assert!(renewed > original, "renewed={renewed} original={original}");
    assert!(!cancellation.load(Ordering::Acquire));
    assert!(!writer_lost.load(Ordering::Acquire));
    // Re-extend and complete the Task under the same surviving writer lease.
    shared
        .lock()
        .unwrap()
        .renew_task_lease(&f.cas, &lease, 60_000)
        .unwrap();
    let runtime = TaskRuntime::with_store(shared.clone(), &f.cas, lease, &authority, &host)
        .unwrap()
        .with_cancellation(&cancellation);
    assert!(runtime.execute().unwrap().complete());
    assert!(!runtime.writer_lost());
}
