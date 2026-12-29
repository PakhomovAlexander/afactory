use std::{fs, path::Path};

use afl_engine::{
    reducer::{Error, Outcome, Program},
    storage::Store,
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

#[test]
fn union_values_coerce_to_concrete_list_items_and_allowlist_members() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow narrow {
  policy { allowed: List<Text> }
  inputs {
    xs: List<Identifier | Text>
    choice: Identifier | Text within policy.allowed
  }
  let result: List<Text> | Bool = in.xs
  outputs { result: result, allowed: in.choice within policy.allowed }
}
"#,
    );
    let identifier = json!({"kind": "scalar", "value": "Identifier"});
    let tagged = json!({"type": identifier, "value": "first"});
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert_eq!(
        program
            .start(
                &mut store,
                "narrow",
                &json!({"xs": [tagged, "second"], "choice": tagged}),
                &json!({"allowed": ["first"]}),
            )
            .unwrap(),
        Outcome::Succeeded(json!({
            "result": {
                "type": {"kind": "list", "value": {"kind": "scalar", "value": "Text"}},
                "value": ["first", "second"]
            },
            "allowed": true,
        }))
    );
}

#[test]
fn union_coercions_tag_members() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow unions {
  let number: Int | Text = 5
  let items: List<Int | Text> = [7]
  outputs {
    number: number
    nested: { items: items }
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let int = json!({"kind": "scalar", "value": "Int"});
    let expected = Outcome::Succeeded(json!({
        "number": {"type": int, "value": 5},
        "nested": {"items": [{"type": int, "value": 7}]}
    }));
    assert_eq!(
        program
            .start(&mut store, "union", &json!({}), &json!({}))
            .unwrap(),
        expected
    );
    assert_eq!(program.resume(&mut store, "union").unwrap(), expected);
}

#[test]
fn union_coercions_tag_the_unique_compatible_arm() {
    let link = "https://example.test/a";
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let scalar = |name: &str| json!({"kind": "scalar", "value": name});
    let int_or_text = json!({"kind": "union", "value": [scalar("Int"), scalar("Text")]});
    let sha_type = scalar("@af/git@1.Sha");
    for (source, inputs, expected) in [
        (
            r#"afl 1
import "@std/types@1" as std
workflow urls {
  inputs { links: List<std.Url> }
  let widened: List<Uri> | List<Text> = in.links
  outputs { result: widened }
}
"#,
            json!({"links": [link]}),
            json!({
                "type": {"kind": "list", "value": scalar("Uri")},
                "value": [link]
            }),
        ),
        (
            r#"afl 1
workflow empty_list {
  let xs: List<Int> = []
  let widened: List<Int | Text> | List<Bool> = xs
  outputs { result: widened }
}
"#,
            json!({}),
            json!({
                "type": {"kind": "list", "value": int_or_text},
                "value": []
            }),
        ),
        (
            r#"afl 1
workflow absent {
  let o: Optional<Int> = none
  let widened: Optional<Int | Text> | Optional<Bool> = o
  outputs { result: widened }
}
"#,
            json!({}),
            json!({
                "type": {"kind": "optional", "value": int_or_text},
                "value": null
            }),
        ),
        (
            r#"afl 1
import "@af/git@1" as git
workflow commits {
  inputs { commits: List<git.Sha> }
  let widened: List<git.Sha | Int> | List<Text> = in.commits
  outputs { result: widened }
}
"#,
            json!({"commits": [sha]}),
            json!({
                "type": {
                    "kind": "list",
                    "value": {"kind": "union", "value": [sha_type, scalar("Int")]}
                },
                "value": [{"type": sha_type, "value": sha}]
            }),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let program = compile(dir.path(), source);
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        assert_eq!(
            program
                .start(&mut store, "union", &inputs, &json!({}))
                .unwrap(),
            Outcome::Succeeded(json!({"result": expected})),
            "{source}"
        );
    }
}

#[test]
fn union_coercions_refuse_ambiguous_nested_arms() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@af/git@1" as git
workflow commits {
  inputs { commits: List<git.Sha> }
  let widened: List<git.Sha | Text> | List<git.Sha | Int> = in.commits
  outputs { result: widened }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let empty = json!({});
    for (run_id, sha) in [
        ("bare", sha.to_owned()),
        ("prefixed", format!("sha1:{sha}")),
    ] {
        let inputs = json!({"commits": [sha]});
        assert!(
            matches!(
                program.start(&mut store, run_id, &inputs, &empty),
                Err(Error::Invalid("missing or invalid union alternative"))
            ),
            "{sha}"
        );
    }
}

#[test]
fn union_inputs_tag_unique_matches_and_prefer_text() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow unions {
  inputs {
    choice: Int | Text
    quantity: Int | Size
    spelling: Text | Identifier
  }
  outputs {
    choice: in.choice
    spelling: in.spelling
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let text = json!({"kind": "scalar", "value": "Text"});
    assert_eq!(
        program
            .start(
                &mut store,
                "union",
                &json!({"choice": "hello", "quantity": -1, "spelling": "plain"}),
                &json!({}),
            )
            .unwrap(),
        Outcome::Succeeded(json!({
            "choice": {"type": text, "value": "hello"},
            "spelling": {"type": text, "value": "plain"},
        }))
    );
    for inputs in [
        json!({"choice": false, "quantity": -1, "spelling": "plain"}),
        json!({"choice": "hello", "quantity": 1, "spelling": "plain"}),
    ] {
        assert!(
            program
                .validate_bindings(&inputs, &json!({}), &json!({}))
                .is_err()
        );
    }
}

#[test]
fn union_input_selection_uses_durable_scalar_syntax() {
    let scalar = |name: &str| json!({"kind": "scalar", "value": name});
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
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            r#"afl 1
import "@std/types@1" as std
workflow selections {{
  inputs {{ x: {ty} }}
  outputs {{ selected: in.x }}
}}
"#,
        );
        let program = compile(dir.path(), &source);
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let outcome = program.start(&mut store, "select", &json!({"x": input}), &json!({}));
        if let Some(member) = member {
            assert_eq!(
                outcome.unwrap(),
                Outcome::Succeeded(json!({"selected": {"type": scalar(member), "value": input}}))
            );
        } else {
            assert!(matches!(outcome, Err(Error::Invalid(_))), "{input}");
        }
    }
}

#[test]
fn bytes_size_and_timestamp_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow units {
  inputs {
    data: Bytes
    length: Size
    time: Timestamp
  }
  outputs {
    data: in.data
    length: in.length
    time: in.time
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let input = json!({"data": "AQI", "length": 2, "time": 0});
    assert_eq!(
        program
            .start(&mut store, "units", &input, &json!({}))
            .unwrap(),
        Outcome::Succeeded(input)
    );
    for input in [
        json!({"data": [1, 2], "length": 2, "time": 0}),
        json!({"data": "hello", "length": 2, "time": 0}),
        json!({"data": "AQI=", "length": 2, "time": 0}),
        json!({"data": "AQJ", "length": 2, "time": 0}),
        json!({"data": "principal:ALICE", "length": 2, "time": 0}),
        json!({"data": "AQI", "length": -1, "time": 0}),
        json!({"data": "AQI", "length": 1.5, "time": 0}),
        json!({"data": "AQI", "length": 2, "time": "1970-01-01T00:00:00Z"}),
    ] {
        assert!(
            program
                .validate_bindings(&input, &json!({}), &json!({}))
                .is_err(),
            "{input}"
        );
    }
}

#[test]
fn within_input_enforces_uri_prefix_and_list_subset() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow allowlists {
  inputs {
    source: Uri within policy.etl_sources
    metrics: List<Identifier> within policy.allowed_metrics
  }
  outputs { source: in.source }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let policy = json!({
        "etl_sources": ["https://example.test/data/"],
        "allowed_metrics": ["hits", "misses"]
    });
    let uri = "https://example.test/data/today";
    assert_eq!(
        program
            .start(
                &mut store,
                "allowed",
                &json!({"source": uri, "metrics": ["misses", "hits"]}),
                &policy,
            )
            .unwrap(),
        Outcome::Succeeded(json!({"source": uri}))
    );
    for inputs in [
        json!({"source": "https://other.test/data/today", "metrics": []}),
        json!({"source": "https://example.test/data/../private", "metrics": ["hits"]}),
        json!({"source": "https://example.test/data/%2e%2e/private", "metrics": []}),
        json!({"source": "https:example.test/data/today", "metrics": []}),
        json!({"source": uri, "metrics": ["hits", "outside"]}),
    ] {
        assert!(matches!(
            program.validate_bindings(&inputs, &policy, &json!({})),
            Err(Error::Invalid("input outside allowlist"))
        ));
    }

    let mut policy = policy;
    policy["etl_sources"] = json!(["https:example.test/data/"]);
    assert!(matches!(
        program.validate_bindings(&json!({"source": uri, "metrics": []}), &policy, &json!({}),),
        Err(Error::Invalid("input outside allowlist"))
    ));
}

#[test]
fn within_uri_expression_refuses_path_escapes_and_other_origins() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow prefix {
  inputs { source: Uri }
  outputs { allowed: in.source within policy.etl_sources }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let policy = json!({"etl_sources": ["https://example.test/data/"]});
    for (index, (source, allowed)) in [
        ("https://example.test/data/today", true),
        ("https:example.test/data/today", false),
        ("https:///example.test/data/today", false),
        ("https://example.test/database/today", false),
        ("https://example.test/data/%2e%2e/private", false),
        ("https://example.test/data/today%2fother", false),
        ("https://example.test:444/data/today", false),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            program
                .start(
                    &mut store,
                    &format!("prefix-{index}"),
                    &json!({"source": source}),
                    &policy,
                )
                .unwrap(),
            Outcome::Succeeded(json!({"allowed": allowed}))
        );
    }
}

#[test]
fn structural_actor_cannot_tag_missing_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    for field in ["started_by", "requested_by"] {
        let source = format!(
            r#"afl 1
workflow actor {{
  let actor: Principal | Text = run.{field}
  outputs {{ actor: actor }}
}}
"#,
        );
        let program = compile(dir.path(), &source);
        assert!(matches!(
            program.start(&mut store, field, &json!({}), &json!({})),
            Err(Error::Invalid("missing or invalid union alternative"))
        ));
    }
}

