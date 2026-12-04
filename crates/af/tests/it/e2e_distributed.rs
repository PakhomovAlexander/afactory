//! Fast hermetic `e2e-distributed` integration suite covering real distributed cluster failure
//! classes: model-backed workers, reviewed implementation pipelines, concurrent replica locking,
//! large-repo direct bundles above the legacy 64 MiB cap, and cross-host clock skew resilience.

use std::process::Command;

#[test]
fn model_worker_direct_cluster_task_completes_across_hosts() {
    run_distributed_case(&["ModelDirectTask"]);
}

#[test]
fn reviewed_implementation_pipeline_completes_and_handles_gate_reject() {
    run_distributed_case(&["ReviewedImplementationDirectTask"]);
}

#[test]
fn concurrent_replica_store_and_fetch_succeed_without_lock_contention() {
    run_distributed_case(&["ReplicaConcurrency"]);
}

#[test]
fn direct_bundle_admits_large_repo_above_legacy_64mib_cap_and_refuses_oversized() {
    run_distributed_case(&["LargeBundleCeiling"]);
}

#[test]
fn cross_host_minor_clock_skew_completes_while_excessive_skew_is_refused() {
    run_distributed_case(&["CrossHostClockSkew"]);
}

fn run_distributed_case(cases: &[&str]) {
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
