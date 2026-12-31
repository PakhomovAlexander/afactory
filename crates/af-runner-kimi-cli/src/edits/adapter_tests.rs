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
printf 'call\n' >> "$root/calls"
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
        self.invoke_request("Return a typed report.", requirements, changes)
    }

    fn invoke_request(
        &self,
        instructions: &str,
        requirements: Value,
        changes: Vec<Value>,
    ) -> Result<Result<Vec<u8>, String>, String> {
        let request = WorkerRequest::new(
            instructions,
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
        self.script_response(changes);
        self.worker
            .invoke_started(
                &self.cas,
                &self.tree,
                request.rendered().unwrap(),
                Duration::from_secs(15),
                WorkerAccess::WriteSource.for_model(
                    self.worker.provider_kind(),
                    "fixture",
                    "implement",
                    instructions,
                ),
                None,
                &[],
            )
            .map(|returned| returned.message)
            .map_err(|Unstarted(returned)| returned.message.unwrap_err().to_string())
    }

    fn script_response(&self, changes: Vec<Value>) {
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
        assert_eq!(self.calls(), 0);
        assert!(!self.root.path().join("prompt").exists());
    }

    fn calls(&self) -> usize {
        match fs::read_to_string(self.root.path().join("calls")) {
            Ok(calls) => calls.lines().count(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("{error}"),
        }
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
        "Edit docs/a.md. Also edit docs/b.md.",
        "Edit docs/a.md. Also, edit docs/b.md.",
        "Edit docs/a.md. Please update docs/b.md.",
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
        fixture
            .invoke(&goal, changes)
            .unwrap_or_else(|error| panic!("{directive}: {error}"))
            .unwrap();
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.presented().len(), count, "{directive}");
        fixture.assert_contents("docs/b.md", "A revised note.\n");
        if count == 3 {
            fixture.assert_contents("docs/100% ready.md", "Ready.\n");
        }
    }

    for (directive, error) in [
        (
            "Edit docs/a.md. Also edit docs/missing.md.",
            "cannot present requested file docs/missing.md",
        ),
        (
            "Edit docs/a.md. Then update LICENSE.",
            "cannot present requested file LICENSE",
        ),
        (
            "Edit docs/a.md. Also update the second paragraph in LICENSE.",
            "cannot present requested file LICENSE",
        ),
        (
            "Edit docs/a.md\n\"LICENSE\", docs/b.md.",
            "unsupported edit directive",
        ),
        ("Edit docs/a.md\n\"LICENSE\"", "unsupported edit directive"),
        (
            "Edit docs/a.md\nLICENSE, docs/b.md.",
            "unsupported edit directive",
        ),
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
fn partial_scan_accounts_for_targets_across_requirements_and_worker_paragraphs() {
    let bulletin = "The ferry leaves at noon.\n";
    let note = "Use the south entrance.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let inputs = [
        ("bulletin.md", bulletin),
        ("notes/arrivals.md", note),
        ("roster", note),
        ("oversized.txt", &oversized),
    ];
    for (clause, extra) in [
        ("Additionally, edit notes/arrivals.md.", "notes/arrivals.md"),
        ("Independently update roster.", "roster"),
        ("In addition revise roster.", "roster"),
        ("Please revise `roster`.", "roster"),
        (
            "Correct the directions in notes/arrivals.md.",
            "notes/arrivals.md",
        ),
        (
            "Update notes/arrivals.md to reflect the revised entrance.",
            "notes/arrivals.md",
        ),
    ] {
        let instructions = format!(
            "# Work\n\nUse the Task requirements as the specification.\n\n\
            {clause}\nUpdate the boarding area's signs to reflect the new schedule.\n\
            Change ‘The ferry leaves at noon.’ to ‘The ferry leaves at dusk.’"
        );
        let requirements = json!({"text": "Update the departure time in bulletin.md."});
        let fixture = Fixture::new(&inputs);
        fixture
            .invoke_request(
                &instructions,
                requirements.clone(),
                vec![
                    replace_file("bulletin.md", bulletin, "The ferry leaves at dusk.\n"),
                    replace_file(extra, note, "Use the north entrance.\n"),
                ],
            )
            .unwrap_or_else(|error| panic!("{clause}: {error}"))
            .unwrap();
        assert_eq!(fixture.calls(), 1);
        let presented = fixture.presented();
        assert_eq!(presented.len(), 2);
        assert!(presented.iter().any(|file| file["path"] == extra));
        fixture.assert_contents("bulletin.md", "The ferry leaves at dusk.\n");
        fixture.assert_contents(extra, "Use the north entrance.\n");

        let fixture = Fixture::new(&[("bulletin.md", bulletin), ("oversized.txt", &oversized)]);
        fixture.assert_unstarted(
            fixture.invoke_request(&instructions, requirements, vec![]),
            &format!("cannot present requested file {extra}"),
        );
        fixture.assert_contents("bulletin.md", bulletin);
    }

    let fixture = Fixture::new(&inputs);
    let requirements = json!({
        "text": "Edit bulletin.md and update roster; additionally revise notes/arrivals.md.",
        "specification": {"deliverables": {"note": "Edit notices."}}
    });
    fixture.assert_unstarted(
        fixture.invoke_requirements(requirements, vec![]),
        "cannot present requested file notices",
    );
    fixture
        .invoke(
            "1. Edit bulletin.md and update roster; additionally revise notes/arrivals.md.",
            vec![replace_file("roster", note, "Use the north entrance.\n")],
        )
        .unwrap()
        .unwrap();
    assert_eq!(fixture.calls(), 1);
    assert_eq!(fixture.presented().len(), 3);
    fixture.assert_contents("roster", "Use the north entrance.\n");
}

#[test]
fn incomplete_projection_applies_a_described_change_to_the_instructed_file() {
    let old = "The exhibition opens at dawn.\n";
    let new = "The exhibition opens at midday.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let files = [
        ("schedule.txt", old),
        ("roster", old),
        ("oversized.txt", oversized.as_str()),
    ];
    let requirements = json!({
        "text": "Make the requested update.",
        "specification": {"acceptance": ["Keep the edit focused."]},
    });
    let description = "Set the exhibition’s opening hour to Midday.";
    let fixture = Fixture::new(&files);
    fixture
        .invoke_request(
            &format!("Edit schedule.txt. {description}"),
            requirements.clone(),
            vec![replace_file("schedule.txt", old, new)],
        )
        .unwrap()
        .unwrap();
    assert_eq!(fixture.calls(), 1);
    let presented = fixture.presented();
    assert_eq!(presented.len(), 1);
    assert_eq!(presented[0]["path"], "schedule.txt");
    fixture.assert_contents("schedule.txt", new);
    fixture.assert_contents("roster", old);

    for (instructions, error) in [
        (
            description.to_owned(),
            "found no suitable context within its bounds",
        ),
        (
            format!("Edit missing.txt. {description}"),
            "cannot present requested file missing.txt",
        ),
        (
            format!("Edit schedule.txt. {description} Also update missing.txt."),
            "cannot present requested file missing.txt",
        ),
        (
            "Edit schedule.txt. Change the opening hour in roster to Midday.".into(),
            "unsupported edit directive",
        ),
        (
            "Edit schedule.txt. Change the opening hour within roster to Midday.".into(),
            "unsupported edit directive",
        ),
        (
            "Edit schedule.txt. Change the file roster to Midday.".into(),
            "unsupported edit directive",
        ),
        (
            "Edit schedule.txt. Change the opening hour to Midday then proofread roster.".into(),
            "unsupported edit directive",
        ),
    ] {
        let fixture = Fixture::new(&files);
        let result = fixture.invoke_request(&instructions, requirements.clone(), vec![]);
        fixture.assert_unstarted(result, error);
        fixture.assert_contents("schedule.txt", old);
        fixture.assert_contents("roster", old);
    }
}

