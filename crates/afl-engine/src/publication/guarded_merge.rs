//! Broker-side guarded `merge_cas@2` validation-state verification and drift refusal
//! (`AFLIP-2026-12-30-readonly-pr-report-and-broker-merge`).
//!
//! Independently re-derives the required check universe from protected-base policy,
//! exact `(base_sha, head_sha)`, actual changed paths, and current PR labels at merge
//! submission time. Fails closed with `E_GUARDED_MERGE_UNAVAILABLE` if the host/repo
//! cannot guarantee serialized or atomic validation-state comparisons, and with
//! `E_VALIDATION_SELECTION_DRIFT` if labels or derived required checks drifted after
//! verification completed.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::approval::encoding::canonical;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GuardedMergeError {
    #[error(
        "E_GUARDED_MERGE_UNAVAILABLE: repository `{repository}` cannot guarantee atomic or serialized validation-state enforcement at merge submission"
    )]
    GuardedMergeUnavailable { repository: String },
    #[error(
        "E_VALIDATION_SELECTION_DRIFT: PR labels or derived required checks drifted since verification (expected_labels={expected_labels:?}, live_labels={live_labels:?}, expected_checks={expected_checks:?}, live_checks={live_checks:?})"
    )]
    ValidationSelectionDrift {
        expected_labels: BTreeSet<String>,
        live_labels: BTreeSet<String>,
        expected_checks: BTreeSet<String>,
        live_checks: BTreeSet<String>,
    },
    #[error("BaseMoved: expected base_sha `{expected}`, live base_sha `{live}`")]
    BaseMoved { expected: String, live: String },
    #[error("HeadMoved: expected head_sha `{expected}`, live head_sha `{live}`")]
    HeadMoved { expected: String, live: String },
    #[error("RequiredChecksUnmet: missing or non-passing required checks: {missing:?}")]
    RequiredChecksUnmet { missing: BTreeSet<String> },
    #[error("E_MERGE_AUTHORITY_DENIED: {0}")]
    AuthorityDenied(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedMergeCapability {
    pub repository: String,
    pub atomic_validation_state_enforced: bool,
}

/// Protected-base check selection rule used by the broker to independently derive
/// required checks from `(base_branch, changed_paths, pr_labels)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedCheckPolicy {
    pub base_branch: String,
    pub always_required_checks: BTreeSet<String>,
    /// `(label_name, required_check_name)` pairs that expand required CI coverage when present.
    pub label_triggered_checks: Vec<(String, String)>,
    /// `(path_prefix, required_check_name)` pairs that expand required CI coverage when touched.
    pub path_prefix_triggered_checks: Vec<(String, String)>,
}

