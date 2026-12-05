use crate::common::{af_binary, err, out};
use crate::schemas::{valid, validator};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

#[test]
fn hosted_verification_uses_the_signed_report_with_no_store() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture: Value = serde_json::from_slice(
        &std::fs::read(root.join("fixtures/afl-approval/hosted-publication.json")).unwrap(),
    )
    .unwrap();
    let schema = validator("afl-run-report-v1.json");
    for sample in fixture.as_object().unwrap().values() {
        valid(
            &schema,
            &json!({
                "payload": sample["payload"],
                "digest": sample["digest"],
                "signature": sample["signature"],
            }),
        );
    }

    let output = Command::new("python3")
        .arg("-I")
        .arg(root.join("scripts/test-check-pr-report.py"))
        .arg("--af")
        .arg(af_binary())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        out(&output),
        err(&output)
    );
}
