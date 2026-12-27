use super::*;
use af_contracts::task::execution_started::TaskExecutionStartedV1;

#[test]
fn heartbeat_reads_exact_fresh_writer_and_expiry_without_granting_authority() {
    let mut f = Fixture::new(false);
    let old = f.open();
    f.propose(&old);
    let reader = EventStore::open_read_only(&f.path).unwrap();
    assert_eq!(
        reader.task_lease_state(&old).unwrap(),
        f.state().lease_until
    );
    let wrong_writer = TaskLease {
        writer: "other".into(),
        ..old.clone()
    };
    let wrong_epoch = TaskLease {
        epoch: old.epoch + 1,
        ..old.clone()
    };
    assert!(reader.task_lease_state(&wrong_writer).is_err());
    assert!(reader.task_lease_state(&wrong_epoch).is_err());
    f.store.renew_task_lease(&f.cas, &old, 2_000_000).unwrap();
    assert_eq!(
        reader.task_lease_state(&old).unwrap(),
        f.state().lease_until
    );
    f.store.release_task_lease(&f.cas, &old).unwrap();
    assert!(reader.task_lease_state(&old).is_err());
    let current = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-2", 30_000)
        .unwrap();
    assert!(reader.task_lease_state(&old).is_err());
    let prefix = f.store.replay(&task_run_id("task-1").unwrap()).unwrap();
    assert_eq!(
        reader.task_lease_state(&current).unwrap(),
        f.state().lease_until
    );
    // Heartbeat liveness intentionally does not make a corrupt plan usable. The complete
    // renewal and dispatch paths still refuse its missing CAS authority.
    let id = f.plan_id.strip_prefix("sha256:").unwrap();
    let artifact = f
        ._dir
        .path()
        .join("cas/objects")
        .join(&id[..2])
        .join(&id[2..]);
    std::fs::remove_file(artifact).unwrap();
    assert!(reader.task_lease_state(&current).is_ok());
    assert!(f.store.renew_task_lease(&f.cas, &current, 60_000).is_err());
    assert!(
        f.store
            .admit_task_plan(&f.cas, &current, &f.authority)
            .is_err()
    );
    assert_eq!(
        f.store.replay(&task_run_id("task-1").unwrap()).unwrap(),
        prefix
    );
}

