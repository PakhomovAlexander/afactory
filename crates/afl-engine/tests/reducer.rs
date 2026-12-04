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
            include_str!("../../../schemas/afl-structural-checkpoint-v1.json"),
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
