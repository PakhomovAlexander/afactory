use std::{fs, path::Path};

use afl_engine::{
    reducer::{Error, Outcome, Program},
    storage::{Error as StoreError, FrameKey, Store},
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

fn checkpointed(store: &Store, run: &str, frame: &str) -> bool {
    store
        .checkpoint(run, &FrameKey::new(frame).unwrap())
        .unwrap()
        .is_some()
}

fn marker(program: &Program, step: &str, event: &str) -> String {
    let hook = program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.op == "hook" && op.operands["event"] == event)
        .unwrap();
    format!("fk1:{step}/${event}/$hook/{}/marker", hook.path)
}

#[test]
fn root_step_hooks_expire_before_cleanup_runs() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow cleanup_hooks {
  limits { max_wall: 5m, max_active_wall: 5m }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  hook starting on_step_start(target: read) for cleanup_hooks {
    let marker = true
  }
  cleanup(on: always) {
    step read = call log.recent(limit: 1, timeout: 1s)
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    let read = program
        .ir()
        .opcodes
        .iter()
        .find(|op| op.path.ends_with("/read"))
        .unwrap();
    assert_eq!(
        program.start(&mut store, "run", &empty, &empty).unwrap(),
        Outcome::Succeeded(empty)
    );
    assert!(checkpointed(&store, "run", &format!("fk1:{}", read.path)));
    assert!(!checkpointed(
        &store,
        "run",
        &marker(&program, &read.path, "on_step_start")
    ));
}

#[test]
fn root_step_hook_filters_have_a_declaration_frame() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow ready() -> Bool { emit true }
workflow framed_filter {
  hook starting on_step_start(frame_key() == frame_key()) for framed_filter {
    let marker = true
  }
  hook failed on_error(target: work) for framed_filter { let marker = true }
  step work = call ready()
  outputs { done: work }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    assert_eq!(
        program.start(&mut store, "run", &empty, &empty).unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    assert!(checkpointed(
        &store,
        "run",
        &marker(&program, "work", "on_step_start")
    ));

    let header = store.run("run").unwrap().unwrap();
    store.record_run("paused", &header).unwrap();
    for (frame, bytes) in store.list_checkpoints("run").unwrap() {
        if frame.as_str().starts_with("fk1:work/$on_step_start/") {
            store.record_checkpoint("paused", &frame, &bytes).unwrap();
        }
    }
    let blocker = rusqlite::Connection::open(dir.path().join("store.sqlite")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = program.resume(&mut store, "paused").unwrap_err();
    assert!(matches!(error, Error::Store(_)) && error.stops_teardown());
    let frame = marker(&program, "work", "on_error");
    assert!(!checkpointed(&store, "paused", &frame));
    blocker.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        program.resume(&mut store, "paused").unwrap(),
        Outcome::Succeeded(json!({"done": true}))
    );
    assert!(!checkpointed(&store, "paused", &frame));
}

#[test]
fn step_hooks_run_in_order_with_targets_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow identity(value: Text) -> Text { emit value }
workflow step_hooks {
  inputs { enabled: Bool, items: List<Text> }
  limits { max_wall: 5m, max_active_wall: 5m }
  hook starting on_step_start(target: work) for step_hooks {
    let marker = "start"
    step trap = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  hook completed on_step_complete(in.enabled) for step_hooks {
    let marker = "complete"
  }
  let binding = "binding"
  step other = call identity(value: binding)
  step work = call identity(value: "work")
  outputs { work: work }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    let start = |step| marker(&program, step, "on_step_start");
    let complete = |step| marker(&program, step, "on_step_complete");

    for (run, enabled) in [("run", true), ("filtered", false)] {
        let inputs = json!({"enabled": enabled, "items": ["a"]});
        assert_eq!(
            program.start(&mut store, run, &inputs, &empty).unwrap(),
            Outcome::Succeeded(json!({"work": "work"}))
        );
        assert!(checkpointed(&store, run, &start("work")));
        assert!(!checkpointed(&store, run, &start("other")));
        for step in ["other", "work"] {
            assert_eq!(checkpointed(&store, run, &complete(step)), enabled);
        }
        assert!(!checkpointed(&store, run, &complete("binding")));
    }

    // A start hook that traps stops its step before it runs.
    let inputs = json!({"enabled": true, "items": ["a", "b"]});
    assert!(matches!(
        program.start(&mut store, "stopped", &inputs, &empty),
        Err(Error::Invalid("for source exceeds max_items"))
    ));
    assert!(checkpointed(&store, "stopped", &complete("other")));
    assert!(checkpointed(&store, "stopped", &start("work")));
    assert!(!checkpointed(&store, "stopped", "fk1:work"));
}

#[test]
fn terminal_step_error_survives_a_trapping_error_hook() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@std/notify@1" as notify
workflow error_hooks {
  inputs { items: List<Text> }
  limits { max_wall: 2m, max_active_wall: 2m }
  hook failed on_error(target: work) for error_hooks {
    let marker = "handled"
    step trap = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  step work = call notify.send@1(recipient: policy.maintainers, message: "fixture", timeout: 1m)
}
"#,
    );
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    assert!(matches!(
        program.start(&mut store, "failed", &json!({"items": ["a", "b"]}), &json!({})),
        Err(Error::AdapterUnavailable(operation)) if operation == "@std/notify@1.send@1"
    ));
    let frame = marker(&program, "work", "on_error");
    assert!(checkpointed(&store, "failed", &frame));

    let header = store.run("failed").unwrap().unwrap();
    store.record_run("stopped", &header).unwrap();
    store
        .record_checkpoint(
            "stopped",
            &FrameKey::new("fk1:work").unwrap(),
            br#"{"schema":"old","control":{"transition":"next"}}"#,
        )
        .unwrap();
    drop(store);

    let mut store = Store::open(path).unwrap();
    assert!(matches!(
        program.resume(&mut store, "stopped"),
        Err(Error::Invalid("checkpoint schema"))
    ));
    assert!(!checkpointed(&store, "stopped", &frame));
}

#[test]
fn terminal_memory_conflicts_fire_error_hooks_and_preserve_step_errors() {
    for conflict_in_work in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let operation = if conflict_in_work {
            r#"log.append_entry(idempotency_key: in.idem, entry: "work", timeout: 1s)"#
        } else {
            r#"notify.send@1(recipient: policy.maintainers, message: "fixture", timeout: 1s)"#
        };
        let program = compile(
            dir.path(),
            &r#"afl 1
import "@std/notify@1" as notify
workflow conflict_hooks {
  inputs { idem: Identifier }
  limits { max_wall: 2m, max_active_wall: 2m }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  memory audit : EventLog<Text> { scope: run, min_trust: Untrusted }
  step seed = call log.append_entry(idempotency_key: in.idem, entry: "seed", timeout: 1s)
  hook failed on_error(target: work) for conflict_hooks {
    let marker = true
    step original = call audit.append_entry(idempotency_key: in.idem, entry: "first", timeout: 1s)
    step duplicate = call audit.append_entry(idempotency_key: in.idem, entry: "hook", timeout: 1s)
  }
  step work = call WORK
}
"#
            .replace("WORK", operation),
        );
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let result = program.start(&mut store, "run", &json!({"idem": "reused"}), &json!({}));
        if conflict_in_work {
            assert!(matches!(
                result,
                Err(Error::Store(StoreError::Conflict(
                    "memory event_log idempotency key"
                )))
            ));
        } else {
            assert!(matches!(
                result,
                Err(Error::AdapterUnavailable(op)) if op == "@std/notify@1.send@1"
            ));
        }
        let frame = marker(&program, "work", "on_error");
        assert!(checkpointed(&store, "run", &frame));
        assert!(!checkpointed(
            &store,
            "run",
            &frame.replace("/marker", "/duplicate")
        ));
    }
}

#[test]
fn a_trapping_arm_hook_still_allows_its_sibling_to_run_without_fail_fast() {
    for fail_fast in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let program = compile(
            dir.path(),
            &format!(
                r#"afl 1
subflow ready() -> Bool {{ emit true }}
workflow parallel_hooks {{
  inputs {{ items: List<Text> }}
  limits {{ max_wall: 2m, max_active_wall: 2m }}
  hook starting on_step_start(target: first) for parallel_hooks {{
    step trap = for item in in.items acc kept: Text = "" with (max_items: 1) {{
      emit kept + item
    }}
  }}
  step joined = parallel(max_concurrency: 2, fail_fast: {fail_fast}) {{
    first: call ready()
    sibling: call ready()
  }}
  outputs {{ done: joined.sibling }}
}}
"#,
            ),
        );
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let result = program.start(&mut store, "run", &json!({"items": ["a", "b"]}), &json!({}));
        assert!(matches!(
            result,
            Err(Error::Invalid("for source exceeds max_items"))
        ));
        assert!(!checkpointed(&store, "run", "fk1:joined/first"));
        assert_eq!(
            checkpointed(&store, "run", "fk1:joined/sibling"),
            !fail_fast
        );
    }
}

