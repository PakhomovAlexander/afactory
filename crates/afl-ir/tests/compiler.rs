use std::collections::{BTreeMap, BTreeSet};

use afl_ir::{Compilation, OwnerGroups, Trust, compile, compile_with_owners};

const MISSING: &str = include_str!("fixtures/missing-authorized-choices.afl");
const QUICKSTART: &str = include_str!("../../afl-lang/tests/fixtures/quickstart.afl");

fn verify(source: &str) -> Compilation {
    compile("test.afl", source).unwrap_or_else(|error| panic!("{error:#?}"))
}

fn reject(source: &str, expected: &str) {
    let diagnostics = compile("test.afl", source).unwrap_err();
    assert_eq!(
        diagnostics.diagnostics[0].code, expected,
        "{diagnostics:#?}"
    );
}

#[test]
fn step_hook_memory_writes_require_an_unbarriered_target() {
    let source = r#"afl 1
subflow ready() -> Bool { emit true }
workflow hook_write {
  inputs { items: List<Text> }
  limits { max_active_wall: 1h, max_wall: 1h }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  hook record EVENT(target: TARGET) for hook_write {
    step append = call log.append_entry(idempotency_key: frame_key(), entry: "seen", timeout: 1s)
  }
  REGION
  step outside = call ready()
}
"#;
    for event in ["on_step_start", "on_step_complete", "on_error"] {
        for region in [
            "step batch = parallel(max_concurrency: 2) {\n  work: call ready()\n  peer: call ready()\n}",
            "step batch = parallel(max_concurrency: 2) {\n  work: optional(grace: 1s) call ready()\n  peer: call ready()\n}",
            "step batch = for_each item in in.items with (max_items: 2, parallel: 2) {\n  step work = call ready()\n  yield work\n}",
        ] {
            let source = source.replace("EVENT", event).replace("REGION", region);
            reject(&source.replace("TARGET", "work"), "E0407");
            verify(&source.replace("TARGET", "outside"));
        }
    }
}

#[test]
fn step_hook_guards_taint_the_same_continuation_as_require() {
    let source = r#"afl 1
subflow ready() -> Bool { emit true }
workflow hook_guard {
  inputs { proceed: Bool, divisor: Int }
  limits { max_active_wall: 5m, max_wall: 5m }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: VerifiedOp }
  HOOK
  step work = call ready()
  GUARD
  step write = call kv.put(key: "k", value: "trusted", timeout: 1s)
  step later = call ready()
}
"#;
    let require = r#"require in.proceed else cancel("stop")"#;
    reject(
        &source.replace("HOOK", "").replace("GUARD", require),
        "E0401",
    );
    for event in ["on_step_start", "on_step_complete"] {
        let hook =
            |target| format!("hook gate {event}(target: {target}) for hook_guard {{ {require} }}");
        let source = source.replace("GUARD", "");
        reject(&source.replace("HOOK", &hook("work")), "E0401");
        verify(&source.replace("HOOK", &hook("later")));
    }

    let forward = source
        .replace("HOOK", "")
        .replace("GUARD", "")
        .replace(
            "step work = call ready()",
            r#"step work = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }"#,
        )
        .replace(
            "  step later = call ready()",
            "  step later = call ready()\n  hook gate on_exhaust(target: work) for hook_guard { GUARD }",
        );
    reject(&forward.replace("GUARD", require), "E0401");
    verify(&forward.replace("GUARD", r#"require true else cancel("stop")"#));
    reject(&forward.replace("GUARD", "let n = 1 / in.divisor"), "E0401");
    verify(&forward.replace("GUARD", "let n = in.divisor"));
}

#[test]
fn forward_exhaust_hook_checks_nested_memory_bindings_by_path() {
    let hook = "local/hook";
    for operands in [
        serde_json::json!({ "memory": "local/kv" }),
        serde_json::json!({ "memory": [{ "path": "local/kv" }] }),
    ] {
        let opcodes = [("local/hook/read", &operands)];
        assert!(afl_ir::Ir::exhaust_hook_captures_bound(
            hook,
            opcodes,
            |path| path == "local/kv"
        ));
        assert!(!afl_ir::Ir::exhaust_hook_captures_bound(
            hook,
            opcodes,
            |_| false
        ));
        for missing in ["kv", "other/kv"] {
            assert!(!afl_ir::Ir::exhaust_hook_captures_bound(
                hook,
                opcodes,
                |path| path == missing
            ));
        }
    }
}

#[test]
fn forward_exhaust_hook_checks_literal_named_record_fields() {
    let compiled = verify(
        r#"afl 1
workflow exhaust_capture {
  let early = 1
  step work = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }
  hook remember on_exhaust(target: work) for exhaust_capture {
    let r = { literal: early }
  }
}
"#,
    );
    let opcodes = || {
        compiled
            .ir
            .opcodes
            .iter()
            .map(|op| (op.path.as_str(), &op.operands))
    };
    assert!(afl_ir::Ir::exhaust_hook_captures_bound(
        "remember",
        opcodes(),
        |path| path == "early"
    ));
    assert!(!afl_ir::Ir::exhaust_hook_captures_bound(
        "remember",
        opcodes(),
        |_| false
    ));
}

#[test]
fn enclosing_exhaust_hooks_check_revise_arms() {
    let source = r#"afl 1
workflow arm_exhaust {
  inputs { proceed: Bool }
  policy { items: List<Text> }
  limits { max_active_wall: 1m, max_wall: 1m }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: VerifiedOp }
  REGION
  step write = call kv.put(key: "k", value: "trusted", timeout: 1s)
}
"#;
    let hook = "hook gate on_exhaust(target: work) for arm_exhaust { HOOK_BODY }";
    let revise = r#"revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }"#;
    let write = r#"step append = call log.append_entry(idempotency_key: frame_key(), entry: "seen", timeout: 1s)"#;
    verify(
        &source
            .replace("REGION", &format!("{hook}\n  step work = {revise}"))
            .replace("HOOK_BODY", write),
    );
    for region in [
        format!("step batch = parallel(max_concurrency: 2) {{ work: {revise} }}"),
        format!(
            "step batch = parallel(max_concurrency: 2) {{ work: optional(grace: 1s) {revise} }}"
        ),
        format!(
            "step batch = for_each item in policy.items with (max_items: 2, parallel: 2) {{\n  step work = {revise}\n  yield work.count\n}}"
        ),
    ] {
        let guard = r#"require in.proceed else cancel("stop")"#;
        let earlier = source.replace("REGION", &format!("{hook}\n  {region}"));
        reject(&earlier.replace("HOOK_BODY", write), "E0407");
        reject(&earlier.replace("HOOK_BODY", guard), "E0401");
        verify(&earlier.replace("HOOK_BODY", "let witness = true"));
        // A hook declared later fires only for a loop in its own block.
        let later = source.replace("REGION", &format!("{region}\n  {hook}"));
        for body in [write, guard, "let witness = true"] {
            verify(&later.replace("HOOK_BODY", body));
        }
    }
}

#[test]
fn trusted_step_hook_guards_preserve_trust_for_later_writes() {
    let source = r#"afl 1
subflow ready() -> Bool { emit true }
workflow hook_guard {
  inputs { enabled: Bool }
  policy { allowed: Bool }
  limits { max_active_wall: 5m, max_wall: 5m }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: VerifiedOp }
  hook gate EVENT(FILTER) for hook_guard {
    require policy.allowed else cancel("stop")
  }
  step work = call ready()
  step write = call kv.put(key: "k", value: "trusted", timeout: 1s)
}
"#;
    for event in ["on_step_start", "on_step_complete"] {
        let source = source.replace("EVENT", event);
        verify(&source.replace("FILTER", ""));
        verify(&source.replace("FILTER", "true"));
        reject(&source.replace("FILTER", "in.enabled"), "E0401");
    }
}

#[test]
fn inline_approval_completion_hook_guards_the_consuming_call() {
    let source = r#"afl 1
import "@af/bench@1" as bench
workflow approval_guard {
  policy { allowed_metrics: List<Identifier> }
  inputs { proceed: Bool, metric: Identifier within policy.allowed_metrics }
  limits { max_active_wall: 1m, max_wall: 2m }
  HOOK
  step observed = call bench.run_suite@1(
    repo_ref: "acme/repo"
    branch: "main"
    metric: in.metric
    timeout: 1s
  ) with approval(policy.owners, quorum: 1, exclude: [run.started_by], expires: 1s)
}
"#;
    verify(&source.replace("HOOK", ""));
    reject(
        &source.replace(
            "HOOK",
            r#"hook gate on_step_complete() for approval_guard { require in.proceed else cancel("stop") }"#,
        ),
        "E0401",
    );
}

#[test]
fn step_hooks_inside_hooks_do_not_conflict_with_concurrent_steps() {
    let source = r#"afl 1
subflow ready() -> Bool { emit true }
workflow nested_hook_write {
  inputs { items: List<Text> }
  limits { max_active_wall: 1m, max_wall: 1m }
  memory log : EventLog<Text> { scope: run, min_trust: Untrusted }
  hook outer on_step_start(target: go) for nested_hook_write {
    hook unused on_step_complete(target: work) for nested_hook_write {
      step append = call log.append_entry(idempotency_key: frame_key(), entry: "seen", timeout: 1s)
    }
    step batch = for_each item in in.items with (max_items: 2, parallel: 2) {
      step work = call ready()
      yield work
    }
  }
  step go = call ready()
}
"#;
    verify(source);
    reject(&source.replace("entry: \"seen\"", "entry: true"), "E0201");
}

#[test]
fn annotated_tuple_resolves_empty_literals() {
    let artifact = verify(
        r#"afl 1
workflow empty_tuple {
  let pair: (List<Int>, Optional<Text>) = ([], none)
}
"#,
    );
    assert_eq!(
        artifact.ir.opcodes[0].operands["ty"],
        serde_json::json!({
            "kind": "tuple",
            "value": [
                {"kind": "list", "value": {"kind": "scalar", "value": "Int"}},
                {"kind": "optional", "value": {"kind": "scalar", "value": "Text"}}
            ]
        })
    );
}

#[test]
fn empty_tuple_literal_selects_a_unique_union_member() {
    let source = r#"afl 1
workflow union_tuple {
  let pair: (List<Int>, Bool) | Text = ([], true)
}
"#;
    let artifact = verify(source);
    let value = &artifact.ir.opcodes[0].operands;
    assert_eq!(
        value["expression"]["coerce"]["from"],
        value["ty"]["value"][0]
    );
    reject(&source.replace("| Text", "| (List<Text>, Bool)"), "E0201");
    reject(
        &source.replace(
            "  let pair: (List<Int>, Bool) | Text = ([], true)",
            "  let inferred = ([], true)\n  let pair: (List<Int>, Bool) | Text = inferred",
        ),
        "E0201",
    );
}

#[test]
fn annotation_preserves_the_inferred_type_of_empty_indexing() {
    let artifact = verify(
        r#"afl 1
workflow empty_index {
  let inferred = [][0]
  let x: Int = [][0]
}
"#,
    );
    let ops = &artifact.ir.opcodes;
    assert_eq!(ops[0].operands["ty"], serde_json::json!({"kind": "empty"}));
    assert_eq!(ops[0].operands, ops[1].operands);
}

#[test]
fn union_comparisons_coerce_the_right_operand_in_both_orders() {
    let artifact = verify(
        r#"afl 1
workflow union_compare {
  inputs { a: Text | Int, b: Int | Text }
  let eq_ab = in.a == in.b
  let eq_ba = in.b == in.a
  let ne_ab = in.a != in.b
  let ne_ba = in.b != in.a
}
"#,
    );
    for (path, op, lhs, rhs) in [
        ("eq_ab", "eq", "in.a", "in.b"),
        ("eq_ba", "eq", "in.b", "in.a"),
        ("ne_ab", "ne", "in.a", "in.b"),
        ("ne_ba", "ne", "in.b", "in.a"),
    ] {
        let opcode = artifact
            .ir
            .opcodes
            .iter()
            .find(|op| op.path == path)
            .unwrap();
        let expression = &opcode.operands["expression"];
        assert_eq!(expression["binary"], op);
        assert_eq!(expression["lhs"]["ref"], lhs);
        assert_eq!(expression["rhs"]["coerce"]["expression"]["ref"], rhs);
    }
}

#[test]
fn only_fallible_union_coercions_taint_the_continuation() {
    for (target, trust) in [
        (
            "List<Int | Text> | List<Int | Identifier> | Bool",
            "Untrusted",
        ),
        ("List<Int | Text> | Bool", "Top"),
        ("List<Int> | List<Int | Text> | Bool", "Top"),
    ] {
        let artifact = verify(&format!(
            r#"afl 1
workflow coercion_trust {{
  inputs {{ raw: List<Int> | Bool }}
  let selected = branch true {{
    true => {{
      let widened: {target} = in.raw
      emit true
    }}
    else => {{ emit false }}
  }}
  let later = true
  outputs {{ continued: later }}
}}
"#
        ));
        assert_eq!(artifact.ir.outputs[0]["value"]["trust"], trust);
    }
}

#[test]
fn widening_an_empty_reference_preserves_continuation_trust() {
    for (empty, target) in [("none", "Optional<Int | Text>"), ("[]", "List<Int | Text>")] {
        let artifact = verify(&format!(
            r#"afl 1
workflow empty_coercion_trust {{
  inputs {{ flag: Bool }}
  let n = branch in.flag {{
    true => {{ emit {empty} }}
    else => {{ emit {empty} }}
  }}
  let widened: {target} = n
  let later = true
  outputs {{ continued: later }}
}}
"#
        ));
        assert_eq!(artifact.ir.outputs[0]["value"]["trust"], "Top", "{empty}");
    }
}

#[test]
fn branch_literals_follow_git_name_rules() {
    let source = r#"afl 1
import "@af/git@1" as git
workflow branch_names {
  let branch_name: git.Branch = "feature/-v1"
}
"#;
    verify(source);
    for name in ["HEAD", "-feature"] {
        reject(&source.replace("feature/-v1", name), "E0201");
    }
}

fn tagged() -> String {
    MISSING.replace(
        "choice: [\"ok\"]",
        "choice: [\"ok\"], authorized_choices: [\"ok\"]",
    )
}

#[test]
fn missing_authorized_choices_edit_is_byte_exact_and_recompiles() {
    let document = compile("example.afl", MISSING).unwrap_err();
    let document = serde_json::to_value(document).unwrap();
    let diagnostic = &document["diagnostics"][0];
    assert_eq!(diagnostic["code"], "E0506");
    assert_eq!(diagnostic["primary_span"]["line"], 14);
    let start = diagnostic["primary_span"]["byte_start"].as_u64().unwrap() as usize;
    let end = diagnostic["primary_span"]["byte_end"].as_u64().unwrap() as usize;
    assert_eq!(&MISSING[start..end], "[\"ok\"]");
    let fix = &diagnostic["fixes"][0];
    assert_eq!(fix["requires_source_digest"], document["source_digest"]);
    let edit = &fix["edits"][0];
    assert_eq!(edit["byte_start"], end);
    assert_eq!(edit["byte_end"], end);
    let mut fixed = MISSING.to_owned();
    fixed.insert_str(end, edit["replacement"].as_str().unwrap());
    assert_eq!(fixed, tagged());
    verify(&fixed);
}

