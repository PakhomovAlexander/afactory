//! Fast hermetic `e2e-distributed` integration suite covering real distributed cluster failure
//! classes: model-backed workers, reviewed implementation pipelines, concurrent replica locking,
//! large-repo direct bundles above the legacy 64 MiB cap, and cross-host clock skew resilience.

use std::process::Command;

#[test]
fn model_worker_direct_cluster_task_completes_across_hosts() {
    run_distributed_case(&["ModelDirectTask"], None);
}

#[test]
fn reviewed_implementation_pipeline_completes_and_handles_gate_reject() {
    run_distributed_case(&["ReviewedImplementationDirectTask"], None);
}

#[test]
fn concurrent_replica_store_and_fetch_succeed_without_lock_contention() {
    run_distributed_case(&["ReplicaConcurrency"], None);
}

#[test]
fn direct_bundle_admits_large_repo_above_legacy_64mib_cap_and_refuses_oversized() {
    let scratch = std::env::var_os("AF_DURABILITY_SCRATCH")
        .or_else(|| std::env::var_os("AF_CHECK_SCRATCH"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let evidence = tempfile::tempdir_in(scratch).unwrap();
    run_distributed_case(&["LargeBundleCeiling"], Some(evidence.path()));
    let status: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.path().join("status.json")).unwrap())
            .unwrap();
    let fetch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.path().join("fetch.json")).unwrap())
            .unwrap();
    let candidate: serde_json::Value = serde_json::from_slice(
        &std::fs::read(evidence.path().join("candidate-bundle.json")).unwrap(),
    )
    .unwrap();
    crate::schemas::valid(
        &crate::schemas::validator("cluster-task-status-v7.json"),
        &status,
    );
    crate::schemas::valid(
        &crate::schemas::validator("cluster-artifacts-v5.json"),
        &fetch,
    );
    crate::schemas::valid(
        &crate::schemas::validator("cluster-direct-bundle-v4.json"),
        &candidate,
    );
    let mut over_cap = candidate;
    over_cap["binding"]["input"]["length"] = serde_json::json!(268_435_457u64);
    assert!(
        !crate::schemas::validator("cluster-direct-bundle-v4.json").is_valid(&over_cap),
        "bundle schema must reject lengths above 256 MiB"
    );
}

#[test]
fn cross_host_minor_clock_skew_completes_while_excessive_skew_is_refused() {
    run_distributed_case(&["CrossHostClockSkew"], None);
}

fn run_distributed_case(cases: &[&str], evidence: Option<&std::path::Path>) {
    let script = crate::common::workspace()
        .join("scripts/durability-e2e")
        .join("test_e2e_distributed.py");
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
    if let Some(dir) = evidence {
        python.env("AF_E2E_DISTRIBUTED_EVIDENCE", dir);
    }
    let output = python
        .output()
        .expect("start offline e2e-distributed fixture");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
