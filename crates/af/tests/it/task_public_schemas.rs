//! Public Task schemas checked against CLI admission and the actual serialized graph/history.
use af_contracts::schema_versions::{
    COMPILED_TASK_FILE, TASK_INSPECTION_FILE, TASK_PLAN_INSPECTION_FILE,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use af_contracts::task::delivery::{
    TASK_DELIVERY_RECORD_V1, TaskDeliveryRecordV1, TaskDeliveryStatusV1,
};
use af_contracts::task::execution::{TaskAttemptResultV1, TaskExecutionRecordV1};
use af_graph::task::CompiledTask;
use serde_json::{Value, json};

use crate::task_cli;

use crate::schemas::{valid, validator};

fn workspace() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn cli(repo: &Path, state: &Path, args: &[&str]) -> Output {
    crate::common::af()
        .current_dir(repo)
        .args(args)
        .args(["--json", "--state"])
        .arg(state)
        .output()
        .unwrap()
}

fn json_output(output: Output, status: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(status),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn refused(output: Output, label: &str) {
    let error = json_output(output, 1);
    assert_eq!(error["schema"], "af/error@2", "{label}");
    assert!(!error["error"].as_str().unwrap().is_empty(), "{label}");
}

fn file(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn catalog(path: &Path) -> Value {
    let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::to_value(parsed).unwrap()
}

fn append_delivery(
    cas: &af_store::Cas,
    store: &mut af_store::EventStore,
    lease: &af_store::store::task::TaskLease,
    template: &TaskDeliveryRecordV1,
    receipt: &Value,
) -> Result<(), af_store::StoreError> {
    let mut record = template.clone();
    record.receipt_id = cas.put_json(receipt).unwrap();
    record.target_id = cas.put_json(&receipt["target"]).unwrap();
    let id = cas
        .put_artifact(
            TASK_DELIVERY_RECORD_V1,
            af_contracts::Producer::KernelOperation {
                run_id: af_store::store::task::task_run_id(&record.task_id).unwrap(),
                node_id: None,
                operation_id: "local-delivery@1".into(),
            },
            record.references().into_iter().map(str::to_owned).collect(),
            None,
            serde_json::to_value(record).unwrap(),
        )
        .unwrap()
        .0;
    store.record_task_delivery(cas, lease, &id).map(drop)
}

#[test]
fn task_file_and_catalog_schemas_match_real_fixtures_and_cli_refusals() {
    let file_schema = validator("task-file-v1.json");
    let catalog_schema = validator("task-catalog-v2.json");
    for name in ["pagination", "review", "embedded-review", "bounded-repair"] {
        let fixture = workspace().join("fixtures/task-runtime").join(name);
        valid(
            &catalog_schema,
            &catalog(&fixture.join(".af/task-catalog.toml")),
        );
        for filename in ["ticket.json", "review.json"] {
            let path = fixture.join(filename);
            if path.is_file() {
                valid(&file_schema, &file(&path));
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let (repo, _) = task_cli::fixture_named(directory.path(), "pagination");
    let original = file(&repo.join("ticket.json"));
    let mut selected = original.clone();
    selected.as_object_mut().unwrap().remove("pipeline");
    selected.as_object_mut().unwrap().remove("facts");
    valid(&file_schema, &selected);
    std::fs::write(
        repo.join("selected.json"),
        serde_json::to_vec(&selected).unwrap(),
    )
    .unwrap();
    let planned = json_output(
        cli(
            &repo,
            &directory.path().join("selected"),
            &["task", "plan", "--file", "selected.json"],
        ),
        0,
    );
    assert_eq!(
        planned["selection"]["assessment"]["decision"]["kind"],
        "selected"
    );
    valid(&validator(TASK_INSPECTION_FILE), &planned);
    let cases = [
        ("/schema", json!("af.task-file/2")),
        ("/task_id", json!("bad/task")),
        ("/goal", json!(" \n")),
        ("/pipeline", Value::Null),
        ("/placement", Value::Null),
        (
            "/placement",
            json!({"context":"lab", "host":"macbook", "os":"linux"}),
        ),
        ("/facts", Value::Null),
        ("/requirements", json!({})),
        ("/limits/max_attempts", json!(4294967296_u64)),
        ("/limits/tokens", json!(9007199254740992_u64)),
    ];
    for (index, (pointer, value)) in cases.into_iter().enumerate() {
        let mut bad = original.clone();
        if matches!(pointer, "/requirements" | "/placement") {
            bad[pointer.trim_start_matches('/')] = value;
        } else {
            *bad.pointer_mut(pointer).unwrap() = value;
        }
        assert!(!file_schema.is_valid(&bad), "schema accepted {pointer}");
        std::fs::write(repo.join("invalid.json"), serde_json::to_vec(&bad).unwrap()).unwrap();
        let output = cli(
            &repo,
            &directory.path().join(format!("file-{index}")),
            &["task", "plan", "--file", "invalid.json"],
        );
        refused(output, pointer);
    }
    let mut unknown = original.clone();
    unknown["authority"] = json!({});
    assert!(!file_schema.is_valid(&unknown));
    std::fs::write(
        repo.join("invalid.json"),
        serde_json::to_vec(&unknown).unwrap(),
    )
    .unwrap();
    refused(
        cli(
            &repo,
            &directory.path().join("unknown"),
            &["task", "plan", "--file", "invalid.json"],
        ),
        "unknown Task-file property",
    );

    let path = repo.join(".af/task-catalog.toml");
    let original = catalog(&path);
    let cases = [
        ("/schema", json!("af.shared-task-catalog/1")),
        ("/code_policy", json!("../outside.toml")),
        ("/packages/fixture~1evaluator/version", json!("1.0")),
        ("/packages/fixture~1evaluator/digest", json!("sha256:no")),
        ("/packages/fixture~1evaluator/path", json!("../worker")),
        ("/independence/distinct_models", json!("true")),
    ];
    for (index, (pointer, value)) in cases.into_iter().enumerate() {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        assert!(!catalog_schema.is_valid(&bad), "schema accepted {pointer}");
        std::fs::write(&path, toml::to_string(&bad).unwrap()).unwrap();
        // Only this disposable fixture's authority commit changes; production worktrees are
        // never consulted or mutated by this admission test.
        for args in [
            vec!["add", ".af/task-catalog.toml"],
            vec!["commit", "-qm", "invalid catalog"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let output = cli(
            &repo,
            &directory.path().join(format!("catalog-{index}")),
            &["task", "plan", "--file", "ticket.json"],
        );
        refused(output, pointer);
    }
    for name in ["code_policy", "developers", "planner", "review"] {
        let mut bad = original.clone();
        bad[name] = Value::Null;
        assert!(!catalog_schema.is_valid(&bad), "null option {name}");
    }
    let mut imported = original.clone();
    imported["packages"] = json!({});
    imported["imports"] = json!([".af/imports/shared/lock.json"]);
    valid(&catalog_schema, &imported);
    imported["imports"] = json!([
        ".af/imports/shared/lock.json",
        ".af/imports/shared/lock.json"
    ]);
    valid(&catalog_schema, &imported);
    imported["imports"] = json!([]);
    assert!(!catalog_schema.is_valid(&imported));
}

#[test]
fn compiled_task_schema_matches_real_graph_and_closed_rust_variants() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "pagination");
    let inspection = json_output(
        cli(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    valid(&validator(TASK_INSPECTION_FILE), &inspection);
    let schema = validator(COMPILED_TASK_FILE);
    let graph = &inspection["graph"];
    valid(&schema, graph);
    let compiled: CompiledTask = serde_json::from_value(graph.clone()).unwrap();
    assert_eq!(serde_json::to_value(&compiled).unwrap(), *graph);
    compiled.scheduler_plan().unwrap();
    compiled
        .budget(serde_json::from_value(inspection["plan"]["limits"].clone()).unwrap())
        .unwrap();
    let node = compiled.nodes.keys().next().unwrap();
    for operator in [
        json!({"kind":"root_inputs"}),
        json!({"kind":"select"}),
        json!({"kind":"primitive","operator":{"op":"select"},"signature":"select"}),
    ] {
        let mut value = graph.clone();
        value["nodes"][node]["operator"] = operator;
        valid(&schema, &value);
        serde_json::from_value::<CompiledTask>(value).unwrap();
    }
    for operator in [
        json!({"kind":"unknown"}),
        json!({"kind":"select","extra":true}),
        json!({"kind":"provider_admission","bindings":["slot"]}),
        json!({"kind":"provider_admission","bindings":["slot","slot"]}),
        json!({"kind":"review_domain","review_node":"gate","operation":{"kind":"reviewer"}}),
        json!({"kind":"review_domain","review_node":"gate","operation":{"kind":"gate"}}),
        json!({"kind":"review_integration_checks","phase_id":"sha256:".to_owned()+&"a".repeat(64)}),
    ] {
        let mut value = graph.clone();
        value["nodes"][node]["operator"] = operator;
        assert!(!schema.is_valid(&value));
        if let Ok(parsed) = serde_json::from_value::<CompiledTask>(value.clone()) {
            // Admission compares recorded.payload with the complete compiler serialization
            // (catalog.rs compile_inner), so ignored unit-variant extras or normalized sets
            // cannot survive admission even where serde itself accepts them.
            assert!(
                parsed.validate_schema().is_err() || serde_json::to_value(parsed).unwrap() != value
            );
        }
    }
    for (key, bad_value) in [
        ("order", Value::Null),
        ("max_parallel", json!(4294967296_u64)),
        ("allowances", json!([])),
        ("unexpected", json!(true)),
    ] {
        let mut value = graph.clone();
        value[key] = bad_value;
        assert!(!schema.is_valid(&value), "{key}");
        assert!(
            serde_json::from_value::<CompiledTask>(value).is_err(),
            "{key}"
        );
    }
}

#[test]
fn prepared_task_opening_uses_current_output_contracts() {
    use af_contracts::RunEvent;
    use af_contracts::task::agent_loop::TaskEventV1;
    use af_contracts::task::event::PreparedPlan;
    use af_store::store::task::{now, task_run_id};

    let directory = tempfile::tempdir().unwrap();
    let (repo, planned_state) = task_cli::fixture_named(directory.path(), "pagination");
    let planned = json_output(
        cli(
            &repo,
            &planned_state,
            &["task", "plan", "--file", "ticket.json"],
        ),
        0,
    );
    let id = planned["task_id"].as_str().unwrap();
    let revision_id = planned["revision_id"].as_str().unwrap();
    let plan_id = planned["plan_id"].as_str().unwrap();
    let planned_unix_ms = planned["history"][0]["transition"]["now_unix_ms"]
        .as_u64()
        .unwrap();

    // Reuse the exact captured plan and its CAS in a separate journal whose only
    // transition is the prepared opening that the Scenario lease path records.
    let state = directory.path().join("prepared-state");
    task_cli::copy_tree(&planned_state.join("cas"), &state.join("cas"));
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let path = state.join("events.sqlite");
    let mut writer = af_store::EventStore::open(&path).unwrap();
    writer
        .open_task_with_prepared_plan(
            &cas,
            revision_id,
            Some(PreparedPlan {
                plan_id: plan_id.into(),
                planned_unix_ms,
            }),
            "prepared-opening",
            60_000,
        )
        .unwrap();
    drop(writer);

    let shown = json_output(cli(&repo, &state, &["task", "show", id]), 0);
    let streamed = crate::common::af()
        .current_dir(&repo)
        .args(["task", "events", id, "--timeout", "1", "--state"])
        .arg(&state)
        .output()
        .unwrap();
    assert_eq!(
        streamed.status.code(),
        Some(124),
        "{}",
        String::from_utf8_lossy(&streamed.stderr)
    );
    let line: Value = serde_json::from_slice(&streamed.stdout).unwrap();

    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let layout: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let run = task_run_id(id).unwrap();
    let row_schema: String = conn
        .query_row(
            "SELECT envelope FROM events WHERE run_id = ?1 AND sequence = 0",
            [&run],
            |row| row.get(0),
        )
        .unwrap();
    let store = af_store::EventStore::open_read_only(&path).unwrap();
    let events = store.replay(&run).unwrap();
    let [opening] = events.as_slice() else {
        panic!("expected only the prepared opening, got {events:?}");
    };
    let envelope = serde_json::to_value(opening).unwrap();
    assert_eq!(
        (
            shown["schema"].as_str(),
            line["schema"].as_str(),
            envelope["schema"].as_str(),
            row_schema.as_str(),
            layout,
        ),
        (
            Some(af_contracts::schema_versions::TASK_INSPECTION),
            Some("af/task-event@5"),
            Some("review.kernel/RunEvent@6"),
            "review.kernel/RunEvent@6",
            6,
        )
    );
    assert_eq!(shown["task_id"], id);
    assert_eq!(shown["plan_id"], Value::Null);
    assert_eq!(
        shown["history"],
        json!([{"sequence": 0, "transition": opening.payload}])
    );
    assert_eq!(line["task_id"], id);
    assert_eq!(line["record"], "event");
    assert_eq!(line["sequence"], opening.sequence);
    assert_eq!(line["event_id"], opening.event_id);
    assert_eq!(envelope["type"], "TaskTransition@7");
    assert_eq!(line["event_type"], envelope["type"]);
    assert_eq!(line["change"], "opened");
    assert_eq!(line["at_unix_ms"], opening.payload["now_unix_ms"]);

    let projected = store.task_projection(&cas, id).unwrap().unwrap();
    assert!(projected.lease_held_at(now().unwrap()));
    assert_eq!(projected.prepared_plan_id.as_deref(), Some(plan_id));
    assert_eq!(
        opening.payload["change"]["prepared_plan"],
        json!({"plan_id": plan_id, "planned_unix_ms": planned_unix_ms})
    );
    assert!(opening.artifact_refs.iter().any(|id| id == plan_id));
    assert_eq!(
        af_store::EventStore::open_read_only(&path)
            .unwrap()
            .replay(&run)
            .unwrap(),
        events
    );

    for (file, mut document, old) in [
        (TASK_INSPECTION_FILE, shown, "af/task-inspection@21"),
        ("task-event-v5.json", line, "af/task-event@4"),
        ("run-event-v6.json", envelope, "review.kernel/RunEvent@5"),
    ] {
        let schema = crate::schemas::validator(file);
        crate::schemas::valid(&schema, &document);
        document["schema"] = json!(old);
        assert!(!schema.is_valid(&document), "{old}");
        match file {
            "task-event-v5.json" => assert!(
                serde_json::from_value::<TaskEventV1>(document)
                    .unwrap()
                    .validate()
                    .is_err()
            ),
            "run-event-v6.json" => assert!(serde_json::from_value::<RunEvent>(document).is_err()),
            _ => {
                let result = crate::common::af()
                    .args(["schema", "show", old])
                    .output()
                    .unwrap();
                assert_eq!(result.status.code(), Some(1));
                assert!(String::from_utf8_lossy(&result.stderr).contains(&format!(
                    "only {}",
                    af_contracts::schema_versions::TASK_INSPECTION
                )));
            }
        }
    }
}

#[test]
fn inspection_and_list_schemas_preserve_actual_output_and_exact_record_types() {
    let directory = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(directory.path(), "pagination");
    let inspection_schema = validator(TASK_INSPECTION_FILE);
    let list_schema = validator("task-list-entry-v5.json");
    let planned = json_output(
        cli(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    valid(&inspection_schema, &planned);
    assert_eq!(
        planned["schema"],
        af_contracts::schema_versions::TASK_INSPECTION
    );
    for old in ["af/task-inspection@17", "af/task-inspection@18"] {
        let mut retired = planned.clone();
        retired["schema"] = json!(old);
        assert!(!inspection_schema.is_valid(&retired));
    }
    let exact = json_output(
        cli(
            &repo,
            &state,
            &[
                "task",
                "explain",
                "pagination-cli",
                "--plan",
                planned["plan_id"].as_str().unwrap(),
            ],
        ),
        0,
    );
    let plan_schema = validator(TASK_PLAN_INSPECTION_FILE);
    valid(&plan_schema, &exact);
    for old in ["af/task-plan-inspection@3", "af/task-plan-inspection@4"] {
        let mut retired = exact.clone();
        retired["schema"] = json!(old);
        assert!(!plan_schema.is_valid(&retired));
    }
    assert_eq!(exact["current_plan"], true);
    assert_eq!(exact["plan"], planned["plan"]);
    assert_eq!(exact["graph"], planned["graph"]);
    assert_eq!(exact["task_revision_id"], planned["revision_id"]);
    let mut invalid = exact.clone();
    invalid["recorded_event_ids"] = json!([]);
    assert!(!plan_schema.is_valid(&invalid));
    let mut invalid = exact;
    invalid["approved"] = json!(true);
    assert!(!plan_schema.is_valid(&invalid));
    let listed = json_output(cli(&repo, &state, &["task", "list"]), 0);
    valid(&list_schema, &listed["tasks"][0]);
    assert!(listed["tasks"][0]["outcome"].is_null());
    let finished = json_output(
        cli(
            &repo,
            &state,
            &["task", "run", "--execute", "pagination-cli"],
        ),
        0,
    );
    valid(&inspection_schema, &finished);
    assert_eq!(
        finished["schema"],
        af_contracts::schema_versions::TASK_INSPECTION
    );
    assert!(
        !finished["runtime_observations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!finished["attempt_walls"].as_array().unwrap().is_empty());
    let listed = json_output(cli(&repo, &state, &["task", "list"]), 0);
    let entry = &listed["tasks"][0];
    valid(&list_schema, entry);
    assert!(finished["execution_records"].as_array().unwrap().len() > 2);
    assert!(!finished["run_reports"].as_array().unwrap().is_empty());
    assert_eq!(
        json_output(cli(&repo, &state, &["task", "show", "pagination-cli"]), 0),
        finished
    );

    let digest = format!("sha256:{}", "a".repeat(64));
    let wide = TaskExecutionRecordV1::Settled {
        attempt_id: "A".repeat(26),
        charged_tokens: u128::MAX,
        result: TaskAttemptResultV1::Failed {
            diagnostic_id: digest.clone(),
            feedback_id: None,
        },
        raw_artifact_ids: vec![],
        usage_id: None,
        unknown_usage: None,
    };
    wide.validate().unwrap();
    let mut value = finished.clone();
    value["execution_records"] = json!([{"artifact_id":digest,"artifact_type":"af/TaskExecutionRecord@5","record":wide,"diagnostic":{"schema":"af.task-diagnostic/1","error":"opaque"}}]);
    value["chargeable_tokens"] = json!(u128::MAX.to_string());
    valid(&inspection_schema, &value);
    let mut opaque = value.clone();
    opaque["execution_records"][0]["diagnostic"] = json!(["opaque"]);
    assert!(
        !inspection_schema.is_valid(&opaque),
        "a Failed settlement's diagnostic is an object"
    );
    value["execution_records"][0]["artifact_type"] = json!("af/TaskExecutionRecord@3");
    assert!(
        !inspection_schema.is_valid(&value),
        "one closed execution record type"
    );
    let mut scoped = finished.clone();
    let other = scoped["execution_records"]
        .as_array()
        .unwrap()
        .iter()
        .position(|entry| {
            !matches!(
                entry["record"]["kind"].as_str(),
                Some("settled" | "usage_observed")
            )
        })
        .expect("a record that is not a settlement");
    scoped["execution_records"][other]["diagnostic"] =
        json!({"schema": "af.task-diagnostic/1", "error": "opaque"});
    assert!(
        !inspection_schema.is_valid(&scoped),
        "only a settlement carries a diagnostic"
    );
    for section in ["attempt_walls", "runtime_observations"] {
        let mut value = finished.clone();
        value.as_object_mut().unwrap().remove(section);
        assert!(
            !inspection_schema.is_valid(&value),
            "measured walls and their runtime sidecars appear together: {section}"
        );
    }
    for charge in [
        json!(7),
        json!("01"),
        json!("-1"),
        json!("340282366920938463463374607431768211456"),
    ] {
        let mut value = finished.clone();
        value["chargeable_tokens"] = charge.clone();
        assert!(!inspection_schema.is_valid(&value));
        let mut value = entry.clone();
        value["chargeable_tokens"] = charge;
        assert!(!list_schema.is_valid(&value));
    }
    for (key, bad) in [
        ("unexpected", json!(true)),
        ("history", Value::Null),
        ("execution_records", json!([{}])),
        ("result", json!({})),
    ] {
        let mut value = finished.clone();
        value[key] = bad;
        assert!(!inspection_schema.is_valid(&value), "{key}");
    }
    let mut value = planned.clone();
    value.as_object_mut().unwrap().remove("plan");
    assert!(!inspection_schema.is_valid(&value));
    let mut value = finished.clone();
    value.as_object_mut().unwrap().remove("result");
    assert!(!inspection_schema.is_valid(&value));
    let mut value = planned.clone();
    value["result"] = finished["result"].clone();
    assert!(!inspection_schema.is_valid(&value));
    let mut value = entry.clone();
    value.as_object_mut().unwrap().remove("delivery");
    assert!(!list_schema.is_valid(&value));
    let mut value = entry.clone();
    value["phase"] = json!({"kind":"submitted"});
    assert!(!list_schema.is_valid(&value));

    let before_delivery = directory.path().join("before-delivery");
    task_cli::copy_tree(&state, &before_delivery);
    let worktree = directory.path().join("delivered");
    let receipt = json_output(
        cli(
            &repo,
            &state,
            &[
                "task",
                "deliver",
                "pagination-cli",
                "--branch",
                "task/schema-delivery",
                "--worktree",
                worktree.to_str().unwrap(),
                "--confirm",
                "pagination-cli",
            ],
        ),
        0,
    );
    let delivered = json_output(cli(&repo, &state, &["task", "show", "pagination-cli"]), 0);
    assert_eq!(delivered["delivery"], receipt);
    valid(&inspection_schema, &delivered);
    let listed = json_output(cli(&repo, &state, &["task", "list"]), 0);
    assert_eq!(listed["tasks"][0]["delivery"], receipt);
    valid(&list_schema, &listed["tasks"][0]);

    // Pending delivery is also public inspection output. Use the actual preparation receipt
    // retained by this same CLI delivery, rather than inventing a second copy of its shape.
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let store = af_store::EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let projection = store
        .task_projection(&cas, "pagination-cli")
        .unwrap()
        .unwrap();
    let prepared = projection
        .deliveries
        .iter()
        .find(|(_, record)| record.status == TaskDeliveryStatusV1::Prepared)
        .unwrap();
    let mut value = delivered.clone();
    value["delivery"] = cas.get_json(&prepared.1.receipt_id).unwrap();
    valid(&inspection_schema, &value);
    value["delivery"]["target"]
        .as_object_mut()
        .unwrap()
        .remove("branch");
    assert!(!inspection_schema.is_valid(&value));
    let mut value = delivered.clone();
    value["delivery"]["unexpected"] = json!(true);
    assert!(!inspection_schema.is_valid(&value));

    let preparation = cas.get_json(&prepared.1.receipt_id).unwrap();
    let terminal = projection
        .deliveries
        .iter()
        .find(|(_, record)| record.status == TaskDeliveryStatusV1::Delivered)
        .unwrap();
    for (index, case) in [
        "missing_revision",
        "extra_target",
        "null_branch",
        "extra_preparation",
        "extra_receipt",
        "extra_outcome",
        "invalid_ignored_paths",
        "missing_ignored_paths",
        "invalid_undeclared_af_paths",
        "empty_undeclared_af_paths",
    ]
    .into_iter()
    .enumerate()
    {
        let is_prepared = index < 4;
        let mut raw = if is_prepared {
            preparation.clone()
        } else {
            receipt.clone()
        };
        match case {
            "missing_revision" => {
                raw.as_object_mut().unwrap().remove("source_revision");
            }
            "extra_target" => raw["target"]["unexpected"] = json!(true),
            "null_branch" => raw["target"]["branch"] = Value::Null,
            "extra_preparation" | "extra_receipt" => raw["unexpected"] = json!(true),
            "extra_outcome" => raw["outcome"]["unexpected"] = json!(true),
            "invalid_ignored_paths" => raw["ignored_paths"] = json!([7]),
            "missing_ignored_paths" => {
                raw.as_object_mut().unwrap().remove("ignored_paths");
            }
            "invalid_undeclared_af_paths" => raw["undeclared_af_paths"] = json!([7]),
            // An empty group is never written: the typed receipt skips it entirely, so a
            // receipt that spells one out did not come from this kernel.
            "empty_undeclared_af_paths" => {
                raw["undeclared_af_paths"] = json!({"paths": [], "bytes": 0});
            }
            _ => unreachable!(),
        }
        let mut view = delivered.clone();
        view["delivery"] = raw.clone();
        assert!(!inspection_schema.is_valid(&view), "{case}");
        let isolated = directory.path().join(format!("delivery-{index}"));
        task_cli::copy_tree(&before_delivery, &isolated);
        let cas = crate::common::open_existing_task_cas(isolated.join("cas")).unwrap();
        let mut store = af_store::EventStore::open(isolated.join("events.sqlite")).unwrap();
        let lease = store
            .take_task_lease(&cas, "pagination-cli", "schema-test", 15000)
            .unwrap();
        if !is_prepared {
            append_delivery(&cas, &mut store, &lease, &prepared.1, &preparation).unwrap();
        }
        append_delivery(
            &cas,
            &mut store,
            &lease,
            if is_prepared {
                &prepared.1
            } else {
                &terminal.1
            },
            &raw,
        )
        .unwrap();
        store.release_task_lease(&cas, &lease).unwrap();
        drop(store);
        for args in [vec!["task", "show", "pagination-cli"], vec!["task", "list"]] {
            refused(cli(&repo, &isolated, &args), case);
        }
    }

    // Every delivery binds the exact Task result: the public schema and the Store both refuse a
    // preparation or receipt without it.
    let isolated = directory.path().join("delivery-missing-result");
    task_cli::copy_tree(&before_delivery, &isolated);
    let cas = crate::common::open_existing_task_cas(isolated.join("cas")).unwrap();
    let mut store = af_store::EventStore::open(isolated.join("events.sqlite")).unwrap();
    let lease = store
        .take_task_lease(&cas, "pagination-cli", "schema-test", 15000)
        .unwrap();
    for (template, bound) in [(&prepared.1, &preparation), (&terminal.1, &receipt)] {
        let mut raw = bound.clone();
        raw.as_object_mut().unwrap().remove("result_id");
        let mut view = delivered.clone();
        view["delivery"] = raw.clone();
        assert!(!inspection_schema.is_valid(&view), "{raw}");
        append_delivery(&cas, &mut store, &lease, template, &raw).unwrap_err();
        append_delivery(&cas, &mut store, &lease, template, bound).unwrap();
    }
    store.release_task_lease(&cas, &lease).unwrap();
}

#[test]
fn preflight_script_prints_only_the_current_closed_native_advisory_contract() {
    let root = workspace();
    let run = |extra: &[&str]| {
        Command::new("python3")
            .arg("-I")
            .arg(root.join("scripts/task-preflight.py"))
            .arg("--inspection")
            .arg(root.join("fixtures/task-runtime/bound-inputs/inspection-bound.json"))
            .arg("--checklist")
            .arg(root.join("fixtures/task-runtime/preflight/checklist.json"))
            .args(["--now-unix-ms", "0", "--json"])
            .args(extra)
            .output()
            .unwrap()
    };
    let actual = run(&[]);
    assert_eq!(actual.status.code(), Some(2), "{actual:?}");
    let mut value: Value = serde_json::from_slice(&actual.stdout).unwrap();
    let schema = validator("preflight-report-v2.json");
    valid(&schema, &value);
    assert_eq!(value["schema"], "af-preflight-report/2");
    assert!(value["budget"].get("review_integration").is_none());
    value["schema"] = json!("af-preflight-report/1");
    assert!(!schema.is_valid(&value));
    value["schema"] = json!("af-preflight-report/2");
    value["budget"]["review_integration"] = json!({});
    assert!(!schema.is_valid(&value));
    let invalid = run(&["--checklist", "/absent-preflight-checklist"]);
    assert_eq!(invalid.status.code(), Some(1));
    valid(
        &schema,
        &serde_json::from_slice::<Value>(&invalid.stdout).unwrap(),
    );
}