#[test]
fn incomplete_projection_accounts_for_all_clauses_before_dispatch() {
    let old = "The desk opens at noon.\n";
    let new = "The desk opens at nine.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    for (clause, path) in [
        ("Update the heading in roster.", "roster"),
        ("Update the heading in the roster.", "roster"),
        ("Fix the heading of LICENSE.", "LICENSE"),
        ("Append the revised hours to roster.", "roster"),
        (
            "Edit bulletin.md to fix typos and docs/access.md to clarify directions.",
            "docs/access.md",
        ),
        (
            "Edit bulletin.md to fix typos, and roster to clarify directions.",
            "roster",
        ),
        ("For this task, edit docs/access.md.", "docs/access.md"),
        ("Before the next release update roster.", "roster"),
        ("Have the editor update the heading in roster.", "roster"),
        (
            "The editor needs to revise docs/access.md.",
            "docs/access.md",
        ),
    ] {
        for (instructions, goal, acceptance) in [
            (clause, "Edit bulletin.md.".to_owned(), vec![]),
            (
                "Return a typed report.",
                format!("Edit bulletin.md. {clause}"),
                vec![],
            ),
            (
                "Return a typed report.",
                "Edit bulletin.md.".to_owned(),
                vec![clause],
            ),
        ] {
            for metadata in ["Edit decoy-one.", "Update decoy-two."] {
                let requirements = json!({
                    "text": goal,
                    "specification": {
                        "acceptance": acceptance,
                        "metadata": metadata,
                    },
                });
                let base = [("bulletin.md", old), ("oversized.txt", oversized.as_str())];
                let fixture = Fixture::new(&[base[0], base[1], (path, old)]);
                fixture
                    .invoke_request(
                        instructions,
                        requirements.clone(),
                        vec![replace_file(path, old, new)],
                    )
                    .unwrap_or_else(|error| panic!("{clause}: {error}"))
                    .unwrap();
                assert_eq!(fixture.calls(), 1);
                let presented = fixture.presented();
                assert_eq!(presented.len(), 2, "{clause}");
                assert!(
                    presented.iter().any(|file| file["path"] == path),
                    "{clause}"
                );
                assert!(
                    presented.iter().any(|file| file["path"] == "bulletin.md"),
                    "{clause}"
                );
                fixture.assert_contents(path, new);
                fixture.assert_contents("bulletin.md", old);

                let fixture = Fixture::new(&base);
                fixture.assert_unstarted(
                    fixture.invoke_request(instructions, requirements, vec![]),
                    &format!("cannot present requested file {path}"),
                );
                fixture.assert_contents("bulletin.md", old);
            }
        }
    }
}

#[test]
fn incomplete_projection_refuses_ambiguous_remainders_before_dispatch() {
    let old = "The desk opens at noon.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    for instructions in [
        "For the next release, edit the files below:",
        "Update the heading in weekly roster.",
        "Update the heading of weekly roster.",
        "Edit bulletin.md to fix typos and roster with the new schedule.",
        "Edit bulletin.md to fix the heading in roster.",
        "Edit bulletin.md to fix typos and",
        "Current text: ‘The desk opens at noon.’ Replacement: ‘The desk opens at nine.’, roster.",
    ] {
        for include_roster in [true, false] {
            let mut files = vec![("bulletin.md", old), ("oversized.txt", oversized.as_str())];
            if include_roster {
                files.push(("roster", old));
            }
            let fixture = Fixture::new(&files);
            fixture.assert_unstarted(
                fixture.invoke_request(
                    instructions,
                    json!({ "text": "Edit bulletin.md." }),
                    vec![],
                ),
                "unsupported edit directive",
            );
            fixture.assert_contents("bulletin.md", old);
        }
    }
}

#[test]
fn incomplete_projection_refuses_unconsumed_clauses_from_each_request_field() {
    let old = "The desk opens at noon.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    for (clause, path) in [
        ("The worker will edit roster to fix typos.", "roster"),
        (
            "Before the next release update roster to fix typos.",
            "roster",
        ),
        ("When ready edit roster.", "roster"),
        ("Polish docs/extra.md.", "docs/extra.md"),
        ("Proofread roster.", "roster"),
        ("Edit bulletin.md to polish roster.", "roster"),
        (
            "The current heading in roster reads ‘The desk opens at noon.’. Change it to ‘Closed today.’.",
            "roster",
        ),
        ("Replace ‘at’ with ‘by’.", "roster"),
    ] {
        for include_extra in [true, false] {
            for (goal, instructions, acceptance) in [
                (
                    format!("Edit bulletin.md. {clause}"),
                    "Return a typed report.",
                    vec![],
                ),
                ("Edit bulletin.md.".into(), clause, vec![]),
                (
                    "Edit bulletin.md.".into(),
                    "Return a typed report.",
                    vec![clause],
                ),
            ] {
                let mut files = vec![("bulletin.md", old), ("oversized.txt", oversized.as_str())];
                if include_extra {
                    files.push((path, old));
                }
                let fixture = Fixture::new(&files);
                let result = fixture.invoke_request(
                    instructions,
                    json!({"text": goal, "specification": {"acceptance": acceptance}}),
                    vec![replace_file("bulletin.md", old, "Closed today.\n")],
                );
                fixture.assert_unstarted(result, "unsupported edit directive");
                for (path, contents) in files {
                    fixture.assert_contents(path, contents);
                }
                assert_eq!(fixture.tree.join(path).exists(), include_extra);
            }
        }
    }
}

