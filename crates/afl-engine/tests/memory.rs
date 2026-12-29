use std::{fs, path::Path};

use afl_engine::{
    reducer::{
        Error, Outcome, Program, checkpoint_cancellation,
        execution::{AgentMemoryBinding, capture_memory_snapshots},
    },
    storage::{
        BarrierEventAppend, BarrierKvPut, BarrierOutbox, CasPutRequest, Error as StorageError,
        EventLogAppend, FrameKey, MemoryScopeKey, RunHeader, Store,
    },
};
use afl_ir::package::{self, LockMode};
use serde_json::json;

fn compile(dir: &Path, source: &str) -> Program {
    let path = dir.join("workflow.afl");
    fs::write(&path, source).unwrap();
    let generated = package::load(&path, LockMode::Generate).unwrap();
    fs::write(dir.join("afl.lock"), generated.lock_bytes()).unwrap();
    let loaded = package::load(&path, LockMode::Pinned(generated.closure_digest())).unwrap();
    Program::compile(&loaded, "workflow.afl").unwrap()
}

fn open_store_with_runs(runs: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    for run_id in runs {
        store
            .record_run(
                run_id,
                &RunHeader {
                    pin_digest:
                        "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                            .into(),
                    bytes: b"header".to_vec(),
                },
            )
            .unwrap();
    }
    (dir, path, store)
}

fn append_invalid_event(store: &mut Store, run_id: &str, scope: &MemoryScopeKey) {
    store
        .memory_event_log_append(&EventLogAppend {
            run_id,
            scope,
            memory_name: "log",
            idempotency_key: "seed",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:seed").unwrap(),
            local_seq: 0,
            payload: b"invalid JSON",
        })
        .unwrap();
}

