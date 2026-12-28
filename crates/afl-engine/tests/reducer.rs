use std::{fs, path::Path, process::Command};

use afl_engine::{
    reducer::{Error, Outcome, Program},
    storage::{FrameKey, Store},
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

const SOURCE: &str = r#"afl 1
subflow identity(x: Int) -> Int {
  emit x
}
workflow checkpointed {
  inputs { count: Int<1..4> }
  let increment = in.count + 1
  step adjusted = call identity(x: increment)
  step result = revise(initial: { number: 0 }, max_iterations: 3, on_exhaust: emit_state) state {
    let next = state.number + adjusted
    branch next >= 8 {
      true => { break { number: next } }
      else => { continue { number: next } }
    }
  }
  require result.number >= 8 else escalate("too few")
  outputs { result: result.number }
}
"#;

#[test]
fn checkpoints_each_iteration_and_resumes_exact_bindings_in_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let source = compile(dir.path(), SOURCE);
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    assert_eq!(
        source
            .start(&mut store, "run", &json!({"count": 3}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({"result": 8}))
    );
    let header = store.run("run").unwrap().unwrap();
    validate(
        include_str!("../../../schemas/afl-structural-run-v1.json"),
        &header.bytes,
    );
    for path in [
        "fk1:adjusted/$exit",
        "fk1:result@0/next",
        "fk1:result@1/next",
        "fk1:$outputs",
    ] {
        let checkpoint = store
            .checkpoint("run", &FrameKey::new(path).unwrap())
            .unwrap()
            .unwrap_or_else(|| panic!("missing frame {path}"));
        validate(
            include_str!("../../../schemas/afl-structural-checkpoint-v7.json"),
            &checkpoint,
        );
    }
    drop(store);
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "resume_in_fresh_process"])
        .env("AFL_REDUCER_FIXTURE_DIR", dir.path())
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );

    let changed = compile(
        dir.path(),
        &SOURCE.replace("identity(x: increment)", "identity(x: in.count)"),
    );
    let mut store = Store::open(path).unwrap();
    assert!(matches!(
        changed.resume(&mut store, "run"),
        Err(Error::PinMismatch)
    ));
}

#[test]
fn resume_in_fresh_process() {
    let Some(dir) = std::env::var_os("AFL_REDUCER_FIXTURE_DIR") else {
        return;
    };
    let dir = Path::new(&dir);
    let source = dir.join("workflow.afl");
    let loaded = package::load(&source, LockMode::Check).unwrap();
    let program = Program::compile(&loaded, "workflow.afl").unwrap();
    let mut store = Store::open(dir.join("store.sqlite")).unwrap();
    assert!(matches!(
        program.start(&mut store, "run", &json!({"count": 4}), &json!({})),
        Err(Error::Store(afl_engine::storage::Error::Conflict(
            "run header"
        )))
    ));
    assert_eq!(
        program.resume(&mut store, "run").unwrap(),
        Outcome::Succeeded(json!({"result": 8}))
    );
}

fn validate(schema: &str, bytes: &[u8]) {
    let schema = serde_json::from_str(schema).unwrap();
    let value = serde_json::from_slice(bytes).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&value), "{value}");
}