#[test]
fn run_metadata_is_available_on_start_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow metadata {
  outputs {
    id: run.id
    starter: run.started_by
    requester: run.requested_by
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let expected =
        Outcome::Succeeded(json!({"id": "metadata", "starter": null, "requester": null}));
    assert_eq!(
        program
            .start(&mut store, "metadata", &json!({}), &json!({}))
            .unwrap(),
        expected
    );
    assert_eq!(program.resume(&mut store, "metadata").unwrap(), expected);
}

#[test]
fn run_metadata_defaults_are_checked_when_the_run_is_bound() {
    let dir = tempfile::tempdir().unwrap();
    let source = r#"afl 1
workflow metadata_defaults {
  inputs {
    label: Text within policy.labels = run.id
    requester: Principal = run.requested_by
  }
  policy { labels: List<Text> }
  outputs { label: in.label, requester: in.requester }
}
"#;
    let program = compile(dir.path(), source);
    let empty = json!({});
    let policy = json!({"labels": ["allowed", "explicit", "unused"]});
    program.validate_bindings(&empty, &policy, &empty).unwrap();
    assert!(matches!(
        program.validate_bindings(&json!({"label": "refused"}), &policy, &empty),
        Err(Error::Invalid("input outside allowlist"))
    ));

    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let outcome = program.start(&mut store, "allowed", &empty, &policy);
    assert!(matches!(outcome, Err(Error::Reference(_))), "{outcome:?}");
    let outcome = program.resume(&mut store, "allowed");
    assert!(matches!(outcome, Err(Error::Reference(_))), "{outcome:?}");
    let inputs = json!({"requester": "principal:alice"});
    let expected = Outcome::Succeeded(json!({"label": "explicit", "requester": "principal:alice"}));
    assert_eq!(
        program
            .start(&mut store, "explicit", &inputs, &policy)
            .unwrap(),
        expected
    );
    assert_eq!(program.resume(&mut store, "explicit").unwrap(), expected);
    assert!(matches!(
        program.start(&mut store, "refused", &empty, &policy),
        Err(Error::Invalid("input outside allowlist"))
    ));

    let unused = compile(dir.path(), &source.replace(", requester: in.requester", ""));
    assert_eq!(
        unused.start(&mut store, "unused", &empty, &policy).unwrap(),
        Outcome::Succeeded(json!({"label": "unused"}))
    );
}

#[test]
fn union_reasons_survive_exhaustion_and_reopen() {
    for (action, expected) in [
        ("cancel", Outcome::Cancelled("exhausted".into())),
        ("escalate", Outcome::Escalated("exhausted".into())),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = r#"afl 1
workflow exhausted {
  inputs { reason: Identifier | Text }
  limits { max_wall: 2m, max_active_wall: 2m }
  step looped = revise(initial: { number: 0 }, max_iterations: 1,
                       on_exhaust: ACTION(in.reason)) state {
    continue { number: state.number + 1 }
  }
}
"#;
        let program = compile(dir.path(), &source.replace("ACTION", action));
        let path = dir.path().join("store.sqlite");
        let mut store = Store::create(&path).unwrap();
        let tagged =
            json!({"type": {"kind": "scalar", "value": "Identifier"}, "value": "exhausted"});
        let inputs = json!({"reason": tagged});
        let policy = json!({});
        assert_eq!(
            program
                .start(&mut store, "exhausted", &inputs, &policy)
                .unwrap(),
            expected
        );
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(program.resume(&mut store, "exhausted").unwrap(), expected);
        let direct = format!(
            r#"afl 1
workflow terminal {{
  inputs {{ reason: Identifier | Text }}
  require false else {action}(in.reason)
}}
"#,
        );
        let program = compile(dir.path(), &direct);
        assert_eq!(
            program
                .start(&mut store, "direct", &inputs, &policy)
                .unwrap(),
            expected
        );
    }
}

#[test]
fn revise_exhaustion_preserves_cancel_and_escalate_reasons() {
    for (action, expected) in [
        ("cancel", Outcome::Cancelled("budget exhausted".into())),
        ("escalate", Outcome::Escalated("budget exhausted".into())),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = r#"afl 1
workflow exhausted {
  limits { max_wall: 2m, max_active_wall: 2m }
  step looped = revise(initial: { number: 0 }, max_iterations: 1,
                       on_exhaust: ACTION("budget exhausted")) state {
    continue { number: state.number + 1 }
  }
}
"#;
        let program = compile(dir.path(), &source.replace("ACTION", action));
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        assert_eq!(
            program
                .start(&mut store, "exhausted", &json!({}), &json!({}))
                .unwrap(),
            expected
        );
        assert_eq!(program.resume(&mut store, "exhausted").unwrap(), expected);
    }
}

#[test]
fn only_a_uri_allowlist_matches_by_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@std/types@1" as std
workflow exact_urls {
  policy { pages: List<std.Url> }
  inputs { page: std.Url within policy.pages }
  outputs { page: in.page }
}
"#,
    );
    let policy = json!({"pages": ["https://example.test/a/"]});
    let check = |page: &str| program.validate_bindings(&json!({"page": page}), &policy, &json!({}));
    check("https://example.test/a/").unwrap();
    assert!(matches!(
        check("https://example.test/a/private"),
        Err(Error::Invalid("input outside allowlist"))
    ));
}