#[test]
fn a_trapping_completion_hook_does_not_repeat_its_body_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow identity(value: Text) -> Text { emit value }
workflow trapping_hook {
  inputs { items: List<Text> }
  limits { max_wall: 5m, max_active_wall: 5m }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  hook completed on_step_complete(target: work) for trapping_hook {
    step seen = call log.recent(limit: 5, timeout: 1m)
    step marker = call log.append_entry(idempotency_key: frame_key(), entry: "complete", timeout: 1m)
    step selected = branch seen.summary {
      "" => { emit in.items }
      else => { emit ["already ran"] }
    }
    step trap = for item in selected acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  step work = call identity(value: "done")
  outputs { work: work }
}
"#,
    );
    let path = dir.path().join("store.sqlite");
    let mut store = Store::create(&path).unwrap();
    assert!(matches!(
        program.start(&mut store, "run", &json!({"items": ["a", "b"]}), &json!({})),
        Err(Error::Invalid("for source exceeds max_items"))
    ));
    assert!(checkpointed(
        &store,
        "run",
        &marker(&program, "work", "on_step_complete")
    ));
    assert!(!checkpointed(&store, "run", "fk1:$outputs"));
    let checkpoint = store
        .checkpoint("run", &FrameKey::new("fk1:work").unwrap())
        .unwrap()
        .unwrap();
    let header = store.run("run").unwrap().unwrap();
    store.record_run("work-only", &header).unwrap();
    store
        .record_checkpoint(
            "work-only",
            &FrameKey::new("fk1:work").unwrap(),
            &checkpoint,
        )
        .unwrap();
    drop(store);

    let mut store = Store::open(path).unwrap();
    for run in ["run", "work-only"] {
        assert!(matches!(
            program.resume(&mut store, run),
            Err(Error::Invalid("for source exceeds max_items"))
        ));
        assert!(checkpointed(
            &store,
            run,
            &marker(&program, "work", "on_step_complete")
        ));
    }
}

