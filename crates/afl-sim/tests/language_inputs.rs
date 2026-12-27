use afl_sim::Suite;
use serde_json::{Value, json};

fn outputs(report: &afl_sim::CaseReport) -> Value {
    serde_json::to_value(report).unwrap()["outputs"].take()
}

fn run(workflow: &str, inputs: impl IntoIterator<Item = Value>) -> Vec<afl_sim::CaseReport> {
    run_with_policy(workflow, json!({}), inputs)
}

fn run_with_policy(
    workflow: &str,
    policy: Value,
    inputs: impl IntoIterator<Item = Value>,
) -> Vec<afl_sim::CaseReport> {
    let cases: Vec<_> = inputs
        .into_iter()
        .enumerate()
        .map(|(index, inputs)| {
            json!({
                "name": format!("case_{index}"),
                "run_meta": {
                    "started_by": "principal:alice",
                    "start_time": "2026-12-09T10:00:00Z"
                },
                "inputs": inputs,
                "mocks": {},
                "expect": {"status": "succeeded"}
            })
        })
        .collect();
    let suite = json!({
        "schema": "afl/sim-suite@1",
        "scenario": "language_inputs.afl",
        "mocks_mode": "strict",
        "policy": policy,
        "trust": {"owners": {}},
        "cases": cases
    });
    let suite = Suite::parse(&suite.to_string()).expect("valid suite");
    let compilation = afl_ir::compile("language_inputs.afl", workflow).expect("workflow compiles");
    suite.run(&compilation.ir, 1, false)
}

/// Runs one case per input set and asserts whether the simulator accepts it.
fn check(workflow: &str, inputs: &[(Value, bool)]) {
    check_with_policy(workflow, json!({}), inputs);
}

fn check_with_policy(workflow: &str, policy: Value, inputs: &[(Value, bool)]) {
    let reports = run_with_policy(
        workflow,
        policy,
        inputs.iter().map(|(input, _)| input.clone()),
    );
    assert_eq!(reports.len(), inputs.len());
    for (report, (inputs, accepted)) in reports.iter().zip(inputs) {
        let summary = report.failure_summary();
        assert_eq!(report.passed, *accepted, "{inputs}: {summary}");
        // An input that does not match its declared type fails the case before the run starts.
        assert!(
            *accepted || summary.contains("E0803: invalid value for"),
            "{inputs}: {summary}"
        );
    }
}

#[test]
fn union_values_coerce_to_concrete_list_items_and_allowlist_members() {
    let identifier = json!({"kind": "scalar", "value": "Identifier"});
    let tagged = json!({"type": identifier, "value": "first"});
    let reports = run(
        r#"afl 1
workflow narrow {
  inputs {
    xs: List<Identifier | Text>
    choice: Identifier | Text
    allowed: List<Text>
  }
  let result: List<Text> | Bool = in.xs
  outputs { result: result, allowed: in.choice within in.allowed }
}
"#,
        [json!({
            "xs": [tagged, "second"],
            "choice": tagged,
            "allowed": ["first"],
        })],
    );
    let report = &reports[0];
    assert!(report.passed, "{}", report.failure_summary());
    assert_eq!(
        outputs(report)["result"],
        json!({
            "type": {"kind": "list", "value": {"kind": "scalar", "value": "Text"}},
            "value": ["first", "second"]
        })
    );
    assert_eq!(outputs(report)["allowed"], true);
}

#[test]
fn union_equality_selects_the_concrete_arm_in_both_orders() {
    let identifier = json!({"kind": "scalar", "value": "Identifier"});
    let reports = run(
        r#"afl 1
workflow compare_union {
  inputs { x: Identifier | Text, y: Identifier | Text }
  outputs {
    left_eq: "same" == in.x,
    right_eq: in.x == "same",
    left_ne: "same" != in.x,
    right_ne: in.x != "same",
    explicit_eq: in.x == in.y
  }
}
"#,
        [
            json!({"x": {"type": identifier, "value": "same"}, "y": "same"}),
            json!({"x": "same", "y": "same"}),
        ],
    );
    for (report, equal) in reports.iter().zip([false, true]) {
        assert!(report.passed, "{}", report.failure_summary());
        assert_eq!(
            outputs(report),
            json!({
                "left_eq": equal, "right_eq": equal,
                "left_ne": !equal, "right_ne": !equal,
                "explicit_eq": equal,
            })
        );
    }
}

