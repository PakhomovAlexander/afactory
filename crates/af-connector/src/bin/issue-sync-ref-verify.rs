//! Verify native qualification against the approved manifest and lock projection.
use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;

use af_extension::ext_test_report::{
    ExtTestReport, ExtTestReportAuthority, LockedTargetKey, OsPlatform,
};
use serde_json::Value;

fn verify(input: Value) -> Option<()> {
    let report: ExtTestReport = serde_json::from_value(input.get("report")?.clone()).ok()?;
    let os_support: BTreeSet<OsPlatform> =
        serde_json::from_value(input.get("os_support")?.clone()).ok()?;
    let targets: Vec<(LockedTargetKey, String)> =
        serde_json::from_value(input.get("locked_targets")?.clone()).ok()?;
    let count = targets.len();
    let locked_targets: BTreeMap<_, _> = targets.into_iter().collect();
    let authority = ExtTestReportAuthority {
        package: input.get("package")?.as_str()?,
        manifest_digest: input.get("manifest_digest")?.as_str()?,
        os_support: &os_support,
        locked_targets: &locked_targets,
    };
    (count == locked_targets.len()
        && report.cross_os_claim_eligible
        && report.verify_consistency(&authority))
    .then_some(())
}

fn main() -> ExitCode {
    if serde_json::from_reader(std::io::stdin().lock())
        .ok()
        .and_then(verify)
        .is_some()
    {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