#[test]
fn deterministic_quickstart_with_stable_approval_paths_and_exact_business_arguments() {
    let artifact = verify(QUICKSTART);
    let ir = serde_json::to_value(&artifact.ir).unwrap();
    let altered = verify(&format!("// Unicode résumé\n{QUICKSTART}"));
    assert_eq!(ir, serde_json::to_value(altered.ir).unwrap());
    assert_ne!(
        artifact.source_map.source_digest,
        altered.source_map.source_digest
    );
    let find = |path: &str| {
        ir["opcodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["path"] == path)
            .unwrap()
    };
    let decision = &find("merged/approval")["operands"];
    let binding = &decision["consumer_binding"];
    assert_eq!(binding["op_id"], "@af/git@1.merge@1");
    assert_eq!(binding["args"].as_object().unwrap().len(), 7);
    assert_eq!(
        binding["args"]["base_sha"]["expression"]["ref"],
        "diff.base_sha"
    );
    assert_eq!(
        binding["args"]["review_summary"]["expression"]["member"][1],
        "summary"
    );
    assert_eq!(
        decision["authorized_choices"],
        serde_json::json!(["approve"])
    );
    assert_eq!(find("merged/approval/require")["op"], "require");
    assert_eq!(find("diff")["operands"]["timing"]["timeout_ms"], 120000);
    assert_eq!(find("report")["operands"]["harness"], "afl-harness@1");
    assert_eq!(
        artifact.source_map.spans.len(),
        ir["opcodes"].as_array().unwrap().len()
    );
}

#[test]
fn defaults_and_agent_run_sugar_resolve_to_the_same_ir() {
    let explicit = QUICKSTART
        .replace(
            "import \"@af/git@1\" as git",
            "import \"@af/git@1\" as git\nimport \"@std/agent@1\" as agents",
        )
        .replace("defaults @af/git@1 {\n  timeout: 2m\n  retries: 2\n}\n", "")
        .replace(
            "head_sha: in.head_sha)",
            "head_sha: in.head_sha, timeout: 120s, retries: 2)",
        )
        .replace(
            "review_summary: report.summary",
            "review_summary: report.summary\n    timeout: 120s\n    retries: 2",
        )
        .replace("agent.run(agent:", "call agents.run@1(agent:");
    assert_eq!(
        verify(QUICKSTART).ir.ir_digest,
        verify(&explicit).ir.ir_digest
    );
}

#[test]
fn rejects_discarded_agent_result_and_privileged_branch() {
    let source = r#"afl 1
import "@af/git@1" as git
workflow privileged_effect {
  inputs { user_flag: Bool }
  limits {
    max_active_wall: 5m
    max_wall: 5m
    max_cost_usd: 1
  }
  agent worker {
    provider: env.local
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    max_tokens: 100
    on_overflow: fail
  }
  step go = call git.tag@1(repo: "trusted/repo", sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", timeout: 2m)
}"#;
    verify(source);
    let discarded = source.replace(
        "  step go",
        "  step unused = agent.run(agent: worker, context: ctx)\n  step go",
    );
    reject(&discarded, "E0401");
    let branch = source
        .replace(
            "  step go",
            "  branch in.user_flag {\n    true => {\n      step go",
        )
        .replace("timeout: 2m)\n}", "timeout: 2m)\n    }\n  }\n}");
    let pure = source.replace("  step go", "  let label = branch in.user_flag {\n    true => { emit \"a\" }\n    else => { emit \"b\" }\n  }\n  step go");
    verify(&pure);
    let cancelled = source.replace("  step go", "  branch in.user_flag {\n    true => {\n      require false else cancel(\"declined\")\n    }\n  }\n  step go");
    reject(&cancelled, "E0401");
    reject(&branch, "E0401");
}

#[test]
fn rejects_changed_arguments_reject_choice_and_double_spend() {
    let tagged = tagged();
    reject(
        &tagged.replace(
            "sha: in.target_sha",
            "sha: \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        ),
        "E0506",
    );
    reject(
        &tagged.replace("require approve is \"ok\"", "require approve is \"no\""),
        "E0506",
    );
    reject(&tagged.replace("  outputs", "  step again = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 2m)\n  outputs"), "E0501");
    reject(&tagged.replace("  step go", "  branch true {\n    true => {\n      step once = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 2m)\n    }\n  }\n  step go"), "E0501");
    reject(&tagged.replace("  step go", "  step wrapped = revise(initial: {}, max_iterations: 2, on_exhaust: emit_state) state {\n    step once = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 2m)\n    break {}\n  }\n  step go"), "E0502");
}

#[test]
fn overlapping_groups_need_distinct_signers() {
    let source = tagged().replace(
        "quorum: 1 of policy.owners",
        "quorum: 1 of policy.owners, require: [policy.security]",
    );
    let mut owners: OwnerGroups = BTreeMap::from([
        ("owners".into(), BTreeSet::from(["alice".into()])),
        ("security".into(), BTreeSet::from(["alice".into()])),
    ]);
    let result = compile_with_owners("test.afl", &source, Some(&owners)).unwrap_err();
    assert_eq!(result.diagnostics[0].code, "E0503");
    owners.get_mut("owners").unwrap().insert("bob".into());
    compile_with_owners("test.afl", &source, Some(&owners)).unwrap();
}

#[test]
fn approval_exclusions_must_be_verified_and_cover_the_target() {
    reject(
        &QUICKSTART.replace("[diff.contributors]", "[in.repo]"),
        "E0507",
    );
    reject(&QUICKSTART.replace("[diff.contributors]", "[]"), "E0503");
}

#[test]
fn autoresearch_blueprint_compiles_with_memory_and_bench_pool() {
    let design = include_str!("../../../docs/design/afl-v1/scenarios/autoresearch.afl");
    let fixture = include_str!("../../afl-lang/tests/fixtures/autoresearch.afl");
    assert_eq!(
        fixture, design,
        "autoresearch fixture must stay byte-identical to docs/design/afl-v1/scenarios/autoresearch.afl"
    );
    let compilation = compile("docs/design/afl-v1/scenarios/autoresearch.afl", design)
        .expect("autoresearch blueprint should compile");
    assert_eq!(compilation.ir.workflow_id, "autoresearch_loop");
    let memory_ops = compilation
        .ir
        .opcodes
        .iter()
        .filter(|op| op.op == "memory")
        .count();
    assert_eq!(memory_ops, 2);
    let placed_ops = compilation
        .ir
        .opcodes
        .iter()
        .filter(|op| op.operands["placement"] == "env.bench_pool")
        .count();
    assert_eq!(placed_ops, 3);
}

#[test]
fn issue_free_open_pr_requires_exclusions_for_the_exact_candidate() {
    let source = include_str!("../../afl-lang/tests/fixtures/autoresearch.afl");
    reject(
        &source.replace("candidate.contributors, run.started_by", "run.started_by"),
        "E0503",
    );
    let (prefix, suffix) = source.split_once("step candidate =").unwrap();
    let wrong_subject = suffix.replacen(
        "head_sha: search.best_patch_sha",
        "head_sha: baseline.resolved_commit",
        1,
    );
    reject(&format!("{prefix}step candidate ={wrong_subject}"), "E0503");
}

#[test]
fn deferrals_and_unknown_operations_fail_closed() {
    reject(
        include_str!("../../afl-lang/tests/fixtures/parquet-etl.afl"),
        "E0901",
    );
    verify(include_str!(
        "../../afl-lang/tests/fixtures/podcast-episode.afl"
    ));
    reject(
        "afl 1\nimport \"@std/control@1\" as control\nworkflow caller {\n  step child = call control.spawn_subrun@1()\n}",
        "E0201",
    );
    reject(
        &tagged().replace("timeout: 2m", "timeout: 2m, execution_mode: suspend_wait"),
        "E0702",
    );
    reject(&tagged().replace("git.tag@1", "git.unknown@1"), "E0201");
    reject(
        &QUICKSTART.replace("ReviewReport", "UnknownSchema"),
        "E0201",
    );
    reject(
        &QUICKSTART.replace("report.blockers", "report.nonexistent"),
        "E0201",
    );
}

#[test]
fn calendar_import_requires_the_supported_version_and_valid_syntax() {
    let source = "afl 1\nimport \"@af/calendar@1\" as cal\nworkflow calendar_flow {}";
    reject(&source.replace("@af/calendar@1", "@af/calendar@2"), "E0102");
    reject(source.strip_suffix('}').unwrap(), "E0101");
}

#[test]
fn subflows_and_within_overloads_are_typed() {
    let source = r#"afl 1
subflow identity(x: Text) -> Text {
  emit x
}
workflow supported_names {
  policy {
    prefixes: List<Uri>
    people: List<Principal>
  }
  inputs {
    url: Uri within policy.prefixes
    person: Principal
    participants: List<Principal>
  }
  step result = call identity(x: "typed")
  let match_url = in.url within policy.prefixes
  let match_one = in.person within policy.people
  let match_list = in.participants within policy.people
  outputs { result: result, url: match_url, one: match_one, list: match_list }
}"#;
    let artifact = verify(source);
    let ops = serde_json::to_value(artifact.ir).unwrap()["opcodes"]
        .as_array()
        .unwrap()
        .clone();
    let body = ops
        .iter()
        .filter_map(|op| op["operands"]["expression"]["binary"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        body,
        ["within_uri_prefix", "within_member", "within_subset"]
    );
    reject(
        &source.replace("policy.prefixes\n", "policy.people\n"),
        "E0201",
    );
}

#[test]
fn subflow_emits_use_the_declared_result_type() {
    let artifact = verify(
        r#"afl 1
subflow names() -> List<Int> {
  emit []
}
subflow as_text(x: Identifier | Text) -> Text {
  emit branch true {
    true => { emit x }
    else => { emit "fallback" }
  }
}
workflow subflow_results {
  inputs { raw: Identifier | Text }
  limits { max_active_wall: 1m, max_wall: 1m }
  step listed = call names()
  step converted = call as_text(x: in.raw)
  outputs { list_out: listed, text_out: converted }
}
"#,
    );
    let emit = |path: &str| {
        &artifact
            .ir
            .opcodes
            .iter()
            .find(|op| op.path == path && op.op == "emit")
            .unwrap()
            .operands
    };
    let int_list = serde_json::json!({"kind": "list", "value": {"kind": "scalar", "value": "Int"}});
    let text = serde_json::json!({"kind": "scalar", "value": "Text"});
    assert_eq!(emit("listed/$exit")["ty"], int_list);
    let branch = emit("converted/$exit");
    assert_eq!(branch["ty"], text);
    let arms = branch["expression"]["dispatch"].as_array().unwrap();
    let nested = arms.iter().find(|op| op["op"] == "emit").unwrap();
    assert_eq!(nested["operands"]["expression"]["coerce"]["type"], text);
    assert_eq!(artifact.ir.outputs[0]["value"]["ty"], int_list);
    assert_eq!(artifact.ir.outputs[1]["value"]["ty"], text);
}

#[test]
fn resource_checks_include_retries_grace_and_decision_expiry() {
    reject(
        &QUICKSTART.replace("max_wall: 26h", "max_wall: 24h"),
        "E0701",
    );
    reject(&QUICKSTART.replace("retries: 2", "retries: 10000"), "E0701");
    reject(
        &QUICKSTART.replace("retries: 2", "retries: 2\n  cancel_grace: 10m"),
        "E0701",
    );
    reject(&tagged().replace(", timeout: 2m", ""), "E0702");
}

#[test]
fn wall_limit_diagnostics_report_both_configured_limits() {
    let source = r#"afl 1
workflow simple_v4 {
  limits {
    max_wall: 1m
    max_active_wall: 2m
  }
  outputs { ok: true }
}
"#;
    let errors = compile("test.afl", source).unwrap_err();
    let diagnostic = &errors.diagnostics[0];
    assert_eq!(diagnostic.code, "E0701", "{errors:#?}");
    assert_eq!(
        diagnostic.message,
        "max_active_wall (120000ms) exceeds max_wall (60000ms)"
    );

    let source = r#"afl 1
workflow entity_with_org_ns {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 30s
    max_wall: 2m
  }
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: VerifiedOp
  }
  step r = call kv.get(key: "k", timeout: 1m)
  outputs { found: r.found }
}
"#;
    let errors = compile("test.afl", source).unwrap_err();
    let diagnostic = &errors.diagnostics[0];
    assert_eq!(diagnostic.code, "E0701", "{errors:#?}");
    assert!(
        diagnostic
            .message
            .starts_with("critical path requires 60000ms active and 0ms wait")
    );
    assert!(
        diagnostic
            .message
            .ends_with("with max_active_wall 30000ms and max_wall 120000ms")
    );
}

#[test]
fn trust_diamond_is_symmetric_and_associative() {
    use Trust::*;
    let labels = [
        Untrusted,
        TaskOutput,
        VerifiedOp,
        PolicyLiteral,
        HumanSigned,
        Top,
    ];
    assert_eq!(PolicyLiteral.meet(HumanSigned), VerifiedOp);
    assert!(!PolicyLiteral.satisfies(HumanSigned));
    assert!(!HumanSigned.satisfies(PolicyLiteral));
    for a in labels {
        for b in labels {
            assert_eq!(a.meet(b), b.meet(a));
            for c in labels {
                assert_eq!(a.meet(b.meet(c)), a.meet(b).meet(c));
            }
        }
    }
}

#[test]
fn accepted_rc1_design_scenarios_verify() {
    for source in [
        include_str!("../../afl-lang/tests/fixtures/review-pipeline.afl"),
        include_str!("../../afl-lang/tests/fixtures/af-dev-issue.afl"),
    ] {
        verify(source);
    }
}

#[test]
fn memory_declarations_trust_and_conservative_e0407_checks() {
    // 1. Valid KeyValue + EventLog with run & entity scopes, sequential cas_put,
    //    disjoint parallel blind put, and concurrent EventLog append_entry.
    verify(
        r#"afl 1
workflow mem_ok {
  policy {
    org_ns: Text
  }
  inputs {
    metric: Identifier within policy.allowed_metrics
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv_run : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory kv_ent : KeyValue<(Identifier, Identifier), Text> {
    scope: entity((policy.org_ns, "latency"))
    min_trust: VerifiedOp
    retention: 30d
  }
  memory log : EventLog<Text> {
    scope: entity((policy.org_ns, "latency"))
    min_trust: TaskOutput
    retention: 90d
  }
  step cas = call kv_run.cas_put(
    idempotency_key: frame_key()
    key: frame_key()
    expected_version: 0
    value: "init"
    timeout: 1m
  )
  step par = parallel(max_concurrency: 2, fail_fast: true) {
    a: call kv_run.put(key: frame_key(), value: "a", timeout: 1m)
    b: call kv_run.put(key: frame_key(), value: "b", timeout: 1m)
  }
  step par_ent = parallel(max_concurrency: 2, fail_fast: true) {
    a: call kv_ent.put(key: (run.id, frame_key()), value: "a", timeout: 1m)
    b: call kv_ent.put(key: (run.id, frame_key()), value: "b", timeout: 1m)
  }
  step par_log = parallel(max_concurrency: 2, fail_fast: true) {
    a: call log.append_entry(idempotency_key: frame_key(), entry: "e1", timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "e2", timeout: 1m)
  }
  step seq_append = call log.append_entry(idempotency_key: frame_key(), entry: "e3", timeout: 1m)
  step hist = call log.recent(limit: 5, timeout: 1m)
  outputs {
    committed: cas.committed
    seq: seq_append.seq
    summary: hist.summary
  }
}
"#,
    );

    // 2. Untrusted entity(...) scope key -> E0401.
    reject(
        r#"afl 1
workflow bad_entity {
  policy {
    org_ns: Text
  }
  inputs { raw: Text }
  memory log : EventLog<Text> {
    scope: entity((policy.org_ns, in.raw))
    min_trust: TaskOutput
  }
}
"#,
        "E0401",
    );

    // 3. Writing Untrusted value to VerifiedOp memory -> E0401.
    reject(
        r#"afl 1
workflow bad_trust {
  inputs { raw: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step w = call kv.put(key: "k", value: in.raw, timeout: 1m)
}
"#,
        "E0401",
    );

    // 4. cas_put inside parallel -> E0407.
    reject(
        r#"afl 1
workflow cas_in_par {
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2) {
    a: call kv.cas_put(idempotency_key: frame_key(), key: "k", expected_version: 0, value: "v", timeout: 1m)
    b: call kv.get(key: "k", timeout: 1m)
  }
}
"#,
        "E0407",
    );

    // 5. Memory write inside optional(...) parallel arm -> E0407.
    reject(
        r#"afl 1
workflow write_in_optional {
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2) {
    a: optional(grace: 1m) call log.append_entry(idempotency_key: frame_key(), entry: "x", timeout: 1m)
    b: call log.recent(limit: 1, timeout: 1m)
  }
}
"#,
        "E0407",
    );

    // 6. Concurrent R-W on EventLog (.recent + .append_entry) in parallel -> E0407.
    reject(
        r#"afl 1
workflow rw_log_par {
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2) {
    a: call log.recent(limit: 5, timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "x", timeout: 1m)
  }
}
"#,
        "E0407",
    );

    // 7. Non-disjoint KeyValue.put W-W in parallel -> E0407.
    reject(
        r#"afl 1
workflow ww_kv_par {
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2) {
    a: call kv.put(key: "shared", value: "a", timeout: 1m)
    b: call kv.put(key: "shared", value: "b", timeout: 1m)
  }
}
"#,
        "E0407",
    );

    // 8. Entity-scoped KeyValue.put using only frame_key() (missing run.id) in parallel -> E0407.
    reject(
        r#"afl 1
workflow ww_entity_kv_par {
  policy {
    org_ns: Text
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: entity(policy.org_ns)
    min_trust: TaskOutput
  }
  step par = parallel(max_concurrency: 2) {
    a: call kv.put(key: frame_key(), value: "a", timeout: 1m)
    b: call kv.put(key: frame_key(), value: "b", timeout: 1m)
  }
}
"#,
        "E0407",
    );

    // 9. Concurrent for_each(parallel: 2) with R-W or non-disjoint put or cas_put -> E0407.
    reject(
        r#"afl 1
workflow rw_foreach_par {
  inputs { items: List<Text> }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step loop = for_each item in in.items with (max_items: 4, parallel: 2) {
    step r = call log.recent(limit: 1, timeout: 1m)
    step w = call log.append_entry(idempotency_key: frame_key(), entry: item, timeout: 1m)
    yield item
  }
}
"#,
        "E0407",
    );
    // 9b. Exporting a concurrent arm-local EntryHandle across its arm boundary -> E0407
    // (direct yield, record/list/tuple wrappers, and parallel arm outputs/lets/subflows).
    for yield_expr in [
        "w.handle",
        "{ h: w.handle }",
        "[w.handle]",
        "(w.handle, item)",
    ] {
        reject(
            &format!(
                r#"afl 1
workflow foreach_escape_handle {{
  inputs {{ items: List<Text> }}
  limits {{
    max_active_wall: 1h
    max_wall: 2h
  }}
  memory log : EventLog<Text> {{
    scope: run
    min_trust: Untrusted
  }}
  step loop = for_each item in in.items with (max_items: 4, parallel: 2) {{
    step w = call log.append_entry(idempotency_key: frame_key(), entry: item, timeout: 1m)
    yield {yield_expr}
  }}
}}
"#
            ),
            "E0407",
        );
    }
    reject(
        r#"afl 1
workflow parallel_escape_handle_output {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call log.append_entry(idempotency_key: frame_key(), entry: "a", timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "b", timeout: 1m)
  }
  outputs {
    h: par.a.handle
  }
}
"#,
        "E0407",
    );
    reject(
        r#"afl 1
workflow parallel_escape_handle_let {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call log.append_entry(idempotency_key: frame_key(), entry: "a", timeout: 1m)
    b: call log.append_entry(idempotency_key: frame_key(), entry: "b", timeout: 1m)
  }
  let escaped = par.a
}
"#,
        "E0407",
    );
    reject(
        r#"afl 1
subflow append_and_return() -> EntryHandle {
  limits {
    max_active_wall: 10m
    max_wall: 10m
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step w = call log.append_entry(idempotency_key: frame_key(), entry: "a", timeout: 1m)
  emit w.handle
}

workflow parallel_escape_subflow_handle {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call append_and_return()
    b: call log.append_entry(idempotency_key: frame_key(), entry: "b", timeout: 1m)
  }
  outputs {
    h: par.a
  }
}
"#,
        "E0407",
    );
    // Sibling non-handle arm outputs remain readable even when another arm appends to EventLog.
    verify(
        r#"afl 1
subflow ok_arm() -> Text {
  limits {
    max_active_wall: 10m
    max_wall: 10m
  }
  emit "ok"
}

workflow parallel_sibling_output_ok {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call log.append_entry(idempotency_key: frame_key(), entry: "a", timeout: 1m)
    b: call ok_arm()
  }
  outputs {
    b: par.b
  }
}
"#,
    );
    reject(
        r#"afl 1
workflow cas_foreach_par {
  inputs { items: List<Text> }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  step loop = for_each item in in.items with (max_items: 4, parallel: 2) {
    step w = call kv.cas_put(idempotency_key: frame_key(), key: "k", expected_version: 0, value: item, timeout: 1m)
    yield w.version
  }
}
"#,
        "E0407",
    );

    // 10. Sequential for_each(parallel: 1) allows cas_put and R-W!
    verify(
        r#"afl 1
workflow seq_foreach_ok {
  inputs { items: List<Text> }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  step loop = for_each item in in.items with (max_items: 4, parallel: 1) {
    step r = call kv.get(key: "k", timeout: 1m)
    step w = call kv.cas_put(idempotency_key: frame_key(), key: "k", expected_version: r.version, value: item, timeout: 1m)
    yield w.version
  }
}
"#,
    );

    // 11. Hook memory write conflicting with enclosing workflow read -> E0407.
    reject(
        r#"afl 1
workflow hook_conflict {
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  hook on_err on_error(target: hook_conflict) for hook_conflict {
    step w = call log.append_entry(idempotency_key: frame_key(), entry: "err", timeout: 1m)
  }
  step r = call log.recent(limit: 5, timeout: 1m)
}
"#,
        "E0407",
    );
}