#[test]
fn refined_string_inputs_follow_their_domain() {
    let valid = json!({
        "branch_name": "feature/release-2",
        "email": "user@example.test",
        "slug": "release-2",
        "date": "2000-02-29"
    });
    let mut nested_hyphen = valid.clone();
    nested_hyphen["branch_name"] = json!("feature/-v1");
    let mut inputs = vec![(valid.clone(), true), (nested_hyphen, true)];
    let longest_label = format!("a@{}.org", "é".repeat(57));
    let longest_local = format!("{}@example.org", "é".repeat(32));
    for email in [
        "É.a!#$%&'*+/=?^_`{|}~-@example.org",
        longest_label.as_str(),
        longest_local.as_str(),
    ] {
        let mut case = valid.clone();
        case["email"] = json!(email);
        inputs.push((case, true));
    }
    let too_long_local = format!("{}a@example.org", "é".repeat(32));
    let too_long_idn_label = format!("a@{}.org", "é".repeat(58));
    for (field, invalid) in [
        ("branch_name", "HEAD"),
        ("branch_name", "-feature"),
        ("branch_name", "feature.lock"),
        ("email", "user@"),
        ("email", "a,b@example.org"),
        ("email", "\"ab\"@example.org"),
        ("email", ".ab@example.org"),
        ("email", "a..b@example.org"),
        ("email", "ab.@example.org"),
        ("email", too_long_local.as_str()),
        ("email", too_long_idn_label.as_str()),
        ("slug", "Release"),
        ("date", "1900-02-29"),
    ] {
        let mut case = valid.clone();
        case[field] = json!(invalid);
        inputs.push((case, false));
    }
    check(
        r#"afl 1
import "@af/git@1" as git
import "@std/types@1" as std
workflow refined_inputs {
  inputs {
    branch_name: git.Branch
    email: std.Email
    slug: std.Slug
    date: std.DateIso
  }
  outputs { email: in.email }
}
"#,
        &inputs,
    );
}

#[test]
fn none_matches_either_empty_optional_union_member() {
    let optional = |name| json!({"kind": "optional", "value": {"kind": "scalar", "value": name}});
    check(
        r#"afl 1
workflow matches {
  inputs { choice: Optional<Int> | Optional<Text>, expected: Bool }
  step selected = match in.choice {
    none => { emit true },
    _ => { emit false }
  }
  let expression = match in.choice {
    none => { emit true },
    _ => { emit false }
  }
  require selected == in.expected else cancel("wrong step match")
  require expression == in.expected else cancel("wrong inline match")
  outputs { matched: selected }
}
"#,
        &[
            (
                json!({"choice": {"type": optional("Int"), "value": null}, "expected": true}),
                true,
            ),
            (
                json!({"choice": {"type": optional("Text"), "value": null}, "expected": true}),
                true,
            ),
            (
                json!({"choice": {"type": optional("Int"), "value": 7}, "expected": false}),
                true,
            ),
        ],
    );
}

#[test]
fn identifier_inputs_follow_the_signing_syntax() {
    check(
        r#"afl 1
workflow identifiers {
  inputs { target: Identifier | Int }
  outputs { target: in.target }
}
"#,
        &[
            (json!({"target": "Build-2.1_ok"}), true),
            (json!({"target": 42}), true),
            (json!({"target": "two words"}), false),
        ],
    );
}

