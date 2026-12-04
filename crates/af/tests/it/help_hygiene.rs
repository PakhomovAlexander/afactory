//! The help pages a person reads first, held as they print: `af help exit-codes` aligned from
//! its first row, `af provider doctor --help` with its own flags only, `af self --help` leading
//! with `status` and `update`, `af review --help` grouped by where a Campaign is in its life,
//! `af onboard --help` written for a person with the agent notes last, and figures in units in
//! human text, the raw figure only under `--json`.

use std::process::Output;

#[path = "../../build.rs"]
pub(crate) mod build;

#[test]
fn sealed_cli_projection_uses_compacted_records_and_late_revisions() {
    use serde_json::{Value, json};
    use std::fs;

    fn record(id: &str, family: &str, key: &str, body: Value) -> Value {
        json!({
            "schema_version": 1, "id": id, "kind": "docs", "title": id,
            "metadata": {"family": family, "key": key}, "body": body.to_string(),
        })
    }

    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let state = root.join(".config/devrec/.devrec");
    let fragments = state.join("fragments");
    let output = root.join("output");
    for directory in [
        fragments.as_path(),
        &root.join("schemas"),
        &root.join("scripts/performance/perflab"),
        &output,
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        root.join("scripts/performance/perflab/af_wire_versions.tsv"),
        "",
    )
    .unwrap();
    fs::write(
        root.join("topic.txt"),
        "{{id:task-inspection}} {{file:task-inspection}}\n",
    )
    .unwrap();
    fs::write(
        root.join("guide.md"),
        "[`task-inspection`](#shipped-schema-ids)\n\n```json\n{\"schema\": \"af/task-inspection@1\"}\n```\n",
    )
    .unwrap();
    for (key, version) in [
        ("task-inspection", 1),
        ("task-inspection", 2),
        ("settings", 1),
    ] {
        fs::write(
            root.join(format!("schemas/{key}-v{version}.json")),
            json!({"properties": {"schema": {"const": format!("af/{key}@{version}")}}}).to_string(),
        )
        .unwrap();
    }
    let original = record(
        "original",
        "shipped-schema",
        "task-inspection",
        json!({"path": "task-inspection-v1.json"}),
    );
    let topic = record(
        "topic",
        "cli-topic",
        "json",
        json!({"order": 1, "description": "JSON", "file": "topic.txt"}),
    );
    let guide = record(
        "guide",
        "cli-topic",
        "guide",
        json!({"order": 2, "description": "Guide", "file": "guide.md"}),
    );
    let added = record(
        "independent",
        "shipped-schema",
        "settings",
        json!({"path": "settings-v1.json"}),
    );
    let mut revision = record(
        "late",
        "shipped-schema",
        "task-inspection",
        json!({"path": "task-inspection-v2.json"}),
    );
    revision["revision"] = json!(2);
    revision["revises"] = json!("original");

    let write = |row: &Value| {
        let name = row["id"].as_str().unwrap();
        fs::write(fragments.join(format!("{name}.json")), row.to_string()).unwrap();
    };
    let project = || {
        build::build_cli_records(root, &output).unwrap();
        [
            fs::read_to_string(output.join("shipped_schemas.rs")).unwrap(),
            fs::read_to_string(output.join("topics.rs")).unwrap(),
        ]
    };
    for row in [&original, &topic, &guide] {
        write(row);
    }
    let initial = project();
    assert!(initial[1].contains("af/task-inspection@1 schemas/task-inspection-v1.json"));
    assert!(initial[1].contains("`af/task-inspection@1`"));
    for row in [&added, &revision] {
        write(row);
    }
    let pending = project();
    for name in ["original", "topic", "guide", "independent", "late"] {
        fs::remove_file(fragments.join(format!("{name}.json"))).unwrap();
    }
    fs::write(
        state.join("baseline.json"),
        json!({"schema_version": 1, "records": {"original": original, "topic": topic, "guide": guide}})
            .to_string(),
    )
    .unwrap();
    for row in [&revision, &added] {
        write(row);
    }
    assert_eq!(pending, project());
    assert!(pending[0].contains("af/settings@1"));
    assert!(!pending[0].contains("af/task-inspection@1"));
    assert!(pending[1].contains("af/task-inspection@2 schemas/task-inspection-v2.json"));
    assert!(pending[1].contains("`af/task-inspection@2`"));
    assert!(pending[1].contains(r#"\"schema\": \"af/task-inspection@1\""#));

    fs::write(state.join("transaction.json"), "{}").unwrap();
    let refusal = build::build_cli_records(root, &output).unwrap_err();
    assert!(refusal.to_string().contains("unfinished release"));
    fs::remove_file(state.join("transaction.json")).unwrap();
    assert_eq!(pending, project());
}

fn af(args: &[&str]) -> Output {
    crate::common::af()
        .args(args)
        .env("NO_COLOR", "1")
        .env("TZ", "UTC")
        .output()
        .unwrap()
}

fn out(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn help_topics_use_current_shipped_ids_and_keep_concrete_examples() {
    let shipped = out(&af(&["schema", "show"]));
    let current = |key: &str| {
        let prefix = format!("af/{key}@");
        shipped
            .split_whitespace()
            .find(|word| word.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing shipped schema {key}"))
    };

    let attention = current("task-attention");
    let states = out(&af(&["help", "task-states"]));
    assert!(states.contains(&format!("`{attention}` holds all seven groups.")));
    assert!(states.contains("finished/gate_failed/check_failed"));
    assert!(out(&af(&["help", "json"])).contains(&format!("{attention}: seven groups")));

    let scenarios = out(&af(&["help", "scenarios"]));
    for key in [
        "scenario-artifact",
        "scenario",
        "scenario-bundle",
        "scenario-decision",
        "scenario-signed-decision",
        "scenario-ci-notification-evidence",
        "scenario-policy",
        "scenario-adapter-request",
        "scenario-adapter-response",
        "ant",
        "result-document",
        "scenario-roadmap-proposal",
        "scenario-roadmap-revision",
        "scenario-roadmap",
        "scenario-roadmap-list",
        "scenario-store",
        "scenario-task-template",
        "scenario-template-pin",
    ] {
        assert!(scenarios.contains(&format!("`{}`", current(key))), "{key}");
    }
    assert!(!scenarios.contains("#shipped-schema-ids"));
    let (_, example) = scenarios.split_once("```json\n").expect("JSON example");
    let (example, _) = example.split_once("\n```").expect("closing JSON fence");
    let example: serde_json::Value = serde_json::from_str(example).expect("valid JSON example");
    assert_eq!(example["schema"], current("result-document"));
    assert!(scenarios.contains("`af/SourceTree@1`"));
    for topic in ["task-states", "scenarios"] {
        let text = out(&af(&["help", topic]));
        let json: serde_json::Value =
            serde_json::from_str(&out(&af(&["help", topic, "--json"]))).unwrap();
        assert_eq!(
            text,
            format!(
                "af help {topic} — {}\n\n{}\n",
                json["description"].as_str().unwrap(),
                json["text"].as_str().unwrap()
            )
        );
    }
}

#[test]
fn cluster_and_report_help_uses_the_shipped_wire_contracts() {
    let help = out(&af(&["help", "json"]));
    for (id, schema) in [
        (
            "af/cluster-task-status@7",
            include_str!("../../../../schemas/cluster-task-status-v7.json"),
        ),
        (
            "af/cluster-scenario-child@1",
            include_str!("../../../../schemas/cluster-scenario-child-v1.json"),
        ),
        (
            "af/cluster-ant-registration@2",
            include_str!("../../../../schemas/cluster-ant-registration-v2.json"),
        ),
        (
            "af/report-collection-result@2",
            include_str!("../../../../schemas/report-collection-result-v2.json"),
        ),
        (
            "af.placed-task-run-authority/2",
            include_str!("../../../../schemas/placed-task-run-authority-v2.json"),
        ),
    ] {
        assert!(help.contains(id), "{id}");
        assert_eq!(out(&af(&["schema", "show", id])), schema, "{id}");
    }
    let task = out(&af(&["help", "task-file"]));
    assert!(task.contains("af.task-file/1. The full shape is schemas/task-file-v1.json"));
    assert_eq!(
        task.matches("af task eligibility --file task.json").count(),
        1
    );
}

/// The lines of `text` from the one equal to `first` through the one equal to `last`.
fn between<'a>(text: &'a str, first: &str, last: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|line| *line == first)
        .unwrap_or_else(|| panic!("{first:?} in\n{text}"));
    let end = lines[start..]
        .iter()
        .position(|line| *line == last)
        .unwrap_or_else(|| panic!("{last:?} in\n{text}"));
    lines[start..=start + end].to_vec()
}

#[test]
fn exit_codes_and_environment_are_aligned_from_their_first_row() {
    let codes = out(&af(&["help", "exit-codes"]));
    assert_eq!(
        codes.lines().take(4).collect::<Vec<_>>(),
        [
            "af help exit-codes — What every exit code means",
            "",
            "  0    pass — the command succeeded; for `review run`, the Round passed",
            "  1    error — af could not do what was asked; stderr names the entity, the knob, and the fix",
        ]
    );
    let environment = out(&af(&["help", "environment"]));
    assert!(
        environment
            .lines()
            .nth(2)
            .unwrap()
            .starts_with("  AF_<TABLE>__<KEY>       override one configuration value"),
        "{environment}"
    );
}

#[test]
fn provider_doctor_shows_only_its_own_flags() {
    let help = out(&af(&["provider", "doctor", "--help"]));
    let flags: Vec<&str> = help
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("--"))
        .map(|rest| rest.split([' ', '<']).next().unwrap())
        .collect();
    assert_eq!(
        flags,
        ["confirm-plan", "repo", "state", "workspace", "json"],
        "{help}"
    );
}

#[test]
fn self_help_leads_with_status_and_update() {
    let help = out(&af(&["self", "--help"]));
    assert!(
        help.starts_with(
            "See, install, update, roll back, and remove af itself, or analyze project economics.\n\nStart with `af self status`"
        ),
        "{help}"
    );
    let commands: Vec<&str> = between(&help, "Commands:", "")
        .into_iter()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        commands,
        [
            "status",
            "update",
            "channel",
            "rollback",
            "install",
            "remove",
            "prune",
            "setup-shell",
            "uninstall",
            "optimize"
        ]
    );
}