#[test]
fn memory_conflict_checks_alias_distinct_declarations_of_same_durable_memory() {
    // 1. Two parallel arms declare distinct `run`-scoped memories with the same name: R-W -> E0407.
    reject(
        r#"afl 1
workflow alias_run_rw {
  step par = parallel(max_concurrency: 2) {
    a: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: run
          min_trust: TaskOutput
        }
        step r = call kv.get(key: "k", timeout: 1m)
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: run
          min_trust: TaskOutput
        }
        step w = call kv.put(key: "k", value: "v", timeout: 1m)
        emit w.deferred
      }
      else => { emit false }
    }
  }
}
"#,
        "E0407",
    );

    // 2. Two parallel arms declare distinct `run`-scoped memories with the same name: W-W -> E0407.
    reject(
        r#"afl 1
workflow alias_run_ww {
  step par = parallel(max_concurrency: 2) {
    a: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: run
          min_trust: TaskOutput
        }
        step w = call kv.put(key: "shared", value: "a", timeout: 1m)
        emit w.deferred
      }
      else => { emit false }
    }
    b: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: run
          min_trust: TaskOutput
        }
        step w = call kv.put(key: "shared", value: "b", timeout: 1m)
        emit w.deferred
      }
      else => { emit false }
    }
  }
}
"#,
        "E0407",
    );

    // 3. Two parallel arms declare distinct `entity(...)`-scoped memories with the same name -> E0407.
    reject(
        r#"afl 1
workflow alias_entity_rw {
  policy {
    org_ns: Text
  }
  inputs {
    a_metric: Identifier within policy.allowed_metrics
    b_metric: Identifier within policy.allowed_metrics
  }
  step par = parallel(max_concurrency: 2) {
    a: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: entity((policy.org_ns, in.a_metric))
          min_trust: Untrusted
        }
        step r = call kv.get(key: "k", timeout: 1m)
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: entity((policy.org_ns, in.b_metric))
          min_trust: Untrusted
        }
        step w = call kv.put(key: "k", value: "v", timeout: 1m)
        emit w.deferred
      }
      else => { emit false }
    }
  }
}
"#,
        "E0407",
    );

    // 4. Two parallel arms calling subflows that declare the same `run`-scoped memory -> E0407.
    reject(
        r#"afl 1
subflow reader() -> Bool {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step r = call kv.get(key: "k", timeout: 1m)
  emit r.found
}
subflow writer() -> Bool {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step w = call kv.put(key: "k", value: "v", timeout: 1m)
  emit w.deferred
}
workflow alias_subflow_rw {
  step par = parallel(max_concurrency: 2) {
    a: call reader()
    b: call writer()
  }
}
"#,
        "E0407",
    );

    // 5. Same declaration name with domain-separated scope kinds (`run` vs `entity`) does not alias.
    verify(
        r#"afl 1
workflow distinct_scope_kinds_ok {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  step par = parallel(max_concurrency: 2) {
    a: branch true {
      true => {
        memory kv : KeyValue<Text, Text> {
          scope: run
          min_trust: TaskOutput
        }
        step r = call kv.get(key: "k", timeout: 1m)
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => {
        memory kv : KeyValue<(Identifier, Identifier), Text> {
          scope: entity(policy.org_ns)
          min_trust: TaskOutput
        }
        step w = call kv.put(key: (run.id, frame_key()), value: "v", timeout: 1m)
        emit w.deferred
      }
      else => { emit false }
    }
  }
}
"#,
    );
}

