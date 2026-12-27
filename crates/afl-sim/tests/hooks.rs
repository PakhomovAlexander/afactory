use afl_ir::{Ir, compile};
use afl_sim::{CaseReport, Suite};
use serde_json::{Value, json};

const DRAIN_WORKFLOW: &str = r#"afl 1
workflow drain_test {
  limits { max_active_wall: 1m, max_wall: 1m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  hook finish on_drain() for drain_test {
    step read = call kv.get(key: "drain", timeout: 1s)
    require read.found else escalate("drain fixture value differs")
  }
  ENDING
  outputs { ok: true }
}
"#;

fn simulate(ir: &Ir, mocks: Value, expected: &str) -> CaseReport {
    let suite: Suite = serde_json::from_value(json!({
        "schema": "afl/sim-suite@1",
        "scenario": "hooks.afl",
        "mocks_mode": "strict",
        "policy": {},
        "trust": { "owners": { "owners": ["principal:owner"] } },
        "cases": [{
            "name": "hooks",
            "run_meta": {
                "started_by": "principal:tester@afactory.example",
                "start_time": "2026-12-22T18:00:00Z"
            },
            "inputs": {},
            "mocks": mocks,
            "expect": { "status": expected }
        }]
    }))
    .unwrap();
    suite.run(ir, 1, false).pop().unwrap()
}

fn drain_ir(ending: &str) -> Ir {
    compile("hooks.afl", &DRAIN_WORKFLOW.replace("ENDING", ending))
        .unwrap()
        .ir
}

fn hook_mock(ir: &Ir, response: Value) -> Value {
    let call = ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.path.ends_with("/read"))
        .unwrap();
    json!({ (&call.path): response })
}

const STEP_FILTER_WORKFLOW: &str = r#"afl 1
subflow ready() -> Bool { emit true }
workflow step_filter {
  limits { max_active_wall: 1m, max_wall: 1m }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: Untrusted }
  hook seen on_step_complete(FILTER) for step_filter {
    step read = call kv.get(key: "seen", timeout: 1s)
  }
  step seed = call ready()
}
"#;

#[test]
fn step_hook_filters_can_observe_completed_steps_and_run_id() {
    for filter in [r#"settled("seed")"#, "run.id == run.id"] {
        let ir = compile("hooks.afl", &STEP_FILTER_WORKFLOW.replace("FILTER", filter))
            .unwrap()
            .ir;
        let mocks = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
        let report = simulate(&ir, mocks, "succeeded");
        assert!(report.passed, "{filter}: {:?}", report.failure_summary());
    }
}

#[test]
fn hook_filter_frame_keys_keep_arm_segments_out_of_mock_selectors() {
    let mut ir = compile(
        "hooks.afl",
        &STEP_FILTER_WORKFLOW.replace("FILTER", "frame_key() == frame_key()"),
    )
    .unwrap()
    .ir;
    let hook = ir.opcodes.iter().position(|op| op.op == "hook").unwrap();
    ir.opcodes[hook].operands["filter"]["rhs"] = json!({ "literal": "fk1:choose/$arm0/seen" });

    // Put the compiled hook and trigger in an executable branch arm.
    for op in &mut ir.opcodes {
        if matches!(op.path.split('/').next(), Some("seen" | "seed")) {
            op.path = format!("choose/$arm0/{}", op.path);
        }
    }
    let mut branch = ir.opcodes[hook].clone();
    branch.op = "branch".into();
    branch.path = "choose".into();
    branch.operands = json!({
        "subject": { "expression": { "literal": true } },
        "arms": [{ "guard": { "fallback": true }, "body": "choose/$arm0" }]
    });
    ir.opcodes.insert(hook, branch);

    let mocks = json!({
        "choose/seen/read": { "found": false, "value": null, "version": 0 }
    });
    let report = simulate(&ir, mocks, "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
}

#[test]
fn drain_hook_failure_fails_an_otherwise_successful_run() {
    let ir = drain_ir("");
    let mocks = hook_mock(&ir, json!({ "error": "read_failed" }));
    let report = simulate(&ir, mocks, "failed");
    assert!(report.passed, "{:?}", report.failure_summary());
}

#[test]
fn failing_drain_hook_does_not_skip_later_hooks() {
    let ir = drain_ir(
        r#"
  hook later on_drain() for drain_test {
    step witness = call kv.get(key: "second", timeout: 1s)
  }
"#,
    );
    let mocks = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
    let mut with_witness = mocks.clone();
    let witness = ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.path.ends_with("/witness"))
        .unwrap();
    with_witness[witness.path.as_str()] = json!({ "error": "read_failed" });
    let report = simulate(&ir, with_witness, "escalated");
    assert!(!report.passed, "the later drain failure must be recorded");
    assert_eq!(report.detail(), Some("drain fixture value differs"));
    let report = serde_json::to_value(report).unwrap();
    assert_eq!(report["failures"][0]["code"], "E0804");

    let report = simulate(&ir, mocks, "escalated");
    assert!(!report.passed, "the later drain hook must require its mock");
    assert_eq!(report.detail(), Some("drain fixture value differs"));
}

