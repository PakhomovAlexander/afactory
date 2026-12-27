use afl_sim::Suite;
use serde_json::{Value, json};

/// Runs one case per input set and asserts whether the simulator accepts it.
fn check(workflow: &str, inputs: &[(Value, bool)]) {
    check_with_policy(workflow, json!({}), inputs);
}

fn check_with_policy(workflow: &str, policy: Value, inputs: &[(Value, bool)]) {
    let cases: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(index, (inputs, _))| {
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
    let reports = suite.run(&compilation.ir, 1, false);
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