#[test]
fn match_literal_guards_use_the_subject_type() {
    let optional = |name| json!({"kind": "optional", "value": {"kind": "scalar", "value": name}});
    let union = "Optional<Int> | Optional<Text>";
    for (ty, value, pattern, expected) in [
        ("Optional<Int | Text>", json!(null), "none", true),
        ("Optional<Int> | Text", json!(null), "none", true),
        ("Optional<Int> | Text", json!("present"), "none", false),
        ("Int | Text", json!(7), "6 | 7", true),
        (
            union,
            json!({"type": optional("Int"), "value": null}),
            "none",
            true,
        ),
        (
            union,
            json!({"type": optional("Text"), "value": null}),
            "none",
            true,
        ),
        (
            union,
            json!({"type": optional("Int"), "value": 7}),
            "none",
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            r#"afl 1
workflow matches {{
  inputs {{ choice: {ty} }}
  step selected = match in.choice {{
    {pattern} => {{ emit true }}
    _ => {{ emit false }}
  }}
  let expression = match in.choice {{
    {pattern} => {{ emit true }}
    _ => {{ emit false }}
  }}
  outputs {{ step_result: selected, inline_result: expression }}
}}
"#,
        );
        let program = compile(dir.path(), &source);
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        assert_eq!(
            program
                .start(&mut store, "match", &json!({"choice": value}), &json!({}))
                .unwrap(),
            Outcome::Succeeded(json!({"step_result": expected, "inline_result": expected}))
        );
    }
}