#[test]
fn heartbeat_refuses_expiry_future_clocks_and_changed_latest_writer() {
    for case in [
        "expiry",
        "future",
        "writer",
        "epoch",
        "foreign",
        "malformed",
    ] {
        let mut f = Fixture::new(false);
        let lease = f.open();
        f.propose(&lease);
        let run = task_run_id("task-1").unwrap();
        let connection = rusqlite::Connection::open(&f.path).unwrap();
        match case {
            "expiry" => {
                connection.execute("UPDATE events SET payload=json_set(payload,'$.change.lease_until_unix_ms',json_extract(payload,'$.now_unix_ms')+1) WHERE run_id=?1 AND sequence=0", [&run]).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            "future" => {
                // The holder's own later recorded time is the time it is judged at (ADR-0128),
                // so a recorded clock that reaches the lease's expiry fences it, whatever the
                // host clock reads.
                let until = f.state().lease_until;
                connection.execute("UPDATE events SET payload=json_set(payload,'$.now_unix_ms',?2) WHERE run_id=?1 AND sequence=1", rusqlite::params![run, i64::try_from(until).unwrap()]).unwrap();
            }
            "writer" | "epoch" => {
                let (field, value) = if case == "writer" {
                    ("$.writer", json!("stolen"))
                } else {
                    ("$.epoch", json!(2))
                };
                connection.execute("UPDATE events SET payload=json_set(payload,?2,json(?3)) WHERE run_id=?1 AND sequence=1", rusqlite::params![run, field, value.to_string()]).unwrap();
            }
            "foreign" => {
                connection
                    .execute(
                        "UPDATE events SET type='RoundStarted@1' WHERE run_id=?1 AND sequence=1",
                        [&run],
                    )
                    .unwrap();
            }
            "malformed" => {
                connection
                    .execute(
                        "UPDATE events SET payload='{}' WHERE run_id=?1 AND sequence=1",
                        [&run],
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(f.store.task_lease_state(&lease).is_err(), "{case}");
        let reopened = EventStore::open_read_only(&f.path).unwrap();
        assert!(
            reopened.task_lease_state(&lease).is_err(),
            "reopened {case}"
        );
    }
}

#[test]
fn a_reopened_connection_renews_only_the_live_exact_writer_and_the_caller_sees_it() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    let run = task_run_id("task-1").unwrap();
    let mut heartbeat = f.store.reopen(std::time::Duration::from_secs(1)).unwrap();
    // The caller's cached projection sees the other connection's renewal and keeps writing.
    heartbeat
        .renew_task_lease(&f.cas, &lease, 2_000_000)
        .unwrap();
    assert_eq!(
        f.state().lease_until,
        heartbeat.task_lease_state(&lease).unwrap()
    );
    f.store.renew_task_lease(&f.cas, &lease, 3_000_000).unwrap();
    assert_eq!(
        heartbeat.task_lease_state(&lease).unwrap(),
        f.state().lease_until
    );
    // A real successor fences the old writer on both connections; nothing is appended for it.
    f.store.release_task_lease(&f.cas, &lease).unwrap();
    let successor = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-2", 30_000)
        .unwrap();
    let prefix = f.store.len(&run).unwrap();
    assert!(heartbeat.task_lease_state(&lease).is_err());
    assert!(heartbeat.renew_task_lease(&f.cas, &lease, 30_000).is_err());
    assert_eq!(f.store.len(&run).unwrap(), prefix);
    assert!(heartbeat.task_lease_state(&successor).is_ok());
    // An expired lease is lost authority: the second connection cannot revive it either.
    let mut expired = Fixture::new(false);
    let short = expired
        .store
        .open_task(&expired.cas, &expired.revision_id, "writer-1", 1)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mut late = expired
        .store
        .reopen(std::time::Duration::from_secs(1))
        .unwrap();
    assert!(late.task_lease_state(&short).is_err());
    assert!(late.renew_task_lease(&expired.cas, &short, 30_000).is_err());
    assert_eq!(expired.store.len(&run).unwrap(), 1);
}

/// Take the database's write lock on a connection of its own, as a Store operation in its
/// append transaction does.
fn write_lock(path: &std::path::Path) -> rusqlite::Connection {
    let lock = rusqlite::Connection::open(path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    lock
}

/// Release a held write lock from another thread once `until` has passed.
fn release_after(
    lock: rusqlite::Connection,
    until: std::time::Instant,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
        lock.execute_batch("ROLLBACK").unwrap();
    })
}

// Issue #134: rusqlite's implicit 5 s busy wait let a heartbeat renewal sit on a held write lock
// far past a lease's last seconds. The reopened connection waits only as long as its caller asks.
#[test]
fn a_reopened_connection_waits_its_bounded_busy_timeout_for_a_held_write_lock() {
    use std::time::{Duration, Instant};
    let mut f = Fixture::new(false);
    let lease = f.open();
    let run = task_run_id("task-1").unwrap();
    let prefix = f.store.len(&run).unwrap();
    let mut heartbeat = f.store.reopen(Duration::from_millis(300)).unwrap();
    let lock = write_lock(&f.path);
    // Observation never waits for the writer: the log is WAL.
    assert!(heartbeat.task_lease_state(&lease).is_ok());
    let started = Instant::now();
    assert!(
        heartbeat
            .renew_task_lease(&f.cas, &lease, 2_000_000)
            .is_err()
    );
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(250), "{waited:?}");
    assert!(waited < Duration::from_millis(2_500), "{waited:?}");
    assert_eq!(f.store.len(&run).unwrap(), prefix);
    // A lock released within the timeout is waited out, and the renewal lands.
    let mut patient = f.store.reopen(Duration::from_secs(5)).unwrap();
    let release = release_after(lock, Instant::now() + Duration::from_millis(300));
    let started = Instant::now();
    patient.renew_task_lease(&f.cas, &lease, 2_000_000).unwrap();
    assert!(started.elapsed() >= Duration::from_millis(250));
    release.join().unwrap();
    assert_eq!(f.store.len(&run).unwrap(), prefix + 1);
}

// A renewal checks expiry when it starts; one that then waits for the write lock past its
// lease's expiry is lost authority and must mint nothing when it finally gets the lock.
#[test]
fn a_renewal_that_waits_past_its_lease_for_the_write_lock_mints_nothing() {
    use std::time::{Duration, Instant};
    let mut f = Fixture::new(false);
    let lease = f
        .store
        .open_task(&f.cas, &f.revision_id, "writer-1", 400)
        .unwrap();
    let until = f.store.task_lease_state(&lease).unwrap();
    let run = task_run_id("task-1").unwrap();
    let mut heartbeat = f.store.reopen(Duration::from_secs(5)).unwrap();
    let remaining = until.saturating_sub(now().unwrap());
    let release = release_after(
        write_lock(&f.path),
        Instant::now() + Duration::from_millis(remaining + 200),
    );
    assert!(heartbeat.renew_task_lease(&f.cas, &lease, 30_000).is_err());
    release.join().unwrap();
    assert_eq!(f.store.len(&run).unwrap(), 1, "no renewal after expiry");
    assert!(heartbeat.task_lease_state(&lease).is_err());
    f.store
        .take_task_lease(&f.cas, "task-1", "writer-2", 30_000)
        .unwrap();
}

#[test]
fn a_store_without_a_database_file_cannot_be_reopened() {
    let store = EventStore::open(":memory:").unwrap();
    assert!(store.reopen(std::time::Duration::from_secs(1)).is_err());
}

#[test]
fn heartbeat_projection_synthetic_history_benchmark() {
    let mut f = Fixture::new(false).with_execution_graph();
    let lease = f.open();
    f.propose(&lease);
    f.store
        .admit_task_plan(&f.cas, &lease, &f.authority)
        .unwrap();
    f.record_execution_inputs(&lease);
    // Real protected writes; no fake payloads or local-time lease approximation.
    for index in 1..=128 {
        f.store
            .renew_task_lease(&f.cas, &lease, 1_000_000 + index * 1000)
            .unwrap();
    }
    let prefix = f.store.len(&task_run_id("task-1").unwrap()).unwrap();
    let started = std::time::Instant::now();
    for _ in 0..64 {
        assert!(f.store.task_lease_state(&lease).unwrap() > now().unwrap());
    }
    let elapsed = started.elapsed().as_micros();
    assert_eq!(
        f.store.len(&task_run_id("task-1").unwrap()).unwrap(),
        prefix
    );
    eprintln!(
        "heartbeat benchmark: events={prefix}, iterations=64, lease_only_us={elapsed}; synthetic single Task, no multi-Round performance claim"
    );
}

/// The race behind the second half of #134's failures: the work's operation reads the time,
/// its own heartbeat renews through its second connection a moment later, then the work
/// appends with the earlier time. The writer is the same and its lease is valid throughout.
#[test]
fn a_live_writer_append_timed_before_its_own_renewal_is_not_fenced() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    let before = now().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut own = f.store.reopen(std::time::Duration::from_secs(1)).unwrap();
    own.renew_task_lease(&f.cas, &lease, 100_000_000).unwrap();
    let result = f.store.task_change(
        &f.cas,
        &lease,
        TaskChangeV1::LeaseRenewed {
            lease_until_unix_ms: before + 200_000_000,
        },
        before,
    );
    assert!(result.is_ok(), "{result:?}");
    // It is recorded at the renewal's time, not before it: the log stays monotonic.
    let state = f.state();
    assert!(
        state.last_time > before,
        "stamped at the last recorded time"
    );
    // Another writer's stale time is still its own: a different epoch is fenced.
    let stale = TaskLease {
        epoch: lease.epoch + 1,
        ..lease.clone()
    };
    assert!(
        f.store
            .task_change(&f.cas, &stale, TaskChangeV1::Resumed {}, before)
            .is_err()
    );
}