#[test]
fn incomplete_projection_consumes_mixed_location_operands_in_either_order() {
    let old = "The desk opens at noon.\n";
    let new = "The desk opens at nine.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    for goal in [
        "Update both docs/a.md and the heading in roster.",
        "Update both the Opening Hours in roster and docs/a.md.",
    ] {
        for missing in [None, Some("docs/a.md"), Some("roster")] {
            let files = [
                ("docs/a.md", old),
                ("roster", old),
                ("oversized.txt", oversized.as_str()),
            ];
            let files: Vec<_> = files
                .into_iter()
                .filter(|(path, _)| Some(*path) != missing)
                .collect();
            let fixture = Fixture::new(&files);
            let result = fixture.invoke(
                goal,
                vec![
                    replace_file("docs/a.md", old, new),
                    replace_file("roster", old, new),
                ],
            );
            if let Some(path) = missing {
                fixture.assert_unstarted(result, &format!("cannot present requested file {path}"));
                for (path, contents) in files {
                    fixture.assert_contents(path, contents);
                }
                assert!(!fixture.tree.join(path).exists());
            } else {
                result.unwrap().unwrap();
                assert_eq!(fixture.calls(), 1);
                let mut paths: Vec<_> = fixture
                    .presented()
                    .into_iter()
                    .map(|file| file["path"].as_str().unwrap().to_owned())
                    .collect();
                paths.sort();
                assert_eq!(paths, ["docs/a.md", "roster"]);
                fixture.assert_contents("docs/a.md", new);
                fixture.assert_contents("roster", new);
            }
        }
    }
}

#[test]
fn change_note_package_admits_its_document_directives() {
    const DECLARATION: &str = "- One change note as a new file under `changelog.d/<topic>.md`";
    const FIRST: &str = "docs/library.md";
    const SECOND: &str = "docs/cafe.md";
    const OLD: &str = "Open at noon.\n";
    const NEW: &str = "Open at nine.\n";
    const NOTE: &str = "- Update the opening hours.\n  Include the weekday schedule.\n- Refresh the cafe notice.\n";

    for instructions in [
        format!(
            "Edit {FIRST}.\n\n{DECLARATION} (its README gives the shape); Update the Opening Hours in {SECOND}."
        ),
        format!(
            "{}\n\nPlease revise both the Opening Hours within {FIRST} and {SECOND}.",
            include_str!(
                "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
            )
        ),
    ] {
        let WorkerAccess::WriteSourceWithChangelog(destination) =
            WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", &instructions)
        else {
            panic!("expected a bound change note");
        };
        let note = destination.path();
        let requirements = json!({"text": "Make the requested correction."});
        let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
        let base = [
            (FIRST, OLD),
            ("changelog.d/README.md", "Keep change notes here.\n"),
            ("oversized.txt", oversized.as_str()),
        ];
        for files in [&base[..2], &base[..]] {
            let fixture = Fixture::new(files);
            fixture.assert_unstarted(
                fixture.invoke_request(&instructions, requirements.clone(), vec![]),
                &format!("cannot present requested file {SECOND}"),
            );
        }
        let fixture = Fixture::new(&[base[0], base[1], base[2], (SECOND, OLD)]);
        let ambiguous = format!("{instructions}\n\nProofread the weekly schedule.");
        fixture.assert_unstarted(
            fixture.invoke_request(&ambiguous, requirements.clone(), vec![]),
            "unsupported edit directive",
        );
        fixture
            .invoke_request(
                &instructions,
                requirements,
                vec![
                    replace_file(FIRST, OLD, NEW),
                    replace_file(SECOND, OLD, NEW),
                    json!({"path": note, "before": null, "text": NOTE}),
                ],
            )
            .unwrap()
            .unwrap();
        assert_eq!(fixture.calls(), 1);
        let presented = fixture.presented();
        assert_eq!(presented.len(), 2);
        assert!(presented.iter().any(|file| file["path"] == FIRST));
        assert!(presented.iter().any(|file| file["path"] == SECOND));
        fixture.assert_contents(FIRST, NEW);
        fixture.assert_contents(SECOND, NEW);
        fixture.assert_contents(&note, NOTE);
    }
}

#[test]
fn ordinary_notice_and_assigned_note_work_with_both_package_versions() {
    const BUNDLED: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const CAPTURED: &str = include_str!("fixtures/captured-test-package.txt");
    const PATH: &str = "notices/timetable.md";
    const OLD: &str = "The reading room opens at nine.\n";
    const NEW: &str = "The reading room opens at ten.\n";
    const NOTE: &str = "- Update the reading-room hours.\n";
    const ORIGINAL: &str = "including every ignored test's reason";
    let descriptive_list = CAPTURED.replace(ORIGINAL, "including functional, e2e and uix tests");
    let oxford_comma = CAPTURED.replace(ORIGINAL, "including functional, e2e, and uix tests");
    let punctuated = CAPTURED.replace(
        ORIGINAL,
        "including these classes: fast-path, E2E (tier 2), and UIX — with each class’s name",
    );
    let edit_noun = CAPTURED.replace(ORIGINAL, "including functional and update tests");
    let edit_nouns_at_boundaries = CAPTURED.replace(
        ORIGINAL,
        "including functional, record review tests, and change detection (tier 2) tests",
    );
    // Each variant is the complete captured package with only its qualifier changed.
    assert!(CAPTURED.contains(ORIGINAL));
    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    let files = [
        (PATH, OLD),
        ("changelog.d/README.md", "Change notes.\n"),
        ("appendix.txt", oversized.as_str()),
    ];
    for (version, package) in [
        ("captured", CAPTURED),
        ("bundled", BUNDLED),
        ("descriptive-list", descriptive_list.as_str()),
        ("oxford-comma", oxford_comma.as_str()),
        ("punctuated", punctuated.as_str()),
        ("edit-noun", edit_noun.as_str()),
        (
            "edit-nouns-at-boundaries",
            edit_nouns_at_boundaries.as_str(),
        ),
    ] {
        let WorkerAccess::WriteSourceWithChangelog(destination) =
            WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", package)
        else {
            panic!("{version} package must bind a change note");
        };
        let note = destination.path();
        for view in [&files[..2], &files[..]] {
            let fixture = Fixture::new(view);
            let result = fixture.invoke_request(
                package,
                json!({"text": "Replace “The reading room opens at nine.” with “The reading room opens at ten.”."}),
                vec![
                    replace_file(PATH, OLD, NEW),
                    json!({"path": note, "before": null, "text": NOTE}),
                ],
            );
            assert!(matches!(result, Ok(Ok(_))), "{version}: {result:?}");
            assert_eq!(fixture.calls(), 1);
            assert_eq!(fixture.presented()[0]["path"], PATH);
            fixture.assert_contents(PATH, NEW);
            fixture.assert_contents(&note, NOTE);
        }
    }
}