#[test]
fn stored_memory_that_is_not_json_fails_the_run_and_later_teardown_runs() {
    let source = r#"afl 1
workflow invalid_stored_memory {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  cleanup(on: always) {
    step witness = call kv.put(key: "witness", value: "done", timeout: 1m)
  }
  cleanup(on: always) {
    step read = call kv.get(key: "broken", timeout: 1m)
    step recent = call log.recent(limit: 1, timeout: 1m)
  }
  outputs { done: true }
}
"#;
    let (dir, _, mut store) = open_store_with_runs(&[]);
    let program = compile(dir.path(), source);
    let empty = json!({});
    let check = |store: &Store, scope: &MemoryScopeKey, error: Error, expected: &str| {
        assert!(matches!(error, Error::Invalid(message) if message == expected));
        assert!(!error.stops_teardown());
        let witness = store
            .memory_kv_get(scope, "kv", br#""witness""#)
            .unwrap()
            .unwrap();
        assert_eq!(witness.value, br#""done""#);
    };

    let scope = MemoryScopeKey::for_run("bad-kv").unwrap();
    store
        .memory_kv_put(&scope, "kv", br#""broken""#, b"invalid JSON")
        .unwrap();
    let error = program
        .start(&mut store, "bad-kv", &empty, &empty)
        .unwrap_err();
    check(&store, &scope, error, "stored memory kv value");

    // Register the second run so its event can be seeded before workflow execution.
    let header = store.run("bad-kv").unwrap().unwrap();
    store.record_run("bad-log", &header).unwrap();
    let scope = MemoryScopeKey::for_run("bad-log").unwrap();
    append_invalid_event(&mut store, "bad-log", &scope);
    let error = program.resume(&mut store, "bad-log").unwrap_err();
    check(&store, &scope, error, "stored memory event_log payload");
}

#[test]
fn unusable_memory_snapshots_do_not_stop_teardown() {
    let (_dir, _, mut store) = open_store_with_runs(&["snapshots"]);
    let scope = MemoryScopeKey::for_run("snapshots").unwrap();
    let binding = |name: &str, kind: &str| AgentMemoryBinding {
        name: name.into(),
        scope_key: scope.as_str().into(),
        kind: kind.into(),
        min_trust: "Untrusted".into(),
        read_only: true,
    };
    store
        .memory_kv_put(&scope, "kv", br#""key""#, &[b'x'; 512])
        .unwrap();
    store
        .memory_kv_put(&scope, "bad_key", b"invalid JSON", br#""value""#)
        .unwrap();
    append_invalid_event(&mut store, "snapshots", &scope);

    for (binding, expected) in [
        (binding("kv", "key_value"), "stored memory kv value"),
        (binding("bad_key", "key_value"), "stored memory kv key"),
        (
            binding("log", "event_log"),
            "stored memory event_log payload",
        ),
    ] {
        let error = capture_memory_snapshots(&store, &[binding], 4096).unwrap_err();
        assert!(matches!(error, Error::Invalid(message) if message == expected));
        assert!(!error.stops_teardown());
    }

    let error = capture_memory_snapshots(&store, &[binding("kv", "key_value")], 256).unwrap_err();
    assert!(matches!(error, Error::Store(StorageError::BudgetExceeded)));
    assert!(!error.stops_teardown());
}

#[test]
fn malformed_checkpoint_still_stops_teardown() {
    let error = checkpoint_cancellation(b"invalid JSON").unwrap_err();
    assert!(matches!(error, Error::Json(_)));
    assert!(error.stops_teardown());
}

#[test]
fn invalid_memory_call_does_not_stop_remaining_cleanup() {
    let source = r#"afl 1
workflow invalid_memory_cleanup {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  cleanup(on: always) {
    step witness = call kv.put(key: "cleanup", value: "done", timeout: 1m)
  }
  cleanup(on: always) {
    step invalid = call kv.cas_put(
      idempotency_key: ""
      key: "body"
      expected_version: 0
      value: "ignored"
      timeout: 1m
    )
  }
  outputs { done: true }
}
"#;
    let (dir, _, mut store) = open_store_with_runs(&[]);
    let program = compile(dir.path(), source);
    let empty = json!({});
    let run_id = "run";
    let result = program.start(&mut store, run_id, &empty, &empty);
    assert!(matches!(
        result,
        Err(Error::Store(StorageError::Invalid(
            "memory cas_put idempotency key"
        )))
    ));
    let scope = MemoryScopeKey::for_run(run_id).unwrap();
    let witness = store
        .memory_kv_get(&scope, "kv", br#""cleanup""#)
        .unwrap()
        .unwrap();
    assert_eq!(witness.value, br#""done""#);
}

#[test]
fn failed_memory_call_is_replayed_after_interrupted_teardown() {
    let source = r#"afl 1
workflow failed_memory_call {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  cleanup(on: always) {
    step read = call kv.get(key: "cleanup", timeout: 1m)
    step finish = call kv.put(key: "cleanup", value: "done", timeout: 1m)
  }
  step first = call kv.cas_put(
    idempotency_key: "shared"
    key: "body"
    expected_version: 0
    value: "first"
    timeout: 1m
  )
  step conflict = call kv.cas_put(
    idempotency_key: "shared"
    key: "body"
    expected_version: 0
    value: "different"
    timeout: 1m
  )
  outputs { committed: first.committed }
}
"#;
    let (dir, path, mut store) = open_store_with_runs(&[]);
    let program = compile(dir.path(), source);
    let empty = json!({});
    let run_id = "run";
    let scope = MemoryScopeKey::for_run(run_id).unwrap();
    let cleanup_key = br#""cleanup""#;

    store
        .memory_kv_put(&scope, "kv", cleanup_key, br#""ready""#)
        .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TRIGGER refuse_cleanup_insert BEFORE INSERT ON memory_store
        WHEN NEW.entry_key = CAST('"cleanup"' AS BLOB)
        BEGIN SELECT RAISE(ABORT, 'refused'); END;
        CREATE TRIGGER refuse_cleanup_update BEFORE UPDATE ON memory_store
        WHEN NEW.entry_key = CAST('"cleanup"' AS BLOB)
        BEGIN SELECT RAISE(ABORT, 'refused'); END;
        "#,
    )
    .unwrap();
    let error = program
        .start(&mut store, run_id, &empty, &empty)
        .unwrap_err();
    assert!(matches!(error, Error::Store(_)));
    assert!(error.stops_teardown());
    conn.execute_batch("DROP TRIGGER refuse_cleanup_insert; DROP TRIGGER refuse_cleanup_update;")
        .unwrap();

    let message = StorageError::Conflict("memory cas_put idempotency key").to_string();
    assert!(matches!(
        program.resume(&mut store, run_id),
        Err(Error::TeardownFailure { frame, message: saved })
            if frame.as_str() == "fk1:conflict" && saved == message
    ));
    let witness = store
        .memory_kv_get(&scope, "kv", cleanup_key)
        .unwrap()
        .unwrap();
    assert_eq!(witness.value, br#""done""#);
}

#[test]
fn kv_linearizable_put_get_and_cas_put_versioning() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-1"]);
    let scope = MemoryScopeKey::for_run("run-1").unwrap();

    assert_eq!(store.memory_kv_get(&scope, "cache", b"k1").unwrap(), None);

    let v1 = store.memory_kv_put(&scope, "cache", b"k1", b"one").unwrap();
    assert_eq!(v1, 1);
    let entry = store
        .memory_kv_get(&scope, "cache", b"k1")
        .unwrap()
        .unwrap();
    assert_eq!(entry.version, 1);
    assert_eq!(entry.value, b"one");

    let v2 = store.memory_kv_put(&scope, "cache", b"k1", b"two").unwrap();
    assert_eq!(v2, 2);

    // CAS with matching expected_version succeeds and increments version.
    let ok = store
        .memory_kv_cas_put(&CasPutRequest {
            run_id: "run-1",
            scope: &scope,
            memory_name: "cache",
            idempotency_key: "fk1:step_cas_ok",
            key: b"k1",
            expected_version: 2,
            value: b"three",
        })
        .unwrap();
    assert!(ok.committed);
    assert_eq!(ok.version, 3);
    assert!(!ok.replayed);

    // CAS with stale expected_version and a new idempotency key fails cleanly without mutation.
    let stale = store
        .memory_kv_cas_put(&CasPutRequest {
            run_id: "run-1",
            scope: &scope,
            memory_name: "cache",
            idempotency_key: "fk1:step_cas_stale",
            key: b"k1",
            expected_version: 2,
            value: b"stale",
        })
        .unwrap();
    assert!(!stale.committed);
    assert_eq!(stale.version, 3);
    assert!(!stale.replayed);

    let entry = store
        .memory_kv_get(&scope, "cache", b"k1")
        .unwrap()
        .unwrap();
    assert_eq!(entry.version, 3);
    assert_eq!(entry.value, b"three");
}

#[test]
fn crash_after_cas_put_commit_replays_without_spurious_version_conflict() {
    let (_dir, path, mut store) = open_store_with_runs(&["run-1", "run-2"]);
    let scope = MemoryScopeKey::for_entity("org:acme", br#"["repo-a"]"#).unwrap();

    // 1. Run 1 commits cas_put from version 0 -> 1.
    let first = store
        .memory_kv_cas_put(&CasPutRequest {
            run_id: "run-1",
            scope: &scope,
            memory_name: "state",
            idempotency_key: "fk1:update_state",
            key: b"best",
            expected_version: 0,
            value: b"v1",
        })
        .unwrap();
    assert!(first.committed);
    assert_eq!(first.version, 1);
    assert!(!first.replayed);

    // 2. Simulate crash after commit: drop Store, reopen from disk, and even let
    //    another run advance the key to version 2 before run-1 replays!
    drop(store);
    let mut store = Store::open(&path).unwrap();
    let v2 = store
        .memory_kv_put(&scope, "state", b"best", b"v2")
        .unwrap();
    assert_eq!(v2, 2);

    // 3. Run 1 replays the exact same cas_put (expected_version: 0). Because E_idem
    //    is checked BEFORE evaluating the CAS precondition, replay returns the prior
    //    committed result (committed=true, version=1) without a spurious version conflict.
    let replayed = store
        .memory_kv_cas_put(&CasPutRequest {
            run_id: "run-1",
            scope: &scope,
            memory_name: "state",
            idempotency_key: "fk1:update_state",
            key: b"best",
            expected_version: 0,
            value: b"v1",
        })
        .unwrap();
    assert!(replayed.committed);
    assert_eq!(replayed.version, 1);
    assert!(replayed.replayed);

    // Current durable value remains v2 (replay did not overwrite).
    let current = store
        .memory_kv_get(&scope, "state", b"best")
        .unwrap()
        .unwrap();
    assert_eq!(current.version, 2);
    assert_eq!(current.value, b"v2");

    // 4. Reusing the same E_idem with a different payload must fail closed with Conflict.
    let conflict = store.memory_kv_cas_put(&CasPutRequest {
        run_id: "run-1",
        scope: &scope,
        memory_name: "state",
        idempotency_key: "fk1:update_state",
        key: b"best",
        expected_version: 0,
        value: b"mutated",
    });
    assert!(matches!(
        conflict,
        Err(StorageError::Conflict("memory cas_put idempotency key"))
    ));
}

#[test]
fn event_log_deterministic_ordering_and_cross_run_idem_partitioning() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-1", "run-2"]);
    let scope = MemoryScopeKey::for_entity("org:acme", br#"["bench","p99"]"#).unwrap();

    // Submit barrier entries intentionally out of order across
    // (join_barrier_epoch, canonical_frame_key, local_seq).
    let outbox = BarrierOutbox {
        kv_puts: vec![BarrierKvPut {
            run_id: "run-1".into(),
            idempotency_key: "put:fk1:par/arm_b#0".into(),
            scope: scope.clone(),
            memory_name: "kv".into(),
            canonical_frame_key: FrameKey::new("fk1:par/arm_b").unwrap(),
            local_seq: 0,
            key: b"k_b".to_vec(),
            value: b"vb".to_vec(),
        }],
        event_appends: vec![
            BarrierEventAppend {
                run_id: "run-1".into(),
                scope: scope.clone(),
                memory_name: "lab_metrics".into(),
                idempotency_key: "fk1:par/arm_b#1".into(),
                join_barrier_epoch: 1,
                canonical_frame_key: FrameKey::new("fk1:par/arm_b").unwrap(),
                local_seq: 1,
                payload: br#"{"tag":"e1-b-1"}"#.to_vec(),
            },
            BarrierEventAppend {
                run_id: "run-1".into(),
                scope: scope.clone(),
                memory_name: "lab_metrics".into(),
                idempotency_key: "fk1:par/arm_a#0".into(),
                join_barrier_epoch: 1,
                canonical_frame_key: FrameKey::new("fk1:par/arm_a").unwrap(),
                local_seq: 0,
                payload: br#"{"tag":"e1-a-0"}"#.to_vec(),
            },
            BarrierEventAppend {
                run_id: "run-1".into(),
                scope: scope.clone(),
                memory_name: "lab_metrics".into(),
                idempotency_key: "fk1:par/arm_b#0".into(),
                join_barrier_epoch: 1,
                canonical_frame_key: FrameKey::new("fk1:par/arm_b").unwrap(),
                local_seq: 0,
                payload: br#"{"tag":"e1-b-0"}"#.to_vec(),
            },
            BarrierEventAppend {
                run_id: "run-1".into(),
                scope: scope.clone(),
                memory_name: "lab_metrics".into(),
                idempotency_key: "fk1:par/early#0".into(),
                join_barrier_epoch: 0,
                canonical_frame_key: FrameKey::new("fk1:par/early").unwrap(),
                local_seq: 0,
                payload: br#"{"tag":"e0-early-0"}"#.to_vec(),
            },
        ],
    };

    let results = store.commit_memory_barrier(&outbox).unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(
        results.iter().map(|r| r.seq).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );

    let ordered = store
        .memory_event_log_ordered(&scope, "lab_metrics")
        .unwrap();
    let payloads: Vec<&str> = ordered
        .iter()
        .map(|e| std::str::from_utf8(&e.payload).unwrap())
        .collect();
    assert_eq!(
        payloads,
        vec![
            r#"{"tag":"e0-early-0"}"#,
            r#"{"tag":"e1-a-0"}"#,
            r#"{"tag":"e1-b-0"}"#,
            r#"{"tag":"e1-b-1"}"#,
        ]
    );

    // Recent(2) returns the last two entries in chronological order.
    let recent = store
        .memory_event_log_recent(&scope, "lab_metrics", 2)
        .unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].seq, 3);
    assert_eq!(recent[1].seq, 4);

    // Cross-run E_idem partitioning: run-2 using the exact same structural
    // idempotency_key ("fk1:par/arm_a#0") in the same entity scope must NOT collide.
    let run2 = store
        .memory_event_log_append(&EventLogAppend {
            run_id: "run-2",
            scope: &scope,
            memory_name: "lab_metrics",
            idempotency_key: "fk1:par/arm_a#0",
            join_barrier_epoch: 1,
            canonical_frame_key: &FrameKey::new("fk1:par/arm_a").unwrap(),
            local_seq: 0,
            payload: br#"{"tag":"run2-a-0"}"#,
        })
        .unwrap();
    assert_eq!(run2.seq, 5);
    assert!(!run2.replayed);
}

#[test]
fn tenant_scope_keys_are_sha256_isolated() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-1"]);

    let run_scope = MemoryScopeKey::for_run("run-1").unwrap();
    let tenant_a = MemoryScopeKey::for_entity("tenant-a", br#"["bc"]"#).unwrap();
    let tenant_ab = MemoryScopeKey::for_entity("tenant-ab", br#"["c"]"#).unwrap();
    let tenant_b = MemoryScopeKey::for_entity("tenant-b", br#"["bc"]"#).unwrap();

    for key in [&run_scope, &tenant_a, &tenant_ab, &tenant_b] {
        assert!(key.as_str().starts_with("sha256:"));
        assert_eq!(key.as_str().len(), 71);
    }
    assert_ne!(tenant_a, tenant_ab);
    assert_ne!(tenant_a, tenant_b);
    assert_ne!(run_scope, tenant_a);

    store
        .memory_kv_put(&tenant_a, "shared_name", b"k", b"alpha")
        .unwrap();
    store
        .memory_kv_put(&tenant_b, "shared_name", b"k", b"beta")
        .unwrap();

    assert_eq!(
        store
            .memory_kv_get(&tenant_a, "shared_name", b"k")
            .unwrap()
            .unwrap()
            .value,
        b"alpha"
    );
    assert_eq!(
        store
            .memory_kv_get(&tenant_b, "shared_name", b"k")
            .unwrap()
            .unwrap()
            .value,
        b"beta"
    );
    assert_eq!(
        store
            .memory_kv_get(&tenant_ab, "shared_name", b"k")
            .unwrap(),
        None
    );
}

#[test]
fn reducer_executes_memory_workflow_and_recovers_from_crash_after_cas_put() {
    let source = r#"afl 1
workflow memory_demo {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }

  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }

  step first = call kv.cas_put(
    idempotency_key: frame_key()
    key: "leader"
    expected_version: 0
    value: "node-1"
    timeout: 1m
  )

  step par = parallel(max_concurrency: 2, fail_fast: true) {
    a: call log.append_entry(idempotency_key: frame_key(), entry: "from-a", timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "from-b", timeout: 1m)
  }

  step hist = call log.recent(limit: 10, timeout: 1m)
  step cur = call kv.get(key: "leader", timeout: 1m)

  outputs {
    committed: first.committed
    version: first.version
    entries: hist.entries
    found: cur.found
  }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();

    let outcome = program
        .start(&mut store, "run-mem-1", &json!({}), &json!({}))
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Succeeded(json!({
            "committed": true,
            "version": 1,
            "entries": ["from-a", "from-b"],
            "found": true,
        }))
    );

    // Simulate crash right after `first` cas_put committed but BEFORE its checkpoint
    // was written by clearing checkpoints on a fresh handle and resuming the run.
    drop(store);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DELETE FROM checkpoints WHERE run_id = 'run-mem-1'", [])
            .unwrap();
    }
    let mut store = Store::open(&path).unwrap();
    let resumed = program.resume(&mut store, "run-mem-1").unwrap();
    assert_eq!(
        resumed,
        Outcome::Succeeded(json!({
            "committed": true,
            "version": 1,
            "entries": ["from-a", "from-b"],
            "found": true,
        }))
    );
}

#[test]
fn idempotent_barrier_replay_and_stable_epoch_across_resume() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-idem-1"]);
    let scope = MemoryScopeKey::for_run("run-idem-1").unwrap();
    let fk1 = FrameKey::new("fk1:par1").unwrap();
    let fk2 = FrameKey::new("fk1:par2").unwrap();

    let e1 = store.allocate_barrier_epoch("run-idem-1", &fk1).unwrap();
    let e2 = store.allocate_barrier_epoch("run-idem-1", &fk2).unwrap();
    assert_eq!(e1, 1);
    assert_eq!(e2, 2);
    // Replaying fk2 after skipping fk1 must return the exact same epoch 2.
    assert_eq!(store.allocate_barrier_epoch("run-idem-1", &fk2).unwrap(), 2);

    let outbox = BarrierOutbox {
        kv_puts: vec![BarrierKvPut {
            run_id: "run-idem-1".into(),
            idempotency_key: "put:fk1:par2/a:0".into(),
            scope: scope.clone(),
            memory_name: "kv".into(),
            canonical_frame_key: FrameKey::new("fk1:par2/a").unwrap(),
            local_seq: 0,
            key: b"k1".to_vec(),
            value: b"v1".to_vec(),
        }],
        event_appends: vec![],
    };
    store.commit_memory_barrier(&outbox).unwrap();
    assert_eq!(
        store
            .memory_kv_get(&scope, "kv", b"k1")
            .unwrap()
            .unwrap()
            .version,
        1
    );
    // Replaying the committed barrier must NOT increment the KV version a second time.
    store.commit_memory_barrier(&outbox).unwrap();
    assert_eq!(
        store
            .memory_kv_get(&scope, "kv", b"k1")
            .unwrap()
            .unwrap()
            .version,
        1
    );
}

#[test]
fn nested_parallel_discards_inner_writes_when_outer_arm_fails() {
    let source = r#"afl 1
workflow nested_fail {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory notes : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step outer = parallel(max_concurrency: 2, fail_fast: true) {
    left: parallel(max_concurrency: 2, fail_fast: true) {
      a: call notes.append_entry(idempotency_key: frame_key(), entry: "should-discard", timeout: 1m)
      b: call notes.append_entry(idempotency_key: frame_key(), entry: "should-discard-2", timeout: 1m)
    }
    right: branch true {
      when true => {
        require(false) else cancel("outer failure")
        emit "unreachable"
      }
      otherwise => { emit "ok" }
    }
  }
  outputs { status: "done" }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let outcome = program
        .start(&mut store, "run-nested-1", &json!({}), &json!({}))
        .unwrap();
    assert!(matches!(outcome, Outcome::Cancelled(_)));
    let scope = MemoryScopeKey::for_run("run-nested-1").unwrap();
    assert!(
        store
            .memory_event_log_ordered(&scope, "notes")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn teardown_in_a_required_arm_uses_immediate_memory_results() {
    let source = r#"afl 1
workflow arm_teardown {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: Untrusted
  }
  step joined = parallel(max_concurrency: 2, fail_fast: true) {
    worker: branch true {
      true => {
        cleanup(on: always) {
          step cleanup_put = call kv.put(key: frame_key(), value: "cleanup", timeout: 1m)
          let cleanup_version: Int = cleanup_put.version
        }
        obligation finish(on: always) {
          step obligation_put = call kv.put(key: frame_key(), value: "obligation", timeout: 1m)
          let obligation_version: Int = obligation_put.version
        }
        emit true
      }
      else => { emit false }
    }
  }
  outputs { done: joined.worker }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let find = |name: &str| {
        program
            .ir()
            .opcodes
            .iter()
            .find(|op| op.path.rsplit('/').next() == Some(name))
            .unwrap()
    };
    for name in ["cleanup_put", "obligation_put"] {
        assert_eq!(find(name).operands["deferred"], json!(false));
    }
    let check = |store: &Store| {
        for name in ["cleanup_version", "obligation_version"] {
            let frame = FrameKey::new(format!("fk1:{}", find(name).path)).unwrap();
            let bytes = store.checkpoint("run", &frame).unwrap().unwrap();
            let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record["control"]["value"], json!(1));
        }
    };
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let expected = Outcome::Succeeded(json!({"done": true}));
    let empty = json!({});
    assert_eq!(
        program.start(&mut store, "run", &empty, &empty).unwrap(),
        expected
    );
    check(&store);
    drop(store);
    let mut store = Store::open(&path).unwrap();
    assert_eq!(program.resume(&mut store, "run").unwrap(), expected);
    check(&store);
}

#[test]
fn for_each_concurrent_memory_barrier_and_missing_tenant_refusal() {
    let source = r#"afl 1
workflow foreach_mem {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  inputs {
    items: List<Text>
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step collected = for_each item in in.items with (max_items: 4, parallel: 2) {
    step w = call log.append_entry(idempotency_key: frame_key(), entry: item, timeout: 1m)
    yield item
  }
  step recent = call log.recent(limit: 10, timeout: 1m)
  outputs {
    entries: recent.entries
  }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let outcome = program
        .start(
            &mut store,
            "run-fe-1",
            &json!({"items": ["a", "b"]}),
            &json!({}),
        )
        .unwrap();
    assert_eq!(outcome, Outcome::Succeeded(json!({"entries": ["a", "b"]})));

    // Entity-scoped memory must fail closed when policy.org_ns is absent or empty,
    // both in validate_config (before execution) and at runtime, and succeed when declared & supplied.
    let entity_src = r#"afl 1
workflow entity_mem {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  policy {
    org_ns: Text
  }
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step w = call kv.put(key: "k", value: "v1", timeout: 1m)
  step g = call kv.get(key: "k", timeout: 1m)
  outputs { ok: g.found, version: w.version }
}
"#;
    let dir2 = tempfile::tempdir().unwrap();
    let program2 = compile(dir2.path(), entity_src);
    assert!(
        program2
            .validate_config(&json!({}), &json!({}), true)
            .is_err(),
        "validate_config must reject missing policy.org_ns for entity memory"
    );
    assert!(
        program2
            .validate_config(&json!({"org_ns": ""}), &json!({}), true)
            .is_err(),
        "validate_config must reject empty policy.org_ns for entity memory"
    );
    program2
        .validate_config(&json!({"org_ns": "acme"}), &json!({}), true)
        .expect("validate_config accepts non-empty policy.org_ns");

    let path2 = dir2.path().join("store2.sqlite");
    let mut store2 = Store::create(&path2).unwrap();
    let err = program2.start(&mut store2, "run-ent-1", &json!({}), &json!({"org_ns": ""}));
    assert!(err.is_err(), "empty policy.org_ns must fail closed");

    let ok = program2
        .start(
            &mut store2,
            "run-ent-2",
            &json!({}),
            &json!({"org_ns": "acme"}),
        )
        .expect("declared and supplied policy.org_ns succeeds");
    assert_eq!(ok, Outcome::Succeeded(json!({"ok": true, "version": 1})));
}

#[test]
fn crash_before_join_replay_and_nested_barrier_preserve_local_seq_and_entry_handle() {
    let source = r#"afl 1
subflow interleaved() -> Bool {
  limits {
    max_active_wall: 10m
    max_wall: 10m
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step e = call log.append_entry(idempotency_key: frame_key(), entry: "first", timeout: 1m)
  step p = call kv.put(key: frame_key(), value: "second", timeout: 1m)
  let _local_handle = e.handle
  emit true
}

workflow interleaved_replay {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2, fail_fast: true) {
    a: call interleaved()
    b: parallel(max_concurrency: 2, fail_fast: true) {
      x: call log.append_entry(idempotency_key: frame_key(), entry: "nested-append", timeout: 1m)
      y: call kv.put(key: frame_key(), value: "nested-put", timeout: 1m)
    }
  }
  outputs {
    ok: par.a
  }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let run_id = "run-interleaved-replay";

    // 1. Full run to capture pre-crash checkpoints and expected committed entries.
    let path1 = dir.path().join("store1.sqlite");
    let mut store1 = Store::create(&path1).unwrap();
    let Outcome::Succeeded(out1) = program
        .start(&mut store1, run_id, &json!({}), &json!({}))
        .unwrap()
    else {
        panic!("expected full run to succeed");
    };
    assert_eq!(out1, json!({"ok": true}));

    // Verify nested barrier promotion preserved canonical (epoch, frame_key, local_seq) on full run.
    let scope = MemoryScopeKey::for_run(run_id).unwrap();
    let entries1 = store1.memory_event_log_ordered(&scope, "log").unwrap();
    assert_eq!(entries1.len(), 2);
    let handles1: Vec<(u64, String, u64, Vec<u8>)> = entries1
        .iter()
        .map(|e| {
            (
                e.join_barrier_epoch,
                e.canonical_frame_key.as_str().to_string(),
                e.local_seq,
                e.payload.clone(),
            )
        })
        .collect();
    // Both entries ("first" from arm `a` and "nested-append" from nested arm `b.x`) committed.
    let payloads1: Vec<&str> = entries1
        .iter()
        .map(|e| std::str::from_utf8(&e.payload).unwrap())
        .collect();
    assert!(payloads1.contains(&r#""first""#));
    assert!(payloads1.contains(&r#""nested-append""#));

    // 2. Simulate crash after arm `a` (which interleaved append(local_seq=0) then put(local_seq=1))
    //    was checkpointed, before arm `b` or the join barrier committed.
    let path2 = dir.path().join("store2.sqlite");
    let mut store2 = Store::create(&path2).unwrap();
    let header = store1.run(run_id).unwrap().unwrap();
    store2.record_run(run_id, &header).unwrap();
    for fk in ["fk1:log", "fk1:kv", "fk1:par/a"] {
        let frame = FrameKey::new(fk).unwrap();
        let bytes = store1
            .checkpoint(run_id, &frame)
            .unwrap()
            .expect("pre-crash checkpoint exists");
        store2.record_checkpoint(run_id, &frame, &bytes).unwrap();
    }

    // Resume from the crash: arm `a` replays from checkpoint, arm `b` runs fresh, barrier commits.
    let Outcome::Succeeded(out2) = program.resume(&mut store2, run_id).unwrap() else {
        panic!("expected resumed run to succeed");
    };
    assert_eq!(out2, json!({"ok": true}));

    let entries2 = store2.memory_event_log_ordered(&scope, "log").unwrap();
    assert_eq!(entries2.len(), 2);
    let handles2: Vec<(u64, String, u64, Vec<u8>)> = entries2
        .iter()
        .map(|e| {
            (
                e.join_barrier_epoch,
                e.canonical_frame_key.as_str().to_string(),
                e.local_seq,
                e.payload.clone(),
            )
        })
        .collect();
    assert_eq!(
        handles2, handles1,
        "replayed run mutated committed (epoch, frame_key, local_seq) entries"
    );
}

#[test]
fn concurrent_let_frame_key_put_is_reproducible_by_post_barrier_get() {
    let source = r#"afl 1
subflow store_arm(val: Text) -> Identifier {
  limits {
    max_active_wall: 10m
    max_wall: 10m
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  let k = frame_key()
  step w = call kv.put(key: k, value: val, timeout: 1m)
  emit k
}

workflow concurrent_put_then_get {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2, fail_fast: true) {
    a: call store_arm(val: "alpha")
    b: call store_arm(val: "beta")
  }
  step ga = call kv.get(key: par.a, timeout: 1m)
  step gb = call kv.get(key: par.b, timeout: 1m)
  outputs {
    found_a: ga.found
    val_a: ga.value
    found_b: gb.found
    val_b: gb.value
  }
}
"#;
    let dir = tempfile::tempdir().unwrap();
    let program = compile(dir.path(), source);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    let outcome = program
        .start(&mut store, "run-repro-get", &json!({}), &json!({}))
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Succeeded(json!({
            "found_a": true,
            "val_a": {"some": "alpha"},
            "found_b": true,
            "val_b": {"some": "beta"},
        }))
    );
}

#[test]
fn memory_event_log_ordered_preserves_committed_seq_across_sequential_barriers_and_runs() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-1", "run-2"]);
    let scope = MemoryScopeKey::for_entity("org-1", br#""shared-log""#).unwrap();

    // 1. Sequential appends in reverse lexicographical frame-key order (`z` then `a`),
    //    both with join_barrier_epoch = 0.
    let s1 = store
        .memory_event_log_append(&EventLogAppend {
            run_id: "run-1",
            scope: &scope,
            memory_name: "events",
            idempotency_key: "fk1:z#0",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:z").unwrap(),
            local_seq: 0,
            payload: br#""seq-z""#.as_slice(),
        })
        .unwrap();
    let s2 = store
        .memory_event_log_append(&EventLogAppend {
            run_id: "run-1",
            scope: &scope,
            memory_name: "events",
            idempotency_key: "fk1:a#0",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:a").unwrap(),
            local_seq: 0,
            payload: br#""seq-a""#.as_slice(),
        })
        .unwrap();
    assert_eq!((s1.seq, s2.seq), (1, 2));

    // 2. Concurrent barrier commit (outbox inputs reversed: arm_b before arm_a).
    //    Commit assigns seq 3 -> arm_a, seq 4 -> arm_b.
    let barrier1 = store
        .commit_memory_barrier(&BarrierOutbox {
            kv_puts: vec![],
            event_appends: vec![
                BarrierEventAppend {
                    run_id: "run-1".into(),
                    scope: scope.clone(),
                    memory_name: "events".into(),
                    idempotency_key: "fk1:par/arm_b#0".into(),
                    join_barrier_epoch: 1,
                    canonical_frame_key: FrameKey::new("fk1:par/arm_b").unwrap(),
                    local_seq: 0,
                    payload: br#""r1-bar-b""#.to_vec(),
                },
                BarrierEventAppend {
                    run_id: "run-1".into(),
                    scope: scope.clone(),
                    memory_name: "events".into(),
                    idempotency_key: "fk1:par/arm_a#0".into(),
                    join_barrier_epoch: 1,
                    canonical_frame_key: FrameKey::new("fk1:par/arm_a").unwrap(),
                    local_seq: 0,
                    payload: br#""r1-bar-a""#.to_vec(),
                },
            ],
        })
        .unwrap();
    assert_eq!(
        barrier1.iter().map(|r| r.seq).collect::<Vec<_>>(),
        vec![3, 4]
    );

    // 3. Post-barrier sequential append from run-1 (epoch 0 again, after epoch 1 barrier!).
    let s5 = store
        .memory_event_log_append(&EventLogAppend {
            run_id: "run-1",
            scope: &scope,
            memory_name: "events",
            idempotency_key: "fk1:b#0",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:b").unwrap(),
            local_seq: 0,
            payload: br#""r1-post-seq-b""#.as_slice(),
        })
        .unwrap();
    assert_eq!(s5.seq, 5);

    // 4. Second run sharing the same entity log: sequential append then barrier commit.
    let s6 = store
        .memory_event_log_append(&EventLogAppend {
            run_id: "run-2",
            scope: &scope,
            memory_name: "events",
            idempotency_key: "fk1:a#0",
            join_barrier_epoch: 0,
            canonical_frame_key: &FrameKey::new("fk1:a").unwrap(),
            local_seq: 0,
            payload: br#""r2-seq-a""#.as_slice(),
        })
        .unwrap();
    assert_eq!(s6.seq, 6);
    let barrier2 = store
        .commit_memory_barrier(&BarrierOutbox {
            kv_puts: vec![],
            event_appends: vec![BarrierEventAppend {
                run_id: "run-2".into(),
                scope: scope.clone(),
                memory_name: "events".into(),
                idempotency_key: "fk1:par/arm_a#0".into(),
                join_barrier_epoch: 1,
                canonical_frame_key: FrameKey::new("fk1:par/arm_a").unwrap(),
                local_seq: 0,
                payload: br#""r2-bar-a""#.to_vec(),
            }],
        })
        .unwrap();
    assert_eq!(barrier2[0].seq, 7);

    let ordered = store.memory_event_log_ordered(&scope, "events").unwrap();
    let ordered_seqs: Vec<u64> = ordered.iter().map(|e| e.seq).collect();
    let ordered_payloads: Vec<&str> = ordered
        .iter()
        .map(|e| std::str::from_utf8(&e.payload).unwrap())
        .collect();
    assert_eq!(ordered_seqs, vec![1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        ordered_payloads,
        vec![
            r#""seq-z""#,
            r#""seq-a""#,
            r#""r1-bar-a""#,
            r#""r1-bar-b""#,
            r#""r1-post-seq-b""#,
            r#""r2-seq-a""#,
            r#""r2-bar-a""#,
        ]
    );

    // memory_event_log_recent returns the last N entries in chronological seq ASC order,
    // matching memory_event_log_ordered exactly for the full log and for any suffix.
    let recent_all = store.memory_event_log_recent(&scope, "events", 10).unwrap();
    assert_eq!(recent_all, ordered);
    let recent_tail = store.memory_event_log_recent(&scope, "events", 3).unwrap();
    assert_eq!(recent_tail, ordered[4..]);
}

#[test]
fn bounded_memory_queries_stop_early_when_budget_exceeded() {
    let (_dir, _path, mut store) = open_store_with_runs(&["run-bounded"]);
    let scope = MemoryScopeKey::for_run("run-bounded").unwrap();
    let payload = format!("\"{}\"", "x".repeat(2048));
    for i in 0..200 {
        let key = format!("\"k{i:04}\"");
        store
            .memory_kv_put(&scope, "big_kv", key.as_bytes(), payload.as_bytes())
            .unwrap();
        store
            .memory_event_log_append(&EventLogAppend {
                run_id: "run-bounded",
                scope: &scope,
                memory_name: "big_log",
                idempotency_key: &format!("ev-{i:04}"),
                join_barrier_epoch: 0,
                canonical_frame_key: &FrameKey::new("fk1:/step").unwrap(),
                local_seq: i as u64,
                payload: payload.as_bytes(),
            })
            .unwrap();
    }

    assert!(matches!(
        store.memory_kv_entries_bounded(&scope, "big_kv", 4096),
        Err(StorageError::BudgetExceeded)
    ));
    assert!(matches!(
        store.memory_event_log_ordered_bounded(&scope, "big_log", 4096),
        Err(StorageError::BudgetExceeded)
    ));

    // With sufficient budget, bounded queries return exact full results.
    let kv_all = store.memory_kv_entries(&scope, "big_kv").unwrap();
    let kv_bounded = store
        .memory_kv_entries_bounded(&scope, "big_kv", 1024 * 1024)
        .unwrap();
    assert_eq!(kv_bounded, kv_all);

    let log_all = store.memory_event_log_ordered(&scope, "big_log").unwrap();
    let log_bounded = store
        .memory_event_log_ordered_bounded(&scope, "big_log", 1024 * 1024)
        .unwrap();
    assert_eq!(log_bounded, log_all);
}