/// Apply `transition` to a copy of `state` the way an append does, but without the append's
/// stamp, so the projection's own clock rule is what judges it.
fn apply_unstamped(
    f: &Fixture,
    state: &TaskProjection,
    transition: &TaskTransitionV1,
) -> Result<TaskProjection, StoreError> {
    let (event_type, payload) = crate::store::task::journal::encode_transition(transition)?;
    let mut next = state.clone();
    next.apply(
        &f.cas,
        &RunEvent {
            event_id: String::new(),
            run_id: task_run_id(&state.task_id)?,
            sequence: state.next_sequence,
            event_type,
            occurred_at: String::new(),
            node_id: None,
            attempt_id: None,
            causation_id: None,
            correlation_id: None,
            artifact_refs: references(&f.cas, &transition.change, Some(state))?,
            payload,
        },
        transition,
    )?;
    Ok(next)
}

/// Issue #231, with injected times: the work's operation reads its clock, its own heartbeat
/// then records a later renewal through its other connection, and only then does the work
/// observe its lease and write. Both are judged at the renewal's time; nothing sleeps.
#[test]
fn a_writer_whose_clock_read_precedes_its_own_renewal_observes_and_writes() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    let read = f.state().last_time;
    let renewed_at = read + 103;
    let until = f.state().lease_until + 1_000;
    let mut heartbeat = f.store.reopen(std::time::Duration::from_secs(1)).unwrap();
    heartbeat
        .task_change(
            &f.cas,
            &lease,
            TaskChangeV1::LeaseRenewed {
                lease_until_unix_ms: until,
            },
            renewed_at,
        )
        .unwrap();
    // Before this record the observation failed: "observed at …, last recorded …".
    assert_eq!(f.store.task_lease_state_at(&lease, read).unwrap(), until);
    assert_eq!(heartbeat.task_lease_state_at(&lease, read).unwrap(), until);
    let event = f
        .store
        .task_change(
            &f.cas,
            &lease,
            TaskChangeV1::Waiting {
                reason: TaskWaitingReasonV1::NeedsHuman,
            },
            read,
        )
        .unwrap();
    // Stamped at the renewal's time before it was persisted: the log stays monotonic.
    assert_eq!(
        read_task_transition(&event).unwrap().now_unix_ms,
        renewed_at
    );
    let state = f.state();
    assert_eq!(state.last_time, renewed_at);
    assert_eq!(
        state.phase,
        TaskPhaseV1::Waiting {
            reason: TaskWaitingReasonV1::NeedsHuman
        }
    );
    assert_eq!(f.store.task_lease_state_at(&lease, read).unwrap(), until);
}

/// The observation's same-writer rule never covers lost authority: another writer or epoch,
/// a real expiry and a fenced writer are refused at every time.
#[test]
fn lease_observation_still_refuses_another_writer_an_expiry_and_a_fenced_writer() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    let read = f.state().last_time;
    let until = f.state().lease_until + 1_000;
    f.store
        .task_change(
            &f.cas,
            &lease,
            TaskChangeV1::LeaseRenewed {
                lease_until_unix_ms: until,
            },
            read + 103,
        )
        .unwrap();
    let other = TaskLease {
        writer: "writer-2".into(),
        ..lease.clone()
    };
    let stale = TaskLease {
        epoch: lease.epoch + 1,
        ..lease.clone()
    };
    for time in [read, read + 103, until - 1] {
        assert!(f.store.task_lease_state_at(&other, time).is_err());
        assert!(f.store.task_lease_state_at(&stale, time).is_err());
    }
    assert_eq!(
        f.store.task_lease_state_at(&lease, until - 1).unwrap(),
        until
    );
    for time in [until, until + 1] {
        let error = f.store.task_lease_state_at(&lease, time).unwrap_err();
        assert!(error.to_string().contains("expired or fenced"), "{error}");
    }
    // Released and taken by a successor: the old writer is fenced even at an earlier time.
    f.store.release_task_lease(&f.cas, &lease).unwrap();
    let released = f.state().last_time;
    assert!(f.store.task_lease_state_at(&lease, read).is_err());
    let successor = TaskLease {
        writer: "writer-2".into(),
        epoch: lease.epoch + 1,
        ..lease.clone()
    };
    f.store
        .append_task_transition(
            &f.cas,
            "task-1",
            TaskTransitionV1 {
                writer: successor.writer.clone(),
                epoch: successor.epoch,
                now_unix_ms: released,
                change: TaskChangeV1::LeaseTaken {
                    lease_until_unix_ms: released + 1_000_000,
                },
            },
        )
        .unwrap();
    for time in [read, released, released + 1] {
        assert!(f.store.task_lease_state_at(&lease, time).is_err());
    }
    assert_eq!(
        f.store.task_lease_state_at(&successor, released).unwrap(),
        released + 1_000_000
    );
}

