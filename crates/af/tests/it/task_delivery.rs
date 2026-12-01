//! A verified file Task ends at a materializable internal Snapshot that only explicit delivery
//! places in a new local branch and worktree. Delivery is exact and idempotent, recovers a
//! crash without deleting operator work, and refuses unverified, dirty or busy sources.

use std::path::{Path, PathBuf};
use std::process::Command;

use af_pipeline_config::lock::package_digest;
use af_source_git::Manifest;
use af_store::Cas;

use crate::task_cli;

fn verification(outcome: &serde_json::Value, state: &Path) -> serde_json::Value {
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    cas.get_json(
        outcome["result"]["outputs"]["verification"]["artifact_ids"][0]
            .as_str()
            .unwrap(),
    )
    .unwrap()["payload"]
        .clone()
}

fn worker_context(outcome: &serde_json::Value, cas: &Cas, node: &str) -> serde_json::Value {
    for entry in outcome["execution_records"].as_array().unwrap() {
        let record = &entry["record"];
        if record["kind"] != "reserved" {
            continue;
        }
        let input = cas
            .get_json(record["invocation_id"].as_str().unwrap())
            .unwrap();
        if input["payload"]["node"] == node {
            let context_id = outcome["execution_records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| &entry["record"])
                .find(|bound| {
                    bound["kind"] == "context_bound" && bound["attempt_id"] == record["attempt_id"]
                })
                .unwrap()["context_id"]
                .as_str()
                .unwrap();
            return cas.get_json(context_id).unwrap()["payload"].clone();
        }
    }
    panic!("No reserved Attempt for {node}");
}

fn terminal_delivery(state: &Path, task_id: &str) -> &'static str {
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let store = af_store::EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let task = store.task_projection(&cas, task_id).unwrap().unwrap();
    match task.deliveries.last().unwrap().1.status {
        af_contracts::task::delivery::TaskDeliveryStatusV1::Failed => "TaskDeliveryFailed@1",
        af_contracts::task::delivery::TaskDeliveryStatusV1::Prepared => "TaskDeliveryPrepared@1",
        af_contracts::task::delivery::TaskDeliveryStatusV1::Delivered => "TaskDelivered@1",
    }
}