#[test]
fn declared_policy_allowlists_use_decoded_values() {
    for (input_ty, item_ty, allowed, refused) in [
        ("Int | Text", "Int | Text", json!(7), json!("7")),
        ("Int", "Int | Text", json!(7), json!(8)),
        (
            "Optional<Text>",
            "Optional<Text>",
            json!("yes"),
            json!("no"),
        ),
    ] {
        for (clause, condition) in [
            ("", "in.choice within policy.allowed"),
            (" within policy.allowed", "true"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let source = format!(
                r#"afl 1
workflow allowlists {{
  policy {{ allowed: List<{item_ty}> }}
  inputs {{ choice: {input_ty}{clause} }}
  outputs {{ allowed: {condition} }}
}}
"#,
            );
            let program = compile(dir.path(), &source);
            let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
            let policy = json!({"allowed": [allowed]});
            for (run_id, value, expected) in
                [("allowed", &allowed, true), ("refused", &refused, false)]
            {
                let outcome = program.start(&mut store, run_id, &json!({"choice": value}), &policy);
                if expected || clause.is_empty() {
                    assert_eq!(
                        outcome.unwrap(),
                        Outcome::Succeeded(json!({"allowed": expected}))
                    );
                } else {
                    assert!(matches!(
                        outcome,
                        Err(Error::Invalid("input outside allowlist"))
                    ));
                }
            }
            assert!(matches!(
                program.validate_bindings(
                    &json!({"choice": allowed}),
                    &json!({"allowed": false}),
                    &json!({}),
                ),
                Err(Error::Invalid("invalid input list"))
            ));
        }
    }
}

#[test]
fn union_widening_keeps_a_decoded_git_sha() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@af/git@1" as git
workflow widen {
  inputs { commit: git.Sha | Int }
  let widened: git.Sha | Int | Text = in.commit
  outputs { commit: widened }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let sha = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
        program
            .start(&mut store, "widen", &json!({"commit": sha}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({
            "commit": {
                "type": {"kind": "scalar", "value": "@af/git@1.Sha"},
                "value": sha
            }
        })),
    );
}

#[test]
fn negated_within_refuses_non_list_operands() {
    for condition in [
        "in.metric within policy.allowed_metrics",
        "in.metrics within policy.allowed_metrics",
        "in.source within policy.etl_sources",
        "policy.allowed_metrics within in.metrics",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            r#"afl 1
workflow malformed {{
  inputs {{ metric: Identifier, metrics: List<Identifier>, source: Uri }}
  outputs {{ allowed: !({condition}) }}
}}
"#,
        );
        let program = compile(dir.path(), &source);
        let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
        let inputs =
            json!({"metric": "hits", "metrics": ["hits"], "source": "https://example.test/data/"});
        let policy =
            json!({"allowed_metrics": "hits", "etl_sources": "https://example.test/data/"});
        assert!(matches!(
            program.start(&mut store, "malformed", &inputs, &policy),
            Err(Error::Invalid("list value"))
        ));
    }
}