/// The projection judges the current writer's transition at the later of its time and the last
/// recorded time, and records it there, so a heartbeat's renewal between the operation's clock
/// read and its write no longer looks like a clock moving backwards (#231). Another writer's
/// earlier time, a stale epoch, an expired lease and a finished Task are refused as before.
#[test]
fn projection_applies_the_same_writers_earlier_time_and_fences_every_other_case() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    let read = f.state().last_time;
    let renewed_at = read + 103;
    let until = f.state().lease_until + 1_000;
    f.store
        .task_change(
            &f.cas,
            &lease,
            TaskChangeV1::LeaseRenewed {
                lease_until_unix_ms: until,
            },
            renewed_at,
        )
        .unwrap();
    let state = f.state();
    assert_eq!(state.last_time, renewed_at);
    let waiting = |writer: &str, epoch: u64, now_unix_ms: u64| TaskTransitionV1 {
        writer: writer.into(),
        epoch,
        now_unix_ms,
        change: TaskChangeV1::Waiting {
            reason: TaskWaitingReasonV1::NeedsHuman,
        },
    };

    let applied = apply_unstamped(&f, &state, &waiting(&lease.writer, lease.epoch, read)).unwrap();
    assert_eq!(
        applied.last_time, renewed_at,
        "never recorded before the renewal"
    );
    assert_eq!(applied.next_sequence, state.next_sequence + 1);
    // A same-writer release timed before the renewal ends the lease at the renewal, not earlier.
    let released = apply_unstamped(
        &f,
        &state,
        &TaskTransitionV1 {
            change: TaskChangeV1::LeaseReleased {},
            ..waiting(&lease.writer, lease.epoch, read)
        },
    )
    .unwrap();
    assert_eq!(released.lease_until, renewed_at);

    for (name, transition) in [
        ("another writer", waiting("writer-2", lease.epoch, read)),
        (
            "a stale epoch",
            waiting(&lease.writer, lease.epoch + 1, read),
        ),
        (
            "another writer, later",
            waiting("writer-2", lease.epoch, renewed_at + 1),
        ),
        (
            "an expired lease",
            waiting(&lease.writer, lease.epoch, until),
        ),
        (
            "a premature takeover",
            TaskTransitionV1 {
                change: TaskChangeV1::LeaseTaken {
                    lease_until_unix_ms: until + 1_000_000,
                },
                ..waiting("writer-2", lease.epoch + 1, read)
            },
        ),
    ] {
        assert!(
            apply_unstamped(&f, &state, &transition).is_err(),
            "{name} must be refused"
        );
    }
    // A finished Task refuses the same writer's ordinary work at either time.
    let mut finished = state.clone();
    finished.phase = TaskPhaseV1::Finished {
        result_id: "sha256:finished".into(),
    };
    for time in [read, renewed_at + 1] {
        let error =
            apply_unstamped(&f, &finished, &waiting(&lease.writer, lease.epoch, time)).unwrap_err();
        assert!(error.to_string().contains("finished"), "{error}");
    }
}

/// Telemetry numbers a run's executions by the leases that began kernel execution (design §5):
/// each leaves one execution marker (`TaskExecutionStarted@1`, its own event of the Task log)
/// before anything else it does, so a lease that
/// stops before any Attempt is counted like one that prepared several; a lease that only
/// planned, or one a housekeeping command took, leaves none. A second runtime of the same lease
/// records nothing more.
#[test]
fn only_leases_that_began_a_kernel_run_are_counted() {
    let mut f = Fixture::new(false).with_execution_graph();
    let count = |f: &Fixture, epoch: u64| {
        f.store
            .task_run_executions_before(&f.cas, "task-1", epoch)
            .unwrap()
    };
    let planning = f.open();
    f.propose(&planning);
    f.store.release_task_lease(&f.cas, &planning).unwrap();
    let housekeeping = f
        .store
        .take_task_lease(&f.cas, "task-1", "af-storage-sweep-1", 60_000)
        .unwrap();
    f.store.release_task_lease(&f.cas, &housekeeping).unwrap();
    let stopped = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-3", 60_000)
        .unwrap();
    assert_eq!(stopped.epoch(), 3);
    assert_eq!(
        count(&f, 3),
        0,
        "planning and housekeeping began no kernel run"
    );
    // An execution that stops before any Attempt (a refusal, an interrupt) still began one.
    assert!(
        f.store
            .begin_task_execution(&f.cas, &stopped)
            .unwrap()
            .is_some()
    );
    assert!(
        f.store
            .begin_task_execution(&f.cas, &stopped)
            .unwrap()
            .is_none(),
        "a second runtime of the same lease records nothing more"
    );
    f.store.release_task_lease(&f.cas, &stopped).unwrap();
    assert_eq!(count(&f, 3), 0, "a lease is not before itself");
    assert_eq!(count(&f, 4), 1, "the stopped execution counts");
    let run = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-4", 60_000)
        .unwrap();
    f.store.begin_task_execution(&f.cas, &run).unwrap();
    f.store.admit_task_plan(&f.cas, &run, &f.authority).unwrap();
    f.record_execution_inputs(&run);
    f.store
        .reserve_task_attempt(&f.cas, &run, "root.nodes.write", &f.authority)
        .unwrap();
    assert_eq!(count(&f, 4), 1);
    assert_eq!(count(&f, 5), 2, "each execution its own ordinal");
    // The marker is its own event of the Task log, beside the transitions.
    let markers: Vec<RunEvent> = f
        .store
        .replay(&task_run_id("task-1").unwrap())
        .unwrap()
        .into_iter()
        .filter(crate::store::task::is_execution_started)
        .collect();
    assert_eq!(markers.len(), 2);
    for marker in &markers {
        assert_eq!(marker.event_type, EventType::TaskExecutionStartedV1);
        assert!(marker.artifact_refs.is_empty(), "references nothing");
        crate::store::task::read_execution_started(marker).unwrap();
    }
    // The marker is the lease's own: a fenced writer cannot record one.
    let now = crate::store::task::now().unwrap();
    let state = f.store.task_projection(&f.cas, "task-1").unwrap().unwrap();
    let fenced = TaskExecutionStartedV1::new("writer-3", 3, now);
    assert!(apply_marker(&state, &fenced).is_err());
    let current = TaskExecutionStartedV1::new("writer-4", 4, now);
    let error = apply_marker(&state, &current).unwrap_err();
    assert!(error.to_string().contains("once"), "{error}");
    // A finished Task refuses it, even from its current lease.
    let mut finished = state.clone();
    finished.execution_epochs.clear();
    assert!(apply_marker(&finished, &current).is_ok());
    finished.phase = TaskPhaseV1::Finished {
        result_id: "sha256:finished".into(),
    };
    let error = apply_marker(&finished, &current).unwrap_err();
    assert!(error.to_string().contains("finished"), "{error}");
}

