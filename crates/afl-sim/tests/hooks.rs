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
        "trust": { "owners": {} },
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
    assert!(report.passed, "{:?}", report.failure_summary());
    assert_eq!(report.detail(), Some("drain fixture value differs"));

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
    for (exit, expected) in [("continue", "failed"), ("break", "succeeded")] {
        let ir = compile("hooks.afl", &source.replace("EXIT", exit))
            .unwrap()
            .ir;
        let mocks = if exit == "continue" {
            hook_mock(&ir, json!({ "error": "read_failed" }))
        } else {
            json!({})
        };
        let report = simulate(&ir, mocks, expected);
        assert!(report.passed, "{:?}", report.failure_summary());
    }
}