#[test]
fn workflow_step_hooks_do_not_run_during_teardown() {
    let mut ir = drain_ir(
        r#"
  hook starting on_step_start() for drain_test {
    step probe = call kv.get(key: "unexpected", timeout: 1s)
  }
"#,
    );
    let mocks = hook_mock(
        &ir,
        json!({ "found": true, "value": { "some": "mocked" }, "version": 1 }),
    );
    let report = simulate(&ir, mocks.clone(), "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());

    // Exercise the same teardown body as a cleanup with no drain hooks.
    let hook = ir
        .opcodes
        .iter_mut()
        .find(|op| op.op == "hook" && op.operands["event"] == "on_drain")
        .unwrap();
    hook.op = "cleanup".into();
    hook.operands = json!({ "on": "always" });
    let report = simulate(&ir, mocks, "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
}

#[test]
fn step_cancellation_and_escalation_do_not_fire_error_hooks() {
    for (action, status) in [("cancel", "cancelled"), ("escalate", "escalated")] {
        let source = DRAIN_WORKFLOW
            .replace(
                "  limits",
                "  inputs { items: List<Text> = [\"a\"] }\n  limits",
            )
            .replace("on_drain()", "on_error(target: work)")
            .replace(
                "ENDING",
                &format!(
                    r#"step work = for item in in.items acc kept: Text = "" with (max_items: 1) {{
    require false else {action}("original")
    emit kept + item
  }}"#
                ),
            );
        let ir = compile("hooks.afl", &source).unwrap().ir;
        let reply = json!({ "found": true, "value": { "some": "mocked" }, "version": 1 });
        let report = simulate(&ir, hook_mock(&ir, reply), status);
        assert_eq!(report.detail(), Some("original"));
        let report = serde_json::to_value(report).unwrap();
        assert_eq!(report["status"], status);
        let hook_calls = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["step"] == "finish/read")
            .count();
        assert_eq!(hook_calls, 0, "{action}");
    }
}