/// Apply the execution marker `marker` to a copy of `state` as the next event of its log.
fn apply_marker(
    state: &TaskProjection,
    marker: &TaskExecutionStartedV1,
) -> Result<TaskProjection, StoreError> {
    let (event_type, payload) = crate::store::task::journal::encode_execution_started(marker)?;
    let mut next = state.clone();
    next.apply_execution_started(
        &RunEvent {
            event_id: String::new(),
            run_id: task_run_id(&state.task_id)?,
            sequence: state.next_sequence,
            event_type,
            occurred_at: String::new(),
            node_id: None,
            attempt_id: None,
            causation_id: None,
            correlation_id: None,
            artifact_refs: Vec::new(),
            payload,
        },
        marker,
    )?;
    Ok(next)
}

/// L4 of the 2026-10-20 audit: a Task stopped before it finished — cancelled, or abandoned by a
/// writer that died — takes a gate cleanup record from the writer that cleans up after it, in
/// whatever phase it stopped; the phase stays as it was.
#[test]
fn a_gate_cleanup_is_recorded_for_a_task_that_stopped_before_it_finished() {
    let mut f = Fixture::new(false);
    let lease = f.open();
    f.propose(&lease);
    f.store.release_task_lease(&f.cas, &lease).unwrap();
    let phase = f.state().phase;
    assert!(!matches!(phase, TaskPhaseV1::Finished { .. }));
    let cleaner = f
        .store
        .take_task_lease(&f.cas, "task-1", "af-gate-cleanup", 30_000)
        .unwrap();
    let cleanup = af_contracts::task::remote_check::TaskGateCleanupV1 {
        schema: af_contracts::task::remote_check::TASK_GATE_CLEANUP_V1.into(),
        github: "owner/repo".into(),
        pull_requests: vec![12],
        branches: af_contracts::task::remote_check::TaskGateCleanupV1::branches_of("task-1"),
        outcome: af_contracts::task::remote_check::GateCleanupOutcomeV1::Done,
        reason: None,
    };
    f.store
        .record_task_gate_cleanup(&f.cas, &cleaner, cleanup.clone())
        .unwrap();
    let state = f.state();
    assert_eq!(state.gate_cleanups, [cleanup]);
    assert_eq!(state.phase, phase);
}

/// ADR-0208: a Provider event is its own event of the Task log, and only for an Attempt that has
/// started and not settled, on the node it names: an event for a reserved but unstarted Attempt,
/// for another node or for no Attempt at all is refused, and nothing is appended.
#[test]
fn a_provider_event_is_refused_for_an_attempt_that_is_not_running() {
    use af_contracts::task::provider_event::{ProviderEventV2, TransientClassV1};
    let mut f = Fixture::new(false).with_execution_graph();
    let lease = f.open();
    f.propose(&lease);
    f.store.release_task_lease(&f.cas, &lease).unwrap();
    let run = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-2", 60_000)
        .unwrap();
    f.store.admit_task_plan(&f.cas, &run, &f.authority).unwrap();
    f.record_execution_inputs(&run);
    let reserved = f
        .store
        .reserve_task_attempt(&f.cas, &run, "root.nodes.write", &f.authority)
        .unwrap();
    let before = f
        .store
        .replay(&task_run_id("task-1").unwrap())
        .unwrap()
        .len();
    let wait = ProviderEventV2::RetryWait {
        class: TransientClassV1::Capacity,
        retry: 1,
        max_retries: 3,
        wait_ms: 60_000,
        retry_after: false,
    };
    for (attempt, node) in [
        (reserved.id(), "root.nodes.write"),
        (reserved.id(), "root.nodes.other"),
        ("01jd8m4qz9k7v3n2p6r8t0w299", "root.nodes.write"),
    ] {
        let error = f
            .store
            .record_task_provider_event(&f.cas, &run, attempt, node, wait.clone())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("A Provider event names a started, unsettled Attempt of its node"),
            "{error}"
        );
    }
    assert_eq!(
        f.store
            .replay(&task_run_id("task-1").unwrap())
            .unwrap()
            .len(),
        before,
        "nothing was appended"
    );
    assert!(f.state().provider_events.is_empty());
}