#[test]
fn branch_and_match_preserve_optional_parallel_results() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow publish(value: Int) -> Int {
  emit value
}
workflow structural_panels {
  limits { max_wall: 2m, max_active_wall: 2m }
  step panel = parallel(max_concurrency: 2, fail_fast: false) {
    left: call publish(value: 5)
    right: optional(grace: 1s) call publish(value: 7)
  }
  step selected = match panel.right {
    some(value) => { emit value },
    none => { emit panel.left }
  }
  let verdict = branch selected {
    7 => { emit "optional selected" }
    else => { emit "fallback" }
  }
  outputs { verdict: verdict }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert_eq!(
        program
            .start(&mut store, "panel", &json!({}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({"verdict": "optional selected"}))
    );
}

#[test]
fn unavailable_connector_leaves_the_call_uncheckpointed() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@std/notify@1" as notify
workflow notifications {
  limits { max_wall: 2m, max_active_wall: 2m }
  let message = "fixture"
  step notify = call notify.send@1(recipient: policy.maintainers, message: message, timeout: 1m)
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert!(
        matches!(program.start(&mut store, "notification", &json!({}), &json!({})), Err(Error::AdapterUnavailable(operation)) if operation == "@std/notify@1.send@1")
    );
    assert!(
        store
            .checkpoint("notification", &FrameKey::new("fk1:message").unwrap())
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .checkpoint("notification", &FrameKey::new("fk1:notify").unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn refuses_old_structural_checkpoints_and_replays_v5_with_deferred_writes() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow parallel_mem {
  limits { max_wall: 5m, max_active_wall: 5m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2, fail_fast: true) {
    a: call kv.put(key: frame_key(), value: "va", timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "eb", timeout: 1m)
  }
  step hist = call log.recent(limit: 5, timeout: 1m)
  outputs {
    summary: hist.summary
  }
}
"#,
    );
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();

    // Run to completion and validate the written checkpoints, including deferred writes.
    let outcome = program
        .start(&mut store, "run-v2", &json!({}), &json!({}))
        .unwrap();
    assert_eq!(outcome, Outcome::Succeeded(json!({"summary": "#1:\"eb\""})));

    let arm_a = store
        .checkpoint("run-v2", &FrameKey::new("fk1:par/a").unwrap())
        .unwrap()
        .expect("arm a checkpoint");
    validate(
        include_str!("../../../schemas/afl-structural-checkpoint-v7.json"),
        &arm_a,
    );
    let arm_a_json: serde_json::Value = serde_json::from_slice(&arm_a).unwrap();
    assert_eq!(arm_a_json["schema"], "afl/structural-checkpoint@7");
    assert_eq!(
        arm_a_json["deferred_writes"]["kv_puts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let arm_b = store
        .checkpoint("run-v2", &FrameKey::new("fk1:par/b").unwrap())
        .unwrap()
        .expect("arm b checkpoint");
    validate(
        include_str!("../../../schemas/afl-structural-checkpoint-v7.json"),
        &arm_b,
    );
    let arm_b_json: serde_json::Value = serde_json::from_slice(&arm_b).unwrap();
    assert_eq!(arm_b_json["schema"], "afl/structural-checkpoint@7");
    assert_eq!(
        arm_b_json["deferred_writes"]["event_appends"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Replaying the completed @5 run succeeds deterministically.
    assert_eq!(
        program.resume(&mut store, "run-v2").unwrap(),
        Outcome::Succeeded(json!({"summary": "#1:\"eb\""}))
    );

    // Refuse earlier identities even when the payload matches the current writer.
    let header = store.run("run-v2").unwrap().unwrap();
    let frame = FrameKey::new("fk1:kv").unwrap();
    let current = store.checkpoint("run-v2", &frame).unwrap().unwrap();
    let schema = serde_json::from_str(include_str!(
        "../../../schemas/afl-structural-checkpoint-v7.json"
    ))
    .unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    for version in [2, 3, 4, 5, 6] {
        let run_id = format!("old-checkpoint-{version}");
        store.record_run(&run_id, &header).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&current).unwrap();
        legacy["schema"] = json!(format!("afl/structural-checkpoint@{version}"));
        assert!(!validator.is_valid(&legacy));
        store
            .record_checkpoint(&run_id, &frame, &serde_json::to_vec(&legacy).unwrap())
            .unwrap();
        assert!(matches!(
            program.resume(&mut store, &run_id),
            Err(Error::Invalid("checkpoint schema"))
        ));
    }
}

#[test]
fn structural_checkpoint_replay_requires_objects_but_allows_list_values() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow checkpoint_shape {
  let result = ["original"]
  outputs { result: result }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    program
        .start(&mut store, "original", &json!({}), &json!({}))
        .unwrap();
    let header = store.run("original").unwrap().unwrap();
    let frame = FrameKey::new("fk1:result").unwrap();
    for (run, bytes) in [
        (
            "valid",
            br#" { "control": {"value":["replayed"],"transition":"bind"},
                   "deferred_writes":{"event_appends":[],"kv_puts":[]},
                   "obligations":[],"drain_hooks":[],
                   "schema":"afl/structural-checkpoint@7" } "#
                .as_slice(),
        ),
        (
            "positional",
            br#"["afl/structural-checkpoint@7",{"transition":"bind","value":"replayed"}]"#,
        ),
    ] {
        store.record_run(run, &header).unwrap();
        store.record_checkpoint(run, &frame, bytes).unwrap();
        let result = program.resume(&mut store, run);
        if run == "valid" {
            assert_eq!(
                result.unwrap(),
                Outcome::Succeeded(json!({"result": ["replayed"]}))
            );
        } else {
            let error = result.expect_err(run);
            assert!(
                matches!(error, Error::Invalid("checkpoint object encoding")),
                "{run}: {error}"
            );
            assert!(
                store
                    .checkpoint(run, &FrameKey::new("fk1:$outputs").unwrap())
                    .unwrap()
                    .is_none()
            );
        }
    }
}
