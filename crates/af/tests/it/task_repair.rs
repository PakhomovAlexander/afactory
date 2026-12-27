//! Real S1 finding -> one bounded repair -> independent current-S2 verification.
use crate::review_memo;
use crate::task_cli;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn run(repo: &Path, state: &Path, args: &[&str]) -> (i32, Value) {
    let output = crate::common::af()
        .current_dir(repo)
        .args(args)
        .args(["--json", "--state"])
        .arg(state)
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| serde_json::json!({"stdout":String::from_utf8_lossy(&output.stdout),"stderr":String::from_utf8_lossy(&output.stderr)}));
    (output.status.code().unwrap(), value)
}

fn pr_body(repo: &Path, state: &Path) -> String {
    let output = crate::common::af()
        .current_dir(repo)
        .args(["task", "report", "repair-cli", "--pr-body", "--state"])
        .arg(state)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn bounded_repair_preserves_one_round_and_delivers_verified_s2() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "bounded-repair");
    let (code, plan) = run(&repo, &state, &["task", "plan", "--file", "ticket.json"]);
    assert_eq!(code, 0, "{plan:#}");
    assert_eq!(plan["attempts"], 0);
    let (code, result) = run(&repo, &state, &["task", "run", "--execute", "repair-cli"]);
    assert_eq!(code, 0, "{result:#}");
    assert_eq!(result["result"]["acceptance"], "satisfied");
    assert_eq!(result["attempts"], 8);
    assert_eq!(result["review_rounds"].as_array().unwrap().len(), 1);
    assert_eq!(result["review_rounds"][0]["round"], 1);
    assert_eq!(
        result["review_rounds"][0]["conclusion"],
        "changes_requested"
    );
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let verification = result["result"]["outputs"]["verification"]["artifact_ids"][0]
        .as_str()
        .unwrap();
    let accepted = cas.get_json(verification).unwrap();
    assert_eq!(accepted["type"], "af/RepairAllowedImplementation@1");
    assert_eq!(accepted["payload"]["scope"], "targeted_fixes");
    assert_ne!(
        accepted["payload"]["snapshot_id"],
        result["review_rounds"][0]["snapshot_id"]
    );
    let repair_id = accepted["payload"]["invocation"]["inputs"]["repair"]["artifact_ids"][0]
        .as_str()
        .unwrap();
    let context = cas.get_json(repair_id).unwrap();
    assert_eq!(
        context["payload"]["continuation"]["previous_subject_id"],
        result["review_rounds"][0]["subject_id"]
    );
    assert_eq!(
        context["payload"]["previous_snapshot_id"],
        result["review_rounds"][0]["snapshot_id"]
    );
    let history_id = context["payload"]["continuation"]["prior_history_id"]
        .as_str()
        .unwrap();
    let history = cas.get_json(history_id).unwrap();
    let original_round = cas
        .get_json(history["payload"]["round_report_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(original_round["payload"], result["review_rounds"][0]);
    let report = pr_body(&repo, &state);
    assert!(
        report.contains("Unresolved findings: 0 blocker, 0 major, 0 minor"),
        "{report}"
    );
    assert!(report.contains("| 1 major |"), "{report}");
    let (code, resumed) = run(&repo, &state, &["task", "run", "--execute", "repair-cli"]);
    assert_eq!(code, 0, "{resumed:#}");
    assert_eq!(resumed, result);
    review_memo::refuses_changed_history(
        &state,
        &context["payload"]["invocation"],
        &result["review_rounds"][0],
    );
    let worktree = directory.path().join("delivered");
    let output = crate::common::af()
        .current_dir(&repo)
        .args([
            "task",
            "deliver",
            "repair-cli",
            "--branch",
            "repair-output",
            "--worktree",
        ])
        .arg(&worktree)
        .args(["--confirm", "repair-cli", "--state"])
        .arg(&state)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        std::fs::read_to_string(worktree.join("pagination.py"))
            .unwrap()
            .contains("raise ValueError")
    );
}