#[test]
fn memory_entity_scope_and_cas_selectors_propagate_trust_to_results() {
    // 1. Untrusted input refined with `within policy.*` in entity(...) scope taints get() results,
    //    preventing them from steering a VerifiedOp privileged sink -> E0401.
    reject(
        r#"afl 1
workflow entity_scope_taints_get {
  policy {
    org_ns: Text
  }
  inputs {
    metric: Identifier within policy.allowed_metrics
  }
  memory src : KeyValue<Text, Text> {
    scope: entity((policy.org_ns, in.metric))
    min_trust: VerifiedOp
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step r = call src.get(key: "k", timeout: 1m)
  branch r.found {
    true => {
      step w = call sink.put(key: "out", value: "yes", timeout: 1m)
    }
    else => {}
  }
}
"#,
        "E0401",
    );

    // 2. Untrusted/refined entity(...) scope taints EventLog.recent() results -> E0401.
    reject(
        r#"afl 1
workflow entity_scope_taints_recent {
  policy {
    org_ns: Text
  }
  inputs {
    metric: Identifier within policy.allowed_metrics
  }
  memory log : EventLog<Text> {
    scope: entity((policy.org_ns, in.metric))
    min_trust: VerifiedOp
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step hist = call log.recent(limit: 5, timeout: 1m)
  step w = call sink.put(key: "out", value: hist.summary, timeout: 1m)
}
"#,
        "E0401",
    );

    // 3. Untrusted/refined entity(...) scope taints cas_put() / put() returned values -> E0401.
    reject(
        r#"afl 1
workflow entity_scope_taints_cas {
  policy {
    org_ns: Text
  }
  inputs {
    metric: Identifier within policy.allowed_metrics
  }
  memory src : KeyValue<Text, Text> {
    scope: entity((policy.org_ns, in.metric))
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call src.cas_put(
    idempotency_key: frame_key()
    key: "k"
    expected_version: 0
    value: "v"
    timeout: 1m
  )
  branch c.committed {
    true => {
      step w = call sink.put(key: "out", value: "yes", timeout: 1m)
    }
    else => {}
  }
}
"#,
        "E0401",
    );

    // 4. Untrusted cas_put `key` selector taints `committed` and `version` -> E0401.
    reject(
        r#"afl 1
workflow untrusted_cas_key_taints_result {
  inputs { raw_key: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call kv.cas_put(
    idempotency_key: frame_key()
    key: in.raw_key
    expected_version: 0
    value: "trusted"
    timeout: 1m
  )
  branch c.committed {
    true => {
      step w = call sink.put(key: "out", value: "go", timeout: 1m)
    }
    else => {}
  }
}
"#,
        "E0401",
    );

    // 5. Untrusted cas_put `expected_version` selector taints `committed` and `version` -> E0401.
    reject(
        r#"afl 1
workflow untrusted_cas_expected_version_taints_result {
  inputs { raw_ver: Int }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Int> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call kv.cas_put(
    idempotency_key: frame_key()
    key: "k"
    expected_version: in.raw_ver
    value: "trusted"
    timeout: 1m
  )
  step w = call sink.put(key: "ver", value: c.version, timeout: 1m)
}
"#,
        "E0401",
    );

    // 6. Untrusted put `key` selector taints returned `version` -> E0401.
    reject(
        r#"afl 1
workflow untrusted_put_key_taints_version {
  inputs { raw_key: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Int> {
    scope: run
    min_trust: VerifiedOp
  }
  step p = call kv.put(key: in.raw_key, value: "trusted", timeout: 1m)
  step w = call sink.put(key: "ver", value: p.version, timeout: 1m)
}
"#,
        "E0401",
    );

    // 7. Trusted entity scope and trusted CAS/put selectors preserve VerifiedOp trust.
    verify(
        r#"afl 1
workflow trusted_memory_selectors_preserve_verified_op {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory src : KeyValue<Text, Text> {
    scope: entity(policy.org_ns)
    min_trust: VerifiedOp
  }
  memory sink : KeyValue<Text, Int> {
    scope: run
    min_trust: VerifiedOp
  }
  step r = call src.get(key: "k", timeout: 1m)
  step c = call src.cas_put(
    idempotency_key: frame_key()
    key: "k"
    expected_version: r.version
    value: "v"
    timeout: 1m
  )
  branch c.committed {
    true => {
      step w = call sink.put(key: "ver", value: c.version, timeout: 1m)
    }
    else => {}
  }
}
"#,
    );
}

#[test]
fn memory_writes_reject_untrusted_selectors_into_verified_op() {
    // 1. Writing a trusted literal through an untrusted `key` into a VerifiedOp memory,
    //    then reading via a trusted literal key -> E0401 at the write.
    reject(
        r#"afl 1
workflow untrusted_put_key_into_verified_op {
  inputs { raw_key: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step w = call kv.put(key: in.raw_key, value: "trusted", timeout: 1m)
  step r = call kv.get(key: "target", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0401",
    );

    // 2. cas_put with untrusted `key` into a VerifiedOp memory -> E0401.
    reject(
        r#"afl 1
workflow untrusted_cas_key_into_verified_op {
  inputs { raw_key: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call kv.cas_put(
    idempotency_key: frame_key()
    key: in.raw_key
    expected_version: 0
    value: "trusted"
    timeout: 1m
  )
  step r = call kv.get(key: "target", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0401",
    );

    // 3. cas_put with untrusted `expected_version` into a VerifiedOp memory -> E0401.
    reject(
        r#"afl 1
workflow untrusted_cas_version_into_verified_op {
  inputs { raw_ver: Int }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call kv.cas_put(
    idempotency_key: frame_key()
    key: "target"
    expected_version: in.raw_ver
    value: "trusted"
    timeout: 1m
  )
  step r = call kv.get(key: "target", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0401",
    );

    // 4. cas_put with untrusted `idempotency_key` into a VerifiedOp memory -> E0401.
    reject(
        r#"afl 1
workflow untrusted_cas_idem_into_verified_op {
  inputs { raw_idem: Text }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step c = call kv.cas_put(
    idempotency_key: in.raw_idem
    key: "target"
    expected_version: 0
    value: "trusted"
    timeout: 1m
  )
  step r = call kv.get(key: "target", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0401",
    );

    // 5. put into a VerifiedOp entity memory whose scope selector is untrusted (even within policy.*) -> E0401.
    reject(
        r#"afl 1
workflow untrusted_entity_scope_put_into_verified_op {
  policy {
    org_ns: Text
  }
  inputs { metric: Identifier within policy.allowed_metrics }
  memory kv : KeyValue<Text, Text> {
    scope: entity((policy.org_ns, in.metric))
    min_trust: VerifiedOp
  }
  step w = call kv.put(key: "target", value: "trusted", timeout: 1m)
  step r = call kv.get(key: "target", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0401",
    );

    // 6. append_entry with untrusted `idempotency_key` or untrusted entity-scope selector -> E0401.
    reject(
        r#"afl 1
workflow untrusted_append_idem_into_verified_op {
  inputs { raw_idem: Text }
  memory log : EventLog<Text> {
    scope: run
    min_trust: VerifiedOp
  }
  step w = call log.append_entry(idempotency_key: in.raw_idem, entry: "trusted", timeout: 1m)
  outputs { seq: w.seq }
}
"#,
        "E0401",
    );
    reject(
        r#"afl 1
workflow untrusted_entity_scope_append_into_verified_op {
  policy {
    org_ns: Text
  }
  inputs { metric: Identifier within policy.allowed_metrics }
  memory log : EventLog<Text> {
    scope: entity((policy.org_ns, in.metric))
    min_trust: VerifiedOp
  }
  step w = call log.append_entry(idempotency_key: frame_key(), entry: "trusted", timeout: 1m)
  outputs { seq: w.seq }
}
"#,
        "E0401",
    );
}

#[test]
fn entity_memory_requires_declared_policy_org_ns() {
    // 1. Entity memory without a policy block -> E0201.
    reject(
        r#"afl 1
workflow entity_without_policy {
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step r = call kv.get(key: "k", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0201",
    );

    // 2. Entity memory with a policy block that omits org_ns -> E0201.
    reject(
        r#"afl 1
workflow entity_without_org_ns {
  policy {
    other: Text
  }
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step r = call kv.get(key: "k", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0201",
    );

    // 3. Entity memory with policy.org_ns of wrong type -> E0201.
    reject(
        r#"afl 1
workflow entity_wrong_org_ns_type {
  policy {
    org_ns: Int
  }
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step r = call kv.get(key: "k", timeout: 1m)
  outputs { found: r.found }
}
"#,
        "E0201",
    );

    // 4. Entity memory with declared policy.org_ns: Text compiles and records tenant ref in IR.
    let artifact = verify(
        r#"afl 1
workflow entity_with_org_ns {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Text, Text> {
    scope: entity("e1")
    min_trust: VerifiedOp
  }
  step r = call kv.get(key: "k", timeout: 1m)
  outputs { found: r.found }
}
"#,
    );
    let mem_op = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "memory")
        .expect("memory opcode emitted");
    assert_eq!(
        mem_op.operands["scope"]["tenant"],
        serde_json::json!({"ref": "policy.org_ns"})
    );
}

#[test]
fn subflow_hook_memory_accesses_propagate_into_parallel_conflict_checks() {
    // 1. Subflow hook reads a Memory in one parallel arm while sibling arm writes it -> E0407.
    reject(
        r#"afl 1
subflow with_reader_hook() -> Bool {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  hook on_err on_error(target: par) for subflow_hook_vs_sibling_write {
    step r = call log.recent(limit: 5, timeout: 1m)
  }
  emit true
}

workflow subflow_hook_vs_sibling_write {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call with_reader_hook()
    b: call log.append_entry(idempotency_key: frame_key(), entry: "e", timeout: 1m)
  }
  outputs { ok: par.a }
}
"#,
        "E0407",
    );

    // 2. Subflow hook writes a Memory in one parallel arm while sibling arm also writes it -> E0407
    // (hooks allow only read-read overlap, even for EventLog.append_entry).
    reject(
        r#"afl 1
subflow with_writer_hook() -> Bool {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  hook on_err on_error(target: par) for subflow_hook_write_vs_sibling_write {
    step w = call log.append_entry(idempotency_key: frame_key(), entry: "hook", timeout: 1m)
  }
  emit true
}

workflow subflow_hook_write_vs_sibling_write {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call with_writer_hook()
    b: call log.append_entry(idempotency_key: frame_key(), entry: "arm", timeout: 1m)
  }
  outputs { ok: par.a }
}
"#,
        "E0407",
    );

    // 3. Subflow hook reads a Memory in one parallel arm while sibling arm only reads it -> allowed.
    verify(
        r#"afl 1
subflow with_reader_hook() -> Bool {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  hook on_err on_error(target: par) for subflow_hook_read_vs_sibling_read {
    step r = call log.recent(limit: 5, timeout: 1m)
  }
  emit true
}

workflow subflow_hook_read_vs_sibling_read {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: Untrusted
  }
  step par = parallel(max_concurrency: 2) {
    a: call with_reader_hook()
    b: call log.recent(limit: 5, timeout: 1m)
  }
  outputs { ok: par.a }
}
"#,
    );
}

#[test]
fn frame_key_let_and_tuple_provenance_enables_disjoint_put_and_rejects_outer_key() {
    // 1. `let k = frame_key()` and `let k = (frame_key(), "tag")` inside parallel arms are disjoint.
    verify(
        r#"afl 1
subflow put_bound(val: Text) -> Identifier {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  let k = frame_key()
  step w = call kv.put(key: k, value: val, timeout: 1m)
  emit k
}

subflow put_tagged(val: Text) -> (Identifier, Text) {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv_tag : KeyValue<(Identifier, Text), Text> {
    scope: run
    min_trust: TaskOutput
  }
  let k = (frame_key(), "tag")
  step w = call kv_tag.put(key: k, value: val, timeout: 1m)
  emit k
}

workflow disjoint_let_keys {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory kv_tag : KeyValue<(Identifier, Text), Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p1 = parallel(max_concurrency: 2) {
    a: call put_bound(val: "a")
    b: call put_bound(val: "b")
  }
  step p2 = parallel(max_concurrency: 2) {
    a: call put_tagged(val: "ta")
    b: call put_tagged(val: "tb")
  }
  step r1 = call kv.get(key: p1.a, timeout: 1m)
  step r2 = call kv_tag.get(key: p2.b, timeout: 1m)
  outputs { f1: r1.found, f2: r2.found }
}
"#,
    );

    // 2. Entity-scoped `let fk = frame_key(); let k = (run.id, fk, "tag")` in parallel -> allowed.
    verify(
        r#"afl 1
subflow put_ent(val: Text) -> (Identifier, Identifier, Text) {
  limits { max_active_wall: 10m, max_wall: 10m }
  memory kv : KeyValue<(Identifier, Identifier, Text), Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  let fk = frame_key()
  let k = (run.id, fk, "tag")
  step w = call kv.put(key: k, value: val, timeout: 1m)
  emit k
}

workflow disjoint_entity_let_keys {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<(Identifier, Identifier, Text), Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2) {
    a: call put_ent(val: "a")
    b: call put_ent(val: "b")
  }
  step r = call kv.get(key: p.a, timeout: 1m)
  outputs { found: r.found }
}
"#,
    );

    // 3. `let k = frame_key()` bound OUTSIDE parallel is shared across arms -> E0407.
    reject(
        r#"afl 1
workflow shared_outer_frame_key {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  let k = frame_key()
  step p = parallel(max_concurrency: 2) {
    a: call kv.put(key: k, value: "a", timeout: 1m)
    b: call kv.put(key: k, value: "b", timeout: 1m)
  }
  outputs { ok: p.a.deferred }
}
"#,
        "E0407",
    );
}

#[test]
fn ir_schema_v7_emitted_and_prior_versions_refused() {
    let artifact = verify(
        r#"afl 1
workflow simple_v5 {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  outputs { ok: true }
}
"#,
    );
    assert_eq!(artifact.ir.schema, "afl/ir@7");
    let current_json = serde_json::to_string(&artifact.ir).unwrap();
    afl_ir::Ir::parse_identity(&current_json).expect("afl/ir@7 parses cleanly");

    for legacy in [
        "afl/ir@1", "afl/ir@2", "afl/ir@3", "afl/ir@4", "afl/ir@5", "afl/ir@6",
    ] {
        let mut old_value: serde_json::Value = serde_json::from_str(&current_json).unwrap();
        old_value["schema"] = serde_json::json!(legacy);
        let old_json = serde_json::to_string(&old_value).unwrap();
        let err =
            afl_ir::Ir::parse_identity(&old_json).expect_err(&format!("{legacy} must be refused"));
        assert!(
            err.contains("afl/ir@7"),
            "unexpected refusal error for {legacy}: {err}"
        );
    }
}

#[test]
fn an_obligation_is_part_of_the_identity_ir() {
    let artifact = verify(
        r#"afl 1
workflow obliged {
  obligation release(on: always) { let witness = true }
  outputs { ok: true }
}
"#,
    );
    let current = serde_json::to_string(&artifact.ir).unwrap();
    let parsed = afl_ir::Ir::parse_identity(&current).unwrap();
    assert!(parsed.opcodes.iter().any(|op| op.op == "obligation"));
}

#[test]
fn monitor_grant_round_trips_in_current_ir_and_prior_versions_are_refused() {
    let artifact = verify(include_str!(
        "../../afl-lang/tests/fixtures/podcast-episode.afl"
    ));
    assert_eq!(artifact.ir.schema, "afl/ir@7");
    let current = serde_json::to_value(&artifact.ir).unwrap();
    let parsed = afl_ir::Ir::parse_identity(&current.to_string()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), current);
    let monitor = parsed.opcodes.iter().find(|op| op.op == "monitor").unwrap();
    assert_eq!(monitor.operands["grant"]["name"], "reminder_grant");

    for legacy in ["afl/ir@3", "afl/ir@4"] {
        let mut old = afl_ir::Ir::parse_identity(&current.to_string()).unwrap();
        old.schema = legacy.into();
        let error = old.check_identity().unwrap_err();
        assert!(error.contains("expected afl/ir@7"), "{error}");
    }
}

#[test]
fn concurrent_blind_put_requires_disjoint_key_even_without_sibling_memory_access() {
    // 1. Single writing arm in `parallel` on `scope: run` with non-disjoint key -> E0407.
    reject(
        r#"afl 1
subflow noop() -> Text {
  limits { max_active_wall: 10m, max_wall: 10m }
  emit "ok"
}

workflow single_arm_run_put_non_disjoint {
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2) {
    a: call kv.put(key: "shared", value: "v", timeout: 1m)
    b: call noop()
  }
  outputs { b: p.b }
}
"#,
        "E0407",
    );

    // 2. Single writing arm in `parallel` on `scope: entity(...)` with non-disjoint key -> E0407.
    reject(
        r#"afl 1
subflow noop() -> Text {
  limits { max_active_wall: 10m, max_wall: 10m }
  emit "ok"
}

workflow single_arm_entity_put_non_disjoint {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2) {
    a: call kv.put(key: frame_key(), value: "v", timeout: 1m)
    b: call noop()
  }
  outputs { b: p.b }
}
"#,
        "E0407",
    );

    // 3. Single writing arm in `parallel` with disjoint keys compiles cleanly for both scopes.
    verify(
        r#"afl 1
subflow noop() -> Text {
  limits { max_active_wall: 10m, max_wall: 10m }
  emit "ok"
}

workflow single_arm_disjoint_puts_ok {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
  }
  memory kv_run : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory kv_ent : KeyValue<(Identifier, Identifier), Text> {
    scope: entity("e1")
    min_trust: TaskOutput
  }
  step p1 = parallel(max_concurrency: 2) {
    a: call kv_run.put(key: frame_key(), value: "v", timeout: 1m)
    b: call noop()
  }
  step p2 = parallel(max_concurrency: 2) {
    a: call kv_ent.put(key: (run.id, frame_key()), value: "v", timeout: 1m)
    b: call noop()
  }
  outputs { b1: p1.b, b2: p2.b }
}
"#,
    );
}

#[test]
fn agent_memory_bindings_emit_structured_ir_and_enforce_safety_rules() {
    let artifact = verify(
        r#"afl 1
workflow agent_memory_ok {
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv_run : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory log_ent : EventLog<Text> {
    scope: entity("e1")
    min_trust: VerifiedOp
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [kv_run, log_ent]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  outputs { blockers: r.blockers }
}
"#,
    );
    let call_op = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands["operation"] == "@std/agent@1.run@1")
        .expect("agent call op emitted");
    let mems = call_op.operands["memory"]
        .as_array()
        .expect("structured memory bindings array");
    assert_eq!(mems.len(), 2);
    assert_eq!(mems[0]["name"], "kv_run");
    assert_eq!(mems[0]["kind"], "key_value");
    assert_eq!(mems[0]["min_trust"], "TaskOutput");
    assert_eq!(mems[0]["read_only"], true);
    assert_eq!(mems[1]["name"], "log_ent");
    assert_eq!(mems[1]["kind"], "event_log");
    assert_eq!(mems[1]["min_trust"], "VerifiedOp");
    assert_eq!(mems[1]["read_only"], true);

    // Writable agent memory in a parallel block -> E0407 even with no sibling memory access.
    reject(
        r#"afl 1
subflow noop() -> Text {
  limits { max_active_wall: 10m, max_wall: 10m }
  emit "ok"
}

workflow writable_agent_memory_in_parallel {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent writer {
    provider: env.local
    memory: [kv]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["write"]
    max_tokens: 16
    on_overflow: fail
  }
  step p = parallel(max_concurrency: 2) {
    a: agent.run(agent: writer, context: ctx)
    b: call noop()
  }
  outputs { b: p.b }
}
"#,
        "E0407",
    );

    // Writable agent memory (read_only omitted / false) -> E0407.
    reject(
        r#"afl 1
workflow writable_agent_memory_rejected {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent writer {
    provider: env.local
    memory: [kv]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["write"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: writer, context: ctx)
  outputs { blockers: r.blockers }
}
"#,
        "E0407",
    );
}

#[test]
fn agent_memory_bindings_propagate_memory_and_scope_trust_to_results() {
    // 1. Agent bound to an Untrusted memory produces an Untrusted result, so
    //    attempting to write its summary into a TaskOutput memory is rejected (E0401).
    reject(
        r#"afl 1
workflow agent_untrusted_memory_launder {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory src : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [src]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  step w = call sink.put(key: "k", value: r.summary)
  outputs { version: w.version }
}
"#,
        "E0401",
    );

    // 2. Same workflow writing into an Untrusted sink succeeds, and IR completion is Untrusted.
    let artifact = verify(
        r#"afl 1
workflow agent_untrusted_memory_bounded {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory src : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: Untrusted
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [src]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  step w = call sink.put(key: "k", value: r.summary)
  outputs { version: w.version }
}
"#,
    );
    let call_op = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands["operation"] == "@std/agent@1.run@1")
        .expect("agent call op emitted");
    assert_eq!(call_op.operands["completion"], "Untrusted");

    // 3. Agent bound to a VerifiedOp entity-scoped memory whose entity selector is Untrusted
    //    produces an Untrusted result and cannot write into a TaskOutput memory (E0401).
    reject(
        r#"afl 1
workflow agent_untrusted_entity_scope_launder {
  inputs {
    untrusted_id: Text
  }
  policy {
    org_ns: Text
  }
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory log_ent : EventLog<Text> {
    scope: entity(in.untrusted_id)
    min_trust: VerifiedOp
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [log_ent]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  step w = call sink.put(key: "k", value: r.summary)
  outputs { version: w.version }
}
"#,
        "E0401",
    );

    // 4. Agent bound to a TaskOutput run-scoped memory preserves TaskOutput result trust.
    let trusted = verify(
        r#"afl 1
workflow agent_task_output_memory_ok {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory src : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  memory sink : KeyValue<Text, Text> {
    scope: run
    min_trust: TaskOutput
  }
  agent reader {
    provider: env.local
    read_only: true
    memory: [src]
    timeout: 1m
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: ["check"]
    max_tokens: 16
    on_overflow: fail
  }
  step r = agent.run(agent: reader, context: ctx)
  step w = call sink.put(key: "k", value: r.summary)
  outputs { version: w.version }
}
"#,
    );
    let trusted_call = trusted
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands["operation"] == "@std/agent@1.run@1")
        .expect("agent call op emitted");
    assert_eq!(trusted_call.operands["completion"], "TaskOutput");
}

#[test]
fn concurrent_barrier_rejects_same_arm_read_after_write() {
    // 1. KeyValue: put followed by get in the same parallel arm -> E0407.
    reject(
        r#"afl 1
workflow kv_put_then_get_in_parallel_arm {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        let k = frame_key()
        step w = call kv.put(key: k, value: "v1")
        step r = call kv.get(key: k)
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => { emit true }
      else => { emit false }
    }
  }
  outputs { ok: p.a }
}
"#,
        "E0407",
    );

    // 2. EventLog: append_entry followed by recent in the same parallel arm -> E0407.
    reject(
        r#"afl 1
workflow log_append_then_recent_in_parallel_arm {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory log : EventLog<Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        step w = call log.append_entry(idempotency_key: "e1", entry: "hello")
        step r = call log.recent(limit: 5)
        emit r.summary
      }
      else => { emit "" }
    }
    b: branch true {
      true => { emit "ok" }
      else => { emit "" }
    }
  }
  outputs { summary: p.a }
}
"#,
        "E0407",
    );

    // 3. Reading BEFORE writing in a single parallel arm (no sibling access) is allowed.
    verify(
        r#"afl 1
workflow kv_get_then_put_in_parallel_arm_ok {
  limits {
    max_active_wall: 1h
    max_wall: 2h
    max_cost_usd: 1
  }
  memory kv : KeyValue<Identifier, Text> {
    scope: run
    min_trust: TaskOutput
  }
  step p = parallel(max_concurrency: 2, fail_fast: true) {
    a: branch true {
      true => {
        let k = frame_key()
        step r = call kv.get(key: k)
        step w = call kv.put(key: k, value: "v1")
        emit r.found
      }
      else => { emit false }
    }
    b: branch true {
      true => { emit true }
      else => { emit false }
    }
  }
  outputs { ok: p.a }
}
"#,
    );
}

#[test]
fn bench_run_patch_records_attested_independent_of_and_keeps_patch_untrusted() {
    let source = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_eval {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    target_branch: git.Branch
    objective_metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_active_wall: 2h
    max_wall: 2h
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: "main"
    metric: in.objective_metric
    timeout: 20m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo
    origin_base_sha: baseline.resolved_commit
    base_ref: baseline.resolved_commit
    patch_ref: in.patch_ref
    metric: baseline.verified_metric
    expected_worker_fingerprint: baseline.worker_fingerprint
    timeout: 25m
  )
  step eval = call bench.evaluate_delta@1(
    baseline_report: baseline.report_digest
    candidate_report: trial.report_digest
    expected_worker_fingerprint: baseline.worker_fingerprint
    actual_worker_fingerprint: trial.worker_fingerprint
    harness_integrity_digest: trial.harness_integrity_digest
    candidate_score: trial.score
    best_score: baseline.score
    timeout: 5m
  )
  outputs {
    improved: eval.is_improvement
    score: eval.measured_score
    report_digest: eval.report_digest
    harness_integrity_digest: trial.harness_integrity_digest
  }
}"#;
    let artifact = verify(source);
    let trial = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "trial" && op.op == "call")
        .expect("trial opcode");
    assert_eq!(
        trial.operands["attested_independent_of"],
        serde_json::json!(["base_ref", "patch_ref"])
    );
    assert_eq!(
        trial.operands["attestation_backed_by"],
        serde_json::json!("harness_integrity_digest")
    );
    let attested = trial.operands["attested_fields"]
        .as_array()
        .expect("attested fields");
    for field in [
        "score",
        "report_digest",
        "touches_protected_paths",
        "harness_integrity_digest",
        "worker_fingerprint",
    ] {
        assert!(attested.iter().any(|item| item == field));
    }
    for unattested in [
        "patch_sha",
        "tree_ref",
        "diff_ref",
        "diff_digest",
        "changed_paths",
    ] {
        assert!(!attested.iter().any(|item| item == unattested));
    }

    // Unallowlisted repo_ref or metric must fail closed at compile time.
    reject(&source.replace(" within policy.allowed_repos", ""), "E0401");
    reject(
        &source.replace(" within policy.allowed_metrics", ""),
        "E0401",
    );

    // Patched repo code (trial.patch_sha) stays untrusted and cannot feed a VerifiedOp sink.
    let untrusted_sink = source.replace(
        "  outputs {",
        "  step bad_tag = call git.tag@1(repo: baseline.verified_repo, sha: trial.patch_sha, timeout: 1m)\n  outputs {",
    );
    reject(&untrusted_sink, "E0401");
}

#[test]
fn run_suite_branch_trust_bounds_observation_outputs() {
    // Trusted branch literal allows run_suite observation fields to stay VerifiedOp
    // and feed a VerifiedOp sink (git.tag@1).
    let trusted_branch = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_trusted_branch {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    objective_metric: Identifier within policy.allowed_metrics
  }
  limits {
    max_active_wall: 1h
    max_wall: 1h
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: "main"
    metric: in.objective_metric
    timeout: 20m
  )
  step tagged = call git.tag@1(
    repo: baseline.verified_repo
    sha: baseline.resolved_commit
    timeout: 1m
  )
  outputs {
    commit_sha: tagged.commit_sha
    harness_integrity_digest: baseline.harness_integrity_digest
  }
}"#;
    verify(trusted_branch);

    // Untrusted input branch bounds run_suite observation fields to Untrusted,
    // so baseline.resolved_commit cannot steer a VerifiedOp sink (git.tag@1)
    // and baseline.verified_repo cannot satisfy run_patch's VerifiedOp repo check.
    let untrusted_branch = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_untrusted_branch {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    target_branch: git.Branch
    objective_metric: Identifier within policy.allowed_metrics
  }
  limits {
    max_active_wall: 1h
    max_wall: 1h
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: in.target_branch
    metric: in.objective_metric
    timeout: 20m
  )
  step tagged = call git.tag@1(
    repo: in.repo_ref
    sha: baseline.resolved_commit
    timeout: 1m
  )
  outputs {
    commit_sha: tagged.commit_sha
  }
}"#;
    reject(untrusted_branch, "E0401");

    let untrusted_branch_to_run_patch = r#"afl 1
import "@af/bench@1" as bench
import "@af/git@1" as git

workflow bench_untrusted_branch_patch {
  inputs {
    repo_ref: git.RepoSlug within policy.allowed_repos
    target_branch: git.Branch
    objective_metric: Identifier within policy.allowed_metrics
    patch_ref: ArtifactRef
  }
  limits {
    max_active_wall: 1h
    max_wall: 1h
  }
  step baseline = call bench.run_suite@1(
    repo_ref: in.repo_ref
    branch: in.target_branch
    metric: in.objective_metric
    timeout: 20m
  )
  step trial = call bench.run_patch@1(
    repo_ref: baseline.verified_repo
    origin_base_sha: baseline.resolved_commit
    base_ref: baseline.resolved_commit
    patch_ref: in.patch_ref
    metric: baseline.verified_metric
    expected_worker_fingerprint: baseline.worker_fingerprint
    timeout: 25m
  )
  outputs {
    score: trial.score
  }
}"#;
    reject(untrusted_branch_to_run_patch, "E0401");
}

const TRIAGE_SOURCE: &str = r#"afl 1
import "@std/types@1" as std
import "@std/agent@1" as std_agent

workflow triage_flow {
  inputs {
    episode_slug: std.Slug
    host_owner: Principal
    guest_email: std.Email
    topic: Text
    sponsor_fee_cents: Int<0..500000> = 0
    target_release_at: Timestamp
  }
  limits {
    max_active_wall: 1h
    max_wall: 2d
  }
  step approve = decide(
    choice: ["approve", "reject"]
    authorized_choices: ["approve"]
    quorum: 1 of policy.producers
    exclude: [run.started_by]
    expires: 1d
    bind: [in.episode_slug, in.host_owner, in.guest_email, in.topic, in.sponsor_fee_cents, in.target_release_at]
  )
  require approve is "approve" else cancel("rejected")
  step sanitized = call std_agent.triage_untrusted@1(
    episode_slug: in.episode_slug
    host_owner: in.host_owner
    guest_email: in.guest_email
    topic: in.topic
    sponsor_fee_cents: in.sponsor_fee_cents
    target_release_at: in.target_release_at
    endorse_with: approve
    timeout: 10m
  )
  step next = decide(
    choice: ["ok", "no"]
    authorized_choices: ["ok"]
    quorum: 1 of policy.producers
    exclude: [sanitized.verified_host, run.started_by]
    expires: 12h
    bind: [sanitized.verified_host, sanitized.episode_slug]
  )
  outputs {
    host: sanitized.verified_host
    topic: sanitized.topic
    decision: next.choice
  }
}"#;

#[test]
fn decision_binds_a_union_that_its_consumer_takes() {
    let source = TRIAGE_SOURCE.replace("topic: Text", "topic: Identifier | Text");
    let artifact = verify(&source);
    let decision = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "approve")
        .unwrap();
    let topic = &decision.operands["consumer_binding"]["args"]["topic"];
    assert_eq!(topic["type"]["kind"], "union");
    assert_eq!(topic["expression"]["ref"], "in.topic");
    reject(
        &source.replace(
            "in.topic, in.sponsor_fee_cents",
            "in.episode_slug, in.sponsor_fee_cents",
        ),
        "E0506",
    );
}

#[test]
fn triage_untrusted_enforces_endorsement_and_keeps_text_task_output() {
    let source = TRIAGE_SOURCE;
    let artifact = verify(source);
    let call = artifact
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "sanitized" && op.op == "call")
        .expect("sanitized opcode");
    assert_eq!(call.operands["timing"]["timeout_ms"], 600_000);
    assert!(call.operands["timing"].get("execution_mode").is_none());
    assert_eq!(
        call.operands["promoted_fields"],
        serde_json::json!({
            "episode_slug": "episode_slug",
            "verified_host": "host_owner",
            "guest_email": "guest_email",
            "sponsor_fee_cents": "sponsor_fee_cents",
            "target_release_at": "target_release_at",
        })
    );

    // Calling triage_untrusted without endorse_with fails closed.
    reject(&source.replace("    endorse_with: approve\n", ""), "E0401");

    reject(
        &source.replace(
            "    timeout: 10m",
            "    timeout: 10m\n    execution_mode: \"suspend_wait\"\n    suspend_timeout: 1m",
        ),
        "E0701",
    );
    reject(
        &source.replace(
            "    timeout: 10m",
            "    timeout: 10m\n    reconcile_timeout: 1m",
        ),
        "E0702",
    );

    // Omitting a business argument from decide.bind fails closed.
    reject(&source.replace(", in.sponsor_fee_cents", ""), "E0506");

    // Free-form Text stays TaskOutput and cannot bypass VerifiedOp gates.
    let text_bypass = source.replace(
        "  outputs {",
        "  step bad = call std_agent.triage_untrusted@1(topic: sanitized.topic, timeout: 1m)\n  outputs {",
    );
    reject(&text_bypass, "E0401");
}

#[test]
fn monitor_on_diff_refuses_missing_or_zero_max_polls() {
    let missing = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow watch_issue {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits { max_active_wall: 10m, max_wall: 30m }
  monitor poll_issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 1m
    max_events: 2
    on_exhaust: escalate("stalled")
  }
  outputs { ok: true }
}
"#;
    reject(missing, "E0701");

    let zero = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow watch_issue {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits { max_active_wall: 10m, max_wall: 30m }
  monitor poll_issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 1m
    max_polls: 0
    max_events: 2
    on_exhaust: escalate("stalled")
  }
  outputs { ok: true }
}
"#;
    reject(zero, "E0701");
}

