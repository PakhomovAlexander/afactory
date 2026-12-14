//! `afl/ext-test-report@1` data model and `cross_os_claim_eligible` derivation.
//!
//! Enforces `LANGUAGE-SPEC.md`:
//! - Binds `manifest_digest`
//! - Requires exact non-empty set equality between `locked_targets[]` and the
//!   target closure in `afl.lock`
//! - Derives `cross_os_claim_eligible` strictly as `true` iff every declared
//!   `os_support` platform in the manifest (with `raw_socket_denied == true`)
//!   and every locked target has `status == "passed"` (zero `"not_tested"` or
//!   `"failed"`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::protocol::valid_digest;

pub const EXT_TEST_REPORT_SCHEMA: &str = "afl/ext-test-report@1";

/// Standardized OS tokens across `afl-ext/1`, `afl-lock/1`, and `afl/ext-test-report@1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsPlatform {
    Linux,
    Macos,
    Windows,
}

/// Verification status for a platform or locked target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetTestStatus {
    Passed,
    Failed,
    NotTested,
}

/// Tagged target runtime tuple matching `afl-lock/1`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LockedTargetKey {
    Python {
        os: OsPlatform,
        arch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        libc: Option<String>,
        python_abi: String,
    },
    Rust {
        os: OsPlatform,
        arch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        libc: Option<String>,
    },
    Wasm {
        os: String,
        target: String,
    },
}

/// Per-platform native confinement & execution test outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformTestResult {
    pub status: TargetTestStatus,
    pub raw_socket_denied: bool,
    pub confinement_mode: String,
}

/// Per-locked-target verification entry in `afl/ext-test-report@1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedTargetResult {
    pub target: LockedTargetKey,
    pub artifact_digest: String,
    pub status: TargetTestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_abi_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wit_world_digest: Option<String>,
}

/// Normative `afl/ext-test-report@1` report structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtTestReport {
    pub schema: String,
    pub package: String,
    pub manifest_digest: String,
    pub os_support: Vec<OsPlatform>,
    pub platform_results: BTreeMap<OsPlatform, PlatformTestResult>,
    pub locked_targets: Vec<LockedTargetResult>,
    pub cross_os_claim_eligible: bool,
}

/// Expected identities from the admitted manifest and its locked target closure.
/// Callers must obtain these values independently of the report under verification.
pub struct ExtTestReportAuthority<'a> {
    pub package: &'a str,
    pub manifest_digest: &'a str,
    pub os_support: &'a BTreeSet<OsPlatform>,
    pub locked_targets: &'a BTreeMap<LockedTargetKey, String>,
}

impl ExtTestReport {
    /// Construct a report using the same validation as replay.
    pub fn build(
        authority: &ExtTestReportAuthority<'_>,
        platform_results: BTreeMap<OsPlatform, PlatformTestResult>,
        locked_targets: Vec<LockedTargetResult>,
    ) -> Result<Self, Error> {
        let os_support: Vec<_> = authority.os_support.iter().copied().collect();
        let cross_os_claim_eligible =
            derive_cross_os_claim_eligible(&os_support, &platform_results, &locked_targets);
        let report = Self {
            schema: EXT_TEST_REPORT_SCHEMA.into(),
            package: authority.package.into(),
            manifest_digest: authority.manifest_digest.into(),
            os_support,
            platform_results,
            locked_targets,
            cross_os_claim_eligible,
        };
        if !report.verify_consistency(authority) {
            return Err(Error::InvalidDeclaration);
        }
        Ok(report)
    }