fn forget_terminal_delivery(state: &Path, task_id: &str) {
    // Fault fixture: materialization finished but the terminal journal write did not. Retain
    // the writer's lease release at the next dense sequence, so recovery exercises delivery
    // ownership immediately without changing clocks or weakening Store replay validation.
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let store = af_store::EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let task = store.task_projection(&cas, task_id).unwrap().unwrap();
    let record = &task.deliveries.last().unwrap().0;
    assert_eq!(terminal_delivery(state, task_id), "TaskDelivered@1");
    let run_id = af_store::store::task::task_run_id(task_id).unwrap();
    let mut connection = rusqlite::Connection::open(state.join("events.sqlite")).unwrap();
    let transaction = connection.transaction().unwrap();
    let sequence: i64 = transaction.query_row("SELECT sequence FROM events WHERE run_id = ?1 AND json_extract(payload, '$.change.record_id') = ?2",rusqlite::params![run_id,record],|r|r.get(0)).unwrap();
    let (payload, occurred_at): (String,String) = transaction.query_row("SELECT payload, occurred_at FROM events WHERE run_id = ?1 ORDER BY sequence DESC LIMIT 1",[&run_id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap()["change"]["kind"],
        "lease_released"
    );
    transaction.execute("UPDATE events SET payload = ?3, artifact_refs = '[]', occurred_at = ?4 WHERE run_id = ?1 AND sequence = ?2",rusqlite::params![run_id,sequence,payload,occurred_at]).unwrap();
    transaction
        .execute(
            "DELETE FROM events WHERE run_id = ?1 AND sequence > ?2",
            rusqlite::params![run_id, sequence],
        )
        .unwrap();
    transaction.commit().unwrap();
    assert_eq!(terminal_delivery(state, task_id), "TaskDeliveryPrepared@1");
}

fn git(repo: &Path, home: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repo)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The checked-in pagination Task, with an implementer that also derives `implemented.txt` and two
/// files the repository ignores. Without `passing_gate` it leaves the unfinished pagination
/// source, so the required check fails.
fn fixture(root: &Path, passing_gate: bool) -> (PathBuf, PathBuf, PathBuf) {
    let (repo, state) = task_cli::fixture_named(root, "pagination");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(repo.join(".gitignore"), "*.generated\n").unwrap();
    // The repository stages its generated files for sealing (ADR-0207), so they reach the
    // candidate and the delivery, which lists them as ignored paths.
    std::fs::write(repo.join(".af/seal-ignore"), "!*.generated\n").unwrap();
    let pagination = if passing_gate {
        "open('pagination.py','w').write('def paginate(items, offset=0, limit=2):\\n    return items[offset:offset+limit]\\n')\n"
    } else {
        ""
    };
    let implementer = repo.join(".af/task-packages/fixture/implementer");
    std::fs::write(
        implementer.join("worker.py"),
        format!(
            "import json,sys\njson.load(sys.stdin)\n{pagination}\
             open('implemented.txt','w').write('derived\\n')\n\
             open('proof.generated','w').write('ignored but delivered\\n')\n\
             open('50%-off.generated','w').write('encoded ignored\\n')\n\
             print(json.dumps({{'schema':'af.worker-reply/1','outputs':{{'report':[{{'summary':'Implemented pagination'}}]}}}}))\n"
        ),
    )
    .unwrap();
    let catalog_path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    catalog["packages"]["fixture/implementer"]["digest"] =
        toml::Value::String(package_digest("fixture/implementer", &implementer).unwrap());
    std::fs::write(&catalog_path, toml::to_string(&catalog).unwrap()).unwrap();
    git(&repo, &home, &["add", "-A"]);
    git(&repo, &home, &["commit", "-q", "-m", "delivery fixture"]);
    (repo, home, state)
}

fn run_task(repo: &Path, home: &Path, state: &Path) -> (i32, String, String) {
    run_af(
        repo,
        home,
        &[
            "task",
            "start",
            "--execute",
            "--file",
            "ticket.json",
            "--state",
            state.to_str().unwrap(),
            "--json",
        ],
    )
}

fn run_af(repo: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    let output = crate::common::af()
        .current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn verified_task_ends_at_a_materializable_internal_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        outcome["schema"],
        af_contracts::schema_versions::TASK_INSPECTION
    );
    assert_eq!(outcome["result"]["acceptance"], "satisfied");
    assert!(outcome.get("delivery").is_none());
    assert_eq!(outcome["attempts"], 3);
    assert_eq!(verification(&outcome, &state)["outcome"], "passed");
    assert!(
        !repo.join("implemented.txt").exists(),
        "source checkout changed"
    );
    assert!(state.join("events.sqlite").exists());

    let cas = Cas::open(state.join("cas")).unwrap();
    let snapshot_id = outcome["result"]["outputs"]["snapshot"]["snapshot_id"]
        .as_str()
        .unwrap();
    let snapshot = cas.get_json(snapshot_id).unwrap();
    let manifest: Manifest = serde_json::from_value(
        cas.get_json(snapshot["manifest_id"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    let materialized = tempfile::tempdir().unwrap();
    af_source_git::materialize(&manifest, &cas, materialized.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(materialized.path().join("implemented.txt")).unwrap(),
        "derived\n"
    );

    // The evaluator receives exactly its declared ports, never the implementer's report or
    // transcript, and command Workers reserve no model tokens.
    let evaluator = worker_context(&outcome, &cas, "root.nodes.evaluate");
    let inputs: Vec<&str> = evaluator["invocation"]["inputs"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(inputs, ["checks", "requirements", "source"]);
    assert!(
        evaluator["manifest"]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["artifact_type"] != "af/ImplementationReport@1"),
        "{evaluator}"
    );
    for entry in outcome["execution_records"].as_array().unwrap() {
        if entry["record"]["kind"] == "reserved" {
            assert_eq!(entry["record"]["reserved_tokens"], 0);
        }
    }
}

#[test]
fn failed_gate_is_typed_unverified_and_skips_the_evaluator() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), false);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    // A failed gate is `gate_failed`, never `changes_requested`, and exits 5.
    assert_eq!(code, 5, "{stderr}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(outcome["state"]["outcome"], "gate_failed");
    assert_eq!(outcome["state"]["cause"], "check_failed");
    assert_eq!(outcome["result"]["acceptance"], "unsatisfied");
    assert_eq!(verification(&outcome, &state)["outcome"], "failed");
    assert_eq!(outcome["attempts"], 2);
    assert!(
        verification(&outcome, &state)
            .get("evaluation_id")
            .is_none()
    );
    assert!(!repo.join("implemented.txt").exists());
}

#[test]
fn verified_task_delivery_is_local_exact_recoverable_and_inspectable() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let worktree = directory.path().join("delivered");
    let delivery_args = [
        "task",
        "deliver",
        task_id,
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "af/pilot",
        "--worktree",
        worktree.to_str().unwrap(),
        "--confirm",
        task_id,
        "--state",
        state.to_str().unwrap(),
        "--json",
    ];
    let (code, stdout, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    let receipt: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(receipt["schema"], "af/task-delivery@1");
    assert_eq!(receipt["outcome"]["kind"], "delivered");
    assert_eq!(
        receipt["ignored_paths"],
        serde_json::json!(["50%25-off.generated", "proof.generated"])
    );
    assert_eq!(receipt["remote_actions"], serde_json::json!([]));
    assert_eq!(
        std::fs::read_to_string(worktree.join("implemented.txt")).unwrap(),
        "derived\n"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("proof.generated")).unwrap(),
        "ignored but delivered\n"
    );
    let delivered_status = Command::new("git")
        .current_dir(&worktree)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(delivered_status.status.success());
    let delivered_status = String::from_utf8(delivered_status.stdout).unwrap();
    assert!(
        delivered_status
            .lines()
            .any(|line| line == "?? implemented.txt"),
        "derived change was not presented as ordinary unstaged work: {delivered_status}"
    );
    assert!(
        delivered_status.lines().all(|line| !line.starts_with('D')),
        "source tree was staged as deleted: {delivered_status}"
    );
    assert!(!repo.join("implemented.txt").exists());
    let source_status = Command::new("git")
        .current_dir(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(source_status.status.success());
    assert!(source_status.stdout.is_empty(), "source checkout changed");

    // Simulate a crash after exact materialization but before the terminal receipt. The durable
    // prepared record must let the exact repeat reconcile and seal the delivery without rewriting.
    forget_terminal_delivery(&state, task_id);
    let (code, recovered, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    let recovered: serde_json::Value = serde_json::from_str(recovered.trim()).unwrap();
    assert_eq!(recovered["delivery_id"], receipt["delivery_id"]);

    let (code, repeated, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    let repeated: serde_json::Value = serde_json::from_str(repeated.trim()).unwrap();
    assert_eq!(repeated, recovered, "exact repeat must be idempotent");

    // Once sealed, the receipt remains inspectable after the operator changes bytes and moves
    // the branch. The repeat authenticates delivery identity; it does not re-attest current bytes.
    std::fs::write(worktree.join("operator-note.txt"), "post-delivery\n").unwrap();
    git(&worktree, &home, &["add", "implemented.txt"]);
    git(&worktree, &home, &["commit", "-q", "-m", "operator commit"]);
    let (code, repeated_after_use, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    let repeated_after_use: serde_json::Value =
        serde_json::from_str(repeated_after_use.trim()).unwrap();
    assert_eq!(repeated_after_use, recovered);

    let (code, listed, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "list",
            "--repo",
            repo.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    let listed: serde_json::Value = serde_json::from_str(listed.trim()).unwrap();
    assert_eq!(listed["tasks"][0]["task_id"], task_id);
    assert_eq!(listed["tasks"][0]["state"]["outcome"], "verified");
    // Once delivered, no next command is left.
    assert!(listed["tasks"][0]["state"]["next_action"].is_null());
    assert_eq!(
        listed["tasks"][0]["delivery"]["outcome"]["kind"],
        "delivered"
    );

    let (code, shown, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "show",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    let shown: serde_json::Value = serde_json::from_str(shown.trim()).unwrap();
    assert_eq!(
        shown["schema"],
        af_contracts::schema_versions::TASK_INSPECTION
    );
    assert_eq!(shown["result"]["acceptance"], "satisfied");
    assert!(shown["history"].as_array().unwrap().len() >= 8);
}

#[test]
fn delivery_ignored_paths_include_operator_global_excludes() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    std::fs::create_dir_all(home.join(".config/git")).unwrap();
    std::fs::write(home.join(".config/git/ignore"), "implemented.txt\n").unwrap();
    let worktree = directory.path().join("global-ignore");
    let (code, stdout, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/global-ignore",
            "--worktree",
            worktree.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    let receipt: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        receipt["ignored_paths"],
        serde_json::json!(["50%25-off.generated", "implemented.txt", "proof.generated"])
    );
    git(&worktree, &home, &["add", "-f", "--", "50%-off.generated"]);
}

#[test]
fn crash_before_index_population_recovers_the_empty_owned_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let worktree = directory.path().join("empty-index");
    let delivery_args = [
        "task",
        "deliver",
        task_id,
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "af/empty-index",
        "--worktree",
        worktree.to_str().unwrap(),
        "--confirm",
        task_id,
        "--state",
        state.to_str().unwrap(),
    ];
    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");

    forget_terminal_delivery(&state, task_id);
    git(&worktree, &home, &["read-tree", "--empty"]);
    for child in std::fs::read_dir(&worktree).unwrap() {
        let child = child.unwrap();
        if child.file_name() == ".git" {
            continue;
        }
        if child.file_type().unwrap().is_dir() {
            std::fs::remove_dir_all(child.path()).unwrap();
        } else {
            std::fs::remove_file(child.path()).unwrap();
        }
    }

    let (code, stdout, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("ignored  proof.generated"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(worktree.join("implemented.txt")).unwrap(),
        "derived\n"
    );
    let index = Command::new("git")
        .current_dir(&worktree)
        .args(["ls-files", "-z"])
        .output()
        .unwrap();
    assert!(index.status.success());
    assert!(!index.stdout.is_empty(), "re-delivery left the index empty");
}

#[test]
fn crash_during_materialization_becomes_terminal_and_can_redeliver() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let worktree = directory.path().join("partial-materialization");
    let delivery_args = [
        "task",
        "deliver",
        task_id,
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "af/partial-materialization",
        "--worktree",
        worktree.to_str().unwrap(),
        "--confirm",
        task_id,
        "--state",
        state.to_str().unwrap(),
    ];
    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    forget_terminal_delivery(&state, task_id);
    std::fs::remove_file(worktree.join("proof.generated")).unwrap();
    std::fs::write(worktree.join(".materialize-interrupted"), "partial\n").unwrap();

    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("recovery stopped and preserved"),
        "{stderr}"
    );
    assert!(worktree.join("implemented.txt").is_file());
    let terminal = terminal_delivery(&state, task_id);
    assert_eq!(terminal, "TaskDeliveryFailed@1");

    let replacement = directory.path().join("replacement-delivery");
    let (code, _, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/replacement-delivery",
            "--worktree",
            replacement.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(worktree.join(".materialize-interrupted").is_file());
    assert_eq!(
        std::fs::read_to_string(replacement.join("implemented.txt")).unwrap(),
        "derived\n"
    );
}

#[test]
fn crash_recovery_preserves_operator_modified_delivery() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let worktree = directory.path().join("operator-work");
    let delivery_args = [
        "task",
        "deliver",
        task_id,
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "af/operator-work",
        "--worktree",
        worktree.to_str().unwrap(),
        "--confirm",
        task_id,
        "--state",
        state.to_str().unwrap(),
        "--json",
    ];
    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");

    // Simulate a crash after materialization but before the terminal receipt, followed by a human
    // editing the delivered worktree. Recovery must preserve those bytes and end explicitly.
    forget_terminal_delivery(&state, task_id);
    std::fs::write(worktree.join("implemented.txt"), "operator work\n").unwrap();

    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("recovery stopped and preserved"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("implemented.txt")).unwrap(),
        "operator work\n"
    );

    // A deletion is operator work too. The failed terminal leaves this original target outside
    // future automatic recovery; reusing it remains refused even if its bytes become a subset.
    std::fs::write(worktree.join("implemented.txt"), "derived\n").unwrap();
    std::fs::remove_file(worktree.join("proof.generated")).unwrap();
    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("worktree path already exists"), "{stderr}");
    assert!(!worktree.join("proof.generated").exists());
    let branch = Command::new("git")
        .current_dir(&repo)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/af/operator-work",
        ])
        .output()
        .unwrap();
    assert!(branch.status.success(), "delivery branch was removed");
    let terminal = terminal_delivery(&state, task_id);
    assert_eq!(terminal, "TaskDeliveryFailed@1");
}