impl ProtectedCheckPolicy {
    pub fn derive_required_checks(
        &self,
        changed_paths: &BTreeSet<String>,
        pr_labels: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut required = self.always_required_checks.clone();
        for (label, check) in &self.label_triggered_checks {
            if pr_labels.contains(label) {
                required.insert(check.clone());
            }
        }
        for (prefix, check) in &self.path_prefix_triggered_checks {
            if changed_paths.iter().any(|p| p.starts_with(prefix)) {
                required.insert(check.clone());
            }
        }
        required
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeValidationSnapshot {
    pub repository: String,
    pub pr_number: i64,
    pub base_branch: String,
    pub base_sha: String,
    pub head_sha: String,
    pub pr_labels: BTreeSet<String>,
    pub changed_paths: BTreeSet<String>,
    pub passed_checks: BTreeSet<String>,
    pub required_checks_derived: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedMergePermit {
    pub merge_cas_digest: String,
    pub repository: String,
    pub pr_number: i64,
    pub base_sha: String,
    pub head_sha: String,
    pub verified_required_checks: BTreeSet<String>,
}

/// Evaluate guarded `merge_cas@2` immediately before the broker redeems a single-use
/// JIT write grant and invokes the protected GitHub merge sink.
pub fn evaluate_guarded_merge_cas(
    capability: &GuardedMergeCapability,
    policy: &ProtectedCheckPolicy,
    expected_at_wait: &MergeValidationSnapshot,
    live_at_submit: &MergeValidationSnapshot,
    parent_authority_valid: bool,
    revocation_floor_ok: bool,
) -> Result<GuardedMergePermit, GuardedMergeError> {
    if !capability.atomic_validation_state_enforced
        || capability.repository != live_at_submit.repository
    {
        return Err(GuardedMergeError::GuardedMergeUnavailable {
            repository: live_at_submit.repository.clone(),
        });
    }
    if !parent_authority_valid {
        return Err(GuardedMergeError::AuthorityDenied(
            "parent StandingGrantAuth@1 or HumanReceipt is expired or invalid",
        ));
    }
    if !revocation_floor_ok {
        return Err(GuardedMergeError::AuthorityDenied(
            "live af/revocation-floor@1 check failed",
        ));
    }
    if live_at_submit.repository != expected_at_wait.repository
        || live_at_submit.pr_number != expected_at_wait.pr_number
        || live_at_submit.base_branch != policy.base_branch
    {
        return Err(GuardedMergeError::AuthorityDenied(
            "live PR target does not match expected policy/subject",
        ));
    }
    if live_at_submit.base_sha != expected_at_wait.base_sha {
        return Err(GuardedMergeError::BaseMoved {
            expected: expected_at_wait.base_sha.clone(),
            live: live_at_submit.base_sha.clone(),
        });
    }
    if live_at_submit.head_sha != expected_at_wait.head_sha {
        return Err(GuardedMergeError::HeadMoved {
            expected: expected_at_wait.head_sha.clone(),
            live: live_at_submit.head_sha.clone(),
        });
    }

    let live_required =
        policy.derive_required_checks(&live_at_submit.changed_paths, &live_at_submit.pr_labels);
    if live_at_submit.pr_labels != expected_at_wait.pr_labels
        || live_required != expected_at_wait.required_checks_derived
    {
        return Err(GuardedMergeError::ValidationSelectionDrift {
            expected_labels: expected_at_wait.pr_labels.clone(),
            live_labels: live_at_submit.pr_labels.clone(),
            expected_checks: expected_at_wait.required_checks_derived.clone(),
            live_checks: live_required,
        });
    }

    let missing: BTreeSet<String> = live_required
        .difference(&live_at_submit.passed_checks)
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(GuardedMergeError::RequiredChecksUnmet { missing });
    }

    let canonical_bytes = canonical(&(
        "af:merge-cas:v2",
        &live_at_submit.repository,
        live_at_submit.pr_number,
        &live_at_submit.base_sha,
        &live_at_submit.head_sha,
        &live_at_submit.pr_labels,
        &live_required,
    ))
    .map_err(|_| GuardedMergeError::AuthorityDenied("failed to canonicalize merge permit"))?;

    Ok(GuardedMergePermit {
        merge_cas_digest: format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(&canonical_bytes))
        ),
        repository: live_at_submit.repository.clone(),
        pr_number: live_at_submit.pr_number,
        base_sha: live_at_submit.base_sha.clone(),
        head_sha: live_at_submit.head_sha.clone(),
        verified_required_checks: live_required,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_policy() -> ProtectedCheckPolicy {
        ProtectedCheckPolicy {
            base_branch: "main".into(),
            always_required_checks: ["PR report / af task report".into(), "validate".into()]
                .into_iter()
                .collect(),
            label_triggered_checks: vec![("windows-native".into(), "windows-offline-ref".into())],
            path_prefix_triggered_checks: vec![("crates/afl-".into(), "afl-conformance".into())],
        }
    }

    fn base_snapshot(policy: &ProtectedCheckPolicy) -> MergeValidationSnapshot {
        let changed_paths: BTreeSet<String> = ["crates/afl-engine/src/lib.rs".into()]
            .into_iter()
            .collect();
        let pr_labels = BTreeSet::new();
        let required = policy.derive_required_checks(&changed_paths, &pr_labels);
        MergeValidationSnapshot {
            repository: "PakhomovAlexander/afactory".into(),
            pr_number: 1601,
            base_branch: "main".into(),
            base_sha: "1".repeat(40),
            head_sha: "2".repeat(40),
            pr_labels,
            changed_paths,
            passed_checks: required.clone(),
            required_checks_derived: required,
        }
    }

    #[test]
    fn guarded_merge_succeeds_when_checks_and_labels_match_and_refuses_label_drift() {
        let policy = sample_policy();
        let cap = GuardedMergeCapability {
            repository: "PakhomovAlexander/afactory".into(),
            atomic_validation_state_enforced: true,
        };
        let expected = base_snapshot(&policy);
        let live_ok = expected.clone();

        let permit =
            evaluate_guarded_merge_cas(&cap, &policy, &expected, &live_ok, true, true).unwrap();
        assert!(permit.verified_required_checks.contains("afl-conformance"));

        // Refusal case 2: label expanding required CI coverage added after wait_checks@2!
        let mut live_drifted = expected.clone();
        live_drifted.pr_labels.insert("windows-native".into());
        let err = evaluate_guarded_merge_cas(&cap, &policy, &expected, &live_drifted, true, true)
            .unwrap_err();
        assert!(matches!(
            err,
            GuardedMergeError::ValidationSelectionDrift { .. }
        ));
        assert!(err.to_string().contains("E_VALIDATION_SELECTION_DRIFT"));
    }

    #[test]
    fn guarded_merge_fails_closed_when_atomic_enforcement_unavailable() {
        let policy = sample_policy();
        let cap = GuardedMergeCapability {
            repository: "PakhomovAlexander/afactory".into(),
            atomic_validation_state_enforced: false,
        };
        let snap = base_snapshot(&policy);
        let err = evaluate_guarded_merge_cas(&cap, &policy, &snap, &snap, true, true).unwrap_err();
        assert!(matches!(
            err,
            GuardedMergeError::GuardedMergeUnavailable { .. }
        ));
        assert!(err.to_string().contains("E_GUARDED_MERGE_UNAVAILABLE"));
    }
}