#[test]
fn cluster_handoff_lease_tolerates_bounded_clock_skew_and_refuses_excessive_or_active_takeover() {
    let mut f = Fixture::new(false);
    let lease = test_clock::with_time(100_000, |_| {
        let lease = f.open();
        f.propose(&lease);
        f.store.release_task_lease(&f.cas, &lease).unwrap();
        lease
    });
    assert_eq!(lease.epoch, 1);
    assert_eq!(f.state().last_time, 100_000);
    assert_eq!(f.state().lease_until, 100_000);

    // Excessive lag beyond MAX_CLUSTER_CLOCK_SKEW_MS (30s) is refused fail-closed.
    test_clock::with_time(69_999, |_| {
        let error = f
            .store
            .take_cluster_task_lease(&f.cas, "task-1", "worker-lag", 6_000)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cluster host clock lags the Task journal by 30001 ms (limit 30000 ms)"),
            "{error}"
        );
    });

    // Bounded minor lag (5s <= 30s) succeeds monotonically and lease renewal stays ahead of last_time.
    let handoff = test_clock::with_time(95_000, |_| {
        let handoff = f
            .store
            .take_cluster_task_lease(&f.cas, "task-1", "worker-skew", 6_000)
            .unwrap();
        assert_eq!(f.state().last_time, 100_000);
        assert_eq!(f.state().lease_until, 106_000);
        f.store.renew_task_lease(&f.cas, &handoff, 6_000).unwrap();
        assert_eq!(f.state().last_time, 100_000);
        assert!(f.state().lease_until > 106_000);
        handoff
    });
    assert_eq!(handoff.epoch, 2);

    // Active (unreleased) lease takeover is STILL refused even within MAX_CLUSTER_CLOCK_SKEW_MS.
    test_clock::with_time(99_000, |_| {
        let error = f
            .store
            .take_cluster_task_lease(&f.cas, "task-1", "worker-racer", 6_000)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Task is finished or its policy clock moved backwards")
                || error
                    .to_string()
                    .contains("Task lease takeover is premature or has a stale epoch"),
            "{error}"
        );
    });

    // Clean release at the monotonic clock lets the next host acquire cleanly.
    test_clock::with_time(95_500, |_| {
        f.store.release_task_lease(&f.cas, &handoff).unwrap();
    });
    assert_eq!(f.state().lease_until, 100_000);

    // Finished Tasks retain strict host-clock rules even after a clean lease release: a lagging
    // cluster host (5s behind) must be refused instead of receiving the monotonic handoff floor.
    test_clock::with_time(100_000, |_| {
        let finisher = f
            .store
            .take_task_lease(&f.cas, "task-1", "finisher", 6_000)
            .unwrap();
        let result = task::TaskResultV1 {
            task_revision_id: f.revision_id.clone(),
            execution: task::TaskExecutionV1::Completed,
            acceptance: task::TaskAcceptanceV1::Inconclusive,
            domain_conclusion: "finished".into(),
            outputs: BTreeMap::new(),
            evidence: BTreeSet::new(),
            missing_obligations: BTreeSet::from(["checked".into()]),
        };
        let result_id = f
            .cas
            .put_artifact(
                task::TASK_RESULT_V1,
                producer(),
                vec![f.revision_id.clone()],
                None,
                serde_json::to_value(result).unwrap(),
            )
            .unwrap()
            .0;
        f.store
            .task_change(
                &f.cas,
                &finisher,
                TaskChangeV1::Finished { result_id },
                100_000,
            )
            .unwrap();
        f.store.release_task_lease(&f.cas, &finisher).unwrap();
    });
    assert!(matches!(f.state().phase, TaskPhaseV1::Finished { .. }));
    assert_eq!(f.state().lease_until, 100_000);
    test_clock::with_time(95_000, |_| {
        let error = f
            .store
            .take_cluster_task_lease(&f.cas, "task-1", "worker-after-finish", 6_000)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Task is finished or its policy clock moved backwards"),
            "{error}"
        );
    });
}

#[test]
fn cluster_handoff_preserves_attempt_wall_on_lagging_host() {
    let mut f = Fixture::new(false).with_execution_graph();
    // Coordinator opens, proposes, admits, and cleanly releases at t = 100_000.
    test_clock::with_time(100_000, |_| {
        let lease = f.open();
        f.propose(&lease);
        f.store
            .admit_task_plan(&f.cas, &lease, &f.authority)
            .unwrap();
        f.record_execution_inputs(&lease);
        f.store.release_task_lease(&f.cas, &lease).unwrap();
    });
    let wall_ms = f.state().execution.as_ref().unwrap().graph.allowances["root.nodes.write"]
        .wall_ms_per_attempt;
    assert!(wall_ms > 0);
    assert_eq!(f.state().last_time, 100_000);

    // A lagging cluster host (5 s behind, local_now = 95_000) takes the cleanly released lease
    // and reserves an Attempt. The journal reservation uses the monotonic floored time (100_000),
    // while `host_deadline_unix_ms` subtracts the 5 s lag floor so physical execution never
    // exceeds `wall_ms`.
    let handoff = test_clock::with_time(95_000, |_| {
        f.store
            .take_cluster_task_lease(&f.cas, "task-1", "worker-lagging", 60_000)
            .unwrap()
    });
    let context_id = f
        .cas
        .put_json(&serde_json::json!({ "context": "lagging-host-wall-check" }))
        .unwrap();

    // 1. If context preparation runs past `host_deadline_unix_ms`, `bind_task_attempt_context`
    // refuses before binding (even though the floored journal deadline is still 5 s away).
    let expired_bind = test_clock::with_time(95_000, |_| {
        let reserved = f
            .store
            .reserve_task_attempt(&f.cas, &handoff, "root.nodes.write", &f.authority)
            .unwrap();
        assert_eq!(reserved.reservation().deadline_unix_ms, 100_000 + wall_ms);
        assert_eq!(reserved.host_deadline_unix_ms(), 95_000 + wall_ms);
        reserved
    });
    test_clock::with_time(95_000 + wall_ms, |_| {
        let error = f
            .store
            .bind_task_attempt_context(&f.cas, &handoff, &expired_bind, &context_id, &f.authority)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Task Attempt deadline expired before context binding"),
            "{error}"
        );
        f.store
            .release_reserved_task_attempt(&f.cas, &handoff, &expired_bind, "expired before bind")
            .unwrap();
    });
    assert_eq!(
        f.state()
            .execution
            .as_ref()
            .unwrap()
            .budget
            .begun_attempts(),
        0
    );

    // 2. If host wall expires between context binding and `start_task_attempt`, starting is
    // refused WITHOUT consuming an Attempt (even though floored journal time is still 100_000).
    let expired_start = test_clock::with_time(95_000, |_| {
        let reserved = f
            .store
            .reserve_task_attempt(&f.cas, &handoff, "root.nodes.write", &f.authority)
            .unwrap();
        let prepared = f
            .store
            .bind_task_attempt_context(&f.cas, &handoff, &reserved, &context_id, &f.authority)
            .unwrap();
        assert_eq!(prepared.host_deadline_unix_ms(), 95_000 + wall_ms);
        prepared
    });
    test_clock::with_time(95_000 + wall_ms, |_| {
        let error = f
            .store
            .start_task_attempt(&f.cas, &handoff, &expired_start, &f.authority)
            .unwrap_err();
        assert!(
            error.to_string().contains("its Attempt deadline passed"),
            "{error}"
        );
        f.store
            .release_task_attempt(&f.cas, &handoff, &expired_start, "expired before start")
            .unwrap();
    });
    assert_eq!(
        f.state()
            .execution
            .as_ref()
            .unwrap()
            .budget
            .begun_attempts(),
        0,
        "refused expired start must not consume an Attempt"
    );

    // 3. Starting within `host_deadline_unix_ms` succeeds, and `check_task_attempt_current`
    // enforces the exact physical host deadline boundary.
    let prepared = test_clock::with_time(95_000, |_| {
        let reserved = f
            .store
            .reserve_task_attempt(&f.cas, &handoff, "root.nodes.write", &f.authority)
            .unwrap();
        assert_eq!(reserved.reservation().deadline_unix_ms, 100_000 + wall_ms);
        assert_eq!(reserved.host_deadline_unix_ms(), 95_000 + wall_ms);
        let prepared = f
            .store
            .bind_task_attempt_context(&f.cas, &handoff, &reserved, &context_id, &f.authority)
            .unwrap();
        assert_eq!(prepared.host_deadline_unix_ms(), 95_000 + wall_ms);
        f.store
            .start_task_attempt(&f.cas, &handoff, &prepared, &f.authority)
            .unwrap();
        prepared
    });
    assert_eq!(
        f.state()
            .execution
            .as_ref()
            .unwrap()
            .budget
            .begun_attempts(),
        1
    );

    // At 1 ms before the host's physical Attempt wall, the Attempt is still current.
    test_clock::with_time(95_000 + wall_ms - 1, |_| {
        f.store
            .check_task_attempt_current(&f.cas, &handoff, &prepared, &f.authority)
            .unwrap();
    });

    // At the host's physical Attempt wall (still 5 s ahead of the floored journal deadline!),
    // `check_task_attempt_current` must refuse further effects.
    test_clock::with_time(95_000 + wall_ms, |_| {
        let error = f
            .store
            .check_task_attempt_current(&f.cas, &handoff, &prepared, &f.authority)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Task Attempt is not current started work"),
            "{error}"
        );
    });
}