fn commit_fixture(repo: &Path) {
    let path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for (name, pin) in catalog["packages"].as_table_mut().unwrap() {
        pin["digest"] = toml::Value::String(
            af_pipeline_config::lock::package_digest(
                name,
                &repo.join(pin["path"].as_str().unwrap()),
            )
            .unwrap(),
        );
    }
    std::fs::write(path, toml::to_string(&catalog).unwrap()).unwrap();
    for args in [
        vec!["add", "-A"],
        vec!["commit", "-qm", "repair fixture variation"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(repo)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
}

fn repair_is_rejected(case: &str) {
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "bounded-repair");
    let path = repo.join(".af/task-packages/fixture/fix-verifier/worker.py");
    let original = std::fs::read_to_string(&path).unwrap();
    let replacement = match case {
        "negative" => original.replace("'positive' if fixed else 'negative'", "'negative'"),
        "missing" => "raise Exception('fix verifier unavailable')\n".into(),
        "stale_subject" => original.replace(
            "c['continuation']['current_subject_id']",
            "c['continuation']['previous_subject_id']",
        ),
        // Rejected by the package output schema (`claims.minProperties`) before
        // `validate_context`, so this real-process case is not a contract-case duplicate.
        "missing_claim" => original.replace("print(json.dumps", "claims={}\nprint(json.dumps"),
        "failed_checks" => {
            let repair = repo.join(".af/task-packages/fixture/repairer/worker.py");
            std::fs::write(
                &repair,
                std::fs::read_to_string(&repair)
                    .unwrap()
                    .replace("items[offset:offset+limit]", "items[:1]"),
            )
            .unwrap();
            original
        }
        _ => unreachable!(),
    };
    std::fs::write(path, replacement).unwrap();
    commit_fixture(&repo);
    let (code, value) = run(
        &repo,
        &state,
        &["task", "start", "--execute", "--file", "ticket.json"],
    );
    // A negative fix verification asked for changes (3), a failed check is a failed gate (5),
    // and a fix-verifier reply the kernel refuses is a failed Worker (6).
    let expected = match case {
        "negative" => 3,
        "failed_checks" => 5,
        _ => 6,
    };
    assert_eq!(code, expected, "{case}: {value:#}");
    assert_ne!(value["result"]["acceptance"], "satisfied", "{case}");
    assert_eq!(
        value["attempts"],
        if case == "failed_checks" { 6 } else { 8 },
        "{case}"
    );
    assert_eq!(
        value["review_rounds"].as_array().unwrap().len(),
        1,
        "{case}"
    );
    let report = pr_body(&repo, &state);
    assert!(
        report.contains("Unresolved findings: 0 blocker, 1 major, 0 minor"),
        "{case}: {report}"
    );
    let (replay_code, replayed) = run(&repo, &state, &["task", "run", "--execute", "repair-cli"]);
    assert_eq!(replay_code, code, "{case}");
    assert_eq!(
        replayed, value,
        "{case}: spent repair allowance cannot be reopened"
    );
}

#[test]
fn repair_rejects_a_negative_receipt() {
    repair_is_rejected("negative");
}

#[test]
fn repair_rejects_a_missing_receipt() {
    repair_is_rejected("missing");
}

#[test]
fn repair_rejects_a_stale_subject_receipt() {
    repair_is_rejected("stale_subject");
}

#[test]
fn repair_rejects_a_receipt_without_claims() {
    repair_is_rejected("missing_claim");
}

#[test]
fn repair_rejects_current_check_failures() {
    repair_is_rejected("failed_checks");
}

#[test]
fn repair_cannot_claim_full_review_omit_verifiers_or_bypass_reserved_budget() {
    for case in [
        "full_review",
        "policy_refuses",
        "omitted_verifier",
        "reserve",
        "repair_bound",
        "self_verify",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (repo, state) = task_cli::fixture_named(directory.path(), "bounded-repair");
        match case {
            "full_review" | "reserve" => {
                let path = repo.join("ticket.json");
                let mut value: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                if case == "full_review" {
                    value["verification"] = "review".into();
                } else {
                    value["limits"]["verification"]["attempts"] = 4.into();
                }
                std::fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
            }
            "policy_refuses" => {
                let path = repo.join(".af/task-catalog.toml");
                let mut value: toml::Value =
                    toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                value["review"]["allow_targeted_repairs"] = false.into();
                std::fs::write(path, toml::to_string(&value).unwrap()).unwrap();
            }
            "omitted_verifier" | "repair_bound" => {
                let path = repo.join(".af/task-packages/fixture/repair/pipeline.toml");
                let mut value: af_contracts::task::pipeline::PipelineDefinition =
                    af_pipeline_config::task::parse_task_pipeline(
                        &std::fs::read_to_string(&path).unwrap(),
                    )
                    .unwrap();
                if case == "repair_bound" {
                    value.max_attempts = 2;
                } else {
                    value
                        .nodes
                        .iter_mut()
                        .find(|n| n.id == "accept_repair")
                        .unwrap()
                        .inputs
                        .remove("verification");
                }
                std::fs::write(path, toml::to_string(&value).unwrap()).unwrap();
            }
            "self_verify" => {
                let path = repo.join(".af/task-packages/fixture/fix-verifier/worker.toml");
                let mut value: af_pipeline_config::task::catalog::TaskWorkerManifest =
                    toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                value.signature.effects.insert("write-source".into());
                std::fs::write(path, toml::to_string(&value).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        commit_fixture(&repo);
        let (code, value) = run(&repo, &state, &["task", "plan", "--file", "ticket.json"]);
        assert_eq!(code, 1, "{case}: {value:#}");
    }
}

#[test]
fn clean_review_selects_s1_without_spending_the_repair_allowance() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "bounded-repair");
    let package = repo.join(".af/task-packages/fixture");
    std::fs::copy(
        package.join("correctness/worker.py"),
        package.join("bugs/worker.py"),
    )
    .unwrap();
    commit_fixture(&repo);
    let (code, result) = run(
        &repo,
        &state,
        &["task", "start", "--execute", "--file", "ticket.json"],
    );
    assert_eq!(code, 0, "{result:#}");
    assert_eq!(result["attempts"], 5);
    assert_eq!(result["result"]["acceptance"], "satisfied");
    assert_eq!(result["review_rounds"][0]["conclusion"], "pass");
    assert!(result.get("repair_assessments").is_none());
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let id = result["result"]["outputs"]["verification"]["artifact_ids"][0]
        .as_str()
        .unwrap();
    assert_eq!(
        cas.get_json(id).unwrap()["payload"]["scope"],
        "complete_review"
    );
}

#[test]
fn interrupted_fix_verification_resumes_same_continuation_and_charges_the_lost_attempt() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "bounded-repair");
    let package = repo.join(".af/task-packages/fixture");
    let worker = package.join("fix-verifier/worker.py");
    let source = std::fs::read_to_string(&worker).unwrap();
    std::fs::write(&worker, format!("import time\ntime.sleep(2)\n{source}")).unwrap();
    for name in ["implementation", "repair"] {
        let path = package.join(name).join("pipeline.toml");
        let mut value: af_contracts::task::pipeline::PipelineDefinition =
            af_pipeline_config::task::parse_task_pipeline(&std::fs::read_to_string(&path).unwrap())
                .unwrap();
        value.max_attempts += 1;
        value.slots.get_mut("fix-verifier").unwrap().max_attempts = 2;
        std::fs::write(path, toml::to_string(&value).unwrap()).unwrap();
    }
    let ticket = repo.join("ticket.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&ticket).unwrap()).unwrap();
    value["limits"]["max_attempts"] = 9.into();
    // The interrupted verifier, not any wall, is the subject (ADR-0114); the Task's deadline
    // bounds the observation below, so a loaded host gets the whole load-safe wall.
    task_cli::load_safe_walls(&repo);
    task_cli::load_safe_limits(&mut value["limits"]);
    std::fs::write(ticket, serde_json::to_vec(&value).unwrap()).unwrap();
    commit_fixture(&repo);
    let (code, plan) = run(&repo, &state, &["task", "plan", "--file", "ticket.json"]);
    assert_eq!(code, 0, "{plan:#}");
    // The interrupted run's own words, for a run that ends before the observation does: on a
    // loaded host that is the host's refusal (a full disk, say), never a silent early exit.
    let said = directory.path().join("interrupted-run.stderr");
    let mut child = crate::common::af()
        .current_dir(&repo)
        .env("AF_TEST_TASK_LEASE_MS", "6000")
        .args([
            "task",
            "run",
            "--execute",
            "repair-cli",
            "--json",
            "--state",
        ])
        .arg(&state)
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&said).unwrap())
        .spawn()
        .unwrap();
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let store = af_store::EventStore::open(state.join("events.sqlite")).unwrap();
    let revision = cas.get_json(plan["revision_id"].as_str().unwrap()).unwrap();
    let deadline = revision["payload"]["limits"]["deadline_unix_ms"]
        .as_u64()
        .unwrap();
    let run_id = af_store::store::task::task_run_id("repair-cli").unwrap();
    let mut next_sequence = 0;
    let mut target_attempts = std::collections::BTreeSet::new();
    // Observe only newly appended records. Full projection replay validates the entire
    // artifact closure and can itself delay the Worker enough to miss a short crash window.
    let interrupted_attempt = 'observe: loop {
        for event in store.replay_from(&run_id, next_sequence).unwrap() {
            next_sequence = event.sequence + 1;
            if af_store::store::task::is_execution_started(&event) {
                continue;
            }
            let transition: af_contracts::task::event::TaskTransitionV1 =
                serde_json::from_value(event.payload).unwrap();
            if let af_contracts::task::event::TaskChangeV1::ExecutionRecorded { record_id } =
                transition.change
            {
                let record = cas.get_json(&record_id).unwrap();
                if record["payload"]["kind"] == "reserved" {
                    let invocation = cas
                        .get_json(record["payload"]["invocation_id"].as_str().unwrap())
                        .unwrap();
                    if invocation["payload"]["node"] == "root.nodes.repair.nodes.verify_fixes" {
                        target_attempts
                            .insert(record["payload"]["attempt_id"].as_str().unwrap().to_owned());
                    }
                } else if record["payload"]["kind"] == "started"
                    && let Some(attempt) = record["payload"]["attempt_id"].as_str()
                    && target_attempts.contains(attempt)
                {
                    // Fence the process before doing expensive projection validation.
                    child.kill().unwrap();
                    child.wait().unwrap();
                    break 'observe attempt.to_owned();
                }
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if now >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            let projection = store.task_projection(&cas, "repair-cli").unwrap().unwrap();
            panic!(
                "No started fix-verifier Attempt before the admitted Task deadline: phase={:?}, attempts={}; the run said: {}",
                projection.phase,
                projection
                    .execution
                    .as_ref()
                    .map_or(0, |e| e.budget.begun_attempts()),
                std::fs::read_to_string(&said).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let frozen = store.task_projection(&cas, "repair-cli").unwrap().unwrap();
    let interrupted = frozen.execution.as_ref().unwrap();
    assert_eq!(interrupted.budget.begun_attempts(), 7);
    assert!(
        interrupted
            .outputs
            .contains_key("root.nodes.repair.nodes.attest")
    );
    assert!(
        interrupted
            .pending_attempts()
            .contains(&interrupted_attempt)
    );
    let final_lease = store
        .task_projection(&cas, "repair-cli")
        .unwrap()
        .unwrap()
        .lease_until_unix_ms();
    let execution = frozen.execution.as_ref().unwrap();
    let context = execution.outputs["root.nodes.repair.nodes.attest"].clone();
    let original = execution.outputs["root.nodes.review.nodes.reduce"].clone();
    // Recovery uses the real fenced lease boundary. The already-running command has only
    // read authority and exits after its bounded two-second fixture delay.
    loop {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if now > final_lease {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (code, result) = run(&repo, &state, &["task", "run", "--execute", "repair-cli"]);
    assert_eq!(code, 0, "{result:#}");
    // The interrupted verifier's usage is unknown by design (it never reported); any other
    // unknown usage would be an Attempt lost to the host, a failure of its own.
    assert_eq!(
        result["unknown_usage_attempts"].as_u64().unwrap_or(0),
        1,
        "only the interrupted verifier's usage is unknown: {result:#}"
    );
    assert_eq!(
        result["attempts"], 9,
        "The abandoned verifier still consumes its parent and child allowance"
    );
    let resumed = store.task_projection(&cas, "repair-cli").unwrap().unwrap();
    let outputs = &resumed.execution.as_ref().unwrap().outputs;
    assert_eq!(outputs["root.nodes.repair.nodes.attest"], context);
    assert_eq!(outputs["root.nodes.review.nodes.reduce"], original);
    assert_eq!(result["review_rounds"].as_array().unwrap().len(), 1);
    assert_eq!(result["repair_assessments"].as_array().unwrap().len(), 1);
    let (code, again) = run(&repo, &state, &["task", "run", "--execute", "repair-cli"]);
    assert_eq!(code, 0);
    assert_eq!(again, result);
}
