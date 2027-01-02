use super::*;
use crate::{CaseReport, Suite};
use afl_ir::Ir;

#[test]
fn optional_parallel_arms_preserve_refusal_diagnostics() {
    for fail_fast in [false, true] {
        for code in ["E0401", "E0506", "E0507", "E0702", "E0804"] {
            let mut results = ParallelResults::default();
            assert_eq!(
                results.record(
                    "optional".into(),
                    Err(denied(code, "synthetic refusal")),
                    true,
                    Some(10),
                    fail_fast,
                ),
                fail_fast
            );
            let Err(Stop::Terminal {
                status: crate::Status::Failed,
                code: Some(FailureCode::Diagnostic(actual)),
                detail,
                ..
            }) = results.finish()
            else {
                panic!("expected refusal {code}");
            };
            assert_eq!(actual, code);
            assert_eq!(detail.as_deref(), Some("synthetic refusal"));
        }

        let mut results = ParallelResults::default();
        assert!(results.record(
            "budget".into(),
            Err(denied("E0701", "synthetic budget refusal")),
            true,
            Some(10),
            fail_fast,
        ));
        assert!(matches!(
            results.finish(),
            Err(Stop::Terminal { code: Some(FailureCode::Budget), detail, .. })
                if detail.as_deref() == Some("synthetic budget refusal")
        ));
    }
}

#[test]
fn parallel_arms_keep_success_and_apply_optional_connector_rules() {
    for fail_fast in [false, true] {
        let mut results = ParallelResults::default();
        assert!(!results.record("ready".into(), Ok(json!(7)), true, Some(10), fail_fast));
        assert!(!results.record(
            "expired".into(),
            Err(Stop::OptionalExpired(10)),
            true,
            Some(10),
            fail_fast,
        ));
        assert_eq!(
            results.finish().ok(),
            Some(json!({"ready": {"some": 7}, "expired": null}))
        );

        for optional in [false, true] {
            for code in ["transient", "non_retryable", "E0702"] {
                let mut results = ParallelResults::default();
                assert_eq!(
                    results.record(
                        "call".into(),
                        Err(failed(
                            FailureCode::Connector(code.into()),
                            "synthetic call failure"
                        )),
                        optional,
                        optional.then_some(10),
                        fail_fast,
                    ),
                    fail_fast
                );
                if optional && !fail_fast {
                    assert_eq!(results.finish().ok(), Some(json!({"call": null})));
                } else {
                    assert!(matches!(
                        results.finish(),
                        Err(Stop::Terminal {
                            code: Some(FailureCode::Connector(actual)), detail, ..
                        }) if actual == code && detail.as_deref() == Some("synthetic call failure")
                    ));
                }
            }
        }
    }
}

#[test]
fn parallel_arms_propagate_inherited_expiry_and_ambiguous_effects() {
    for fail_fast in [false, true] {
        let mut results = ParallelResults::default();
        assert!(!results.record(
            "inner".into(),
            Err(Stop::OptionalExpired(10)),
            true,
            None,
            fail_fast,
        ));
        assert!(matches!(results.finish(), Err(Stop::OptionalExpired(10))));

        let mut results = ParallelResults::default();
        assert_eq!(
            results.record(
                "ambiguous".into(),
                Err(Stop::AmbiguousEffect("synthetic frame".into())),
                true,
                Some(10),
                fail_fast,
            ),
            fail_fast
        );
        assert!(matches!(
            results.finish(),
            Err(Stop::AmbiguousEffect(frame)) if frame == "synthetic frame"
        ));
    }
}