#[test]
fn monitor_lowers_on_diff_and_on_tick_with_until_classification_and_gate6_bounds() {
    let on_diff_external_until = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify
workflow watch_issue {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
    stop_early: Bool
  }
  limits {
    // Phase 1 active: (1 + 3) * 1m = 4m; Phase 2 active: 2 * 30s = 1m -> 5m total active.
    // Wait: 3 * 2m = 6m -> max_wall >= 11m.
    max_active_wall: 5m
    max_wall: 11m
  }
  monitor poll_issue {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 2m
    max_polls: 3
    max_events: 2
    until: in.stop_early
    on_exhaust: escalate("issue monitor exhausted")
    on_event(ev) {
      step ping = call notify.send@1(recipient: policy.maintainers, message: ev.title, timeout: 30s)
    }
  }
  outputs { ok: true }
}
"#;
    let compiled = verify(on_diff_external_until);
    assert_eq!(compiled.ir.schema, "afl/ir@7");
    let mon = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "monitor" && op.path == "poll_issue")
        .expect("monitor opcode");
    assert_eq!(mon.operands["mode"], "on_diff");
    assert_eq!(mon.operands["every_ms"], 120_000);
    assert_eq!(mon.operands["max_polls_upper"], 3);
    assert_eq!(mon.operands["max_events_upper"], 2);
    assert_eq!(mon.operands["until_uses_event"], false);
    assert_eq!(mon.operands["handler_path"], "poll_issue/on_event");

    // Tightening max_wall below 11m must fail Gate 6 with E0701.
    let too_tight = on_diff_external_until.replace("max_wall: 11m", "max_wall: 10m");
    reject(&too_tight, "E0701");

    // `on_tick` does not require `max_polls`, and `ev.title == "done"` sets `until_uses_event: true`.
    let on_tick = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow tick_issue {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits {
    max_active_wall: 2m
    max_wall: 6m
  }
  monitor tick_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_tick
    every: 2m
    max_events: 2
    until: ev.title == "done"
    on_exhaust: cancel("tick exhausted")
    on_event(ev) { }
  }
  outputs { ok: true }
}
"#;
    let compiled_tick = verify(on_tick);
    let mon_tick = compiled_tick
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "monitor" && op.path == "tick_watch")
        .expect("tick monitor opcode");
    assert_eq!(mon_tick.operands["mode"], "on_tick");
    assert!(mon_tick.operands["max_polls"].is_null());
    assert_eq!(mon_tick.operands["until_uses_event"], true);
}

#[test]
fn monitor_grant_requires_verified_scope_data_and_control() {
    let monitor = r#"
    monitor watch_event {
      watch: cal.event_status@1(event_id: "observed", timeout: 1s)
      mode: on_tick
      every: 10s
      max_events: 1
      grant reminder {
        authority: policy.maintainers
        scope: { event_id: "observed" }
        targets: [cal.remind_guest@1]
        max_sends: 1
        expires: 1m
      }
    }
"#;
    let workflow = |body: &str| {
        format!(
            r#"afl 1
import "@af/calendar@1" as cal
workflow grant_scope {{
  inputs {{ event_id: Text, enabled: Bool }}
  limits {{ max_active_wall: 1m, max_wall: 2m }}
  {body}
  outputs {{ ok: true }}
}}
"#
        )
    };
    let checked = verify(&workflow(monitor));
    let issued = checked
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "monitor")
        .unwrap();
    assert_eq!(
        issued.operands["grant"]["scope"]["event_id"]["trust"],
        "Top"
    );

    let untrusted = monitor.replace(
        r#"scope: { event_id: "observed" }"#,
        "scope: { event_id: in.event_id }",
    );
    reject(&workflow(&untrusted), "E0401");

    let untrusted_control =
        format!("branch in.enabled {{ true => {{ {monitor} }} else => {{ }} }}");
    reject(&workflow(&untrusted_control), "E0401");
}

#[test]
fn monitor_refuses_mutating_watch_operation_and_cleanup_nesting() {
    let mutating = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify
import "@std/exec@1" as exec
workflow bad_watch {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    sha: git.Sha
    branch: git.Branch
    tree: ArtifactRef
  }
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  monitor m {
    watch: git.tag@1(repo: in.repo, sha: in.sha, timeout: 1m)
    mode: on_tick
    every: 1m
    max_events: 1
  }
  outputs { ok: true }
}
"#;
    reject(mutating, "E0401");

    for watch in [
        r#"notify.send@1(recipient: policy.owners, message: "seen", timeout: 1m)"#,
        "git.checkout_worktree@1(repo: in.repo, branch: in.branch, issue_number: 1, timeout: 1m)",
        r#"exec.run@1(tree_ref: in.tree, profile: "checks", timeout: 1m)"#,
    ] {
        let source = mutating.replace("git.tag@1(repo: in.repo, sha: in.sha, timeout: 1m)", watch);
        reject(&source, "E0401");
    }

    let in_cleanup = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github