#[test]
fn infra_lifecycle_help_describes_credentials_units_and_consent() {
    for (command, arguments) in [
        (
            "setup",
            &[
                ("--context", "pinned management target"),
                ("--credential-ref", "Local SSH identity reference"),
                ("--plan", "record a setup plan ID"),
                ("--apply", "Approve the exact saved setup plan ID"),
                ("--file", "JSON or YAML infra manifest"),
                ("--provider", "provider kind (proxmox)"),
            ][..],
        ),
        (
            "status",
            &[("--credential-ref", "Override the context's SSH identity")][..],
        ),
        (
            "allocations",
            &[("--credential-ref", "Override the context's SSH identity")][..],
        ),
        (
            "plan",
            &[
                ("--count", "identical VMs"),
                ("--vcpu", "Number of virtual CPUs"),
                ("--ram", "GiB suffix (for example, 4GiB)"),
                ("--disk", "GiB suffix (for example, 80GiB)"),
            ][..],
        ),
        (
            "release",
            &[
                ("<ALLOCATION_ID>", "AF-owned allocation ID"),
                ("--plan", "stop the VM and retain its disk"),
            ][..],
        ),
    ] {
        let help = out(&af(&["infra", command, "--help"]));
        for (argument, description) in arguments {
            // clap may put a description on an indented continuation line.
            let entry = help
                .lines()
                .skip_while(|line| line.split_whitespace().next() != Some(argument))
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            let entry = entry.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(entry.contains(description), "{command} {argument}:\n{help}");
        }
    }
}

