use std::{fs, path::Path};

use afl_engine::{
    reducer::{Outcome, Program},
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
fn annotated_empty_values_keep_their_element_types() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
workflow empty_values {
  let l: List<Int> = []
  let o: Optional<Int> = none
  step selected = match o {
    some(x) => { emit l[0] + x + 1 },
    none => { emit 0 }
  }
  outputs { selected: selected, items: l, missing: o }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    assert_eq!(
        program
            .start(&mut store, "empty", &json!({}), &json!({}))
            .unwrap(),
        Outcome::Succeeded(json!({"selected": 0, "items": [], "missing": null}))
    );
}

#[test]
fn run_start_validates_refined_string_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let program = compile(
        dir.path(),
        r#"afl 1
import "@af/git@1" as git
import "@std/types@1" as std
workflow refined_inputs {
  inputs {
    branch_name: git.Branch,
    email: std.Email,
    slug: std.Slug,
    date: std.DateIso
  }
  outputs {
    branch_name: in.branch_name,
    email: in.email,
    slug: in.slug,
    date: in.date
  }
}
"#,
    );
    let mut store = Store::create(dir.path().join("store.sqlite")).unwrap();
    let valid = json!({
        "branch_name": "feature/release-2",
        "email": "A+tag@example.org",
        "slug": "release-2",
        "date": "2000-02-29"
    });
    assert_eq!(
        program
            .start(&mut store, "valid", &valid, &json!({}))
            .unwrap(),
        Outcome::Succeeded(valid.clone())
    );

    let mut nested_hyphen = valid.clone();
    nested_hyphen["branch_name"] = json!("feature/-v1");
    assert_eq!(
        program
            .start(&mut store, "nested-hyphen", &nested_hyphen, &json!({}))
            .unwrap(),
        Outcome::Succeeded(nested_hyphen)
    );

    // A label of 57 copies of é uses 63 bytes in its ASCII form.
    let longest_label = format!("a@{}.org", "é".repeat(57));
    let longest_local = format!("{}@example.org", "é".repeat(32));
    for (run_id, email) in [
        ("hyphen", "A+tag@exam-ple.org"),
        ("unicode", longest_label.as_str()),
        ("dot-atom", "É.a!#$%&'*+/=?^_`{|}~-@example.org"),
        ("local-length", longest_local.as_str()),
    ] {
        let mut inputs = valid.clone();
        inputs["email"] = json!(email);
        assert_eq!(
            program
                .start(&mut store, run_id, &inputs, &json!({}))
                .unwrap(),
            Outcome::Succeeded(inputs)
        );
    }

    let too_long_email = format!("{}@example.org", "a".repeat(243));
    let too_long_local = format!("{}a@example.org", "é".repeat(32));
    let too_long_label = format!("a@{}.org", "a".repeat(64));
    let too_long_idn_label = format!("a@{}.org", "é".repeat(58));
    let too_long_slug = "a".repeat(129);
    for (index, (field, invalid)) in [
        ("branch_name", "../x y\n--evil"),
        ("branch_name", "HEAD"),
        ("branch_name", "-feature"),
        ("branch_name", ".hidden"),
        ("branch_name", "a/.b"),
        ("branch_name", "feature.lock/topic"),
        ("branch_name", "topic."),
        ("email", "@example.org"),
        ("email", "a@example"),
        ("email", "a@exam..org"),
        ("email", "a@b@example.org"),
        ("email", "a b@example.org"),
        ("email", "a,b@example.org"),
        ("email", "\"ab\"@example.org"),
        ("email", ".ab@example.org"),
        ("email", "a..b@example.org"),
        ("email", "ab.@example.org"),
        ("email", too_long_local.as_str()),
        ("email", "a\u{7f}@example.org"),
        ("email", too_long_email.as_str()),
        ("email", "a@exam/ple.org"),
        ("email", "a@exam_ple.org"),
        ("email", "a@-example.org"),
        ("email", "a@example-.org"),
        ("email", too_long_label.as_str()),
        ("email", too_long_idn_label.as_str()),
        ("slug", ""),
        ("slug", "Release-2"),
        ("slug", "-release"),
        ("slug", "release-"),
        ("slug", "release--2"),
        ("slug", too_long_slug.as_str()),
        ("date", "1900-02-29"),
        ("date", "2024-04-31"),
        ("date", "2024-2-29"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut inputs = valid.clone();
        inputs[field] = json!(invalid);
        assert!(
            program
                .start(&mut store, &format!("invalid-{index}"), &inputs, &json!({}))
                .is_err(),
            "accepted {field} input {invalid:?}"
        );
    }
}