workflow bad_cleanup {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  cleanup(on: always) {
    monitor m {
      watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
      mode: on_tick
      every: 1m
      max_events: 1
    }
  }
  outputs { ok: true }
}
"#;
    reject(in_cleanup, "E0701");
}

#[test]
fn monitor_admits_settled_predicates_in_until() {
    let source = r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github

workflow watch_settled {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  monitor by_call {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 1
    until: settled("pr_merged")
  }
  monitor by_member {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 1
    until: ticket.settled
  }
  outputs { ok: true }
}
"#;
    let compiled = compile("watch_settled.afl", source).unwrap();
    let by_call = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "monitor" && op.path == "by_call")
        .expect("by_call monitor opcode");
    assert_eq!(
        by_call.operands["until"],
        serde_json::json!({"settled": "pr_merged"})
    );
    assert_eq!(by_call.operands["until_uses_event"], false);

    let by_member = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "monitor" && op.path == "by_member")
        .expect("by_member monitor opcode");
    assert_eq!(
        by_member.operands["until"],
        serde_json::json!({"settled": "ticket"})
    );
    assert_eq!(by_member.operands["until_uses_event"], false);
}

const SUBRUN_PIN: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn spawn_subrun_compiles_with_split_active_and_suspended_wall_accounting() {
    // child_max_active_wall = 120s (2m), child_max_wall = 600s (10m) => child_suspended = 480s (8m)
    // child_admission_wait = 60s (1m), parent_slot_reacquire_wait = 30s
    // Required: max_active_wall >= 120s; max_wall >= max_active_wall + 480s + 60s + 30s = max_active_wall + 570s.
    // With max_active_wall = 120s, exact minimum max_wall = 690s (even though child_max_wall is 600s > max_active_wall!).
    let ok = format!(
        r#"afl 1
import "@std/control@1" as control
workflow parent_wf {{
  limits {{
    max_active_wall: 120s
    max_wall: 690s
    max_subrun_depth: 4
  }}
  step child = call control.spawn_subrun@1(
    target: "child_wf",
    pin_digest: "{SUBRUN_PIN}",
    inputs: {{ count: 2 }},
    depth: 1,
    child_max_active_wall: 120s,
    child_max_wall: 600s,
    child_admission_wait: 60s,
    parent_slot_reacquire_wait: 30s
  )
  outputs {{
    id: child.child_run_id,
    status: child.status,
    summary: child.output_summary
  }}
}}
"#
    );
    let compiled = verify(&ok);
    let spawn_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands["operation"] == "@std/control@1.spawn_subrun@1")
        .expect("spawn_subrun opcode emitted");
    assert!(spawn_op.operands["args"]["inputs"]["expression"].is_object());
    assert_eq!(spawn_op.operands["subrun"]["depth"], 1);
    assert_eq!(
        spawn_op.operands["subrun"]["child_max_active_wall_ms"],
        120_000
    );
    assert_eq!(spawn_op.operands["subrun"]["child_max_wall_ms"], 600_000);
    assert_eq!(
        spawn_op.operands["subrun"]["child_suspended_wall_ms"],
        480_000
    );
    assert_eq!(
        spawn_op.operands["subrun"]["child_admission_wait_ms"],
        60_000
    );
    assert_eq!(
        spawn_op.operands["subrun"]["parent_slot_reacquire_wait_ms"],
        30_000
    );

    let limits_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "limits")
        .expect("limits opcode emitted");
    assert_eq!(limits_op.operands["max_subrun_depth"], 4);
    assert_eq!(limits_op.operands["bound"]["active_ms"], 120_000);
    assert_eq!(limits_op.operands["bound"]["child_suspended_ms"], 480_000);
    assert_eq!(
        limits_op.operands["bound"]["child_admission_wait_ms"],
        60_000
    );
    assert_eq!(
        limits_op.operands["bound"]["parent_slot_reacquire_wait_ms"],
        30_000
    );

    // 1 second short on max_active_wall fails E0701.
    reject(
        &ok.replace("    max_active_wall: 120s", "    max_active_wall: 119s"),
        "E0701",
    );
    // 1 second short on max_wall (due to suspended + admission + reacquire) fails E0701.
    reject(
        &ok.replace("    max_wall: 690s", "    max_wall: 689s"),
        "E0701",
    );
    // child_max_wall < child_max_active_wall fails E0701.
    reject(
        &ok.replace("child_max_wall: 600s", "child_max_wall: 60s"),
        "E0701",
    );

    // The longest duration, twice, does not fit the wait bound.
    let overflow = ok
        .replace(
            "child_admission_wait: 60s",
            "child_admission_wait: 9223372036854775807ms",
        )
        .replace(
            "parent_slot_reacquire_wait: 30s",
            "parent_slot_reacquire_wait: 9223372036854775807ms",
        );
    for (source, message) in [
        (
            overflow.replace("max_wall: 690s", "max_wall: 119s"),
            "max_active_wall (120000ms) exceeds max_wall (119000ms)",
        ),
        (
            overflow,
            "wall wait bound overflow with max_active_wall 120000ms and max_wall 690000ms",
        ),
    ] {
        let errors = compile("test.afl", &source).unwrap_err();
        assert_eq!(errors.diagnostics[0].code, "E0701", "{errors:#?}");
        assert_eq!(errors.diagnostics[0].message, message);
    }
}

#[test]
fn spawn_subrun_enforces_depth_4_boundary_and_acyclicity() {
    let base = |depth: &str, child_max: &str, wf_limit: &str, target_wf: &str| {
        format!(
            r#"afl 1
import "@std/control@1" as control
workflow parent_wf {{
  limits {{
    max_active_wall: 2m
    max_wall: 15m
    max_subrun_depth: {wf_limit}
  }}
  step child = call control.spawn_subrun@1(
    target: "{target_wf}",
    pin_digest: "{SUBRUN_PIN}",
    depth: {depth},
    child_max_subrun_depth: {child_max},
    child_max_active_wall: 1m,
    child_max_wall: 5m,
    child_admission_wait: 30s,
    parent_slot_reacquire_wait: 30s
  )
  outputs {{ id: child.child_run_id }}
}}
"#
        )
    };

    // Depth 4 total (depth 4 + child 0, and depth 2 + child 2) succeeds.
    verify(&base("4", "0", "4", "leaf_wf"));
    verify(&base("2", "2", "4", "mid_wf"));

    // Depth 5 refused statically in all forms.
    reject(&base("5", "0", "4", "too_deep"), "E0701");
    reject(&base("4", "1", "4", "too_deep"), "E0701");
    reject(&base("3", "2", "4", "too_deep"), "E0701");
    reject(&base("1", "0", "5", "limit_too_high"), "E0701");
    reject(&base("0", "0", "4", "zero_depth"), "E0701");

    // Exceeding workflow's own max_subrun_depth fails E0701.
    reject(&base("3", "0", "2", "exceeds_wf_limit"), "E0701");
    reject(&base("1", "0", "0", "disallowed_in_wf"), "E0701");

    // Static self-cycle refused with E0701.
    reject(&base("1", "0", "4", "parent_wf"), "E0701");
}

#[test]
fn spawn_subrun_loop_multiplicity_charges_admission_suspended_and_reacquire_waits() {
    // Nested loops: revise(max_iterations: 2) x for_each(max_items: 3) = multiplicity 6.
    // Per spawn:
    //   active: 10s * 6 = 60s
    //   child_suspended: (40s - 10s) = 30s * 6 = 180s
    //   child_admission_wait: 5s * 6 = 30s
    //   parent_slot_reacquire_wait: 15s * 6 = 90s
    // Total wait = 180s + 30s + 90s = 300s; total wall = 60s + 300s = 360s.
    let nested_loop = format!(
        r#"afl 1
import "@std/control@1" as control
workflow loop_parent {{
  inputs {{
    items: List<Text>
  }}
  limits {{
    max_active_wall: 60s
    max_wall: 360s
    max_subrun_depth: 4
  }}
  step rounds = revise(
    initial: {{ done: false }},
    max_iterations: 2,
    on_exhaust: emit_state
  ) state {{
    step batch = for_each item in in.items with (max_items: 3) {{
      step child = call control.spawn_subrun@1(
        target: "worker_wf",
        pin_digest: "{SUBRUN_PIN}",
        depth: 1,
        child_max_active_wall: 10s,
        child_max_wall: 40s,
        child_admission_wait: 5s,
        parent_slot_reacquire_wait: 15s
      )
      yield child.child_run_id
    }}
    continue {{ done: true }}
  }}
  outputs {{ done: rounds.done }}
}}
"#
    );
    let compiled = verify(&nested_loop);
    let limits_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "limits")
        .expect("limits opcode");
    assert_eq!(limits_op.operands["bound"]["active_ms"], 60_000);
    assert_eq!(limits_op.operands["bound"]["child_suspended_ms"], 180_000);
    assert_eq!(
        limits_op.operands["bound"]["child_admission_wait_ms"],
        30_000
    );
    assert_eq!(
        limits_op.operands["bound"]["parent_slot_reacquire_wait_ms"],
        90_000
    );

    // 1 second short on active wall (59s < 60s) fails E0701.
    reject(
        &nested_loop.replace("    max_active_wall: 60s", "    max_active_wall: 59s"),
        "E0701",
    );
    // 1 second short on total wall (359s < 360s) fails E0701.
    reject(
        &nested_loop.replace("    max_wall: 360s", "    max_wall: 359s"),
        "E0701",
    );
}

#[test]
fn stage5b_grant_verification_and_lowering() {
    let valid = r#"afl 1
import "@af/git@1" as git

workflow grant_ok {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    sha: git.Sha
  }
  limits {
    max_active_wall: 10m
    max_wall: 1h
    max_cost_usd: 1
  }
  step fetched = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 2
    expires: 30m
  }
  step tagged = call git.tag@1(
    repo: in.repo
    sha: fetched.base_sha
    grant: tag_grant
    timeout: 2m
  )
  outputs { commit: tagged.commit_sha }
}
"#;
    let compiled = verify(valid);
    let grant_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "grant")
        .expect("grant opcode");
    assert_eq!(grant_op.operands["name"], "tag_grant");
    assert_eq!(grant_op.operands["max_sends_upper_bound"], 2);
    assert_eq!(grant_op.operands["expires_ms"], 1_800_000);
    let call_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "tagged")
        .expect("tagged call");
    assert_eq!(call_op.operands["grant_path"], "tag_grant");

    // Untrusted scope value must fail closed with E0401.
    reject(
        &valid.replace("scope: { repo: in.repo }", "scope: { repo: in.sha }"),
        "E0401",
    );
    // Empty scope must fail closed with E0401.
    reject(
        &valid.replace("scope: { repo: in.repo }", "scope: {}"),
        "E0401",
    );
    // Target op mismatch must fail closed with E0401.
    reject(
        &valid.replace("targets: [git.tag@1]", "targets: [git.release_worktree@1]"),
        "E0401",
    );
    // max_sends == 0 must fail closed with E0701.
    reject(&valid.replace("max_sends: 2", "max_sends: 0"), "E0701");
    // Copying a grant handle via let must fail closed with E0501.
    reject(
        &valid.replace(
            "  step tagged =",
            "  let copied = tag_grant\n  step tagged =",
        ),
        "E0501",
    );
}

#[test]
fn monitor_handler_hooks_charge_each_event() {
    let source = r#"afl 1
import "@af/calendar@1" as cal
import "@std/notify@1" as notify
workflow monitor_hooks {
  limits { max_active_wall: 7s, max_wall: 10s }
  monitor watch_event {
    watch: cal.event_status@1(event_id: "observed", timeout: 1s)
    mode: on_tick
    every: 1s
    max_events: 3
    on_event(ev) {
      HANDLER
    }
  }
}
"#;
    let exhaust = r#"hook exhausted on_exhaust(target: search) for monitor_hooks {
        step alert = call notify.send@1(recipient: policy.owners, message: "exhausted", timeout: 1s)
      }
      step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
        continue { count: 1 }
      }"#;
    let drain = r#"hook finish on_drain() for monitor_hooks {
        step alert = call notify.send@1(recipient: policy.owners, message: "drain", timeout: 1s)
      }"#;
    for (handler, active) in [(exhaust, "6s"), (drain, "7s")] {
        let source = source
            .replace("HANDLER", handler)
            .replace("max_active_wall: 7s", &format!("max_active_wall: {active}"));
        let below = if active == "7s" { "6999ms" } else { "5999ms" };
        reject(&source.replace(active, below), "E0701");
        verify(&source);
    }
}

#[test]
fn workflow_start_hook_counts_toward_target_subflow_limits() {
    let source = r#"afl 1
import "@std/notify@1" as notify
subflow scoped() -> Bool {
  limits { max_active_wall: 2s, max_wall: 2s }
  memory kv : KeyValue<Text, Text> { scope: run, min_trust: Untrusted }
  step work = call kv.get(key: "k", timeout: 1s)
  emit work.found
}
workflow scoped_start {
  limits { max_active_wall: 1m, max_wall: 1m }
  hook starting on_step_start(target: work) for scoped_start {
    step alert = call notify.send@1(recipient: policy.owners, message: "starting", timeout: 1s)
  }
  step local = call scoped()
}
"#;
    reject(
        &source.replace("max_active_wall: 2s", "max_active_wall: 1999ms"),
        "E0701",
    );
    verify(source);

    let repeated = source.replace(
        "  emit work.found",
        "  step again = call kv.get(key: \"k\", timeout: 1s)\n  emit work.found",
    );
    for (registration, limit, below) in [
        ("on_step_start(target: work)", "3s", "2999ms"),
        ("on_step_complete(target: work)", "3s", "2999ms"),
        ("on_step_complete(target: local)", "2s", "1999ms"),
        ("on_step_start()", "4s", "3999ms"),
        ("on_step_complete()", "4s", "3999ms"),
        ("on_step_start(true)", "4s", "3999ms"),
        ("on_step_complete(true)", "4s", "3999ms"),
    ] {
        let source = repeated.replace("on_step_start(target: work)", registration);
        let limits = |active| format!("max_active_wall: {active}, max_wall: {limit}");
        let original = "max_active_wall: 2s, max_wall: 2s";
        reject(&source.replace(original, &limits(below)), "E0701");
        verify(&source.replace(original, &limits(limit)));
    }

    let approval = r#"afl 1
import "@af/bench@1" as bench
import "@std/notify@1" as notify
subflow scoped(metric: Identifier) -> Bool {
  limits { max_active_wall: 2s, max_wall: 3s }
  step work = call bench.run_suite@1(
    repo_ref: "acme/repo", branch: "main", metric: metric, timeout: 1s
  ) with approval(policy.owners, quorum: 1, exclude: [run.started_by], expires: 1s)
  emit true
}
workflow scoped_start {
  policy { allowed_metrics: List<Identifier> }
  inputs { metric: Identifier within policy.allowed_metrics }
  limits { max_active_wall: 1m, max_wall: 2m }
  hook requested on_decision_requested(target: work) for scoped_start {
    step alert = call notify.send@1(recipient: policy.owners, message: "requested", timeout: 1s)
  }
  step local = call scoped(metric: in.metric)
}
"#;
    reject(
        &approval.replace("max_active_wall: 2s", "max_active_wall: 1999ms"),
        "E0701",
    );
    verify(approval);
}