#[test]
fn review_help_describes_the_one_native_task_lifecycle() {
    let help = out(&af(&["review", "--help"]));
    let commands: Vec<_> = between(&help, "Commands:", "")
        .into_iter()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        commands,
        [
            "run",
            "plan",
            "inspect",
            "show",
            "ledger",
            "report",
            "resume",
            "continue",
            "export",
            "decision-context",
            "decide"
        ]
    );
    assert!(help.contains("Campaign selectors and Review Pipeline configuration are retired"));
    assert!(help.contains("common native Task lifecycle"));
    assert!(help.contains("sealed proposed repair independently"));
}

#[test]
fn onboard_help_is_written_for_a_person_with_agent_notes_last() {
    let help = out(&af(&["onboard", "--help"]));
    assert_eq!(
        help.lines().take(9).collect::<Vec<_>>(),
        [
            "Set up a repository for af review: write the `.af/` policy a review runs under, then commit it. af",
            "reads review policy only from a commit, so nothing you have not reviewed and committed ever governs",
            "a review. Four steps:",
            "",
            "  1. af onboard          preview what would be written; token-free, writes nothing",
            "  2. af onboard --apply  write `.af/`, only where none exists; it never overwrites one",
            "  3. git add .af && git commit -m \"af review policy\"",
            "  4. af review plan --file ../review.json --base HEAD --uncommitted   see what a review would run",
            "",
        ]
    );
    let notes = help
        .find("Notes for agents and automation:")
        .expect("agent notes");
    for earlier in ["Usage: af onboard", "Options:", "Examples:"] {
        assert!(
            help.find(earlier).unwrap() < notes,
            "{earlier} after the notes"
        );
    }
    assert!(
        help.contains("the retired --heavy Campaign flag is refused."),
        "{help}"
    );
    assert!(
        help.trim_end().ends_with(
            "the recorded Task with its exact plan ID; its limits and accounting remain captured."
        ),
        "{help}"
    );
}

