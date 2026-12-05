use super::*;
use crate::worker::KimiWorker;
use af_runner::task::{Unstarted, WorkerAccess, WorkerModelAdapter, WorkerValue};
use af_source_git::Entry;
use af_source_git::task::{
    TASK_SOURCE_ORIGIN_SCHEMA, TaskSourceOrigin, capture_snapshot, write_origin,
};
use serde_json::{Value, json};
use std::{fs, time::Duration};

struct Fixture {
    root: tempfile::TempDir,
    cas: Cas,
    tree: PathBuf,
    snapshot: String,
    worker: KimiWorker,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tree");
        fs::create_dir(&tree).unwrap();
        let cas = Cas::open(root.path().join("cas")).unwrap();
        let manifest = Manifest::new(
            files
                .iter()
                .map(|(path, text)| {
                    let destination = tree.join(path);
                    fs::create_dir_all(destination.parent().unwrap()).unwrap();
                    fs::write(destination, text).unwrap();
                    Entry {
                        path: (*path).into(),
                        content: cas.put(text.as_bytes()).unwrap(),
                        kind: EntryKind::File,
                        size: text.len() as u64,
                    }
                })
                .collect(),
        )
        .unwrap();
        let origin = write_origin(
            &cas,
            &TaskSourceOrigin::Captured {
                schema: TASK_SOURCE_ORIGIN_SCHEMA.into(),
                repository_id: "fixture".into(),
                content_digest: manifest.content_digest(),
                source_revision: None,
            },
        )
        .unwrap();
        let snapshot = capture_snapshot(&cas, &manifest, &origin, None).unwrap();
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        fs::write(
            profile.join("config.toml"),
            "[providers.fixture]\ntype = 'kimi'\napi_key = 'synthetic'\n[models.fixture]\nprovider = 'fixture'\nmodel = 'fixture'\n",
        )
        .unwrap();
        let program = root.path().join("kimi");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
root=${0%/*}
printf '%s' "$2" > "$root/prompt"
exec /bin/cat "$root/response"
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let staged = crate::Profile::stage(&profile).unwrap();
        let model = crate::configured_models(&staged)
            .unwrap()
            .models
            .remove(0)
            .id;
        let worker = KimiWorker::new(program.to_str().unwrap().into(), profile, model);
        Self {
            root,
            cas,
            tree,
            snapshot,
            worker,
        }
    }

    fn invoke(&self, goal: &str, changes: Vec<Value>) -> Result<Result<Vec<u8>, String>, String> {
        let request = WorkerRequest::new(
            "Return a typed report.",
            BTreeMap::from([
                (
                    "source".into(),
                    vec![WorkerValue {
                        artifact_id: self.snapshot.clone(),
                        artifact_type: SOURCE_TREE_V1.into(),
                        snapshot_id: Some(self.snapshot.clone()),
                        payload: json!({"snapshot_id": self.snapshot}),
                    }],
                ),
                (
                    "requirements".into(),
                    vec![WorkerValue {
                        artifact_id: digest_bytes(b"requirements"),
                        artifact_type: "af/Requirements@1".into(),
                        snapshot_id: None,
                        payload: json!({"text": goal}),
                    }],
                ),
            ]),
            vec![],
            BTreeMap::from([("report".into(), json!({"type":"object"}))]),
        );
        let response = json!({
            "changes": changes,
            "reply": {"schema": "af.worker-reply/1", "outputs": {"report": [{}]}}
        });
        let meta = json!({"role":"meta","type":"system.version","model":"fixture"});
        let frame = json!({"role":"assistant","content":response.to_string()});
        fs::write(
            self.root.path().join("response"),
            format!("{meta}\n{frame}\n"),
        )
        .unwrap();
        self.worker
            .invoke_started(
                &self.cas,
                &self.tree,
                request.rendered().unwrap(),
                Duration::from_secs(15),
                WorkerAccess::WriteSource,
                None,
                &[],
            )
            .map(|returned| returned.message)
            .map_err(|Unstarted(returned)| returned.message.unwrap_err().to_string())
    }

    fn presented(&self) -> Vec<Value> {
        let prompt = fs::read_to_string(self.root.path().join("prompt")).unwrap();
        let (_, files) = prompt
            .rsplit_once("\n\nSource files (JSON lines):\n")
            .unwrap();
        files
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_unstarted(&self, result: Result<Result<Vec<u8>, String>, String>, expected: &str) {
        let error = result.unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(!self.root.path().join("prompt").exists());
    }

    fn assert_contents(&self, path: &str, expected: &str) {
        assert_eq!(fs::read(self.tree.join(path)).unwrap(), expected.as_bytes());
    }
}

fn replace_file(path: &str, before: &str, text: &str) -> Value {
    json!({"path": path, "before": digest_bytes(before.as_bytes()), "text": text})
}

fn replace_span(path: &str, source: &str, before: &str) -> Value {
    let mut edit = replace_file(path, source, "Porch lamps stay lit");
    edit["span"] = json!({"offset": 0, "before": before});
    edit
}

#[test]
fn complete_scan_ranks_contextual_quotes_and_keeps_related_tests() {
    let source = "Evening lantern protocol\nThe reading room is open.\n";
    let test = "assert True  # revise corresponding test\n";
    let updated = "Evening lantern protocol\nThe reading room is closed.\n";
    for context in ["", "Background: \"Evening lantern protocol\"."] {
        for instruction in [
            "Close the room and revise its corresponding test.",
            "Replace \"The reading room is open\" with \"The reading room is closed\". Revise its corresponding test.",
        ] {
            let fixture = Fixture::new(&[("a_test.py", test), ("z_source.py", source)]);
            let goal = format!("{instruction}\n{context}");
            fixture
                .invoke(
                    &goal,
                    vec![
                        replace_file("z_source.py", source, updated),
                        replace_file("a_test.py", test, "assert False\n"),
                    ],
                )
                .unwrap()
                .unwrap();
            let presented = fixture.presented();
            assert_eq!(presented.len(), 2);
            if !context.is_empty() {
                assert_eq!(presented[0]["path"], "z_source.py");
            }
            fixture.assert_contents("z_source.py", updated);
            fixture.assert_contents("a_test.py", "assert False\n");
        }
    }
}

#[test]
fn incomplete_scan_includes_every_explicit_path_or_refuses_before_start() {
    let source = "The reading room is open.\n";
    let test = "Evening lantern protocol\n";
    let unrelated = "x".repeat(MAX_BLOB_BYTES + 1);
    let files = [
        ("docs/a.md", source),
        ("docs/b.md", test),
        ("zz.txt", &unrelated),
    ];
    for context in ["", "Background: \"Evening lantern protocol\"."] {
        for selector in [
            "",
            "Replace \"The reading room is open\" with \"The reading room is closed\".",
        ] {
            let fixture = Fixture::new(&files);
            let goal = format!("Edit docs/a.md. Edit docs/b.md.\n{selector}\n{context}");
            fixture
                .invoke(
                    &goal,
                    vec![
                        replace_file("docs/a.md", source, "The reading room is closed.\n"),
                        replace_file("docs/b.md", test, "Updated lantern protocol\n"),
                    ],
                )
                .unwrap()
                .unwrap();
            let presented = fixture.presented();
            assert_eq!(presented.len(), 2);
            assert!(presented.iter().any(|file| file["path"] == "docs/a.md"));
            assert!(presented.iter().any(|file| file["path"] == "docs/b.md"));
            fixture.assert_contents("docs/a.md", "The reading room is closed.\n");
            fixture.assert_contents("docs/b.md", "Updated lantern protocol\n");

            for path in ["docs/missing.md", "zz.txt"] {
                let fixture = Fixture::new(&files);
                let refused_goal = format!("{goal}\nEdit {path}.");
                fixture.assert_unstarted(fixture.invoke(&refused_goal, vec![]), path);
                fixture.assert_contents("docs/a.md", source);
                fixture.assert_contents("docs/b.md", test);
            }
        }
    }
}

#[test]
fn incomplete_scan_refuses_a_required_path_that_exceeds_the_prompt_budget() {
    let full_file = "x".repeat(MAX_FILE_BYTES);
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let fixture = Fixture::new(&[
        ("a.md", "The reading room is open.\n"),
        ("b.md", &full_file),
        ("c.md", &full_file),
        ("d.md", &full_file),
        ("e.md", &full_file),
        ("zz.txt", &oversized),
    ]);
    let goal = "Edit a.md. Edit b.md. Edit c.md. Edit d.md. Edit e.md.\n\
        Replace \"The reading room is open\" with \"The reading room is closed\".";
    fixture.assert_unstarted(
        fixture.invoke(goal, vec![]),
        "cannot present requested file e.md",
    );
}

#[test]
fn incomplete_selector_and_apply_count_the_same_source_tokens() {
    let old = "Café team’s lantern glows";
    let embedded = format!("{old}word\n");
    let prefix = format!("{embedded}{old}\n");
    let source = format!("{prefix}{}", "Unrelated text\n".repeat(1300));
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let goal = format!("Edit guide.md. Replace \"{old}\" with \"Porch lamps stay lit\".");
    let fixture = Fixture::new(&[("guide.md", &source), ("zz.txt", &oversized)]);
    fixture
        .invoke(&goal, vec![replace_span("guide.md", &source, old)])
        .unwrap()
        .unwrap();
    let presented = fixture.presented();
    assert_eq!(presented.len(), 1);
    let excerpt = presented[0]["text"].as_str().unwrap();
    assert_eq!(excerpt.len(), 4096);
    assert!(excerpt.starts_with(&prefix));
    let expected = format!(
        "{embedded}{}",
        source[embedded.len()..].replacen(old, "Porch lamps stay lit", 1)
    );
    fixture.assert_contents("guide.md", &expected);

    let duplicate = format!("{source}{old}\n");
    let fixture = Fixture::new(&[("guide.md", &duplicate), ("zz.txt", &oversized)]);
    fixture.assert_unstarted(fixture.invoke(&goal, vec![]), "selector 1 is ambiguous");
    fixture.assert_contents("guide.md", &duplicate);
}

#[test]
fn apply_checks_full_file_boundaries_and_uniqueness_at_excerpt_end() {
    let old = "The lantern glows";
    let prefix = "Evening lantern protocol";
    let at_limit = format!(
        "{prefix}{}{old}",
        " ".repeat(4096 - prefix.len() - old.len())
    );
    let padding = "Unrelated text\n".repeat(1300);
    let goal = "Edit z-guide.md. Edit a-note.md. Background: \"Evening lantern protocol\".";
    for (suffix, refusal) in [
        (format!("\n{padding}"), None),
        (
            format!("\n{padding}{old}\n"),
            Some("ambiguous span preimage"),
        ),
        (
            format!("word\n{padding}{old}\n"),
            Some("stale or unpresented span preimage"),
        ),
    ] {
        let source = format!("{at_limit}{suffix}");
        let fixture = Fixture::new(&[("z-guide.md", &source), ("a-note.md", "Old note\n")]);
        let result = fixture
            .invoke(
                goal,
                vec![
                    replace_file("a-note.md", "Old note\n", "New note\n"),
                    replace_span("z-guide.md", &source, old),
                ],
            )
            .unwrap();
        let presented = fixture.presented();
        let excerpt = presented
            .iter()
            .find(|file| file["path"] == "z-guide.md")
            .unwrap();
        assert_eq!(excerpt["offset"], 0);
        assert_eq!(excerpt["text"], at_limit);
        if let Some(refusal) = refusal {
            let error = result.unwrap_err();
            assert!(error.contains(refusal), "{error}");
            fixture.assert_contents("a-note.md", "Old note\n");
            fixture.assert_contents("z-guide.md", &source);
        } else {
            result.unwrap();
            fixture.assert_contents("a-note.md", "New note\n");
            fixture.assert_contents(
                "z-guide.md",
                &format!("{}{suffix}", at_limit.replace(old, "Porch lamps stay lit")),
            );
        }
    }
}