#[test]
fn union_input_selection_uses_durable_scalar_syntax() {
    for (ty, input, member) in [
        ("Principal | Bytes", "principal:alice", Some("Principal")),
        ("Principal | Bytes", "AQI", Some("Bytes")),
        ("Principal | Bool", "principal:alice", Some("Principal")),
        ("Principal | Bool", "principal:ALICE", None),
        ("Principal | Bool", "PRINCIPAL:alice", None),
        ("Bytes | Bool", "hello", None),
        ("Bytes | Bool", "AQI=", None),
        ("Uri | Bool", "https://example.test/a b", None),
        ("Uri | Bool", "https://example.test/a%20b", Some("Uri")),
        ("Uri | Bool", "urn:example:1", Some("Uri")),
        ("std.Url | Bool", "https://example.test/a b", None),
        ("std.Url | Bool", "urn:example:1", None),
        ("std.Url | Bool", "mailto:a@b", None),
        ("std.Url | Bool", "https://", None),
        (
            "std.Url | Bool",
            "https://example.test/a%20b",
            Some("@std/types@1.Url"),
        ),
    ] {
        let source = format!(
            r#"afl 1
import "@std/types@1" as std
workflow selections {{
  inputs {{ x: {ty} }}
  outputs {{ selected: in.x }}
}}
"#,
        );
        let reports = run(&source, [json!({"x": input})]);
        let report = &reports[0];
        assert_eq!(
            report.passed,
            member.is_some(),
            "{}",
            report.failure_summary()
        );
        if let Some(member) = member {
            assert_eq!(
                outputs(report)["selected"],
                json!({"type": {"kind": "scalar", "value": member}, "value": input})
            );
        } else {
            assert!(
                report
                    .failure_summary()
                    .contains("E0803: invalid value for")
            );
        }
    }
}

#[test]
fn bytes_inputs_require_unpadded_base64url() {
    check(
        r#"afl 1
workflow bytes_input {
  inputs { data: Bytes }
  outputs { data: in.data }
}
"#,
        &[
            (json!({"data": ""}), true),
            (json!({"data": "_w"}), true),
            (json!({"data": "AQI"}), true),
            (json!({"data": "hello"}), false),
            (json!({"data": "AQI="}), false),
            (json!({"data": "AQJ"}), false),
            (json!({"data": "principal:ALICE"}), false),
        ],
    );
}

#[test]
fn git_sha_union_inputs_need_the_documented_prefix() {
    let sha1 = "a".repeat(40);
    let sha256 = "a".repeat(64);
    check(
        r#"afl 1
import "@af/git@1" as git
workflow commits {
  inputs { commit: git.Sha | Int }
  outputs { commit: in.commit }
}
"#,
        &[
            (json!({"commit": sha1}), false),
            (json!({"commit": sha256}), false),
            (json!({"commit": format!("sha1:{sha1}")}), true),
            (json!({"commit": format!("sha256:{sha256}")}), true),
            (json!({"commit": format!("sha1:{}", "a".repeat(39))}), false),
            (
                json!({"commit": format!("sha1:{}", sha1.to_ascii_uppercase())}),
                false,
            ),
        ],
    );
}

#[test]
fn evaluated_and_explicit_inputs_validate_identifiers() {
    for (ty, expression) in [
        ("Identifier", "policy.allowed_metrics[0]"),
        ("Optional<Identifier>", "some(policy.allowed_metrics[0])"),
    ] {
        let source = format!(
            r#"afl 1
workflow checked_inputs {{
  inputs {{ id: {ty} = {expression} }}
  outputs {{ id: in.id }}
}}
"#,
        );
        check_with_policy(
            &source,
            json!({"allowed_metrics": ["two words"]}),
            &[
                (json!({"id": "two words"}), false),
                (json!({}), false),
                (json!({"id": "hits"}), true),
            ],
        );
        check_with_policy(
            &source,
            json!({"allowed_metrics": ["hits"]}),
            &[(json!({}), true)],
        );
    }
}