#[test]
fn human_text_prints_figures_in_units_and_json_keeps_them_raw() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "# Repo\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);
    let in_repo = |args: &[&str]| {
        crate::common::af()
            .args(args)
            .current_dir(&repo)
            .env("NO_COLOR", "1")
            .env("TZ", "UTC")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("AF_PROVIDERS_FILE", root.path().join("providers.toml"))
            .output()
            .unwrap()
    };
    let onboard = in_repo(&[
        "onboard",
        "--runner",
        "codex",
        "--gate",
        "check=true",
        "--apply",
    ]);
    assert!(onboard.status.success(), "{onboard:?}");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "policy"]);
    let auth = root.path().join("codex-auth");
    std::fs::create_dir_all(&auth).unwrap();
    let added = in_repo(&[
        "provider",
        "add",
        "codex-main",
        "--kind",
        "codex",
        "--auth-dir",
        auth.to_str().unwrap(),
        "--unverified",
    ]);
    assert!(added.status.success(), "{added:?}");

    // A Store's use is local time with its zone, to the minute; its size in units.
    let listed = out(&in_repo(&["storage"]));
    let project = listed
        .lines()
        .find(|line| line.starts_with("Project Stores"))
        .unwrap_or_else(|| panic!("{listed}"));
    assert!(
        project.contains(" KiB") && project.contains(" UTC"),
        "{project}"
    );
    assert!(
        !project
            .split_whitespace()
            .any(|word| word.contains('T') && word.ends_with('Z')),
        "no RFC 3339 UTC stamp in human text: {project}"
    );
    let document: serde_json::Value =
        serde_json::from_slice(&in_repo(&["storage", "--json"]).stdout).unwrap();
    let kind = document["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|kind| kind["kind"] == "project_store")
        .unwrap_or_else(|| panic!("{document}"));
    assert!(kind["newest_use_unix_ms"].as_u64().unwrap() > 0, "{kind}");
    assert!(kind["bytes"].as_u64().unwrap() > 0, "{kind}");

    // Native Review uses the same figure rendering as Task planning, with raw exact limits
    // in JSON. This fixture runs no Provider and creates no Attempt while planning.
    let native = root.path().join("native");
    let (repository, state) = crate::task_cli::fixture_named(&native, "review");
    let mut command = crate::common::af();
    let planned = command
        .current_dir(&repository)
        .args([
            "review",
            "plan",
            "--file",
            "review.json",
            "--json",
            "--state",
        ])
        .arg(&state)
        .output()
        .unwrap();
    assert!(planned.status.success(), "{planned:?}");
    let document: serde_json::Value = serde_json::from_slice(&planned.stdout).unwrap();
    let deadline = document["plan"]["limits"]["deadline_unix_ms"]
        .as_u64()
        .unwrap();
    let opened = document["history"][0]["transition"]["now_unix_ms"]
        .as_u64()
        .unwrap();
    assert_eq!(
        document["clock"]["wall_ms"].as_u64().unwrap(),
        deadline - opened
    );
    assert_eq!(document["attempts"], 0);
    assert_eq!(
        document["graph"]["allowances"]["root.nodes.check"]["wall_ms_per_attempt"],
        5_000
    );
    let inspected = crate::common::af()
        .current_dir(&repository)
        .args(["review", "inspect", "review-cli", "--state"])
        .arg(&state)
        .output()
        .unwrap();
    let text = out(&inspected);
    assert!(text.contains("Attempt wall 5 s"), "{text}");
}