#[test]
fn parallel_arms_keep_the_higher_priority_error_in_either_order() {
    type Outcome = (&'static str, fn() -> Stop);
    let levels: &[&[Outcome]] = &[
        &[
            ("connector", || {
                failed(FailureCode::Connector("transient".into()), "connector")
            }),
            ("inherited expiry", || Stop::OptionalExpired(10)),
        ],
        &[
            ("diagnostic", || denied("E0804", "diagnostic")),
            ("terminal", || {
                super::super::terminal(crate::Status::Cancelled, None, Some("terminal".into()))
            }),
            ("invalid", || Stop::Invalid(fail("E0803", "invalid"))),
        ],
        &[("budget", || denied("E0701", "budget"))],
        &[("ambiguous", || Stop::AmbiguousEffect("ambiguous".into()))],
    ];
    for (index, higher) in levels.iter().enumerate() {
        for &(expected, make_higher) in *higher {
            for &(lower, make_lower) in levels[..index].iter().flat_map(|level| *level) {
                for order in [[make_lower, make_higher], [make_higher, make_lower]] {
                    let mut results = ParallelResults::default();
                    for (arm, make_error) in order.into_iter().enumerate() {
                        // Feed both recorded outcomes directly, including when a budget
                        // refusal would tell the scheduler to stop admitting arms.
                        results.record(arm.to_string(), Err(make_error()), false, None, false);
                    }
                    let actual = match results.finish() {
                        Err(Stop::Terminal {
                            detail: Some(detail),
                            ..
                        })
                        | Err(Stop::AmbiguousEffect(detail)) => detail,
                        Err(Stop::Invalid(failure)) => failure.message,
                        Err(Stop::OptionalExpired(10)) => "inherited expiry".into(),
                        _ => panic!("expected a recorded error"),
                    };
                    assert_eq!(actual, expected, "combining {expected} and {lower}");
                }
            }
        }
    }
}

fn failed_agent(error: &str, wall: u64, active: u64, attempts: u64, expect: &str) -> CaseReport {
    // Supply the executor with a narrowed envelope to exercise runtime limits
    // independently of the compiler's worst-case admission check.
    let ir: Ir = serde_json::from_value(json!({
        "schema": "afl/ir@7", "afl_version": 1, "workflow_id": "retry",
        "ir_digest": "", "inputs": [], "outputs": [], "edges": [], "opt_mode": "none",
        "opcodes": [
            {"path":"$limits", "op":"limits", "operands": {
                "max_wall_ms": wall, "max_active_wall_ms": active,
                "bound": {"agent_attempts": attempts}
            }},
            {"path":"run_agent", "op":"call", "operands": {
                "args": {}, "operation": "@std/agent@1.run@1", "harness": "afl-harness@1",
                "read_only": true, "accepts": [], "tools": [],
                "timing": {"timeout_ms": 10, "cancel_grace_ms": 0, "reconcile_timeout_ms": 0,
                           "retry_backoff_ms": 5, "retries": 2}
            }}
        ]
    }))
    .unwrap();
    let suite = Suite::parse(&json!({
        "schema": "afl/sim-suite@2", "scenario": "retry", "mocks_mode": "strict",
        "policy": {}, "trust": {"owners": {}},
        "cases": [{
            "name": "agent failure",
            "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
            "inputs": {}, "mocks": {"run_agent": {"latency_ms": 3, "error": error}},
            "expect": {"status": "failed", "error_code": expect}
        }]
    }).to_string()).unwrap();
    suite.run(&ir, 1, false).pop().unwrap()
}

#[test]
fn retries_mock_failures_and_charges_each_latency_and_backoff() {
    let report = failed_agent("transient", 100, 100, 3, "transient");
    assert!(report.passed, "{}", report.failure_summary());
    assert_eq!(report.counts.effect_calls, 3);
    assert_eq!(report.counts.agent_attempts, 3);
    assert_eq!((report.boot_ms, report.active_ms), (19, 19));
    let events: Vec<_> = report
        .events
        .iter()
        .map(|event| (event.kind, event.boot_ms))
        .collect();
    assert_eq!(
        events,
        [
            ("call_started", 0),
            ("call_failed", 3),
            ("retry_backoff", 3),
            ("call_started", 8),
            ("call_failed", 11),
            ("retry_backoff", 11),
            ("call_started", 16),
            ("call_failed", 19),
        ]
    );

    for code in ["E0506", "non_retryable"] {
        let report = failed_agent(code, 100, 100, 3, code);
        assert!(report.passed, "{}", report.failure_summary());
        assert_eq!(report.counts.agent_attempts, 1);
        assert_eq!((report.boot_ms, report.active_ms), (3, 3));
    }
}

#[test]
fn exhausts_wall_active_and_invocation_caps_without_an_extra_dispatch() {
    for (wall, active, attempts, calls, elapsed, detail) in [
        (
            7,
            100,
            3,
            1,
            7,
            "max_wall_ms exceeded with max_active_wall 100ms and max_wall 7ms",
        ),
        (
            100,
            9,
            3,
            2,
            9,
            "max_active_wall_ms exceeded with max_active_wall 9ms and max_wall 100ms",
        ),
        (100, 100, 1, 1, 3, "agent attempt bound exceeded"),
    ] {
        let report = failed_agent("transient", wall, active, attempts, "E0701");
        assert!(report.passed, "{}", report.failure_summary());
        assert_eq!(report.counts.effect_calls, calls);
        assert_eq!(report.counts.agent_attempts, calls);
        assert_eq!((report.boot_ms, report.active_ms), (elapsed, elapsed));
        assert_eq!(report.detail.as_deref(), Some(detail));
    }
}

#[test]
fn fake_remote_exposes_duplicate_dispatch_and_cannot_confirm_a_pending_effect() {
    let mut remote = Connector::new(8, true);
    let frame = "pr_pub/opened_pr";
    let operation = "@af/git@1.open_pr@1";
    let args = object(json!({"repo": "fixture/repo"}));
    for commit_at in [14, 34] {
        remote.dispatch(
            frame,
            Mutation {
                operation: operation.into(),
                args: args.clone(),
                response: Some(json!("opened")),
                commit_at,
            },
            true,
        );
        if commit_at == 14 {
            assert!(matches!(
                remote.reconcile(frame, operation, &args, 12),
                Reconciliation::AmbiguousEffect
            ));
            assert!(matches!(
                remote.reconcile(frame, operation, &args, 17),
                Reconciliation::Committed { at: 14, .. }
            ));
            assert!(matches!(
                remote.reconcile("other_frame", operation, &args, 17),
                Reconciliation::Absent
            ));
            assert!(matches!(
                remote.reconcile(frame, "@af/git@1.merge@1", &args, 17),
                Reconciliation::AmbiguousEffect
            ));
            assert!(matches!(
                remote.reconcile(frame, operation, &Object::new(), 17),
                Reconciliation::AmbiguousEffect
            ));
        }
    }
    assert_eq!(remote.commits(35), 2);
    assert!(matches!(
        remote.reconcile(frame, operation, &args, 35),
        Reconciliation::AmbiguousEffect
    ));
}

#[test]
fn input_selected_max_cost_usd_expr_enforces_bound_input_ceiling_in_simulation() {
    let source = r#"afl 1
workflow dynamic_budget_sim {
  inputs {
    budget_usd: Int<1..200>
  }
  limits { max_active_wall: 3m, max_wall: 3m, max_cost_usd: in.budget_usd }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: ["hello"], max_tokens: 8, on_overflow: fail }
  step first = agent.run(agent: worker, context: ctx)
  step second = agent.run(agent: worker, context: ctx)
  outputs { blockers: second.blockers }
}
"#;
    let compiled = afl_ir::compile("dynamic_budget_sim.afl", source).unwrap();
    let suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "dynamic_budget_sim",
            "mocks_mode": "strict",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [{
                "name": "budget_usd 40 caps second 25 usd attempt",
                "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                "inputs": {"budget_usd": 40},
                "mocks": {
                    "first": {"blockers": 0, "summary": "ok"},
                    "second": {"blockers": 0, "summary": "ok"}
                },
                "expect": {"status": "failed", "error_code": "E0701"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let costs = BTreeMap::from([(
        "local".to_owned(),
        crate::AttemptCost::from_decimal("25").unwrap(),
    )]);
    let report = suite
        .run_with_costs(&compiled.ir, 1, false, crate::ProviderCosts::Pinned(&costs))
        .pop()
        .unwrap();
    assert!(report.passed, "{}", report.failure_summary());
    assert_eq!(report.detail.as_deref(), Some("max_cost_usd exceeded"));
    assert_eq!(report.counts.agent_attempts, 1);
}

#[test]
fn strict_memory_mocks_enforce_declared_types_optional_match_and_deferred_shapes() {
    let source = r#"afl 1
workflow memory_strict_sim {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory kv: KeyValue<Text, Text> { scope: run, min_trust: TaskOutput }
  memory log: EventLog<Text> { scope: run, min_trust: TaskOutput }
  step par = parallel(max_concurrency: 2) {
    a: call kv.put(key: frame_key(), value: "va")
    b: call kv.put(key: frame_key(), value: "vb")
  }
  step read = call kv.get(key: "a")
  step label = match read.value {
    some(v) => { emit v }
    none => { emit "empty" }
  }
  step recent = call log.recent(limit: 5)
  outputs {
    label: label
    summary: recent.summary
  }
}
"#;
    let compiled = afl_ir::compile("memory_strict_sim.afl", source).unwrap();

    // 1. Valid strict run with runtime {"some": ...} Optional shape and deferred kv.put.
    let suite_ok = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "memory_strict_sim",
            "mocks_mode": "strict",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [{
                "name": "valid_some_and_deferred",
                "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                "inputs": {},
                "mocks": {
                    "par/a": {"deferred": true},
                    "par/b": {"deferred": true},
                    "read": {"found": true, "value": {"some": "Round 0 runtime"}, "version": 1},
                    "recent": {"entries": ["e1"], "summary": "1 entry"}
                },
                "expect": {"status": "succeeded", "outputs": {"label": "Round 0 runtime", "summary": "1 entry"}}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let ok_report = suite_ok.run(&compiled.ir, 1, false).pop().unwrap();
    assert!(ok_report.passed, "{}", ok_report.failure_summary());

    // 2. Rejects wrong value type on kv.get, wrong item type or missing entries on event_log.recent,
    // and immediate version shape on deferred kv.put.
    for (name, mocks) in [
        (
            "wrong_kv_value_type",
            json!({
                "par/a": {"deferred": true},
                "par/b": {"deferred": true},
                "read": {"found": true, "value": 42, "version": 1},
                "recent": {"entries": ["e1"], "summary": "ok"}
            }),
        ),
        (
            "deferred_put_with_version",
            json!({
                "par/a": {"version": 1},
                "par/b": {"deferred": true},
                "read": {"found": false, "value": null, "version": 0},
                "recent": {"entries": [], "summary": "ok"}
            }),
        ),
        (
            "recent_wrong_item_type",
            json!({
                "par/a": {"deferred": true},
                "par/b": {"deferred": true},
                "read": {"found": false, "value": null, "version": 0},
                "recent": {"entries": [42], "summary": "ok"}
            }),
        ),
        (
            "recent_non_array_entries",
            json!({
                "par/a": {"deferred": true},
                "par/b": {"deferred": true},
                "read": {"found": false, "value": null, "version": 0},
                "recent": {"entries": "not-a-list", "summary": "ok"}
            }),
        ),
        (
            "recent_missing_entries",
            json!({
                "par/a": {"deferred": true},
                "par/b": {"deferred": true},
                "read": {"found": false, "value": null, "version": 0},
                "recent": {"summary": "ok"}
            }),
        ),
    ] {
        let suite = Suite::parse(
            &json!({
                "schema": "afl/sim-suite@2",
                "scenario": "memory_strict_sim",
                "mocks_mode": "strict",
                "policy": {},
                "trust": {"owners": {}},
                "cases": [{
                    "name": name,
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": mocks,
                    "expect": {"status": "succeeded"}
                }]
            })
            .to_string(),
        )
        .unwrap();
        let report = suite.run(&compiled.ir, 1, false).pop().unwrap();
        assert!(
            !report.passed && report.failure_summary().contains("E0803"),
            "{name}: expected E0803 failure, got {}",
            report.failure_summary()
        );
    }
}

#[test]
fn memory_strict_sim_preserves_nested_optional_layers_for_kv_and_event_log() {
    let source = r#"afl 1
workflow nested_optional_memory {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory kv: KeyValue<Text, Optional<Text>> { scope: run, min_trust: TaskOutput }
  memory log: EventLog<Optional<Text>> { scope: run, min_trust: TaskOutput }
  step read = call kv.get(key: "k")
  step recent = call log.recent(limit: 10)
  step outcome = match read.value {
    some(inner) => {
      step nested = match inner {
        some(v) => { emit "some:" + v }
        none => { emit "present-inner-none" }
      }
      emit nested
    }
    none => { emit "outer-none" }
  }
  outputs {
    outcome: outcome
    summary: recent.summary
  }
}
"#;
    let compiled = afl_ir::compile("nested_optional_memory.afl", source).unwrap();

    for (name, read_mock, recent_entries, expected_outcome) in [
        (
            "present_inner_some",
            json!({"found": true, "value": {"some": {"some": "x"}}, "version": 1}),
            json!([{"some": "a"}, null]),
            "some:x",
        ),
        (
            "present_inner_none",
            json!({"found": true, "value": {"some": null}, "version": 1}),
            json!([null]),
            "present-inner-none",
        ),
        (
            "outer_none",
            json!({"found": false, "value": null, "version": 0}),
            json!([]),
            "outer-none",
        ),
    ] {
        let suite = Suite::parse(
            &json!({
                "schema": "afl/sim-suite@2",
                "scenario": "nested_optional_memory",
                "mocks_mode": "strict",
                "policy": {},
                "trust": {"owners": {}},
                "cases": [{
                    "name": name,
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read": read_mock,
                        "recent": {"entries": recent_entries, "summary": "ok"}
                    },
                    "expect": {"status": "succeeded", "outputs": {"outcome": expected_outcome, "summary": "ok"}}
                }]
            })
            .to_string(),
        )
        .unwrap();
        let report = suite.run(&compiled.ir, 1, false).pop().unwrap();
        assert!(report.passed, "case {name}: {}", report.failure_summary());
    }

    // Strict mode must reject a missing outer `some` wrapper on nested Optional kv.get.
    for (name, bad_read) in [
        (
            "missing_outer_some_layer",
            json!({"found": true, "value": {"some": "x"}, "version": 1}),
        ),
        (
            "bare_value_without_some_wrapper",
            json!({"found": true, "value": "x", "version": 1}),
        ),
    ] {
        let suite = Suite::parse(
            &json!({
                "schema": "afl/sim-suite@2",
                "scenario": "nested_optional_memory",
                "mocks_mode": "strict",
                "policy": {},
                "trust": {"owners": {}},
                "cases": [{
                    "name": name,
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read": bad_read,
                        "recent": {"entries": [], "summary": "ok"}
                    },
                    "expect": {"status": "succeeded"}
                }]
            })
            .to_string(),
        )
        .unwrap();
        let report = suite.run(&compiled.ir, 1, false).pop().unwrap();
        assert!(
            !report.passed && report.failure_summary().contains("E0803"),
            "case {name} should fail with E0803, got: {}",
            report.failure_summary()
        );
    }
}

#[test]
fn external_optional_inputs_and_some_expression_parity() {
    let source = r#"afl 1
workflow optional_parity {
  inputs {
    opt: Optional<Text>
    items: List<Optional<Text>>
  }
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory kv: KeyValue<Text, Text> { scope: run, min_trust: TaskOutput }
  step read = call kv.get(key: "k")
  outputs {
    input_matches: in.opt == some("x")
    mem_matches: read.value == some("x")
  }
}
"#;
    let compiled = afl_ir::compile("optional_parity.afl", source).unwrap();

    // External inputs use runtime's bare value / null representation (not {"some": ...}),
    // and both decoded inputs and strict kv.get values compare equal to `some("x")`.
    let suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "optional_parity",
            "mocks_mode": "strict",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [
                {
                    "name": "bare_input_and_mem_match_some",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {"opt": "x", "items": ["a", null]},
                    "mocks": {
                        "read": {"found": true, "value": {"some": "x"}, "version": 1}
                    },
                    "expect": {"status": "succeeded", "outputs": {"input_matches": true, "mem_matches": true}}
                },
                {
                    "name": "null_input_and_absent_mem",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {"opt": null, "items": [null]},
                    "mocks": {
                        "read": {"found": false, "value": null, "version": 0}
                    },
                    "expect": {"status": "succeeded", "outputs": {"input_matches": false, "mem_matches": false}}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    for report in suite.run(&compiled.ir, 1, false) {
        assert!(
            report.passed,
            "case {}: {}",
            report.name,
            report.failure_summary()
        );
    }

    // Permissive mode must normalize bare kv.get values (including nested Optional<Text>)
    // into the runtime Optional representation so `== some(...)` matches the live reducer.
    let nested_source = r#"afl 1
workflow permissive_kv_parity {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory kv: KeyValue<Text, Text> { scope: run, min_trust: TaskOutput }
  memory nested_kv: KeyValue<Text, Optional<Text>> { scope: run, min_trust: TaskOutput }
  step read_plain = call kv.get(key: "k")
  step read_nested = call nested_kv.get(key: "nk")
  outputs {
    plain_matches: read_plain.value == some("x")
    nested_matches: read_nested.value == some(some("y"))
    nested_some_none: read_nested.value == some(none)
  }
}
"#;
    let nested_compiled = afl_ir::compile("permissive_kv_parity.afl", nested_source).unwrap();
    let permissive_suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "permissive_kv_parity",
            "mocks_mode": "permissive",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [
                {
                    "name": "bare_plain_and_nested_values_normalize_to_some",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read_plain": {"found": true, "value": "x", "version": 1},
                        "read_nested": {"found": true, "value": "y", "version": 2}
                    },
                    "expect": {"status": "succeeded", "outputs": {"plain_matches": true, "nested_matches": true, "nested_some_none": false}}
                },
                {
                    "name": "outer_wrapped_inner_null_normalizes_to_some_none",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read_plain": {"found": true, "value": {"some": "x"}, "version": 1},
                        "read_nested": {"found": true, "value": {"some": null}, "version": 3}
                    },
                    "expect": {"status": "succeeded", "outputs": {"plain_matches": true, "nested_matches": false, "nested_some_none": true}}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    for report in permissive_suite.run(&nested_compiled.ir, 1, false) {
        assert!(
            report.passed,
            "permissive case {}: {}",
            report.name,
            report.failure_summary()
        );
    }

    // Type-aware permissive kv.get normalization for a record whose sole field is named `some`
    // (and Optional<record>): bare `{"some": "r"}` must not be misclassified as an invalid wrapper.
    let some_record_ty = json!({
        "kind": "record",
        "value": { "some": { "kind": "scalar", "value": "Text" } }
    });
    let opt_some_record_ty = json!({
        "kind": "optional",
        "value": some_record_ty
    });
    let kv_operands = json!({
        "operation": "@std/memory@1.kv.get@1",
        "result_type": null
    });
    let empty_args = crate::Object::new();

    let bare_rec = super::output(
        json!({"found": true, "value": {"some": "r"}, "version": 1}),
        &empty_args,
        &kv_operands,
        Some(&some_record_ty),
        "read_rec",
        crate::Mode::Permissive,
    )
    .expect("bare record with sole `some` field must be accepted in permissive mode");
    assert_eq!(
        bare_rec,
        json!({"found": true, "value": {"some": {"some": "r"}}, "version": 1})
    );

    let wrapped_rec = super::output(
        json!({"found": true, "value": {"some": {"some": "r"}}, "version": 2}),
        &empty_args,
        &kv_operands,
        Some(&some_record_ty),
        "read_rec",
        crate::Mode::Permissive,
    )
    .expect("wrapped record with sole `some` field must be accepted in permissive mode");
    assert_eq!(
        wrapped_rec,
        json!({"found": true, "value": {"some": {"some": "r"}}, "version": 2})
    );

    let bare_opt_rec = super::output(
        json!({"found": true, "value": {"some": "z"}, "version": 3}),
        &empty_args,
        &kv_operands,
        Some(&opt_some_record_ty),
        "read_opt_rec",
        crate::Mode::Permissive,
    )
    .expect("bare Optional<{ some: Text }> must normalize recursively");
    assert_eq!(
        bare_opt_rec,
        json!({"found": true, "value": {"some": {"some": {"some": "z"}}}, "version": 3})
    );

    let wrapped_opt_rec = super::output(
        json!({"found": true, "value": {"some": {"some": "z"}}, "version": 4}),
        &empty_args,
        &kv_operands,
        Some(&opt_some_record_ty),
        "read_opt_rec",
        crate::Mode::Permissive,
    )
    .expect("outer-wrapped Optional<{ some: Text }> must normalize recursively");
    assert_eq!(
        wrapped_opt_rec,
        json!({"found": true, "value": {"some": {"some": {"some": "z"}}}, "version": 4})
    );

    let some_none_opt_rec = super::output(
        json!({"found": true, "value": {"some": null}, "version": 5}),
        &empty_args,
        &kv_operands,
        Some(&opt_some_record_ty),
        "read_opt_rec",
        crate::Mode::Permissive,
    )
    .expect("some(none) Optional<{ some: Text }> must stay {\"some\": null}");
    assert_eq!(
        some_none_opt_rec,
        json!({"found": true, "value": {"some": null}, "version": 5})
    );

    // Permissive EventLog<Optional<Text>> recent entries must normalize bare optional items
    // so comparing an entry against `some("x")` matches the live reducer.
    let log_source = r#"afl 1
workflow permissive_log_parity {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory log: EventLog<Optional<Text>> { scope: run, min_trust: TaskOutput }
  step recent = call log.recent(limit: 5)
  step has_x = for entry in recent.entries acc found: Bool = false with (max_items: 5) {
    emit found || entry == some("x")
  }
  outputs {
    has_x: has_x
  }
}
"#;
    let log_compiled = afl_ir::compile("permissive_log_parity.afl", log_source).unwrap();
    let log_suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "permissive_log_parity",
            "mocks_mode": "permissive",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [
                {
                    "name": "bare_optional_event_log_entry_matches_some",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "recent": {"entries": ["x", null], "summary": "ok"}
                    },
                    "expect": {"status": "succeeded", "outputs": {"has_x": true}}
                },
                {
                    "name": "omitted_entries_defaults_to_empty_list",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "recent": {"summary": "empty"}
                    },
                    "expect": {"status": "succeeded", "outputs": {"has_x": false}}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    for report in log_suite.run(&log_compiled.ir, 1, false) {
        assert!(
            report.passed,
            "permissive event_log case {}: {}",
            report.name,
            report.failure_summary()
        );
    }

    // Permissive kv.get mocks that omit `found` must populate deterministic `found` so
    // workflows reading `read.found` simulate identically to the live reducer.
    let kv_found_source = r#"afl 1
workflow permissive_kv_found_parity {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  memory kv: KeyValue<Text, Text> { scope: run, min_trust: TaskOutput }
  step read = call kv.get(key: "k")
  outputs {
    found: read.found,
    matched: read.value == some("x")
  }
}
"#;
    let kv_found_compiled =
        afl_ir::compile("permissive_kv_found_parity.afl", kv_found_source).unwrap();
    let kv_found_suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "permissive_kv_found_parity",
            "mocks_mode": "permissive",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [
                {
                    "name": "omitted_found_with_value_defaults_true",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read": {"version": 1, "value": "x"}
                    },
                    "expect": {"status": "succeeded", "outputs": {"found": true, "matched": true}}
                },
                {
                    "name": "omitted_found_without_value_defaults_false",
                    "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                    "inputs": {},
                    "mocks": {
                        "read": {"version": 0}
                    },
                    "expect": {"status": "succeeded", "outputs": {"found": false, "matched": false}}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    for report in kv_found_suite.run(&kv_found_compiled.ir, 1, false) {
        assert!(
            report.passed,
            "permissive kv.get found case {}: {}",
            report.name,
            report.failure_summary()
        );
    }

    // Memory mocks returning RFC 3339 Timestamp strings must normalize to runtime
    // integer milliseconds so equality against a Timestamp workflow input matches
    // for both kv.get and event_log.recent (permissive and strict).
    let ts_source = r#"afl 1
workflow memory_timestamp_parity {
  limits { max_active_wall: 5m, max_wall: 5m, max_cost_usd: 1 }
  inputs { target: Timestamp }
  memory kv: KeyValue<Text, Timestamp> { scope: run, min_trust: TaskOutput }
  memory log: EventLog<Timestamp> { scope: run, min_trust: TaskOutput }
  step read = call kv.get(key: "ts")
  step recent = call log.recent(limit: 5)
  step log_matched = for entry in recent.entries acc ok: Bool = false with (max_items: 5) {
    emit ok || entry == in.target
  }
  outputs {
    kv_matched: read.value == some(in.target),
    log_matched: log_matched
  }
}
"#;
    let ts_compiled = afl_ir::compile("memory_timestamp_parity.afl", ts_source).unwrap();
    for (mocks_mode, kv_val) in [
        ("permissive", json!("2026-01-01T00:00:00Z")),
        ("strict", json!({"some": "2026-01-01T00:00:00Z"})),
    ] {
        let ts_suite = Suite::parse(
            &json!({
                "schema": "afl/sim-suite@2",
                "scenario": "memory_timestamp_parity",
                "mocks_mode": mocks_mode,
                "policy": {},
                "trust": {"owners": {}},
                "cases": [{
                    "name": format!("{mocks_mode}_rfc3339_matches_timestamp_input"),
                    "run_meta": {
                        "started_by": "principal:tester",
                        "start_time": "2026-01-01T00:00:00Z"
                    },
                    "inputs": {"target": "2026-01-01T00:00:00Z"},
                    "mocks": {
                        "read": {"found": true, "value": kv_val, "version": 1},
                        "recent": {"entries": ["2026-01-01T00:00:00Z"], "summary": "ok"}
                    },
                    "expect": {
                        "status": "succeeded",
                        "outputs": {"kv_matched": true, "log_matched": true}
                    }
                }]
            })
            .to_string(),
        )
        .unwrap();
        for report in ts_suite.run(&ts_compiled.ir, 1, false) {
            assert!(
                report.passed,
                "timestamp parity case {}: {}",
                report.name,
                report.failure_summary()
            );
        }
    }

    // Permissive kv.get must tag bare union values (and recursively normalize nested unions)
    // using the runtime union representation.
    let int_ty = json!({"kind": "scalar", "value": "Int"});
    let text_ty = json!({"kind": "scalar", "value": "Text"});
    let union_ty = json!({"kind": "union", "value": [int_ty, text_ty]});
    let union_list_ty = json!({"kind": "list", "value": union_ty});
    let bare_union = super::output(
        json!({"found": true, "value": "x", "version": 6}),
        &empty_args,
        &kv_operands,
        Some(&union_ty),
        "read_union",
        crate::Mode::Permissive,
    )
    .expect("bare union in permissive kv.get must be tagged");
    assert_eq!(
        bare_union,
        json!({"found": true, "value": {"some": {"type": text_ty, "value": "x"}}, "version": 6})
    );
    let nested_union = super::output(
        json!({"found": true, "value": [42, {"type": text_ty, "value": "y"}], "version": 7}),
        &empty_args,
        &kv_operands,
        Some(&union_list_ty),
        "read_union_list",
        crate::Mode::Permissive,
    )
    .expect("nested bare and tagged unions in permissive kv.get must normalize");
    assert_eq!(
        nested_union,
        json!({
            "found": true,
            "value": {"some": [
                {"type": int_ty, "value": 42},
                {"type": text_ty, "value": "y"}
            ]},
            "version": 7
        })
    );

    // External Optional<Text> input must reject runtime-wrapped {"some": "x"} just like afl-engine.
    let bad_suite = Suite::parse(
        &json!({
            "schema": "afl/sim-suite@2",
            "scenario": "optional_parity",
            "mocks_mode": "strict",
            "policy": {},
            "trust": {"owners": {}},
            "cases": [{
                "name": "wrapped_external_optional_rejected",
                "run_meta": {"started_by": "principal:tester", "start_time": "2026-01-01T00:00:00Z"},
                "inputs": {"opt": {"some": "x"}, "items": []},
                "mocks": {
                    "read": {"found": false, "value": null, "version": 0}
                },
                "expect": {"status": "succeeded"}
            }]
        })
        .to_string(),
    )
    .unwrap();
    let report = bad_suite.run(&compiled.ir, 1, false).pop().unwrap();
    assert!(
        !report.passed && report.failure_summary().contains("E0803"),
        "wrapped external Optional<Text> must fail with E0803, got: {}",
        report.failure_summary()
    );
}
