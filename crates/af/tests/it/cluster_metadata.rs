use std::process::Command;

#[test]
fn native_metadata_durability_fixture() {
    durability_fixture("test_cluster_metadata.py", &[], None);
}

#[test]
fn native_receipt_and_trial_judge_fixture() {
    durability_fixture(
        "test_cluster_artifacts.py",
        &["ReceiptJudge", "TrialJudge"],
        None,
    );
}

#[test]
fn native_admission_direct_task_survives_compute_loss() {
    durability_fixture(
        "test_cluster_artifacts.py",
        &["NativeAdmission.test_direct_task_simulates_placement_and_survives_compute_loss"],
        None,
    );
}

#[test]
fn native_admission_direct_task_records_rejection() {
    durability_fixture(
        "test_cluster_artifacts.py",
        &["NativeAdmission.test_direct_task_records_native_rejection"],
        None,
    );
}

#[test]
fn native_admission_candidate_upload_requires_replica_quorum() {
    durability_fixture(
        "test_cluster_artifacts.py",
        &["NativeAdmission.test_candidate_upload_requires_replica_quorum_before_publishing"],
        None,
    );
}

#[test]
fn native_admission_work_and_gate_require_verified_bytes_and_fence_dispatch() {
    durability_fixture(
        "test_cluster_artifacts.py",
        &["NativeAdmission.test_work_and_gate_require_verified_bytes_and_fence_the_dispatch"],
        None,
    );
}

#[cfg(feature = "scenario-tests")]
#[test]
fn native_cluster_scenario_durability_fixture() {
    let scratch = std::env::var_os("AF_DURABILITY_SCRATCH")
        .or_else(|| std::env::var_os("AF_CHECK_SCRATCH"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let evidence = tempfile::tempdir_in(scratch).unwrap();
    durability_fixture(
        "test_cluster_artifacts.py",
        &["NativeScenario"],
        Some(evidence.path()),
    );
    let scenario = crate::schemas::validator("cluster-scenario-run-v1.json");
    let binding = crate::schemas::validator("cluster-scenario-child-v1.json");
    for phase in ["succeeded", "cancelled"] {
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(evidence.path().join(format!("{phase}.json"))).unwrap(),
        )
        .unwrap();
        crate::schemas::valid(&scenario, &record);
        crate::schemas::valid(
            &binding,
            if phase == "succeeded" {
                &record["settled"]["root/work"]
            } else {
                &record["pending"]
            },
        );
        let mut unknown_version = record.clone();
        unknown_version["schema"] = serde_json::json!("af/cluster-scenario-run@0");
        assert!(!scenario.is_valid(&unknown_version));
        let mut missing_epoch = record;
        missing_epoch
            .as_object_mut()
            .unwrap()
            .remove("controller_epoch");
        assert!(!scenario.is_valid(&missing_epoch));
    }
}

fn durability_fixture(name: &str, cases: &[&str], evidence: Option<&std::path::Path>) {
    let script = crate::common::workspace()
        .join("scripts/durability-e2e")
        .join(name);
    let af = crate::common::af();
    let mut python = Command::new("python3");
    python
        .arg("-IB")
        .arg(script)
        .args(cases)
        .env("AF_CLUSTER_TEST_BINARY", af.get_program())
        .envs(
            af.get_envs()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
        );
    if let Some(path) = evidence {
        python.env("AF_CLUSTER_SCENARIO_EVIDENCE", path);
    }
    let output = python
        .output()
        .expect("start offline cluster durability fixture");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