#[test]
fn start_attempt_waiting_past_host_deadline_for_write_lock_commits_nothing() {
    use std::time::{Duration, Instant};
    let mut f = Fixture::new(false).with_execution_graph();
    let lease = f.open();
    f.propose(&lease);
    f.store
        .admit_task_plan(&f.cas, &lease, &f.authority)
        .unwrap();
    f.record_execution_inputs(&lease);
    let reserved = f
        .store
        .reserve_task_attempt(&f.cas, &lease, "root.nodes.write", &f.authority)
        .unwrap();
    let context_id = f
        .cas
        .put_json(&serde_json::json!({ "context": "write-lock-expiry-check" }))
        .unwrap();
    let prepared = f
        .store
        .bind_task_attempt_context(&f.cas, &lease, &reserved, &context_id, &f.authority)
        .unwrap();
    let remaining = prepared
        .host_deadline_unix_ms()
        .saturating_sub(now().unwrap());
    let release = release_after(
        write_lock(&f.path),
        Instant::now() + Duration::from_millis(remaining + 200),
    );
    let started = f
        .store
        .start_task_attempt(&f.cas, &lease, &prepared, &f.authority);
    release.join().unwrap();
    assert!(
        started.is_err(),
        "start waiting past host_deadline_unix_ms on SQLite write lock must fail closed"
    );
    assert_eq!(
        f.state()
            .execution
            .as_ref()
            .unwrap()
            .budget
            .begun_attempts(),
        0,
        "expired start must not commit Started or consume an Attempt"
    );
}

#[test]
fn shared_store_lock_contention_allows_dedicated_connection_lease_renewal() {
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    let mut f = Fixture::new(false).with_execution_graph();
    let lease = f.open();
    f.propose(&lease);
    f.store
        .admit_task_plan(&f.cas, &lease, &f.authority)
        .unwrap();
    let original_until = f.store.task_lease_state(&lease).unwrap();
    let mut dedicated = f.store.reopen(Duration::from_secs(5)).unwrap();
    let path = f.path.clone();
    let shared = crate::SharedEventStore::new(&mut f.store);
    let both_locked = Arc::new(Barrier::new(2));

    let renewed_until = std::thread::scope(|scope| {
        let holder_barrier = Arc::clone(&both_locked);
        let shared_holder = shared.clone();
        let holder = scope.spawn(move || {
            // Stall the shared Store handle AND hold a real SQLite write lock simultaneously.
            let _guard = shared_holder.lock().unwrap();
            let sqlite_lock = write_lock(&path);
            holder_barrier.wait();
            std::thread::sleep(Duration::from_millis(250));
            let released_at = Instant::now();
            sqlite_lock.execute_batch("ROLLBACK").unwrap();
            // Keep the shared Rust mutex held while the dedicated connection commits renewal.
            std::thread::sleep(Duration::from_millis(250));
            released_at
        });

        both_locked.wait();
        // WAL observation on the dedicated connection succeeds immediately without blocking on
        // either the shared mutex or the SQLite write lock.
        let observed = dedicated.task_lease_state(&lease).unwrap();
        assert_eq!(observed, original_until);
        dedicated
            .renew_task_lease(&f.cas, &lease, 2_000_000)
            .unwrap();
        let renewed_at = Instant::now();
        let renewed = dedicated.task_lease_state(&lease).unwrap();
        let released_at = holder.join().unwrap();
        assert!(
            renewed_at >= released_at,
            "dedicated renewal waited out the SQLite write lock"
        );
        renewed
    });

    assert!(
        renewed_until > original_until,
        "dedicated connection renewed lease while shared connection stayed stalled"
    );
    // Once unblocked, the shared handle observes the dedicated renewal and continues mutating
    // without false fencing.
    let mut store = shared.lock().unwrap();
    assert_eq!(store.task_lease_state(&lease).unwrap(), renewed_until);
    store.renew_task_lease(&f.cas, &lease, 2_500_000).unwrap();
    assert!(store.task_lease_state(&lease).unwrap() >= renewed_until);
}