#[test]
fn ordinary_notice_and_register_are_accounted_for() {
    const PACKAGE: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const NOTICE: &str = "notices/timetable.md";
    const REGISTER: &str = "registers/changes.md";
    const OPENING: &str = "The reading room opens at nine.\n";
    const REVISED: &str = "The reading room opens at ten.\n";
    const LINE: &str = "- Timetable: pending.\n";
    const UPDATED: &str = "- Timetable: checked.\n";
    const NOTE: &str = "- Update the reading room timetable.\n";
    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    let request = json!({"text": "Replace “The reading room opens at nine.” with “The reading room opens at ten.”."});
    let mut failures = Vec::new();
    for (marker, replacement) in [
        (
            "Add focused regression coverage",
            "Add focused regression coverage. Record new test classifications in `registers/changes.md`. Add focused regression coverage",
        ),
        (
            "by their behavior and follow",
            "by their behavior (record their classes in `registers/changes.md`) and follow",
        ),
    ] {
        assert_eq!(PACKAGE.matches(marker).count(), 1);
        let instructions = PACKAGE.replacen(marker, replacement, 1);
        let WorkerAccess::WriteSourceWithChangelog(destination) =
            WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", &instructions)
        else {
            panic!("expected a bound note");
        };
        let note = destination.path();
        for (partial, appendix) in [(false, "Reading room index."), (true, oversized.as_str())] {
            let fixture = Fixture::new(&[
                (NOTICE, OPENING),
                (REGISTER, LINE),
                ("appendix.txt", appendix),
                ("changelog.d/README.md", "Change notes.\n"),
            ]);
            let result = fixture.invoke_request(
                &instructions,
                request.clone(),
                vec![
                    replace_file(NOTICE, OPENING, REVISED),
                    replace_file(REGISTER, LINE, UPDATED),
                    json!({"path": note, "before": null, "text": NOTE}),
                ],
            );
            if partial {
                fixture.assert_unstarted(result, "no suitable context within its bounds");
                fixture.assert_contents(NOTICE, OPENING);
                fixture.assert_contents(REGISTER, LINE);
                assert!(!fixture.tree.join(&note).exists());
            } else if matches!(result, Ok(Ok(_))) {
                assert_eq!(fixture.calls(), 1);
                let presented = fixture.presented();
                assert!(presented.iter().any(|item| item["path"] == NOTICE));
                assert!(presented.iter().any(|item| item["path"] == REGISTER));
                fixture.assert_contents(NOTICE, REVISED);
                fixture.assert_contents(REGISTER, UPDATED);
                fixture.assert_contents(&note, NOTE);
            } else {
                failures.push((marker, result, fixture.calls()));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn ordinary_test_class_qualifiers_distinguish_prose_from_document_edits() {
    const CAPTURED: &str = include_str!("fixtures/captured-test-package.txt");
    const BUNDLED: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const NOTICE: &str = "notices/timetable.md";
    const REGISTER: &str = "register";
    const QUALIFIED_REGISTER: &str = "notices/register.md";
    const OLD: &str = "The reading room opens at nine.\n";
    const NEW: &str = "The reading room opens at ten.\n";
    const ENTRY: &str = "Reading room: pending.\n";
    const UPDATED: &str = "Reading room: checked.\n";
    const NOTE: &str = "- Update the reading-room timetable.\n";
    let request = json!({"text": format!(
        "Edit {NOTICE}. Replace “{}” with “{}”.", OLD.trim_end(), NEW.trim_end()
    )});
    #[derive(Clone, Copy)]
    enum Expected {
        NoticeOnly,
        BothDocuments,
        Refusal,
    }
    use Expected::{BothDocuments, NoticeOnly, Refusal};

    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    for (package, marker) in [
        (CAPTURED, ", including every ignored test's reason."),
        (
            BUNDLED,
            "and follow `docs/test-classes.md#authoring-classification-records`.",
        ),
    ] {
        assert_eq!(package.matches(marker).count(), 1);
        let guide = marker.strip_suffix('.').unwrap();
        let guide = guide.split_once(',').map_or(guide, |(guide, _)| guide);
        let cases = [
            (
                "including unit/integration tests and functional tests",
                NoticeOnly,
            ),
            ("including functional tests (update tests)", NoticeOnly),
            ("including functional and update tests", NoticeOnly),
            (
                "including functional tests, update tests (tier 2), and change detection tests",
                NoticeOnly,
            ),
            (
                "including functional tests and update file register",
                BothDocuments,
            ),
            (
                "including functional tests (update files register)",
                BothDocuments,
            ),
            (
                "including functional tests (Update the file register)",
                BothDocuments,
            ),
            (
                "including functional tests and Update the files register",
                BothDocuments,
            ),
            ("including functional tests (File:register)", BothDocuments),
            (
                "including functional tests and update file register or roster",
                Refusal,
            ),
            (
                "including functional tests and update file register to fix the heading in roster",
                Refusal,
            ),
            (
                "including functional tests and record test classes in register",
                BothDocuments,
            ),
            (
                "including functional tests and record results in the register",
                Refusal,
            ),
            (
                "including level-3, fast-path, and change detection tests",
                NoticeOnly,
            ),
            (
                "including level-3 tests, and append the entry to register",
                BothDocuments,
            ),
            (
                "including level-3 tests, then archive class outcomes in register",
                Refusal,
            ),
        ]
        .map(|(qualifier, expected)| (qualifier, expected, REGISTER));
        let labeled = [
            ("including functional tests and update file register to fix typos", REGISTER),
            ("including functional tests and update file register to reflect the new hours", REGISTER),
            ("including functional tests (record the file register)", REGISTER),
            ("including functional tests (tier 2 (record the file ‘register’ to clarify wording))", REGISTER),
            ("including functional tests and amend files register to correct spelling AND notices/timetable.md", REGISTER),
            ("including functional tests (record the file notices/register.md to reflect the new hours)", QUALIFIED_REGISTER),
            ("including functional tests and revise files `notices/register.md` to fix typos, and notices/timetable.md", QUALIFIED_REGISTER),
        ]
        .map(|(qualifier, register)| (qualifier, BothDocuments, register));
        for (qualifier, expected, register) in cases.into_iter().chain(labeled) {
            let edit_register = matches!(expected, BothDocuments);
            let instructions = package.replacen(marker, &format!("{guide}, {qualifier}."), 1);
            let WorkerAccess::WriteSourceWithChangelog(destination) =
                WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", &instructions)
            else {
                panic!("expected a bound change note");
            };
            let note = destination.path();
            for partial in [false, true] {
                for present in [false, true] {
                    let mut files =
                        vec![(NOTICE, OLD), ("changelog.d/README.md", "Change notes.\n")];
                    if partial {
                        files.push(("appendix.txt", oversized.as_str()));
                    }
                    if present {
                        files.push((register, ENTRY));
                    }
                    let fixture = Fixture::new(&files);
                    let mut changes = vec![
                        replace_file(NOTICE, OLD, NEW),
                        json!({"path": note, "before": null, "text": NOTE}),
                    ];
                    if edit_register && present {
                        changes.push(replace_file(register, ENTRY, UPDATED));
                    }
                    let result = fixture.invoke_request(&instructions, request.clone(), changes);
                    let refusal = if matches!(expected, Refusal) {
                        Some("unsupported edit directive".to_owned())
                    } else if edit_register && !present {
                        Some(format!("cannot present requested file {register}"))
                    } else {
                        None
                    };
                    if let Some(reason) = refusal {
                        fixture.assert_unstarted(result, &reason);
                        fixture.assert_contents(NOTICE, OLD);
                        assert!(!fixture.tree.join(&note).exists());
                    } else {
                        assert!(matches!(result, Ok(Ok(_))), "{qualifier}: {result:?}");
                        assert_eq!(fixture.calls(), 1);
                        fixture.assert_contents(NOTICE, NEW);
                        fixture.assert_contents(&note, NOTE);
                        if edit_register {
                            let presented = fixture.presented();
                            assert!(presented.iter().any(|file| file["path"] == NOTICE));
                            assert!(presented.iter().any(|file| file["path"] == register));
                        }
                    }
                    if present {
                        fixture
                            .assert_contents(register, if edit_register { UPDATED } else { ENTRY });
                    }
                }
            }
        }
    }
}

#[test]
fn labeled_directives_project_the_same_preimages_in_both_scan_modes() {
    const CAPTURED: &str = include_str!("fixtures/captured-test-package.txt");
    const BUNDLED: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const NOTICE: &str = "notices/timetable.md";
    const NOTICE_OLD: &str = "The reading room opens at nine.\n";
    const NOTICE_NEW: &str = "The reading room opens at ten.\n";
    const OLD: &str = "Reading room: pending.\n";
    const NEW: &str = "Reading room: checked.\n";
    const NOTE: &str = "- Update the reading-room timetable.\n";
    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    let notice_edit = format!(
        "Edit {NOTICE}. Replace “{}” with “{}”.",
        NOTICE_OLD.trim_end(),
        NOTICE_NEW.trim_end()
    );
    for package in [
        None,
        Some((CAPTURED, ", including every ignored test's reason.")),
        Some((
            BUNDLED,
            "and follow `docs/test-classes.md#authoring-classification-records`.",
        )),
    ] {
        for (directive, paths, omitted, unsupported) in [
            (
                "Update files register and record to fix typos.",
                &["register", "record"][..],
                None,
                false,
            ),
            (
                "Amend file register and update file roster.",
                &["register", "roster"],
                None,
                false,
            ),
            (
                "Carefully update file register.",
                &["register"],
                None,
                false,
            ),
            (
                "Amend docs/index.md and update file roster.",
                &["docs/index.md", "roster"],
                None,
                false,
            ),
            (
                "Update file register and edit docs/index.md.",
                &["register", "docs/index.md"],
                None,
                false,
            ),
            (
                "Update file register and edit README.",
                &["register", "README"],
                None,
                false,
            ),
            (
                "Update file register and edit README!",
                &["register", "README"],
                None,
                false,
            ),
            (
                "Update file register and edit README?",
                &["register", "README"],
                None,
                false,
            ),
            (
                "Update file register and carefully edit docs/index.md.",
                &["register", "docs/index.md"],
                None,
                false,
            ),
            (
                "Update files register and edit.",
                &["register", "edit"],
                None,
                false,
            ),
            (
                "Update file register and record the results.",
                &["register"],
                None,
                true,
            ),
            ("Update file register!", &["register"], None, false),
            (
                "Record the file register to clarify wording?",
                &["register"],
                None,
                false,
            ),
            (
                "Update file register to reflect the new hours.",
                &["register"],
                None,
                false,
            ),
            (
                "Amend file register, and update file roster.",
                &["register", "roster"],
                Some("roster"),
                false,
            ),
            (
                "Update file register or roster.",
                &["register", "roster"],
                None,
                true,
            ),
        ] {
            let (instructions, requirements) = if let Some((package, marker)) = package {
                assert_eq!(package.matches(marker).count(), 1);
                let guide = marker.strip_suffix('.').unwrap();
                let guide = guide.split_once(',').map_or(guide, |(guide, _)| guide);
                (
                    package.replacen(
                        marker,
                        &format!("{guide}, including functional tests and {directive}"),
                        1,
                    ),
                    notice_edit.clone(),
                )
            } else {
                (
                    "Return a typed report.".to_owned(),
                    format!("{notice_edit} {directive}"),
                )
            };
            let note = match WorkerAccess::WriteSource.for_model(
                "kimi",
                "fixture",
                "implement",
                &instructions,
            ) {
                WorkerAccess::WriteSourceWithChangelog(destination) => Some(destination.path()),
                _ => None,
            };
            assert_eq!(note.is_some(), package.is_some());
            for partial in [false, true] {
                let present: Vec<_> = paths
                    .iter()
                    .copied()
                    .filter(|path| Some(*path) != omitted)
                    .collect();
                let mut files = vec![
                    (NOTICE, NOTICE_OLD),
                    ("changelog.d/README.md", "Change notes.\n"),
                ];
                files.extend(present.iter().map(|&path| (path, OLD)));
                if partial {
                    files.push(("appendix.txt", oversized.as_str()));
                }
                let fixture = Fixture::new(&files);
                let mut changes = vec![replace_file(NOTICE, NOTICE_OLD, NOTICE_NEW)];
                changes.extend(present.iter().map(|path| replace_file(path, OLD, NEW)));
                if let Some(note) = &note {
                    changes.push(json!({"path": note, "before": null, "text": NOTE}));
                }
                let result =
                    fixture.invoke_request(&instructions, json!({"text": requirements}), changes);
                let refusal = if unsupported {
                    Some("unsupported edit directive".to_owned())
                } else {
                    omitted
                        .filter(|_| partial || note.is_some())
                        .map(|path| format!("cannot present requested file {path}"))
                };
                if let Some(reason) = refusal {
                    fixture.assert_unstarted(result, &reason);
                    fixture.assert_contents(NOTICE, NOTICE_OLD);
                    for path in &present {
                        fixture.assert_contents(path, OLD);
                    }
                    if let Some(note) = &note {
                        assert!(!fixture.tree.join(note).exists());
                    }
                } else {
                    assert!(
                        matches!(result, Ok(Ok(_))),
                        "{directive}, partial={partial}, package={}: {result:?}",
                        package.is_some()
                    );
                    assert_eq!(fixture.calls(), 1);
                    let presented = fixture.presented();
                    for (path, before, after) in std::iter::once((NOTICE, NOTICE_OLD, NOTICE_NEW))
                        .chain(present.iter().map(|&path| (path, OLD, NEW)))
                    {
                        assert!(
                            presented.iter().any(|file| file["path"] == path
                                && file["before"] == digest_bytes(before.as_bytes())
                                && file["text"] == before),
                            "{path}: {presented:?}"
                        );
                        fixture.assert_contents(path, after);
                    }
                    if let Some(note) = &note {
                        fixture.assert_contents(note, NOTE);
                    }
                }
                if let Some(path) = omitted {
                    assert!(!fixture.tree.join(path).exists());
                }
            }
        }
    }
}

#[test]
fn captured_test_procedure_preserves_requested_register_writes() {
    const PACKAGE: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const NOTICE: &str = "notices/timetable.md";
    const REGISTER: &str = "notices/register.md";
    const OLD: &str = "The reading room opens at nine.\n";
    const NEW: &str = "The reading room opens at ten.\n";
    const OLD_REGISTER: &str = "Test classifications:\n";
    const NEW_REGISTER: &str = "Test classifications:\n- Reading-room notice: functional.\n";
    const NOTE: &str = "- Update the reading-room hours and record the test classification.\n";
    let requirements = json!({"text": format!(
        "Edit {NOTICE}. Replace “{}” with “{}”.", OLD.trim_end(), NEW.trim_end()
    )});
    let oversized = "z".repeat(MAX_BLOB_BYTES + 1);
    let base = [
        (NOTICE, OLD),
        ("changelog.d/README.md", "Change notes.\n"),
        ("appendix.txt", oversized.as_str()),
    ];
    const CAPTURED: &str = include_str!("fixtures/captured-test-package.txt");
    const HISTORICAL: &str = "including every ignored test's reason";
    let writes = [
        "Record new test classifications in `notices/register.md`.",
        "Classify new tests by their behavior and record their classes in `notices/register.md`.",
        "Update the record in `notices/register.md`.",
        "Classify new tests under `checks/catalog.json`, including smoke-test, E2E, and fixture tests, and\nrecord their classes in `notices/register.md`.",
    ];
    let parentheticals = [
        "including functional tests (record test classes in REGISTER)",
        "including functional and update tests (tier 2 (record test classes in `notices/register.md`))",
        "including functional and update tests, then record test classes in `notices/register.md`",
    ];
    let cases = writes.into_iter().map(|write| {
        (write, PACKAGE.replace(
            "Use `tests-exact` for a single-test override.",
            &format!("Use `tests-exact` for a single-test override. {write}"),
        ))
    }).chain(parentheticals.into_iter().flat_map(|supplement| {
        [
            (supplement, CAPTURED.replace(HISTORICAL, supplement)),
            (supplement, PACKAGE.replace(
                "and follow `docs/test-classes.md#authoring-classification-records`.",
                &format!("and follow `docs/test-classes.md#authoring-classification-records`, {supplement}."),
            )),
        ]
    }));
    for (write, instructions) in cases {
        let register = if write.contains("in REGISTER") {
            "REGISTER"
        } else {
            REGISTER
        };
        assert_ne!(instructions, PACKAGE);
        let WorkerAccess::WriteSourceWithChangelog(destination) =
            WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", &instructions)
        else {
            panic!("expected a bound change note");
        };
        let note = destination.path();
        for view in [&base[..2], &base[..]] {
            let missing = Fixture::new(view);
            missing.assert_unstarted(
                missing.invoke_request(&instructions, requirements.clone(), vec![]),
                &format!("cannot present requested file {register}"),
            );
            missing.assert_contents(NOTICE, OLD);
            assert!(!missing.tree.join(&note).exists());
        }

        let files = [base[0], base[1], (register, OLD_REGISTER), base[2]];
        for view in [&files[..3], &files[..]] {
            let fixture = Fixture::new(view);
            let result = fixture.invoke_request(
                &instructions,
                requirements.clone(),
                vec![
                    replace_file(NOTICE, OLD, NEW),
                    replace_file(register, OLD_REGISTER, NEW_REGISTER),
                    json!({"path": note, "before": null, "text": NOTE}),
                ],
            );
            assert!(matches!(result, Ok(Ok(_))), "{write}: {result:?}");
            assert_eq!(fixture.calls(), 1);
            let presented = fixture.presented();
            assert!(presented.iter().any(|file| file["path"] == NOTICE));
            assert!(presented.iter().any(|file| file["path"] == register));
            if view.len() == files.len() {
                assert_eq!(presented.len(), 2);
            }
            fixture.assert_contents(NOTICE, NEW);
            fixture.assert_contents(register, NEW_REGISTER);
            fixture.assert_contents(&note, NOTE);
        }
    }

    for suffix in [
        "(archive test classes in REGISTER)",
        "(record the result somewhere)",
        ", and archive test classes in REGISTER",
    ] {
        let instructions =
            CAPTURED.replace(HISTORICAL, &format!("including functional tests {suffix}"));
        let files = [base[0], base[1], ("REGISTER", OLD_REGISTER), base[2]];
        for view in [&files[..3], &files[..]] {
            let fixture = Fixture::new(view);
            fixture.assert_unstarted(
                fixture.invoke_request(&instructions, requirements.clone(), vec![]),
                "unsupported edit directive",
            );
        }
    }
}

#[test]
fn captured_test_procedure_keeps_quoted_edit_operands() {
    const PACKAGE: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const PATH: &str = "bulletins/welcome.md";
    const SECOND: &str = "bulletins/directions.md";
    const OLD: &str = "The visitor desk opens after lunch.\n";
    const NEW: &str = "The visitor desk opens at dawn.\n";
    const NOTE: &str = "- Clarify the visitor desk hours.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let base = [
        (PATH, OLD),
        ("changelog.d/README.md", "Keep change notes here.\n"),
        ("oversized.txt", oversized.as_str()),
    ];
    for (procedure, edit, second) in [
        (
            "Follow the test-classification procedure in `policy/test-guide.md`.",
            "Replace “The visitor desk opens after lunch.” with “The visitor desk opens at dawn.”.",
            false,
        ),
        (
            "Classify new tests by their behavior in `checks/catalog.json`.",
            "Change the existing line ‘The visitor desk opens after lunch.’ to ‘The visitor desk opens at dawn.’.",
            false,
        ),
        (
            "Follow the test classification procedure in `checks/guide.md#classes`.",
            "The current welcome notice reads ‘The visitor desk opens after lunch.’. Replace it with ‘The visitor desk opens at dawn.’.",
            false,
        ),
        (
            "Classify new tests\nby their behavior under `checks/catalog.json`, including the reason for each ignored test,",
            "Edit bulletins/welcome.md and bulletins/directions.md.",
            true,
        ),
        (
            "Please classify new tests using “checks/catalog.json” (with reasons for ignored tests),",
            "edit bulletins/welcome.md and update bulletins/directions.md.",
            true,
        ),
        (
            "Classify new tests under `checks/catalog.json` — including each ignored test’s reason and",
            "edit bulletins/welcome.md and update bulletins/directions.md.",
            true,
        ),
    ] {
        let requirements = if second {
            json!({"text": format!("Replace “{}” with “{}”.", OLD.trim_end(), NEW.trim_end())})
        } else {
            json!({"text": "Make the requested correction."})
        };
        // Keep the edit in the same paragraph as procedure to ensure only the
        // procedural clauses are consumed. A guide citation is not a source path.
        let instructions = PACKAGE.replace(
            "Classify new tests\nby their behavior and follow `docs/test-classes.md#authoring-classification-records`.",
            &format!("{procedure} {edit}"),
        );
        assert_ne!(instructions, PACKAGE);
        let WorkerAccess::WriteSourceWithChangelog(destination) =
            WorkerAccess::WriteSource.for_model("kimi", "fixture", "implement", &instructions)
        else {
            panic!("expected a bound change note");
        };
        let note = destination.path();
        let mut files = base.to_vec();
        let mut changes = vec![
            replace_file(PATH, OLD, NEW),
            json!({"path": note, "before": null, "text": NOTE}),
        ];
        if second {
            let missing = Fixture::new(&files);
            missing.assert_unstarted(
                missing.invoke_request(&instructions, requirements.clone(), vec![]),
                &format!("cannot present requested file {SECOND}"),
            );
            files.push((SECOND, "Follow the signs.\n"));
            changes.push(replace_file(
                SECOND,
                "Follow the signs.\n",
                "Follow the blue signs.\n",
            ));
        }
        let fixture = Fixture::new(&files);
        fixture
            .invoke_request(&instructions, requirements.clone(), changes)
            .unwrap()
            .unwrap();
        assert_eq!(fixture.calls(), 1);
        let presented = fixture.presented();
        assert_eq!(presented.len(), if second { 2 } else { 1 });
        assert!(presented.iter().any(|file| file["path"] == PATH));
        fixture.assert_contents(PATH, NEW);
        if second {
            assert!(presented.iter().any(|file| file["path"] == SECOND));
            fixture.assert_contents(SECOND, "Follow the blue signs.\n");
        }
        fixture.assert_contents(&note, NOTE);

        for (text, error) in [
            ("Desk hours are posted outside.\n".into(), "is missing"),
            (OLD.repeat(2), "is ambiguous"),
        ] {
            let fixture = Fixture::new(&[(PATH, &text), base[1], base[2]]);
            fixture.assert_unstarted(
                fixture.invoke_request(&instructions, requirements.clone(), vec![]),
                error,
            );
            fixture.assert_contents(PATH, &text);
            assert!(!fixture.tree.join(&note).exists());
        }

        let unresolved =
            instructions.replace(edit, &format!("{edit} Proofread the weekly roster."));
        let fixture = Fixture::new(&base);
        fixture.assert_unstarted(
            fixture.invoke_request(&unresolved, requirements.clone(), vec![]),
            "unsupported edit directive",
        );
    }
}

#[test]
fn incomplete_projection_keeps_exact_edits_independent_of_metadata() {
    let old = "The lantern stays lit.\n";
    let new = "The lantern is dim.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    for (goal, structured) in [
        ("Edit guide.md.", "Background: ‘Night shift’."),
        (
            "Replace ‘The lantern stays lit.’ with ‘The lantern is dim.’.",
            "Read guide.md.",
        ),
    ] {
        for metadata in [
            json!("Edit roster."),
            json!({"tag": ["Proofread notes.md."]}),
        ] {
            let fixture = Fixture::new(&[("guide.md", old), ("oversized.txt", &oversized)]);
            fixture
                .invoke_requirements(
                    json!({"text": goal, "specification": {"metadata": metadata, "acceptance": [structured]}}),
                    vec![replace_file("guide.md", old, new)],
                )
                .unwrap()
                .unwrap();
            assert_eq!(fixture.calls(), 1);
            let presented = fixture.presented();
            assert_eq!(presented.len(), 1);
            assert_eq!(presented[0]["path"], "guide.md");
            fixture.assert_contents("guide.md", new);
        }
    }
}

#[test]
fn incomplete_projection_refuses_prose_in_structured_requirement_keys() {
    let old = "The lantern stays lit.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let fixture = Fixture::new(&[("guide.md", old), ("oversized.txt", &oversized)]);
    let result = fixture.invoke_requirements(
        json!({
            "text": "Edit guide.md.",
            "specification": {"deliverables": {"Proofread roster.": true}},
        }),
        vec![replace_file("guide.md", old, "The lantern is dim.\n")],
    );
    fixture.assert_unstarted(result, "unsupported edit directive");
    fixture.assert_contents("guide.md", old);
}

#[test]
fn incomplete_projection_checks_the_entire_read_first_appendix() {
    use af_contracts::task::findings::TaskReadFirstV2;

    let old = "The lantern stays lit.\n";
    let new = "The lantern is dim.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let files = [
        ("guide.md", old),
        (".af/rules.md", "Project rules."),
        ("oversized.txt", oversized.as_str()),
    ];
    for suffix in ["", "\n- Proofread roster.", " Edit roster."] {
        let fixture = Fixture::new(&files);
        let goal = format!(
            "Edit guide.md.\n\n{}\n- .af/rules.md ({}) — the project's standing rules\n- guide.md#opening-hours ({}){suffix}",
            TaskReadFirstV2::heading(&fixture.snapshot),
            digest_bytes(b"Project rules."),
            digest_bytes(old.as_bytes()),
        );
        let result = fixture.invoke(&goal, vec![replace_file("guide.md", old, new)]);
        if suffix.is_empty() {
            result.unwrap().unwrap();
            assert_eq!(fixture.calls(), 1);
            fixture.assert_contents("guide.md", new);
        } else {
            fixture.assert_unstarted(result, "unsupported edit directive");
            fixture.assert_contents("guide.md", old);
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
    assert_eq!(fixture.calls(), 2);
    let presented = fixture.presented();
    assert_eq!(presented.len(), 1);
    assert_eq!(presented[0]["path"], PATH);
    assert_eq!(presented[0]["offset"], offset);
    assert!(presented[0]["text"].as_str().unwrap().len() <= MAX_SPAN_BYTES);
    fixture.assert_contents(PATH, &SOURCE.replacen(OLD, NEW, 1));
}

#[test]
fn captured_kimi_request_applies_existing_edit_and_bound_note_in_one_reply() {
    use af_contracts::task::{ArtifactInputV1, execution::TaskInvocationV1};
    use af_contracts::{PortCardinality, Producer};
    use af_runner::task::{ModelCallPolicy, invoke_model_with_policy};
    use af_source_git::task::source_tree;

    const INSTRUCTIONS: &str = include_str!(
        "../../../../fixtures/issue-workflows/task-packages/issue-internal/kimi-implementer/instructions.md"
    );
    const PATH: &str = "crates/af/src/cli.rs";
    const SOURCE: &str = include_str!("../../../af/src/cli.rs");
    const OLD: &str = "Report exact native Task accounting and Review history";
    const NEW: &str = "Show recorded Task usage and review history";
    const NOTE: &str = "- Clarify what the review report shows.\n";
    let oversized = "x".repeat(MAX_BLOB_BYTES + 1);
    let names: Vec<_> = (0..5047)
        .map(|index| format!("background/{index:04}.txt"))
        .collect();
    let mut files = vec![
        (PATH, SOURCE),
        ("changelog.d/README.md", "Keep change notes here.\n"),
        ("oversized.txt", &oversized),
    ];
    files.extend(
        names
            .iter()
            .map(|name| (name.as_str(), "Unrelated context.\n")),
    );
    assert_eq!(files.len(), 5050);
    let fixture = Fixture::new(&files);
    let producer = Producer::KernelOperation {
        run_id: "fixture".into(),
        node_id: None,
        operation_id: "capture@1".into(),
    };
    let requirements = fixture.cas.put_artifact(
        "af/Requirements@1",
        producer.clone(),
        vec![],
        None,
        json!({"text":"Clarify the description of af review report in its CLI help.", "specification": {
            "acceptance": [
                "The new first line appears exactly in af review report --help and in the generated command description.",
                "Command path, arguments, options, usage lines, exit status, report schema and execution behavior are preserved. Run the normal public help path and applicable catalog/documentation checks."
            ],
            "issue_text": format!("This private wording calibration changes exactly one description. The current first line of af review report --help is “{OLD}”. Replace it with “{NEW}”.")
        }}),
    ).unwrap().0;
    let invocation = TaskInvocationV1 {
        plan_id: digest_bytes(b"fixture plan"),
        node: "implement".into(),
        inputs: BTreeMap::from([
            (
                "source".into(),
                source_tree(&fixture.cas, producer, &fixture.snapshot, vec![]).unwrap(),
            ),
            (
                "requirements".into(),
                ArtifactInputV1 {
                    artifact_ids: vec![requirements],
                    artifact_type: "af/Requirements@1".into(),
                    cardinality: PortCardinality::One,
                    snapshot_id: None,
                },
            ),
        ]),
    };
    let contract = WorkerContract::capture(
        &fixture.cas,
        json!({}),
        BTreeMap::from([("report".into(), json!({"type":"object"}))]),
    )
    .unwrap();
    let context = contract
        .prepare(&fixture.cas, &invocation, &[], INSTRUCTIONS)
        .unwrap();
    let access = WorkerAccess::WriteSource.for_model(
        fixture.worker.provider_kind(),
        "fixture",
        &invocation.node,
        INSTRUCTIONS,
    );
    let WorkerAccess::WriteSourceWithChangelog(destination) = access else {
        panic!("expected the captured package to bind a change note");
    };
    let path = destination.path();
    let invoke = |changes| {
        fixture.script_response(changes);
        invoke_model_with_policy(
            &fixture.cas,
            &fixture.tree,
            &fixture.worker,
            &contract,
            &context,
            Duration::from_secs(15),
            access,
            None,
            100_000,
            &[],
            ModelCallPolicy::SingleCall,
        )
        .reply
    };
    let mut offset = (SOURCE.find(OLD).unwrap() + OLD.len() / 2).saturating_sub(MAX_SPAN_BYTES / 2);
    while !SOURCE.is_char_boundary(offset) {
        offset += 1;
    }
    let edit = || {
        let mut edit = replace_file(PATH, SOURCE, NEW);
        edit["span"] = json!({"offset": offset, "before": OLD});
        edit
    };
    let note = |path: &str, text: &str| json!({"path":path,"before":null,"text":text});

    fs::write(fixture.tree.join(&path), NOTE).unwrap();
    let collision = invoke(vec![]).unwrap_err();
    assert!(
        collision.contains("must be absent in the workspace"),
        "{collision}"
    );
    assert_eq!(fixture.calls(), 0);
    fs::remove_file(fixture.tree.join(&path)).unwrap();

    let other = "changelog.d/other.md";
    for (changes, expected) in [
        (
            vec![edit(), note(other, NOTE)],
            "must use the bound change note destination",
        ),
        (
            vec![edit(), note(&path, "# Heading\n")],
            "must start with a Markdown bullet",
        ),
        (
            vec![edit(), note(&path, "- Good start\n\n# Heading\n")],
            "must contain Markdown bullets",
        ),
        (vec![edit()], "omitted the bound change note"),
    ] {
        let error = invoke(changes).unwrap_err();
        assert!(error.contains(expected), "{error}");
        fixture.assert_contents(PATH, SOURCE);
        assert!(!fixture.tree.join(&path).exists());
        assert!(!fixture.tree.join(other).exists());
    }

    invoke(vec![edit(), note(&path, NOTE)]).unwrap();
    assert_eq!(fixture.calls(), 5);
    assert_eq!(fixture.presented().len(), 1);
    let prompt = fs::read_to_string(fixture.root.path().join("prompt")).unwrap();
    assert!(prompt.contains(&format!("Create the required change note at {path}")));
    fixture.assert_contents(PATH, &SOURCE.replacen(OLD, NEW, 1));
    fixture.assert_contents(&path, NOTE);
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