#[test]
fn cancellation_does_not_fire_the_completion_hook() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow cancelled_step {
  inputs { items: List<Text>, proceed: Bool }
  limits { max_wall: 2m, max_active_wall: 2m }
  hook completed on_step_complete(target: work) for cancelled_step {
    let marker = "completed"
  }
  step work = for item in in.items acc kept: Text = "" with (max_items: 1) {
    require in.proceed else cancel("stop")
    emit kept + item
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert_eq!(
        program
            .start(
                &mut store,
                "run",
                &json!({"items": ["a"], "proceed": false}),
                &json!({}),
            )
            .unwrap(),
        Outcome::Cancelled("stop".into())
    );
    assert!(!checkpointed(
        &store,
        "run",
        &marker(&program, "work", "on_step_complete")
    ));
}

#[test]
fn escalation_does_not_fire_the_completion_hook() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow escalated_step {
  inputs { items: List<Text>, proceed: Bool }
  limits { max_wall: 2m, max_active_wall: 2m }
  hook completed on_step_complete(target: work) for escalated_step {
    let marker = "completed"
  }
  step work = for item in in.items acc kept: Text = "" with (max_items: 1) {
    require in.proceed else escalate("stop")
    emit kept + item
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let inputs = json!({"items": ["a"], "proceed": false});
    let expected = Outcome::Escalated("stop".into());
    assert_eq!(
        program
            .start(&mut store, "run", &inputs, &json!({}))
            .unwrap(),
        expected
    );
    assert_eq!(program.resume(&mut store, "run").unwrap(), expected);
    assert!(!checkpointed(
        &store,
        "run",
        &marker(&program, "work", "on_step_complete")
    ));
}

#[test]
fn step_hook_exits_preserve_the_reason_without_running_error_hooks() {
    for event in ["on_step_start", "on_step_complete"] {
        for (action, expected) in [
            ("cancel", Outcome::Cancelled("stop".into())),
            ("escalate", Outcome::Escalated("stop".into())),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let program = compile(
                dir.path(),
                &format!(
                    r#"afl 1
subflow ready() -> Bool {{ emit true }}
subflow outer() -> Bool {{
  step work = call ready()
  emit work
}}
workflow hook_exit {{
  hook stopping {event}(target: work) for hook_exit {{
    require false else {action}("stop")
  }}
  hook failed on_error() for hook_exit {{ let marker = true }}
  step job = call outer()
  outputs {{ done: job }}
}}
"#,
                ),
            );
            let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
            let empty = json!({});
            assert_eq!(
                program.start(&mut store, "run", &empty, &empty).unwrap(),
                expected
            );
            assert_eq!(program.resume(&mut store, "run").unwrap(), expected);
            for step in ["job", "job/work"] {
                assert!(!checkpointed(
                    &store,
                    "run",
                    &marker(&program, step, "on_error")
                ));
            }
        }
    }
}

#[test]
fn refuses_budget_threshold_hooks_before_any_step_runs() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow identity(value: Text) -> Text { emit value }
workflow unsupported_hook {
  limits { max_wall: 2m, max_active_wall: 2m }
  hook threshold on_budget_threshold() for unsupported_hook {
    let marker = "unsupported"
  }
  step earlier = call identity(value: "must not run")
  outputs { earlier: earlier }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert!(matches!(
        program.start(&mut store, "run", &json!({}), &json!({})),
        Err(Error::Unavailable(event)) if event == "on_budget_threshold"
    ));
    assert!(!checkpointed(&store, "run", "fk1:earlier"));
}

#[test]
fn refuses_budget_pauses_before_any_step_and_accepts_notify() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"afl 1
subflow identity(value: Text) -> Text { emit value }
workflow budget_threshold {
  limits {
    max_wall: 2m
    max_active_wall: 1m
    max_cost_usd: 1
    on_budget_threshold: { percent: 85, action: notify }
  }
  step earlier = call identity(value: "ran")
  outputs { earlier: earlier }
}
"#;
    let pause = source.replace(
        "action: notify",
        "action: pause_for_decide, quorum: 1 of policy.owners, expires: 1s",
    );
    let program = compile(dir.path(), &pause);
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    assert!(matches!(
        program.start(&mut store, "pause", &empty, &empty),
        Err(Error::Unavailable(event)) if event == "on_budget_threshold"
    ));
    assert!(!checkpointed(&store, "pause", "fk1:earlier"));

    let program = compile(dir.path(), source);
    assert_eq!(
        program.start(&mut store, "notify", &empty, &empty).unwrap(),
        Outcome::Succeeded(json!({"earlier": "ran"}))
    );
    assert!(checkpointed(&store, "notify", "fk1:earlier"));
}

#[test]
fn revise_exhaustion_keeps_its_configured_exit() {
    for (action, expected) in [
        (
            "cancel(\"original\")",
            Some(Outcome::Cancelled("original".into())),
        ),
        (
            "escalate(\"original\")",
            Some(Outcome::Escalated("original".into())),
        ),
        ("emit_state", None),
    ] {
        for body in [
            "require false else cancel(\"hook\")",
            "require false else escalate(\"hook\")",
            r#"step trap = for item in in.items acc kept: Text = "" with (max_items: 1) { emit kept + item }"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let program = compile(
                dir.path(),
                &r#"afl 1
workflow exhaustion_order {
  inputs { items: List<Text> }
  limits { max_wall: 2m, max_active_wall: 2m }
  hook exhausted on_exhaust(target: search) for exhaustion_order {
    let marker = true
    BODY
  }
  hook failed on_error(target: search) for exhaustion_order { let marker = true }
  step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: ACTION) state {
    continue { count: 1 }
  }
}
"#
                .replace("ACTION", action)
                .replace("BODY", body),
            );
            let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
            let inputs = json!({"items": ["a", "b"]});
            let result = program.start(&mut store, "run", &inputs, &json!({}));
            if let Some(expected) = &expected {
                assert_eq!(&result.unwrap(), expected);
            } else {
                assert!(result.is_err());
            }
            let frame = "fk1:search/$hook/exhausted/marker";
            assert!(checkpointed(&store, "run", frame));
            assert_eq!(
                checkpointed(&store, "run", &marker(&program, "search", "on_error")),
                expected.is_none()
            );
            let header = store.run("run").unwrap().unwrap();
            store.record_run("paused", &header).unwrap();
            store
                .record_checkpoint(
                    "paused",
                    &FrameKey::new(frame).unwrap(),
                    br#"{"schema":"old","control":{"transition":"next"}}"#,
                )
                .unwrap();
            assert!(matches!(
                program.resume(&mut store, "paused"),
                Err(Error::Invalid("checkpoint schema"))
            ));
            assert!(!checkpointed(
                &store,
                "paused",
                &marker(&program, "search", "on_error")
            ));
        }
    }
}