    /// Verify report identity and coverage against independent authority, then
    /// compare its recorded eligibility with the derived value.
    pub fn verify_consistency(&self, authority: &ExtTestReportAuthority<'_>) -> bool {
        let declared: BTreeSet<_> = self.os_support.iter().copied().collect();
        if self.schema != EXT_TEST_REPORT_SCHEMA
            || self.package.is_empty()
            || self.package != authority.package
            || !valid_digest(&self.manifest_digest)
            || self.manifest_digest != authority.manifest_digest
            || declared.is_empty()
            || declared.len() != self.os_support.len()
            || &declared != authority.os_support
            || self
                .platform_results
                .iter()
                .any(|(os, entry)| !declared.contains(os) || entry.confinement_mode.is_empty())
            || self.locked_targets.is_empty()
            || self.locked_targets.len() != authority.locked_targets.len()
        {
            return false;
        }

        let mut seen = BTreeSet::new();
        self.locked_targets.iter().all(|entry| {
            seen.insert(&entry.target)
                && valid_digest(&entry.artifact_digest)
                && authority.locked_targets.get(&entry.target) == Some(&entry.artifact_digest)
                && entry.wit_world_digest.as_deref().is_none_or(valid_digest)
        }) && self.cross_os_claim_eligible
            == derive_cross_os_claim_eligible(
                &self.os_support,
                &self.platform_results,
                &self.locked_targets,
            )
    }
}