#[test]
fn union_widening_uses_the_member_that_accepts_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@std/types@1" as std
workflow widen {
  inputs { link: std.Url | Int }
  let widened: Uri | Int = in.link
  outputs { link: widened }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let link = "https://example.test/a";
    assert_eq!(
        program
            .start(&mut store, "widen", &json!({"link": link}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({
            "link": {"type": {"kind": "scalar", "value": "Uri"}, "value": link}
        })),
    );
}

#[test]
fn union_widening_refuses_ambiguous_arms_in_either_order() {
    let scalar = |name: &str| json!({"kind": "scalar", "value": name});
    let list = |item: serde_json::Value| json!({"kind": "list", "value": item});
    let union = |arms: &[serde_json::Value]| json!({"kind": "union", "value": arms});
    let member = list(scalar("Int"));
    let boolean = scalar("Bool");
    let from = union(&[member.clone(), boolean.clone()]);
    let left = list(union(&[scalar("Int"), scalar("Text")]));
    let right = list(union(&[scalar("Int"), scalar("Identifier")]));
    let value = json!([1]);
    let tagged = json!({"type": member, "value": value});
    let to = union(&[member.clone(), scalar("Text")]);
    for invalid in [
        value.clone(),
        json!({"type": scalar("Text"), "value": "not a source member"}),
    ] {
        assert_eq!(
            afl_ir::runtime::normalize(invalid, &to, &from),
            Err("missing or invalid union alternative")
        );
    }
    for [first, second] in [[left.clone(), right.clone()], [right, left]] {
        let to = union(&[first, second, boolean.clone()]);
        assert_eq!(
            afl_ir::runtime::normalize(tagged.clone(), &to, &from),
            Err("missing or invalid union alternative")
        );
        assert_eq!(
            afl_ir::runtime::normalize(value.clone(), &to, &member),
            Err("missing or invalid union alternative")
        );
    }
}

#[test]
fn none_selects_the_optional_union_member() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow absent {
  let missing: Optional<Int> | Text = none
  outputs { result: missing }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let empty = json!({});
    assert_eq!(
        program.start(&mut store, "absent", &empty, &empty).unwrap(),
        Outcome::Succeeded(json!({"result": {
            "type": {"kind": "optional", "value": {"kind": "scalar", "value": "Int"}},
            "value": null
        }}))
    );

    let scalar = |name| json!({"kind": "scalar", "value": name});
    let optional = |item| json!({"kind": "optional", "value": item});
    let from = optional(json!({"kind": "empty"}));
    for arms in [
        [scalar("Int"), scalar("Text")],
        [optional(scalar("Int")), optional(scalar("Text"))],
    ] {
        let to = json!({"kind": "union", "value": arms});
        assert_eq!(
            afl_ir::runtime::normalize(json!(null), &to, &from),
            Err("missing or invalid union alternative")
        );
    }
}
