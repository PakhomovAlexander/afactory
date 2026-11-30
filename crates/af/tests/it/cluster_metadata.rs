use std::process::Command;

#[test]
fn native_metadata_durability_fixture() {
    durability_fixture("test_cluster_metadata.py");
}

#[test]
fn native_artifact_receipt_judge_fixture() {
    durability_fixture("test_cluster_artifacts.py");
}

fn durability_fixture(name: &str) {
    let script = crate::common::workspace()
        .join("scripts/durability-e2e")
        .join(name);
    let af = crate::common::af();
    let output = Command::new("python3")
        .arg("-IB")
        .arg(script)
        .env("AF_CLUSTER_TEST_BINARY", af.get_program())
        .envs(
            af.get_envs()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
        )
        .output()
        .expect("start offline cluster durability fixture");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