#[test]
fn forced_lease_expiry_mid_attempt_fences_shared_writer_and_recovers_on_successor() {
    use crate::store::task::execution::TaskAbandonCause;
    use af_contracts::task::execution::{TaskAttemptResultV1, TaskExecutionRecordV1};
    use std::time::{Duration, Instant};

    let mut f = Fixture::new(false).with_execution_graph();
    // Open with a generous 60 s lease so setup never races wall-clock scheduling under load.
    let lease = f.open();
    f.propose(&lease);
    f.store
        .admit_task_plan(&f.cas, &lease, &f.authority)
        .unwrap();
    f.record_execution_inputs(&lease);
    let context_id = f
        .cas
        .put_json(&serde_json::json!({ "context": "mid-attempt-expiry" }))
        .unwrap();
    let prepared = f
        .store
        .reserve_and_bind_task_attempt(
            &f.cas,
            &lease,
            "root.nodes.write",
            &context_id,
            &f.authority,
        )
        .unwrap();
    f.store
        .start_task_attempt(&f.cas, &lease, &prepared, &f.authority)
        .unwrap();
    let run = task_run_id("task-1").unwrap();

    // Deterministically arm a tight expiry AFTER the attempt has started, then reopen fresh
    // Store handles so neither connection relies on a stale cached projection.
    let expiry = now().unwrap() + 150;
    {
        let conn = rusqlite::Connection::open(&f.path).unwrap();
        conn.execute(
            "UPDATE events SET payload=json_set(payload,'$.change.lease_until_unix_ms',?2) \
             WHERE run_id=?1 AND sequence=0",
            rusqlite::params![&run, i64::try_from(expiry).unwrap()],
        )
        .unwrap();
    }
    f.store = EventStore::open(&f.path).unwrap();

    // Force `lease_expired` mid-attempt by holding a SQLite write lock past the armed expiry
    // while the dedicated connection tries to renew.
    let mut dedicated = f.store.reopen(Duration::from_secs(5)).unwrap();
    let remaining = expiry.saturating_sub(now().unwrap());
    let release = release_after(
        write_lock(&f.path),
        Instant::now() + Duration::from_millis(remaining + 200),
    );
    assert!(
        dedicated.renew_task_lease(&f.cas, &lease, 30_000).is_err(),
        "dedicated renewal after forced expiry must fail closed"
    );
    release.join().unwrap();

    // The expired writer cannot renew or settle on the shared handle, and the pending attempt
    // is never silently dropped.
    let prefix = f.store.len(&run).unwrap();
    let shared = crate::SharedEventStore::new(&mut f.store);
    {
        let mut store = shared.lock().unwrap();
        assert!(store.task_lease_state(&lease).is_err());
        assert!(store.renew_task_lease(&f.cas, &lease, 30_000).is_err());
        let output_id = f
            .cas
            .put_json(&serde_json::json!({ "output": "late-untrusted" }))
            .unwrap();
        let late_settlement = TaskExecutionRecordV1::Settled {
            attempt_id: prepared.id().to_string(),
            charged_tokens: 0,
            usage_id: None,
            raw_artifact_ids: vec![],
            unknown_usage: None,
            result: TaskAttemptResultV1::Succeeded { output_id },
        };
        assert!(
            store
                .settle_task_attempt_with_feedback(
                    &f.cas,
                    &lease,
                    late_settlement,
                    &f.authority,
                    || Ok(None),
                )
                .is_err(),
            "expired writer must be fenced from settling its in-flight attempt"
        );
        assert_eq!(store.len(&run).unwrap(), prefix);
        let state = store.task_projection(&f.cas, "task-1").unwrap().unwrap();
        assert_eq!(
            state.execution.unwrap().pending_attempts(),
            vec![prepared.id().to_string()],
            "interrupted attempt must remain pending for successor recovery"
        );
    }

    // Successor acquires the expired lease and settles the interrupted attempt as WriterLost.
    let successor = f
        .store
        .take_task_lease(&f.cas, "task-1", "writer-2", 60_000)
        .unwrap();
    f.store.recover_task_attempts(&f.cas, &successor).unwrap();
    let execution = f.state().execution.unwrap();
    assert!(execution.pending_attempts().is_empty());
    let row = execution
        .attempt_accounting()
        .into_iter()
        .find(|row| row.attempt_id == prepared.id())
        .unwrap();
    assert_eq!(row.abandoned, Some(TaskAbandonCause::WriterLost));
    let Some(TaskAttemptResultV1::Abandoned { diagnostic_id }) = &row.result else {
        panic!("expected abandoned diagnostic, got {row:#?}");
    };
    let diagnostic = f.cas.get_json(diagnostic_id).unwrap();
    assert_eq!(diagnostic["cause"], "writer_lost");
    assert_eq!(diagnostic["lease_expiry_unix_ms"].as_u64(), Some(expiry));
}