#[test]
fn drain_budget_failure_preserves_a_prior_terminal_outcome() {
    let source = r#"afl 1
workflow drain_bound {
  inputs { items: List<Text> = ["a", "b"] }
  hook finish on_drain() for drain_bound {
    step work = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  ENDING
}
"#;
    for (ending, status) in [
        (r#"require false else cancel("original")"#, "cancelled"),
        ("", "failed"),
    ] {
        let ir = compile("hooks.afl", &source.replace("ENDING", ending))
            .unwrap()
            .ir;
        let report = simulate(&ir, json!({}), status);
        if ending.is_empty() {
            assert!(report.passed, "{:?}", report.failure_summary());
            let report = serde_json::to_value(report).unwrap();
            assert_eq!(report["error_code"], "E0701");
        } else {
            assert_eq!(report.detail(), Some("original"));
            let report = serde_json::to_value(report).unwrap();
            assert_eq!(report["status"], "cancelled");
            assert!(report["reason"].is_null());
            assert!(report["error_code"].is_null());
            assert_eq!(report["failures"][0]["code"], "E0701");
        }
    }
}

#[test]
fn hook_budget_failure_preserves_the_primary_outcome() {
    let source = r#"afl 1
import "@af/calendar@1" as cal
workflow preserve_outcome {
  inputs { items: List<Text> = ["a", "b"] }
  limits { max_active_wall: 1m, max_wall: 2m }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: Untrusted }
  hook finish EVENT(target: work) for preserve_outcome {
    step bounded = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }
  TRIGGER
}
"#;
    let call = r#"step work = call kv.get(key: "primary", timeout: 1s)"#;
    let revise = r#"step work = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: ACTION) state {
    continue { count: 1 }
  }"#;
    let monitor = r#"monitor work {
    watch: cal.event_status@1(event_id: "observed", timeout: 1s)
    mode: on_tick
    every: 1s
    max_events: 1
    on_exhaust: ACTION
  }"#;
    for (event, trigger, action, status) in [
        ("on_error", call, "", "failed"),
        ("on_exhaust", revise, r#"cancel("original")"#, "cancelled"),
        ("on_exhaust", monitor, r#"cancel("original")"#, "cancelled"),
        ("on_exhaust", revise, "emit_state", "failed"),
    ] {
        let source = source
            .replace("EVENT", event)
            .replace("TRIGGER", trigger)
            .replace("ACTION", action);
        let mut ir = compile("hooks.afl", &source).unwrap().ir;
        let mut mocks = json!({});
        if event == "on_error" {
            mocks["work"] = json!({ "error": "read_failed" });
        }
        if let Some(watch) = ir.opcodes.iter_mut().find(|op| op.op == "monitor") {
            watch.operands["watch"]["return_type"] = json!({ "kind": "scalar", "value": "Int" });
            mocks["work@0"] = json!({ "value": 0 });
        }
        let report = serde_json::to_value(simulate(&ir, mocks, status)).unwrap();
        assert_eq!(report["status"], status, "{report}");
        if status == "cancelled" {
            assert_eq!(report["detail"], "original");
            assert!(report["error_code"].is_null());
        } else if event == "on_error" {
            assert_eq!(report["error_code"], "read_failed");
        } else {
            assert_eq!(report["error_code"], "E0701");
            continue;
        }
        assert_eq!(report["failures"][0]["code"], "E0701", "{report}");
    }
}

#[test]
fn drain_that_crosses_a_wall_limit_is_reported_once() {
    for (ending, status) in [
        (r#"require false else cancel("original")"#, "cancelled"),
        ("", "failed"),
    ] {
        let mut ir = drain_ir(ending);
        let limits = ir
            .opcodes
            .iter_mut()
            .find(|op| op.path == "$limits")
            .unwrap();
        limits.operands["max_active_wall_ms"] = json!(1);
        let mocks = hook_mock(&ir, json!({ "error": "read_failed", "latency_ms": 2 }));
        let report = serde_json::to_value(simulate(&ir, mocks, status)).unwrap();
        assert_eq!(report["status"], status);
        let failures: Vec<_> = report["failures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|failure| failure["code"].as_str().unwrap())
            .collect();
        if status == "cancelled" {
            assert!(report["error_code"].is_null());
            assert_eq!(failures, ["E0701"]);
        } else {
            assert_eq!(report["error_code"], "E0701");
            assert_eq!(
                report["detail"],
                "max_active_wall_ms exceeded with max_active_wall 1ms and max_wall 60000ms"
            );
            assert!(failures.is_empty(), "{failures:?}");
        }
    }
}

#[test]
fn drain_diagnostics_remain_visible_after_a_cleanup_budget_failure() {
    let source = DRAIN_WORKFLOW
        .replace(
            "  limits",
            "  inputs { items: List<Text> = [\"a\", \"b\"] }\n  limits",
        )
        .replace(
            "ENDING",
            r#"cleanup(on: always) {
    step work = for item in in.items acc kept: Text = "" with (max_items: 1) {
      emit kept + item
    }
  }"#,
        );
    let ir = compile("hooks.afl", &source).unwrap().ir;
    let report = serde_json::to_value(simulate(&ir, json!({}), "failed")).unwrap();
    assert_eq!(report["status"], "failed");
    assert_eq!(report["error_code"], "E0701");
    assert_eq!(report["failures"][0]["code"], "E0803");
}

#[test]
fn hooks_declared_inside_hook_bodies_are_not_registered() {
    let source = r#"afl 1
subflow identity(value: Text) -> Text { emit value }
workflow nested_hooks {
  limits { max_active_wall: 1m, max_wall: 1m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  hook starting on_step_start(target: work) for nested_hooks {
    step read = call kv.get(key: "start", timeout: 1s)
    hook nested on_drain() for nested_hooks {
      step unexpected = call kv.get(key: "nested", timeout: 1s)
    }
  }
  step work = call identity(value: "done")
}
"#;
    let ir = compile("hooks.afl", source).unwrap().ir;
    let mocks = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
    let report = simulate(&ir, mocks, "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
}

#[test]
fn drain_runs_once_before_cleanup() {
    let source = DRAIN_WORKFLOW.replace("ENDING", "").replace(
        "  hook finish",
        r#"  cleanup(on: always) {
    step release = call kv.get(key: "cleanup", timeout: 1s)
  }
  hook finish"#,
    );
    let ir = compile("hooks.afl", &source).unwrap().ir;
    let reply = json!({ "found": true, "value": { "some": "mocked" }, "version": 1 });
    let mut mocks = hook_mock(&ir, reply.clone());
    mocks["release"] = reply;
    let report = simulate(&ir, mocks, "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
    let report = serde_json::to_value(report).unwrap();
    let events: Vec<_> = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["step"] == "finish/read" || event["step"] == "release")
        .collect();
    let kind = &events.first().expect("teardown calls")["kind"];
    let calls: Vec<_> = events
        .iter()
        .filter(|event| &event["kind"] == kind)
        .map(|event| event["step"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["finish/read", "release"]);
}

#[test]
fn cleanup_registered_drain_hooks_run_before_the_next_cleanup() {
    let source = DRAIN_WORKFLOW.replace(
        "ENDING",
        r#"cleanup(on: always) {
    step last = call kv.get(key: "last", timeout: 1s)
  }
  cleanup(on: always) {
    step first = call kv.get(key: "first", timeout: 1s)
    hook during_cleanup on_drain() for drain_test {
      step between = call kv.get(key: "between", timeout: 1s)
    }
  }"#,
    );
    let ir = compile("hooks.afl", &source).unwrap().ir;
    let reply = json!({ "found": true, "value": { "some": "mocked" }, "version": 1 });
    let mut mocks = json!({});
    for opcode in ir.opcodes.iter().filter(|op| op.op == "call") {
        let path: Vec<_> = opcode
            .path
            .split('/')
            .filter(|segment| !segment.starts_with('$'))
            .collect();
        mocks[path.join("/")] = reply.clone();
    }
    let report = simulate(&ir, mocks, "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
    let report = serde_json::to_value(report).unwrap();
    let starts: Vec<_> = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "call_started")
        .map(|event| event["step"].as_str().unwrap().rsplit('/').next().unwrap())
        .collect();
    assert_eq!(starts, ["read", "first", "between", "last"]);
}

#[test]
fn missing_drain_mock_fails_a_cancelled_case() {
    let ir = drain_ir(r#"require false else cancel("original")"#);
    let report = simulate(&ir, json!({}), "cancelled");
    assert!(
        !report.passed,
        "a cancelled case must report a missing drain mock"
    );
    assert_eq!(report.detail(), Some("original"));
}

#[test]
fn drain_hook_reports_runtime_arithmetic_failure() {
    let source = r#"afl 1
workflow drain_arithmetic {
  inputs { zero: Int = 0 }
  hook finish on_drain() for drain_arithmetic {
    let broken = 1 / in.zero
  }
  outputs { ok: true }
}
"#;
    let ir = compile("hooks.afl", source).unwrap().ir;
    let safe = compile("hooks.afl", &source.replace("Int = 0", "Int = 1"))
        .unwrap()
        .ir;
    let report = simulate(&safe, json!({}), "succeeded");
    assert!(report.passed, "{:?}", report.failure_summary());
    let report = simulate(&ir, json!({}), "succeeded");
    assert!(
        !report.passed,
        "the drain hook must report division by zero"
    );
}

#[test]
fn drain_uses_the_mocked_result() {
    let ir = drain_ir("");
    let mocks = hook_mock(
        &ir,
        json!({ "found": true, "value": { "some": "mocked" }, "version": 1 }),
    );
    let matched = simulate(&ir, mocks, "succeeded");
    assert!(matched.passed, "{:?}", matched.failure_summary());
    let wrong = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
    let mismatched = simulate(&ir, wrong, "succeeded");
    assert!(!mismatched.passed, "the hook must check the mocked result");
    let missing = simulate(&ir, json!({}), "succeeded");
    assert!(!missing.passed, "the drain call must require a mock");
}

#[test]
fn drain_preserves_existing_outcomes_and_reasons() {
    for (ending, status) in [
        (r#"require false else cancel("original")"#, "cancelled"),
        (r#"require false else escalate("original")"#, "escalated"),
    ] {
        let ir = drain_ir(ending);
        let mocks = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
        let report = simulate(&ir, mocks, status);
        assert!(report.passed, "{:?}", report.failure_summary());
        assert_eq!(report.detail(), Some("original"));
    }

    let ir = drain_ir(r#"step primary = call kv.get(key: "primary", timeout: 1s)"#);
    let mut mocks = hook_mock(&ir, json!({ "found": false, "value": null, "version": 0 }));
    mocks["primary"] = json!({ "error": "read_failed" });
    let mut original = hook_mock(
        &ir,
        json!({ "found": true, "value": { "some": "mocked" }, "version": 1 }),
    );
    original["primary"] = mocks["primary"].clone();
    let original = simulate(&ir, original, "failed");
    assert!(original.passed, "{:?}", original.failure_summary());
    let report = simulate(&ir, mocks, "failed");
    assert!(report.passed, "{:?}", report.failure_summary());
    assert_eq!(report.detail(), original.detail());
}

#[test]
fn hook_filter_frame_keys_include_iteration_epochs() {
    let source = r#"afl 1
subflow ready() -> Bool { emit true }
workflow frame_filter {
  inputs { items: List<Text> = ["a", "b"] }
  limits { max_active_wall: 1m, max_wall: 1m }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: Untrusted }
  step batch = for_each item in in.items with (max_items: 2) {
    hook seen on_step_complete(frame_key() == frame_key()) for frame_filter {
      step read = call kv.get(key: item, timeout: 1s)
    }
    step work = call ready()
    yield work
  }
}
"#;
    for (index, item) in ["a", "b"].iter().enumerate() {
        let mut ir = compile("hooks.afl", source).unwrap().ir;
        let hook = ir.opcodes.iter_mut().find(|op| op.op == "hook").unwrap();
        hook.operands["filter"]["rhs"] = json!({ "literal": format!("fk1:batch@{index}/seen") });
        let expected = format!("batch@{index}/seen/read");
        let mocks = json!({ (&expected): { "found": false, "value": null, "version": 0 } });
        let report = simulate(&ir, mocks, "succeeded");
        assert!(report.passed, "{:?}", report.failure_summary());
        let report = serde_json::to_value(report).unwrap();
        let calls: Vec<_> = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["kind"] == "call_started")
            .map(|event| event["step"].as_str().unwrap())
            .collect();
        assert_eq!(
            calls,
            [format!("batch@{index}#{item}/seen/read")],
            "{report}"
        );
    }
}

#[test]
fn unauthorized_decision_skips_completion_hooks() {
    let source = r#"afl 1
workflow denied_vote {
  inputs { proceed: Bool = true }
  limits { max_active_wall: 1s, max_wall: 2s }
  hook completed on_step_complete(target: vote) for denied_vote {
    require false else escalate("unexpected completion")
  }
  step vote = decide(
    choice: ["yes", "no"]
    authorized_choices: ["yes"]
    quorum: 1 of policy.owners
    exclude: [run.started_by]
    expires: 1s
    bind: [in.proceed]
  )
}
"#;
    let ir = compile("hooks.afl", source).unwrap().ir;
    let mocks = json!({ "vote": { "decision": "no", "signers": ["principal:owner"] } });
    let report = serde_json::to_value(simulate(&ir, mocks, "cancelled")).unwrap();
    assert_eq!(report["status"], "cancelled", "{report}");
    assert!(
        report["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["kind"] == "decision_denied" })
    );
}

#[test]
fn consumer_bound_denial_runs_completion_hooks_and_reaches_require() {
    let source = DRAIN_WORKFLOW
        .replace("  limits", "  inputs { proceed: Bool = true }\n  limits")
        .replace("on_drain()", "on_step_complete(target: vote)")
        .replace("max_wall: 1m }", "max_wall: 2m }")
        .replace(
            "ENDING",
            r#"step vote = decide(
    choice: ["yes", "no"]
    authorized_choices: ["yes"]
    quorum: 1 of policy.owners
    exclude: [run.started_by]
    expires: 1s
    bind: [in.proceed]
  )
  require false else cancel("workflow denied vote")"#,
        );
    let mut ir = compile("hooks.afl", &source).unwrap().ir;
    let vote = ir.opcodes.iter_mut().find(|op| op.op == "decide").unwrap();
    vote.operands["consumer_binding"] = json!({ "op_id": "@std/memory@1.kv.get@1", "args": {} });
    let report = simulate(
        &ir,
        json!({
            "vote": { "decision": "no", "signers": ["principal:owner"] },
            "finish/read": { "found": true, "value": { "some": "ready" }, "version": 1 }
        }),
        "cancelled",
    );
    assert!(report.passed, "{}", report.failure_summary());
    assert_eq!(report.detail(), Some("workflow denied vote"));
}

#[test]
fn ambiguous_mutations_skip_error_hooks() {
    let source = DRAIN_WORKFLOW
        .replace("on_drain()", "on_error(target: work)")
        .replace(
            "ENDING",
            r#"step work = call kv.get(key: "primary", timeout: 1s)"#,
        );
    let mut ir = compile("hooks.afl", &source).unwrap().ir;
    let work = ir.opcodes.iter_mut().find(|op| op.path == "work").unwrap();
    work.operands["operation"] = json!("@af/git@1.open_pr@1");
    work.operands["timing"]["reconcile_timeout_ms"] = json!(0);
    let report = simulate(&ir, json!({ "work": { "latency_ms": 1_001 } }), "escalated");
    assert!(report.passed, "{}", report.failure_summary());
    assert_eq!(report.detail(), Some("work: AmbiguousEffect"));
}

#[test]
fn optional_parallel_arms_propagate_hook_connector_failures() {
    for event in ["on_step_complete", "on_exhaust"] {
        let source = DRAIN_WORKFLOW
            .replace("on_drain()", &format!("{event}(target: work)"))
            .replace(
                "ENDING",
                r#"step work = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }"#,
            );
        let mut ir = compile("hooks.afl", &source).unwrap().ir;
        let index = ir.opcodes.iter().position(|op| op.path == "work").unwrap();
        // Run the compiled revise step under an optional arm deadline.
        for op in &mut ir.opcodes {
            if op.path == "work" || op.path.starts_with("work/") {
                op.path.insert_str(0, "fan/");
            }
        }
        ir.opcodes.insert(
            index,
            serde_json::from_value(json!({
                "path": "fan",
                "op": "parallel",
                "operands": {
                    "max_concurrency": 1,
                    "fail_fast": false,
                    "arms": [{ "path": "fan/work", "grace_ms": 5_000 }]
                }
            }))
            .unwrap(),
        );
        let mocks = hook_mock(&ir, json!({ "error": "read_failed" }));
        let report = simulate(&ir, mocks, "failed");
        assert!(report.passed, "{event}: {}", report.failure_summary());
        let report = serde_json::to_value(report).unwrap();
        assert_eq!(report["error_code"], "read_failed", "{event}: {report}");
    }
}

#[test]
fn later_exhaust_hooks_share_target_filter_and_capture_rules() {
    let source = r#"afl 1
import "@af/calendar@1" as cal
workflow forward_exhaust {
  inputs { enabled: Bool = true }
  limits { max_active_wall: 1m, max_wall: 2m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  let ready = "targeted"
  TRIGGER
  let late = "late"
  memory delayed : KeyValue<Text, Text> { scope: run, min_trust: Untrusted }
  hook targeted on_exhaust(target: search) for forward_exhaust {
    step read = call kv.get(key: ready, timeout: 1s)
  }
  hook unfiltered on_exhaust() for forward_exhaust {
    step read = call kv.get(key: "unfiltered", timeout: 1s)
  }
  hook filtered on_exhaust(in.enabled) for forward_exhaust {
    step read = call kv.get(key: "filtered", timeout: 1s)
  }
  hook missing_capture on_exhaust(target: search) for forward_exhaust {
    step read = call kv.get(key: late, timeout: 1s)
  }
  hook missing_memory on_exhaust(target: search) for forward_exhaust {
    step read = call delayed.get(key: "late", timeout: 1s)
  }
}
"#;
    let revise = r#"step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }"#;
    let monitor = r#"monitor search {
    watch: cal.event_status@1(event_id: "observed", timeout: 1s)
    mode: on_tick
    every: 1s
    max_events: 1
    on_exhaust: cancel("exhausted")
  }"#;
    for (trigger, status) in [(revise, "succeeded"), (monitor, "cancelled")] {
        for enabled in [false, true] {
            let source = source
                .replace("TRIGGER", trigger)
                .replace("Bool = true", &format!("Bool = {enabled}"));
            let mut ir = compile("hooks.afl", &source).unwrap().ir;
            let reply = json!({ "found": false, "value": null, "version": 0 });
            let mut mocks = json!({ "targeted/read": &reply, "unfiltered/read": &reply });
            if enabled {
                mocks["filtered/read"] = reply;
            }
            if let Some(watch) = ir.opcodes.iter_mut().find(|op| op.op == "monitor") {
                // This fixture only needs a successful poll to reach exhaustion.
                watch.operands["watch"]["return_type"] =
                    json!({ "kind": "scalar", "value": "Int" });
                mocks["search@0"] = json!({ "value": 0 });
            }
            let report = simulate(&ir, mocks, status);
            assert!(report.passed, "{:?}", report.failure_summary());
            let report = serde_json::to_value(report).unwrap();
            let events = report["events"].as_array().unwrap();
            for (step, fired) in [
                ("targeted/read", true),
                ("unfiltered/read", true),
                ("filtered/read", enabled),
                ("missing_capture/read", false),
                ("missing_memory/read", false),
            ] {
                assert_eq!(
                    events.iter().any(|event| event["step"] == step),
                    fired,
                    "{status}, enabled={enabled}: {step}"
                );
            }
        }
    }
}

#[test]
fn revise_exhaustion_fires_only_for_the_target_when_it_runs_out_of_iterations() {
    let source = r#"afl 1
workflow revise_test {
  limits { max_active_wall: 1m, max_wall: 1m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  step other = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }
  step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: escalate("exhausted")) state {
    EXIT { count: 1 }
  }
  hook exhausted on_exhaust(target: search) for revise_test {
    step read = call kv.get(key: "exhaust", timeout: 1s)
  }
  outputs { count: search.count }
}
"#;
    for (exit, expected) in [("continue", "escalated"), ("break", "succeeded")] {
        let ir = compile("hooks.afl", &source.replace("EXIT", exit))
            .unwrap()
            .ir;
        let mocks = if exit == "continue" {
            hook_mock(&ir, json!({ "error": "read_failed" }))
        } else {
            json!({})
        };
        let report = simulate(&ir, mocks, expected);
        if exit == "continue" {
            assert_eq!(report.detail(), Some("exhausted"));
            let report = serde_json::to_value(report).unwrap();
            assert_eq!(report["status"], expected);
            assert_eq!(report["failures"][0]["code"], "E0804");
        } else {
            assert!(report.passed, "{:?}", report.failure_summary());
        }
    }
}
