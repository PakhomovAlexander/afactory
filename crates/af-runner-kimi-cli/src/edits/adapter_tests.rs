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
                        path: encode_path(path.as_bytes()),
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
        self.invoke_requirements(json!({"text": goal}), changes)
    }

    fn invoke_requirements(
        &self,
        requirements: Value,
        changes: Vec<Value>,
    ) -> Result<Result<Vec<u8>, String>, String> {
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
                        payload: requirements,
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
fn incomplete_scan_admits_full_operand_lists_and_canonical_paths() {
    let first = "The reading room is open.\n";
    let note = "Keep the existing note.\n";
    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    let inputs = [
        ("docs/a.md", first),
        ("docs/b.md", note),
        ("docs/100% ready.md", note),
        ("oversized.txt", &oversized),
    ];
    for directive in [
        "Edit docs/a.md and docs/b.md.",
        "Update docs/a.md, docs/b.md, and \"docs/100% ready.md\".",
        "File: \"docs/100%25%20ready.md\", docs/a.md and docs/b.md.",
    ] {
        let fixture = Fixture::new(&inputs);
        let goal = format!(
            "{directive} Replace \"The reading room is open\" with \"The reading room is closed\"."
        );
        let mut changes = vec![
            replace_file("docs/a.md", first, "The reading room is closed.\n"),
            replace_file("docs/b.md", note, "A revised note.\n"),
        ];
        if directive.contains('%') {
            changes.push(replace_file("docs/100%25%20ready.md", note, "Ready.\n"));
        }
        let count = changes.len();
        fixture.invoke(&goal, changes).unwrap().unwrap();
        assert_eq!(fixture.presented().len(), count, "{directive}");
        fixture.assert_contents("docs/b.md", "A revised note.\n");
        if count == 3 {
            fixture.assert_contents("docs/100% ready.md", "Ready.\n");
        }
    }

    for (directive, error) in [
        ("Edit docs/a.md. Edit \"docs/100%.md\".", "docs/100%25.md"),
        (
            "Edit docs/a.md, \"docs/missing file.md\" and docs/b.md.",
            "docs/missing file.md",
        ),
        (
            "Edit docs/a.md\n\"docs/100% ready.md\", docs/b.md.",
            "unsupported edit directive",
        ),
        (
            "Edit docs/a.md\ndocs/b.md and \"docs/100% ready.md\".",
            "unsupported edit directive",
        ),
        ("Edit docs/a.md or docs/b.md.", "unsupported edit directive"),
        (
            "Edit docs/a.md\nand docs/b.md.",
            "unsupported edit directive",
        ),
        (
            "Edit docs/a.md. Edit README and LICENSE.",
            "cannot present requested file LICENSE",
        ),
        (
            "Edit docs/a.md, docs/b.md and",
            "unsupported edit directive",
        ),
        (
            "Edit docs/a.md and \"docs/b.md",
            "unsupported edit directive",
        ),
        (
            "Edit docs/a.md, docs/b.md with the new wording.",
            "unsupported edit directive",
        ),
    ] {
        let fixture = Fixture::new(&inputs);
        let goal = format!(
            "{directive}\nReplace \"The reading room is open\" with \"The reading room is closed\"."
        );
        fixture.assert_unstarted(fixture.invoke(&goal, vec![]), error);
        fixture.assert_contents("docs/a.md", first);
        fixture.assert_contents("docs/b.md", note);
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
fn report_help_calibration_on_5050_files_changes_one_line_with_an_offline_reply() {
    const PATH: &str = "crates/af/src/cli.rs";
    const SOURCE: &str = include_str!("../../../af/src/cli.rs");
    const OLD: &str = "Report exact native Task accounting and Review history";
    const NEW: &str = "Show recorded Task usage and review history";
    let file_names: Vec<_> = (0..5048)
        .map(|index| format!("background/{index:04}.txt"))
        .collect();
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let mut files = vec![(PATH, SOURCE), ("oversized.txt", oversized.as_str())];
    files.extend(
        file_names
            .iter()
            .map(|name| (name.as_str(), "Unrelated context.\n")),
    );
    assert_eq!(files.len(), 5050);
    assert_eq!(SOURCE.matches(OLD).count(), 1);
    let fixture = Fixture::new(&files);
    let requirements = json!({
        "text": "Clarify the description of af review report in its CLI help.",
        "specification": {
            "issue_text": format!("This private wording calibration changes exactly one description. The current first line of af review report --help is “{OLD}”. Replace it with “{NEW}”.")
        }
    });
    let mut offset = (SOURCE.find(OLD).unwrap() + OLD.len() / 2).saturating_sub(MAX_SPAN_BYTES / 2);
    while !SOURCE.is_char_boundary(offset) {
        offset += 1;
    }
    let span = |text| {
        let mut edit = replace_file(PATH, SOURCE, text);
        edit["span"] = json!({"offset": offset, "before": OLD});
        edit
    };
    assert!(fixture.worker.certified_invocation_ceiling().is_none());
    assert!(!fixture.root.path().join("prompt").exists());
    let unchanged = fixture
        .invoke_requirements(requirements.clone(), vec![span(OLD)])
        .unwrap()
        .unwrap_err();
    assert!(
        unchanged.contains("requires an effective source change"),
        "{unchanged}"
    );
    fixture.assert_contents(PATH, SOURCE);
    fixture
        .invoke_requirements(requirements, vec![span(NEW)])
        .unwrap()
        .unwrap();
    // The only executable invoked is the fixture shell that reads the canned response.
    let presented = fixture.presented();
    assert_eq!(presented.len(), 1);
    assert_eq!(presented[0]["path"], PATH);
    assert_eq!(presented[0]["offset"], offset);
    assert!(presented[0]["text"].as_str().unwrap().len() <= MAX_SPAN_BYTES);
    fixture.assert_contents(PATH, &SOURCE.replacen(OLD, NEW, 1));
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