#[test]
fn forward_exhaust_hooks_use_bindings_available_at_the_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow forward_exhaust {
  inputs { enabled: Bool }
  let ready = "ready"
  hook registered on_exhaust() for forward_exhaust { let marker = ready }
  step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }
  let late = "late"
  hook targeted on_exhaust(target: search) for forward_exhaust { let marker = ready }
  hook unfiltered on_exhaust() for forward_exhaust { let marker = ready }
  hook filtered on_exhaust(in.enabled) for forward_exhaust { let marker = ready }
  hook missing_capture on_exhaust(target: search) for forward_exhaust { let marker = late }
  let boundary = ready
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    for (run, enabled) in [("enabled", true), ("disabled", false)] {
        assert_eq!(
            program
                .start(&mut store, run, &json!({"enabled": enabled}), &json!({}))
                .unwrap(),
            Outcome::Succeeded(json!({}))
        );
        let pin = store.run(run).unwrap().unwrap();
        let report = afl_engine::migration::verify_migration(
            &store,
            &afl_engine::migration::VerificationInput {
                source_run_id: run,
                old_pin_digest: &pin.pin_digest,
                new_pin_digest: &pin.pin_digest,
                old_ir: program.ir(),
                old_pin_bytes: &pin.bytes,
                source_execution: None,
                new_ir: program.ir(),
                new_pin_bytes: &pin.bytes,
                from_step: "boundary",
                active_fence: None,
            },
        )
        .unwrap();
        for (hook, fired) in [
            ("registered", true),
            ("targeted", true),
            ("unfiltered", true),
            ("filtered", enabled),
            ("missing_capture", false),
        ] {
            let frame = format!("fk1:search/$hook/{hook}/marker");
            assert_eq!(checkpointed(&store, run, &frame), fired, "{hook}");
            assert_eq!(report.prefix_checkpoints_to_copy.contains(&frame), fired);
        }
    }
}

#[test]
fn completion_hooks_fire_for_steps_inside_a_subflow() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
subflow select(flag: Bool) -> Text {
  step chosen = branch flag {
    true => { emit "yes" }
    else => { emit "no" }
  }
  emit chosen
}
workflow subflow_hooks {
  limits { max_wall: 2m, max_active_wall: 2m }
  hook completed on_step_complete() for subflow_hooks {
    let marker = "completed"
  }
  step work = call select(flag: true)
  outputs { value: work }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert_eq!(
        program
            .start(&mut store, "run", &json!({}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({"value": "yes"}))
    );
    for step in ["work/chosen", "work"] {
        assert!(checkpointed(
            &store,
            "run",
            &marker(&program, step, "on_step_complete")
        ));
    }
}