/// Every help page — `af <path> --help` for every command and `af help <topic>` for every
/// topic — as a terminal 100 columns wide renders it: no line is wider. clap wraps what it
/// lays out; a topic's text and an example are held to the width as written.
#[test]
fn no_help_line_is_wider_than_100_columns() {
    let mut wide = Vec::new();
    let pages = crate::help_examples::pages();
    assert!(pages.len() > 100, "only {} pages", pages.len());
    for (page, text) in pages {
        for line in text.lines() {
            let width = line.chars().count();
            if width > 100 {
                wide.push(format!("{page}: {width} columns: {line}"));
            }
        }
    }
    assert!(wide.is_empty(), "{}", wide.join("\n"));
}

/// `af help json` names exactly the Task documents whose schema carries the Task's `state`,
/// and the documents it lists are the versions `schemas/` publishes.
#[test]
fn json_help_names_the_documents_that_carry_a_state() {
    let help = out(&af(&["help", "json"]));
    let schemas = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .join("schemas");
    // `af/task-list-entry@5` -> `task-list-entry-v5.json`.
    let file = |document: &str| {
        let (kind, version) = document.trim_start_matches("af/").split_once('@').unwrap();
        schemas.join(format!("{kind}-v{version}.json"))
    };
    let documents = |text: &str| -> Vec<String> {
        text.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == ':')
            .filter(|word| word.starts_with("af/task-") && word.contains('@'))
            .map(|word| word.trim_end_matches(['.', ')']).to_owned())
            .collect()
    };
    let section = help
        .split("The Task documents, each named by its `schema`:")
        .nth(1)
        .unwrap_or_else(|| panic!("{help}"));
    let (table, rest) = section.trim_start_matches('\n').split_once("\n\n").unwrap();
    let listed = documents(table);
    assert!(listed.len() >= 10, "{listed:?}");
    let with_state = documents(
        rest.split_once("carry the Task's `state`")
            .unwrap_or_else(|| panic!("{rest}"))
            .0,
    );
    for document in &listed {
        let path = file(document);
        let schema = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{document}: {}: {error}", path.display()));
        let has_state = schema.contains("\"state\"");
        assert_eq!(
            with_state.contains(document),
            has_state,
            "{document}: its schema {} a `state`; the help {} it\n{help}",
            if has_state { "has" } else { "has no" },
            if with_state.contains(document) {
                "names"
            } else {
                "omits"
            }
        );
    }
}