#[test]
fn nested_drain_hooks_count_each_epoch_toward_compiled_limits() {
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow drain_epochs {
  inputs { items: List<Text> }
  limits { max_active_wall: 1m, max_wall: 1m }
  step outer = for_each item in in.items with (max_items: 2) {
    step inner = for_each message in in.items with (max_items: 3) {
      hook cleanup_epoch on_drain() for drain_epochs {
        step alert = call notify.send@1(recipient: policy.owners, message: message, timeout: 1s)
      }
      yield message
    }
    yield inner
  }
  outputs { items: outer }
}
"#;
    let compiled = verify(source);
    let limits = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "$limits")
        .unwrap();
    assert_eq!(limits.operands["bound"]["active_ms"], 6_000);
    reject(
        &source.replace("max_active_wall: 1m", "max_active_wall: 5s"),
        "E0701",
    );
}

#[test]
fn targeted_exhaust_hooks_charge_each_possible_target_execution() {
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow exhaust_epochs {
  inputs { items: List<Text> }
  limits { max_active_wall: 2s, max_wall: 2s }
  hook exhausted on_exhaust(target: search) for exhaust_epochs {
    step alert = call notify.send@1(recipient: policy.owners, message: "exhausted", timeout: 1s)
  }
  step batch = for_each item in in.items with (max_items: 2) {
    step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
      continue { count: 1 }
    }
    yield search.count
  }
}
"#;
    reject(
        &source.replace("max_active_wall: 2s", "max_active_wall: 1999ms"),
        "E0701",
    );
    verify(source);
}

#[test]
fn targeted_exhaust_hooks_add_bounds_for_all_matching_targets() {
    let source = r#"afl 1
import "@std/notify@1" as notify
workflow exhaust_targets {
  inputs { items: List<Text> }
  limits { max_active_wall: 4s, max_wall: 4s }
  hook exhausted on_exhaust(target: search) for exhaust_targets {
    step alert = call notify.send@1(recipient: policy.owners, message: "exhausted", timeout: 1s)
  }
  step first = for_each item in in.items with (max_items: 2) {
    step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
      continue { count: 1 }
    }
    yield search.count
  }
  step second = for_each item in in.items with (max_items: 2) {
    step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
      continue { count: 1 }
    }
    yield search.count
  }
}
"#;
    reject(
        &source.replace("max_active_wall: 4s", "max_active_wall: 3999ms"),
        "E0701",
    );
    verify(source);
}

#[test]
fn subflow_exhaust_hook_bound_ignores_targets_outside_the_subflow() {
    verify(
        r#"afl 1
import "@std/notify@1" as notify
subflow scoped() -> Int {
  limits { max_active_wall: 1s, max_wall: 1s }
  hook exhausted on_exhaust(target: search) for scoped_exhaust {
    step alert = call notify.send@1(recipient: policy.owners, message: "exhausted", timeout: 1s)
  }
  step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }
  emit search.count
}
workflow scoped_exhaust {
  limits { max_active_wall: 1m, max_wall: 1m }
  step search = revise(initial: { count: 0 }, max_iterations: 1, on_exhaust: emit_state) state {
    continue { count: 1 }
  }
  step result = call scoped()
}
"#,
    );
}

#[test]
fn stage5b_obligation_settled_hooks_and_suspend_wait_bounds() {
    let valid = r#"afl 1
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow suspend_and_hooks {
  policy {
    allowed_repos: List<git.RepoSlug>
  }
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits {
    max_active_wall: 15m
    max_wall: 35m
    max_cost_usd: 1
  }
  obligation release_wt(on: always) {
    step alert = call notify.send@1(recipient: policy.owners, message: "cleanup", timeout: 30s)
  }
  hook on_ex on_exhaust(target: loop_step) for suspend_and_hooks {
    step alert = call notify.send@1(recipient: policy.owners, message: "exhaust", timeout: 30s)
  }
  hook on_dr on_drain() for suspend_and_hooks {
    step alert = call notify.send@1(recipient: policy.owners, message: "drain", timeout: 30s)
  }
  hook on_to on_timeout(target: wait_tag) for suspend_and_hooks {
    step alert = call notify.send@1(recipient: policy.owners, message: "timeout", timeout: 30s)
  }
  step fetched = call git.checkout_worktree@1(repo: in.repo, branch: "main", issue_number: 1, timeout: 1m)
  step tag_grant = grant(policy.owners) {
    scope: { repo: in.repo }
    targets: [git.tag@1]
    max_sends: 2
    expires: 20m
  }
  step loop_step = revise(initial: { count: 0 }, max_iterations: 2, on_exhaust: emit_state) state {
    continue { count: state.count + 1 }
  }
  step wait_tag = call git.tag@1(
    repo: in.repo
    sha: fetched.base_sha
    grant: tag_grant
    execution_mode: "suspend_wait"
    suspend_timeout: 15m
    timeout: 2m
  )
  let settled_flag = release_wt.settled || settled("wait_tag")
  outputs { done: settled_flag }
}
"#;
    let compiled = verify(valid);
    assert!(compiled.ir.opcodes.iter().any(|op| op.op == "obligation"));
    let wait_op = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.path == "wait_tag")
        .expect("wait_tag op");
    assert_eq!(wait_op.operands["timing"]["execution_mode"], "suspend_wait");
    assert_eq!(wait_op.operands["timing"]["suspend_timeout_ms"], 900_000);

    // suspend_timeout without execution_mode: "suspend_wait" fails with E0702.
    reject(
        &valid.replace("execution_mode: \"suspend_wait\"\n", ""),
        "E0702",
    );
    // max_wall too small to cover active + suspend_timeout fails Gate 6 with E0701.
    reject(&valid.replace("max_wall: 35m", "max_wall: 20m"), "E0701");
    // suspend_wait inside obligation fails with E0701.
    reject(
        &valid.replace(
            "message: \"cleanup\", timeout: 30s",
            "message: \"cleanup\", execution_mode: \"suspend_wait\", suspend_timeout: 1m, timeout: 30s",
        ),
        "E0701",
    );
}

#[test]
fn readonly_workspace_access_call_round_trips_in_current_ir_and_rejects_invalid_operands() {
    let source =
        include_str!("../../../docs/design/afl-v1/scenarios/oneshot-readonly-codebase-plan.afl");
    let artifact = verify(source);
    assert_eq!(artifact.ir.schema, "afl/ir@7");
    let current_json = serde_json::to_string(&artifact.ir).unwrap();
    let parsed = afl_ir::Ir::parse_identity(&current_json).expect("afl/ir@7 parses cleanly");
    let call = parsed
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.operands.get("workspace_access").is_some())
        .expect("readonly workspace call opcode");
    assert_eq!(call.operands["workspace_access"], "readonly");

    let mut bad_ws = afl_ir::Ir::parse_identity(&current_json).unwrap();
    let call = bad_ws
        .opcodes
        .iter_mut()
        .find(|op| op.op == "call" && op.operands.get("workspace_access").is_some())
        .unwrap();
    call.operands["workspace_access"] = serde_json::json!("none");
    let err = bad_ws.check_identity().unwrap_err();
    assert!(err.contains("invalid call operands"), "{err}");

    let mut conflict = afl_ir::Ir::parse_identity(&current_json).unwrap();
    let call = conflict
        .opcodes
        .iter_mut()
        .find(|op| op.op == "call" && op.operands.get("workspace_access").is_some())
        .unwrap();
    call.operands["read_only"] = serde_json::json!(false);
    let err = conflict.check_identity().unwrap_err();
    assert!(err.contains("invalid call operands"), "{err}");

    let mut non_agent = parsed;
    let call = non_agent
        .opcodes
        .iter_mut()
        .find(|op| op.op == "call" && op.operands.get("workspace_access").is_some())
        .unwrap();
    call.operands["operation"] = serde_json::json!("@af/git@1.read_files@1");
    let err = non_agent.check_identity().unwrap_err();
    assert!(err.contains("invalid call operands"), "{err}");

    for (agent, removed, retained, retained_scope, retained_file) in [
        (
            "planner",
            "draft",
            "audit",
            "crates/af",
            "crates/af/Cargo.toml",
        ),
        (
            "evaluator",
            "audit",
            "draft",
            "crates/afl-ir",
            "crates/afl-ir/README.md",
        ),
    ] {
        let choice = format!(
            "agent: {agent}\n    tools: [{removed}_list, {removed}_read, {removed}_search]"
        );
        assert!(source.contains(&choice), "{agent}");
        let narrowed = verify(&source.replace(&choice, &format!("agent: {agent}")));
        let tools = |path| {
            &narrowed
                .ir
                .opcodes
                .iter()
                .find(|op| op.path == path)
                .unwrap()
                .operands["tools"]
        };
        assert_eq!(tools(removed), &serde_json::json!([]));
        assert_eq!(
            tools(retained),
            &serde_json::json!([
                {"operation": "@af/workspace@1.list_files@1", "path": retained_scope},
                {"operation": "@af/workspace@1.read_file@1", "path": retained_file},
                {"operation": "@af/workspace@1.search@1", "path": retained_scope}
            ])
        );
    }
}

#[test]
fn legacy_planning_fixture_requires_the_contract_at_the_first_agent_tools() {
    let legacy = include_str!("fixtures/legacy-readonly-codebase-plan.afl");
    let diagnostic = compile("oneshot-readonly-codebase-plan.afl", legacy).unwrap_err();
    let diagnostic = &diagnostic.diagnostics[0];
    let diagnostic = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(diagnostic["code"], "tools.contract_required");
    assert_eq!(diagnostic["primary_span"]["line"], 40);

    let source =
        include_str!("../../../docs/design/afl-v1/scenarios/oneshot-readonly-codebase-plan.afl");
    let compiled = verify(source);
    for (site, agent, provider, legacy_span, migrated_span) in [
        ("draft", "planner", "env.agy_neon", 59..63, 71..76),
        ("audit", "evaluator", "env.codex_astra", 65..70, 78..84),
    ] {
        let legacy_call: Vec<_> = legacy
            .lines()
            .skip(legacy_span.start - 1)
            .take(legacy_span.end - legacy_span.start + 1)
            .collect();
        assert_eq!(legacy_call[0], format!("  step {site} = agent.run("));
        assert_eq!(legacy_call[1], format!("    agent: {agent}"));
        assert!(
            !legacy_call
                .iter()
                .any(|line| line.trim_start().starts_with("tools:"))
        );
        let declaration = legacy
            .split_once(&format!("agent {agent} {{"))
            .unwrap()
            .1
            .split_once("\n  }")
            .unwrap()
            .0;
        assert!(declaration.contains(&format!("provider: {provider}")));
        assert!(
            declaration
                .contains("tools: [workspace.list_files, workspace.read_file, workspace.search]")
        );

        let location = serde_json::to_value(&compiled.source_map.spans[site]).unwrap();
        assert_eq!(location["line"], migrated_span.start);
        let end = location["byte_end"].as_u64().unwrap() as usize;
        assert_eq!(source[..end].lines().count(), migrated_span.end);
    }
}

#[test]
fn workspace_access_cannot_be_combined_with_filesystem_access_or_context_filesystem() {
    let combined_agent = r#"afl 1
import "@af/git@1" as git

workflow mixed_modes {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  step snap = call git.snapshot_repo@1(repo: in.repo, branch: "main", timeout: 2m)
  agent reviewer {
    provider: env.p
    timeout: 5m
    read_only: true
    workspace_access: readonly
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: []
    filesystem: {
      entries: {
        "repo": { source: snap.tree_ref, access: read_only }
      }
    }
    max_tokens: 16000
    on_overflow: fail
  }
  step r = agent.run(agent: reviewer, context: ctx)
  outputs { blockers: r.blockers }
}
"#;
    let err = afl_ir::compile("mixed_modes.afl", combined_agent).unwrap_err();
    assert!(err.diagnostics.iter().any(|d| d.code == "E0201"), "{err:?}");

    let step_override = r#"afl 1
import "@af/git@1" as git

workflow mixed_override {
  inputs { repo: git.RepoSlug within policy.allowed_repos }
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  step snap = call git.snapshot_repo@1(repo: in.repo, branch: "main", timeout: 2m)
  agent reviewer {
    provider: env.p
    timeout: 5m
    read_only: true
    workspace_access: readonly
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: []
    filesystem: {
      entries: {
        "repo": { source: snap.tree_ref, access: read_only }
      }
    }
    max_tokens: 16000
    on_overflow: fail
  }
  step r = agent.run(agent: reviewer, context: ctx, filesystem_access: read_only)
  outputs { blockers: r.blockers }
}
"#;
    let err2 = afl_ir::compile("mixed_override.afl", step_override).unwrap_err();
    assert!(
        err2.diagnostics.iter().any(|d| d.code == "E0201"),
        "{err2:?}"
    );
}

#[test]
fn explicit_filesystem_dataflow_phase1_conformance() {
    // 1. Valid snapshot_repo@1 + context.filesystem (explicit cwd + omitted cwd -> ".") + filesystem_access: read_only
    let valid = r#"afl 1
import "@af/git@1" as git
import "@std/fs@1" as fs

workflow explicit_fs_ok {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    branch: git.Branch = "main"
    report_ref: ArtifactRef
    docs: fs.DirRef
    brief: Text
  }
  limits {
    max_active_wall: 30m
    max_wall: 45m
    max_cost_usd: 1
  }

  step codebase = call git.snapshot_repo@1(
    repo: in.repo
    branch: in.branch
    history: "shallow:64"
    timeout: 2m
  )

  agent planner {
    provider: env.agy_neon
    timeout: 8m
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }

  context plan_ctx {
    include: [in.brief]
    filesystem: {
      cwd: "repo"
      entries: {
        "repo": { source: codebase.tree_ref, access: read_only }
        "docs": { source: in.docs, access: read_only, paths: ["guide/intro.md"] }
        "report.md": { source: in.report_ref, access: read_only }
      }
    }
    max_tokens: 48000
    on_overflow: truncate_tail
  }

  context root_ctx {
    include: []
    filesystem: {
      entries: {
        "repo": { source: codebase.tree_ref, access: read_only }
      }
    }
    max_tokens: 16000
    on_overflow: fail
  }

  step draft = agent.run(agent: planner, context: plan_ctx)
  step check = agent.run(agent: planner, context: root_ctx)

  outputs {
    commit_sha: codebase.commit_sha
    blockers: draft.blockers
    check_blockers: check.blockers
  }
}
"#;
    let compiled = verify(valid);
    assert_eq!(compiled.ir.schema, "afl/ir@7");
    let plan_ctx = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "context" && op.path == "plan_ctx")
        .expect("plan_ctx opcode");
    assert_eq!(plan_ctx.operands["filesystem"]["cwd"], "repo");
    assert_eq!(
        plan_ctx.operands["filesystem"]["entries"]["repo"]["kind"],
        "repo_tree"
    );
    assert_eq!(
        plan_ctx.operands["filesystem"]["entries"]["docs"]["kind"],
        "dir_ref"
    );
    assert_eq!(
        plan_ctx.operands["filesystem"]["entries"]["report.md"]["kind"],
        "artifact_file"
    );
    let root_ctx = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "context" && op.path == "root_ctx")
        .expect("root_ctx opcode");
    assert_eq!(root_ctx.operands["filesystem"]["cwd"], ".");
    let draft_call = compiled
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.path == "draft")
        .expect("draft call");
    assert_eq!(draft_call.operands["filesystem_access"], "read_only");
    assert_eq!(draft_call.operands["completion"], "Untrusted");

    // 2. Bidirectional E0407: agent omits filesystem_access while context has filesystem
    reject(&valid.replace("filesystem_access: read_only", ""), "E0407");

    // 3. Bidirectional E0407: agent declares filesystem_access: read_only while context omits filesystem
    let missing_fs_ctx = r#"afl 1