#[test]
fn crash_recovery_preserves_operator_staging() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let worktree = directory.path().join("operator-index");
    let delivery_args = [
        "task",
        "deliver",
        task_id,
        "--repo",
        repo.to_str().unwrap(),
        "--branch",
        "af/operator-index",
        "--worktree",
        worktree.to_str().unwrap(),
        "--confirm",
        task_id,
        "--state",
        state.to_str().unwrap(),
    ];
    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 0, "{stderr}");
    forget_terminal_delivery(&state, task_id);
    git(&worktree, &home, &["add", "implemented.txt"]);

    let (code, _, stderr) = run_af(&repo, &home, &delivery_args);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("index changed; refusing rollback"),
        "{stderr}"
    );
    assert!(worktree.join("implemented.txt").is_file());
    let staged = Command::new("git")
        .current_dir(&worktree)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .unwrap();
    assert!(staged.status.success());
    assert_eq!(
        String::from_utf8(staged.stdout).unwrap().trim(),
        "implemented.txt"
    );
}

#[test]
fn delivery_refuses_unverified_and_dirty_sources_without_creating_a_target() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), false);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 5, "{stderr}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let refused = directory.path().join("refused");
    let (code, _, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/refused",
            "--worktree",
            refused.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("only a verified Task"), "{stderr}");
    assert!(!refused.exists());

    let clean = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(clean.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let lock = rusqlite::Connection::open(state.join("task-delivery-lock.sqlite")).unwrap();
    lock.busy_timeout(std::time::Duration::from_millis(10))
        .unwrap();
    lock.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS delivery_lock (singleton INTEGER PRIMARY KEY);
         BEGIN IMMEDIATE;",
    )
    .unwrap();
    let busy = clean.path().join("busy-refused");
    let (code, _, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/busy-refused",
            "--worktree",
            busy.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(
        stderr.contains("another Task delivery is active"),
        "{stderr}"
    );
    assert!(!busy.exists());
    drop(lock);

    std::fs::write(repo.join("local.txt"), "operator work\n").unwrap();
    let refused = clean.path().join("dirty-refused");
    let (code, _, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/dirty-refused",
            "--worktree",
            refused.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    assert!(stderr.contains("not clean"), "{stderr}");
    assert!(!refused.exists());
    let (code, stdout, _) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/dirty-refused",
            "--worktree",
            refused.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 1);
    let document: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(document["cause"], "dirty_source", "{document}");
    crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &document);
}