fn derive_cross_os_claim_eligible(
    os_support: &[OsPlatform],
    platform_results: &BTreeMap<OsPlatform, PlatformTestResult>,
    locked_targets: &[LockedTargetResult],
) -> bool {
    if os_support.is_empty() || locked_targets.is_empty() {
        return false;
    }
    let all_platforms_passed = os_support.iter().all(|os| {
        platform_results.get(os).is_some_and(|result| {
            result.status == TargetTestStatus::Passed && result.raw_socket_denied
        })
    });
    let all_targets_passed = locked_targets
        .iter()
        .all(|target| target.status == TargetTestStatus::Passed);
    all_platforms_passed && all_targets_passed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(tag: &str) -> String {
        use sha2::{Digest, Sha256};
        let bytes = Sha256::digest(tag.as_bytes());
        let mut out = String::from("sha256:");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn targets() -> Vec<LockedTargetResult> {
        [
            (OsPlatform::Linux, "x86_64", Some("gnu")),
            (OsPlatform::Linux, "x86_64", Some("musl")),
            (OsPlatform::Macos, "aarch64", None),
            (OsPlatform::Windows, "x86_64", None),
        ]
        .into_iter()
        .map(|(os, arch, libc)| LockedTargetResult {
            target: LockedTargetKey::Rust {
                os,
                arch: arch.into(),
                libc: libc.map(str::to_owned),
            },
            artifact_digest: digest(&format!("{os:?}-{arch}-{libc:?}")),
            status: TargetTestStatus::Passed,
            harness_abi_version: None,
            wit_world_digest: None,
        })
        .collect()
    }

    fn with_authority(test: impl FnOnce(&ExtTestReportAuthority<'_>)) {
        let expected = targets()
            .into_iter()
            .map(|entry| (entry.target, entry.artifact_digest))
            .collect();
        test(&ExtTestReportAuthority {
            package: "@ext/issue_sync_ref@1",
            manifest_digest: &digest("manifest"),
            os_support: &BTreeSet::from([
                OsPlatform::Linux,
                OsPlatform::Macos,
                OsPlatform::Windows,
            ]),
            locked_targets: &expected,
        });
    }

    fn platforms() -> BTreeMap<OsPlatform, PlatformTestResult> {
        [
            (OsPlatform::Linux, "bubblewrap_clone_newnet"),
            (OsPlatform::Macos, "sandbox_exec_deny_network"),
            (OsPlatform::Windows, "appcontainer_wfp_jobobject"),
        ]
        .into_iter()
        .map(|(os, mode)| {
            (
                os,
                PlatformTestResult {
                    status: TargetTestStatus::Passed,
                    raw_socket_denied: true,
                    confinement_mode: mode.into(),
                },
            )
        })
        .collect()
    }

    #[test]
    fn replay_binds_complete_report_to_manifest_and_lock() {
        with_authority(|authority| {
            let complete = ExtTestReport::build(authority, platforms(), targets()).unwrap();
            assert!(complete.cross_os_claim_eligible);

            let mut report = complete.clone();
            report.os_support.reverse();
            report.locked_targets.reverse();
            assert!(report.verify_consistency(authority));

            type ReportMutation = fn(&mut ExtTestReport);
            let mutations: [(&str, ReportMutation); 11] = [
                ("missing Windows", |r| {
                    r.locked_targets.pop();
                }),
                ("extra target", |r| {
                    let mut extra = r.locked_targets[0].clone();
                    extra.target = LockedTargetKey::Wasm {
                        os: "wasi".into(),
                        target: "wasm32-wasip2".into(),
                    };
                    r.locked_targets.push(extra);
                }),
                ("duplicate replacing Windows", |r| {
                    r.locked_targets[3] = r.locked_targets[0].clone();
                }),
                ("replacement target", |r| {
                    r.locked_targets[3].target = LockedTargetKey::Rust {
                        os: OsPlatform::Windows,
                        arch: "aarch64".into(),
                        libc: None,
                    };
                }),
                ("artifact digest", |r| {
                    r.locked_targets[3].artifact_digest = digest("other")
                }),
                ("manifest digest", |r| r.manifest_digest = digest("other")),
                ("extension identity", |r| {
                    r.package = "@ext/another@1".into()
                }),
                ("missing platform", |r| {
                    r.os_support.pop();
                    r.platform_results.remove(&OsPlatform::Windows);
                }),
                ("duplicate platform", |r| {
                    r.os_support.push(OsPlatform::Linux)
                }),
                ("false negative", |r| r.cross_os_claim_eligible = false),
                ("false positive", |r| {
                    r.locked_targets[3].status = TargetTestStatus::NotTested
                }),
            ];
            for (name, change) in mutations {
                let mut report = complete.clone();
                change(&mut report);
                let external: ExtTestReport =
                    serde_json::from_slice(&serde_json::to_vec(&report).unwrap()).unwrap();
                assert!(!external.verify_consistency(authority), "{name}");
            }
        });
    }

    #[test]
    fn build_and_replay_derive_ineligibility_from_incomplete_qualification() {
        with_authority(|authority| {
            let mut targets = targets();
            let mut platforms = platforms();
            platforms
                .get_mut(&OsPlatform::Windows)
                .unwrap()
                .raw_socket_denied = false;
            let report =
                ExtTestReport::build(authority, platforms.clone(), targets.clone()).unwrap();
            assert!(!report.cross_os_claim_eligible);
            assert!(report.verify_consistency(authority));

            let mut report = report;
            report.cross_os_claim_eligible = true;
            assert!(!report.verify_consistency(authority));

            targets.pop();
            assert_eq!(
                ExtTestReport::build(authority, platforms, targets),
                Err(Error::InvalidDeclaration)
            );
        });
    }

    #[test]
    fn serialized_report_validates_against_afl_ext_test_report_v1_schema() {
        let root = std::env::var_os("AF_WORKSPACE_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .and_then(|p| p.parent())
                    .expect("workspace root")
                    .to_path_buf()
            });
        let schema_path = root.join("schemas/afl-ext-test-report-v1.json");
        let schema_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&schema_path).expect("read schema"))
                .expect("parse schema");
        let validator = jsonschema::validator_for(&schema_json).expect("compile schema");

        with_authority(|authority| {
            let report = ExtTestReport::build(authority, platforms(), targets()).unwrap();
            let mut encoded = serde_json::to_value(&report).unwrap();
            assert!(validator.is_valid(&encoded));
            let external: ExtTestReport = serde_json::from_value(encoded.clone()).unwrap();
            assert!(external.verify_consistency(authority));

            encoded["platform_results"]["linux"]["confinement_mode"] = "".into();
            assert!(!validator.is_valid(&encoded));
            let empty: ExtTestReport = serde_json::from_value(encoded).unwrap();
            assert!(!empty.verify_consistency(authority));
            assert_eq!(
                ExtTestReport::build(authority, empty.platform_results, targets()),
                Err(Error::InvalidDeclaration)
            );
        });
    }
}