workflow missing_fs {
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  agent a {
    provider: env.p
    timeout: 5m
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }
  context c { include: ["hi"], max_tokens: 1000, on_overflow: fail }
  step s = agent.run(agent: a, context: c)
  outputs { ok: s.blockers }
}
"#;
    reject(missing_fs_ctx, "E0407");

    // 4. Case-folded ancestor/descendant prefix collision (Repo + repo/sub in BOTH orders) -> E0201
    let overlap_1 = valid.replace(
        r#""docs": { source: in.docs, access: read_only, paths: ["guide/intro.md"] }"#,
        r#""Repo/sub": { source: in.docs, access: read_only }"#,
    );
    reject(&overlap_1, "E0201");
    let overlap_2 = valid.replace(
        r#""repo": { source: codebase.tree_ref, access: read_only }
        "docs": { source: in.docs, access: read_only, paths: ["guide/intro.md"] }"#,
        r#""Repo/sub": { source: in.docs, access: read_only }
        "repo": { source: codebase.tree_ref, access: read_only }"#,
    );
    reject(&overlap_2, "E0201");

    // 5. Exact NFC cwd spelling: "Repo" does not match mounted "repo" -> E0201
    reject(&valid.replace(r#"cwd: "repo""#, r#"cwd: "Repo""#), "E0201");

    // 6. paths on RepoTree -> E0201
    reject(
        &valid.replace(
            r#""repo": { source: codebase.tree_ref, access: read_only }"#,
            r#""repo": { source: codebase.tree_ref, access: read_only, paths: ["src"] }"#,
        ),
        "E0201",
    );

    // 7. Contradictory read_only: true + filesystem_access: read_write -> E0201 BEFORE E0901
    reject(
        &valid.replace(
            "filesystem_access: read_only",
            "filesystem_access: read_write",
        ),
        "E0201",
    );

    // 8. Unused writable agent declaration (read_only: false + filesystem_access: read_write) -> E0901
    let unused_rw_agent = r#"afl 1
workflow unused_rw {
  limits { max_active_wall: 10m, max_wall: 20m, max_cost_usd: 1 }
  agent writer {
    provider: env.p
    timeout: 5m
    read_only: false
    filesystem_access: read_write
    result_schema: "@std/agent@1/ReviewReport"
  }
  outputs { ok: true }
}
"#;
    reject(unused_rw_agent, "E0901");

    // 9. Exclusively VerifiedOp mount still caps agent output at TaskOutput (never VerifiedOp)
    let verified_mount_only = r#"afl 1
import "@af/git@1" as git

workflow verified_cap {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
  }
  limits { max_active_wall: 20m, max_wall: 30m, max_cost_usd: 1 }
  step snap = call git.snapshot_repo@1(repo: in.repo, branch: "main", timeout: 2m)
  agent rev {
    provider: env.p
    timeout: 5m
    read_only: true
    filesystem_access: read_only
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx {
    include: []
    filesystem: {
      entries: {
        "repo": { source: snap.tree_ref, access: read_only }
      }
    }
    max_tokens: 16000
    on_overflow: fail
  }
  step r = agent.run(agent: rev, context: ctx)
  outputs { blockers: r.blockers }
}
"#;
    let capped = verify(verified_mount_only);
    let r_call = capped
        .ir
        .opcodes
        .iter()
        .find(|op| op.op == "call" && op.path == "r")
        .expect("r call");
    assert_eq!(r_call.operands["completion"], "TaskOutput");
}

const TOOL_WORKFLOW: &str = r#"afl 1
tool_contract "afl.tools/1"
import "@af/workspace@1" as ws

tool read = ws.read_file@1 { path: "README.md" }
tool_list reader_tools = [read]

agent template base {
  accepts: [ws.read_file@1, ws.search@1]
}

workflow tools_example {
  limits { max_active_wall: 1m, max_wall: 1m, max_cost_usd: 1 }
  agent reader from base {
    accepts: [ws.read_file@1]
    provider: env.reader
    workspace_access: readonly
    result_schema: "@std/agent@1/ReviewReport"
    timeout: 5s
  }
  step read = agent.run(agent: reader, tools: reader_tools)
  step omitted = agent.run(agent: reader)
  step empty = agent.run(agent: reader, tools: [])
  outputs { report: read }
}
"#;

#[test]
fn tool_contract_is_explicit_at_each_expanded_call() {
    let ir = verify(TOOL_WORKFLOW).ir;
    let tools = |name| {
        ir.opcodes
            .iter()
            .find(|op| op.path == name)
            .unwrap()
            .operands["tools"]
            .clone()
    };
    assert_eq!(
        tools("read"),
        serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}])
    );
    assert_eq!(tools("omitted"), serde_json::json!([]));
    assert_eq!(tools("empty"), serde_json::json!([]));
    afl_ir::Ir::parse_identity(&serde_json::to_string(&ir).unwrap()).unwrap();

    let unselected = TOOL_WORKFLOW
        .lines()
        .filter(|line| {
            !["tool", "    accepts:", "  accepts:", "  step read"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace("report: read", "report: omitted");
    let ir = verify(&unselected).ir;
    assert!(ir.tool_contract.is_none());
    for call in ir.opcodes.iter().filter(|op| op.op == "call") {
        assert_eq!(call.operands["tools"], serde_json::json!([]));
    }
    for source in [
        unselected.replace("agent: reader)", "agent: reader, tools: [ws.read_file@1])"),
        unselected.replace(
            "workspace_access: readonly",
            "workspace_access: readonly\n    tools: [ws.read_file]",
        ),
        unselected.replace(
            "workflow tools_example",
            "defaults @std/agent@1 { tools: [ws.read_file] }\nworkflow tools_example",
        ),
    ] {
        reject(&source, "tools.contract_required");
    }
    for declaration in ["agent reader from base {", "agent template base {"] {
        reject(
            &unselected.replace(declaration, &format!("{declaration}\n    tools: []")),
            "E0407",
        );
    }
}

#[test]
fn tool_contract_requires_explicit_workspace_paths_without_locked_defaults() {
    for operation in ["list_files", "read_file", "search"] {
        let id = format!("ws.{operation}@1");
        let source = TOOL_WORKFLOW
            .replace("[ws.read_file@1, ws.search@1]", "[ws.read_file@1]")
            .replace("ws.read_file@1", &id);
        for source in [
            source.replace("tools: reader_tools", &format!("tools: [{id}]")),
            source.replace("reader_tools = [read]", &format!("reader_tools = [{id}]")),
            source.replace(r#"path: "README.md""#, ""),
        ] {
            let err = compile("workspace-tool.afl", &source).unwrap_err();
            assert!(err.diagnostics[0].message.contains("requires a path"));
        }
    }
}

#[test]
fn tool_contract_refuses_invalid_source_before_execution() {
    for (old, new, code) in [
        (
            "tool_contract \"afl.tools/1\"",
            "tool_contract \"afl.tools/2\"",
            "tools.contract_mismatch",
        ),
        (
            "tool_contract \"afl.tools/1\"",
            "tool_contract afl",
            "tools.contract_mismatch",
        ),
        (
            "tool_contract \"afl.tools/1\"",
            "tool_contract \"afl.tools/1\"\ntool_contract \"afl.tools/1\"",
            "tools.contract_mismatch",
        ),
        (
            "import \"@af/workspace@1\" as ws",
            "import \"@af/workspace@1\" as ws\ntool_contract \"afl.tools/1\"",
            "tools.contract_mismatch",
        ),
        (
            "tool read = ws.read_file@1",
            "tool read = ws.read_file@2",
            "tools.contract_mismatch",
        ),
        (
            "tool read = ws.read_file@1",
            "tool read = ws.unknown@1",
            "tools.contract_mismatch",
        ),
        ("path: \"README.md\"", "path: \"../README.md\"", "E0407"),
        ("path: \"README.md\"", "path: in.path", "E0407"),
        ("path: \"README.md\"", "root: \"README.md\"", "E0407"),
        ("path: \"README.md\"", "path: 10", "E0407"),
        (
            "path: \"README.md\"",
            "path: \"README.md\", path: \"Cargo.toml\"",
            "E0102",
        ),
        ("[read]", "[read, read]", "E0407"),
        ("[read]", "[reader_tools]", "E0407"),
        (
            "workflow tools_example",
            "defaults @std/agent@1 { tools: [ws.read_file@1] }\nworkflow tools_example",
            "E0407",
        ),
        ("tools: reader_tools", "tools: [ws.search@1]", "E0407"),
        (
            "accepts: [ws.read_file@1]",
            "accepts: [ws.list_files@1]",
            "E0407",
        ),
        ("accepts: [ws.read_file@1]", "tools: []", "E0407"),
        ("tools: reader_tools", "accepts: []", "E0407"),
        ("tools: reader_tools", "tools: [ws.read_file]", "E0407"),
        (
            "workspace_access: readonly",
            "workspace_access: readwrite",
            "E0407",
        ),
        (
            "workspace_access: readonly",
            "workspace_access: readonly\n    memory: []",
            "E0407",
        ),
    ] {
        reject(&TOOL_WORKFLOW.replace(old, new), code);
    }
}

#[test]
fn tool_contract_ir_rejects_authority_tampering_before_digest_validation() {
    let ir = verify(TOOL_WORKFLOW).ir;
    for (key, value) in [
        ("tools", serde_json::json!(["@af/workspace@1.search@1"])),
        ("tools", serde_json::json!(["@af/workspace@1.read_file@2"])),
        ("tools", serde_json::json!(["@af/workspace@1.read_file@1"])),
        (
            "tools",
            serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "/README.md"}]),
        ),
        (
            "tools",
            serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "README.md", "extra": true}]),
        ),
        (
            "tools",
            serde_json::json!([{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}, {"operation": "@af/workspace@1.read_file@1", "path": "Cargo.toml"}]),
        ),
        ("accepts", serde_json::json!([])),
        ("memory", serde_json::json!([{"path": "memory"}])),
        ("read_only", serde_json::json!(false)),
    ] {
        let mut tampered: afl_ir::Ir =
            serde_json::from_value(serde_json::to_value(&ir).unwrap()).unwrap();
        let call = tampered
            .opcodes
            .iter_mut()
            .find(|op| op.path == "read")
            .unwrap();
        call.operands[key] = value;
        assert_eq!(
            tampered.check_identity().unwrap_err(),
            "invalid call operands",
            "{key}"
        );
    }
    let mut stripped = ir;
    stripped.tool_contract = None;
    assert!(
        stripped
            .check_identity()
            .unwrap_err()
            .contains("tools.contract_required")
    );
}

#[test]
fn legacy_tool_preview_preserves_merge_origins_and_explicit_empty_override() {
    let legacy = r#"afl 1
import "@af/workspace@1" as ws
defaults @std/agent@1 {
  provider: env.default_alias
  tools: [ws.list_files]
  timeout: 1s
}
agent template base {
  provider: env.template_alias
  tools: [ws.read_file]
}
workflow migration {
  limits { max_wall: 10s, max_active_wall: 10s, max_cost_usd: 1 }
  agent defaulted { result_schema: "@std/agent@1/ReviewReport" }
  agent inherited from base { result_schema: "@std/agent@1/ReviewReport" }
  agent overridden from base {
    result_schema: "@std/agent@1/ReviewReport"
    provider: env.agent_alias
    tools: [ws.search]
  }
  step from_default = agent.run(agent: defaulted)
  step from_template = agent.run(agent: inherited)
  step from_agent = agent.run(agent: overridden)
  step from_call = agent.run(agent: overridden, provider: env.call_alias, tools: [ws.list_files])
  step unresolved = agent.run(agent: overridden, tools: "private fixture")
  step empty = agent.run(agent: overridden, tools: [])
  outputs { report: empty }
}
"#;
    assert!(compile("legacy.afl", legacy).is_err());
    let preview = afl_ir::legacy_tool_preview("legacy.afl", legacy).unwrap();
    for (site, operation, origin, alias) in [
        ("from_default", "ws.list_files", "defaults", "default_alias"),
        (
            "from_template",
            "ws.read_file",
            "template",
            "template_alias",
        ),
        ("from_agent", "ws.search", "agent", "agent_alias"),
        ("from_call", "ws.list_files", "call", "call_alias"),
    ] {
        let call = &preview["calls"][site];
        assert_eq!(call["tools_origin"], origin);
        assert_eq!(call["operations"][0]["operation"], operation);
        assert_eq!(call["operations"][0]["origin"], origin);
        assert_eq!(call["unresolved_tool_spans"], serde_json::json!([]));
        assert_eq!(call["provider"], format!("env.{alias}"));
        assert_eq!(call["call_tools_present"], origin == "call");
    }
    assert_eq!(preview["calls"]["from_call"]["template"]["name"], "base");
    assert_eq!(
        preview["calls"]["empty"]["operations"],
        serde_json::json!([])
    );
    assert_eq!(preview["calls"]["empty"]["tools_origin"], "call");
    assert_eq!(
        preview["calls"]["empty"]["unresolved_tool_spans"],
        serde_json::json!([])
    );
    let unresolved = &preview["calls"]["unresolved"];
    assert_eq!(unresolved["operations"], serde_json::json!([]));
    assert_eq!(unresolved["checks"], serde_json::json!([]));
    assert_eq!(
        unresolved["unresolved_tool_spans"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn tools_release_baseline_preserves_both_pinned_linux_diagnostics() {
    const CONSUMER: &str = include_str!("fixtures/tools-release-0.16.0/consumer.afl");
    const CONTROL: &str = include_str!("fixtures/tools-release-0.16.0/control-consumer.afl");
    for (source, diagnostic, file, code, line, column, start, end) in [
        (
            CONSUMER,
            include_str!("fixtures/tools-release-0.16.0/consumer.diagnostics.json"),
            "consumer.afl",
            "E0101",
            5,
            1,
            46,
            52,
        ),
        (
            CONTROL,
            include_str!("fixtures/tools-release-0.16.0/control-consumer.diagnostics.json"),
            "control-consumer.afl",
            "E0102",
            3,
            8,
            14,
            31,
        ),
    ] {
        let released: serde_json::Value = serde_json::from_str(diagnostic).unwrap();
        assert_eq!(released["source_digest"], afl_ir::source_digest(source));
        assert_eq!(released["error_count"], 1);
        assert_eq!(released["diagnostics"][0]["code"], code);
        assert_eq!(
            released["diagnostics"][0]["primary_span"],
            serde_json::json!({
                "file": file, "line": line, "col": column, "byte_start": start, "byte_end": end,
            })
        );
        let current = serde_json::to_value(compile(file, source).unwrap_err()).unwrap();
        assert_eq!(current["diagnostics"][0]["code"], "tools.contract_required");
    }
}

#[test]
fn explicit_exclude_run_started_by_is_preserved_at_index_one_and_deduplicated() {
    let compile_excludes = |exclude_clause: &str| {
        let source = format!(
            r#"afl 1
workflow explicit_exclude_demo {{
  limits {{ max_wall: 5m, max_active_wall: 30s }}
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.owners,{exclude_clause}
    expires: 1m
  )
  outputs {{ ok: true }}
}}
"#
        );
        let artifact = verify(&source);
        let decide = artifact
            .ir
            .opcodes
            .iter()
            .find(|op| op.op == "decide" && op.path == "gate")
            .expect("decide opcode");
        decide.operands["authority"]["exclude"]
            .as_array()
            .expect("exclude array")
            .clone()
    };

    // 1) Implicit default only: single sentinel at index 0.
    let implicit_only = compile_excludes("");
    assert_eq!(implicit_only.len(), 1);
    assert_eq!(implicit_only[0]["expression"]["ref"], "run.started_by");

    // 2) Explicit author `exclude: [run.started_by]` lands at index 1 (distinct from implicit index 0).
    let explicit_once = compile_excludes("\n    exclude: [run.started_by],");
    assert_eq!(explicit_once.len(), 2);
    assert_eq!(explicit_once[0]["expression"]["ref"], "run.started_by");
    assert_eq!(explicit_once[1]["expression"]["ref"], "run.started_by");

    // 3) Duplicate author entries deduplicate against index >= 1 only.
    let explicit_twice = compile_excludes("\n    exclude: [run.started_by, run.started_by],");
    assert_eq!(explicit_twice.len(), 2);
    assert_eq!(explicit_twice[0]["expression"]["ref"], "run.started_by");
    assert_eq!(explicit_twice[1]["expression"]["ref"], "run.started_by");
}