#[test]
fn failed_local_creation_rolls_back_only_its_owned_refs() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = outcome["task_id"].as_str().unwrap();
    let locked = directory.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    let worktree = locked.join("delivery");
    let (code, _, stderr) = run_af(
        &repo,
        &home,
        &[
            "task",
            "deliver",
            task_id,
            "--repo",
            repo.to_str().unwrap(),
            "--branch",
            "af/rollback",
            "--worktree",
            worktree.to_str().unwrap(),
            "--confirm",
            task_id,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(code, 1);
    assert!(stderr.contains("was rolled back"), "{stderr}");
    assert!(!worktree.exists());
    let branch = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/af/rollback"])
        .output()
        .unwrap();
    assert!(
        !branch.status.success(),
        "delivery branch survived rollback"
    );
    let terminal = terminal_delivery(&state, task_id);
    assert_eq!(terminal, "TaskDeliveryFailed@1");
}

/// ADR-0207: without the staging rule, the generated files the Worker's run left — which the
/// repository's `.gitignore` excludes — are left out of the sealed candidate and listed in the
/// `af.seal-ignored/1` record its envelope references; what the Worker meant to write stays.
#[test]
fn generated_files_the_ignore_rules_exclude_are_left_out_of_the_candidate_unless_staged() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, home, state) = fixture(directory.path(), true);
    std::fs::remove_file(repo.join(".af/seal-ignore")).unwrap();
    git(&repo, &home, &["add", "-A"]);
    git(&repo, &home, &["commit", "-q", "-m", "no staging rule"]);
    let (code, stdout, stderr) = run_task(&repo, &home, &state);
    assert_eq!(code, 0, "{stderr}\n{stdout}");
    assert!(
        stderr.contains("seal: left out 2 generated paths the ignore rules exclude"),
        "{stderr}"
    );
    let outcome: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let candidates: Vec<serde_json::Value> = outcome["execution_records"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["record"]["result"]["output_id"].as_str())
        .filter_map(|id| {
            let output = cas.get_json(id).unwrap()["payload"].clone();
            output["outputs"]["candidate"]["artifact_ids"][0]
                .as_str()
                .map(|id| cas.get_json(id).unwrap())
        })
        .collect();
    assert_eq!(candidates.len(), 1, "one implementer candidate");
    let envelope = &candidates[0];
    let manifest = cas
        .get_json(envelope["payload"]["manifest_id"].as_str().unwrap())
        .unwrap();
    let paths: Vec<&str> = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"implemented.txt"), "{paths:?}");
    assert!(
        !paths.iter().any(|path| path.ends_with(".generated")),
        "{paths:?}"
    );
    let record = envelope["input_artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|id| cas.get_json(id.as_str().unwrap()).ok())
        .find(|value| value["schema"] == "af.seal-ignored/1")
        .expect("the candidate references what sealing left out");
    assert_eq!(
        record["ignored"],
        serde_json::json!(["50%25-off.generated", "proof.generated"])
    );
    assert_eq!(record["ignored_count"], 2);
    assert_eq!(record["manifest_id"], envelope["payload"]["manifest_id"]);
}

mod workspace;