#[test]
fn task_help_separates_product_from_consuming_project_policy() {
    for topic in ["config", "task-file"] {
        let help = out(&af(&["help", topic]));
        assert!(
            help.contains("Illustrative") || help.contains("illustrative"),
            "{help}"
        );
        for owner in [
            "kimi",
            "Terra",
            "astra",
            "issue-internal",
            "8000000",
            "43200000",
        ] {
            assert!(!help.contains(owner), "{owner}: {help}");
        }
        if topic == "task-file" {
            for guidance in [
                "consuming project's captured",
                "af task plan --file task.json --json",
                "af task explain TASK_ID --tree",
                "af catalog test --help",
            ] {
                assert!(help.contains(guidance), "{help}");
            }
        }
    }
}

#[test]
fn report_help_fits_in_one_hundred_columns() {
    for path in [
        &["report"][..],
        &["report", "record"],
        &["report", "collection-scenario"],
        &["report", "collection"],
        &["report", "collection", "accept"],
        &["report", "collection", "ack"],
        &["report", "collection", "analyze"],
        &["report", "collection", "export"],
        &["report", "collection", "freeze"],
        &["report", "collection", "outbox"],
        &["report", "collection", "run"],
        &["report", "collection", "show"],
        &["report", "collection", "withdraw"],
    ] {
        let mut args = path.to_vec();
        args.push("--help");
        let help = out(&af(&args));
        if *path == ["report", "collection", "run"] {
            assert!(help.contains("recorded coverage"), "{help}");
        }
        for line in help.lines() {
            assert!(line.chars().count() <= 100, "{args:?}: {line}");
        }
    }
}

#[test]
fn mac_task_eligibility_help_fits_one_hundred_columns() {
    let help = out(&af(&["task", "eligibility", "--help"]));
    assert!(
        help.contains("--file") && help.contains("declared"),
        "{help}"
    );
    for option in ["--context", "--host", "--os"] {
        assert!(!help.contains(option), "{help}");
    }
    assert!(
        help.lines().all(|line| line.chars().count() <= 100),
        "{help}"
    );
}

#[test]
fn macos_host_offer_help_describes_preflight_within_one_hundred_columns() {
    let help = out(&af(&["infra", "host", "offer", "--help"]));
    for option in ["--name", "--vcpu", "--ram", "--disk", "--plan"] {
        assert!(help.contains(option), "{help}");
    }
    assert!(help.contains("record an exact plan"), "{help}");
    assert!(
        help.lines().all(|line| line.chars().count() <= 100),
        "{help}"
    );
    let route_help = out(&af(&["infra", "host-offer-v1", "--help"]));
    assert!(
        route_help.lines().all(|line| line.chars().count() <= 100),
        "{route_help}"
    );
}

#[test]
fn mac_worker_help_keeps_enrollment_and_status_within_one_hundred_columns() {
    for command in ["enroll", "status"] {
        let help = out(&af(&["cluster", command, "--help"]));
        assert!(help.contains("--credential-ref"), "{help}");
        assert!(
            help.lines().all(|line| line.chars().count() <= 100),
            "{help}"
        );
    }
}

#[test]
fn mac_dispatch_help_names_the_authority_token_and_fits() {
    for command in [
        &["cluster", "metadata", "apply", "--help"][..],
        &["cluster", "artifacts", "bind-assignment", "--help"][..],
    ] {
        let help = out(&af(command));
        assert!(help.contains("--authority-token-file"), "{help}");
        assert!(
            help.lines().all(|line| line.chars().count() <= 100),
            "{help}"
        );
    }
}
