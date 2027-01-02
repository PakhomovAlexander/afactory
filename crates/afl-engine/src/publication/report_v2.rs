//! Portable signed `afl/run-report@2` publication envelopes (AFLIP-2026-12-30-readonly-pr-report-and-broker-merge).
//!
//! Allocates a new closed report schema under `ADR-0145` without mutating `afl/run-report@1`:
//! - Binds `AuthorizationProof` (`HumanReceipt` OR `StandingGrantAuth@1`)
//! - Supports either an issue-backed origin (`Issue`) OR a verified non-issue trigger origin
//!   (`NonIssueTrigger`, e.g., cron `green_ci.afl`)
//! - Carries the mandatory 8-link evidence digest chain
//! - Rejects legacy `@1` envelopes and unwaived native `af-task-report:v1` blocks once
//!   post-`E` enforcement is enabled (`E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E`,
//!   `E_UNWAIVED_NATIVE_REPORT_FORBIDDEN`).

use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::approval::encoding::canonical;
use crate::approval::trust::verify_signature;

use super::Subject;

pub const RUN_REPORT_V2_SCHEMA: &str = "afl/run-report@2";
pub const RUN_REPORT_V2_BEGIN: &str = "<!-- afl-run-report@2 ";
pub const RUN_REPORT_V2_END: &str = " -->";
pub const RUN_REPORT_V1_BEGIN: &str = "<!-- afl-run-report@1 ";
pub const NATIVE_TASK_REPORT_BEGIN: &str = "<!-- af-task-report:v1 -->";
pub const GAP_WAIVER_BEGIN: &str = "<!-- af-gap-waiver:v1 -->";
pub const QUARANTINE_BLOCK_BEGIN: &str = "<!-- af-pr-quarantine:v1 -->";

const REPORT_V2_DOMAIN_PREFIX: &[u8] = b"af:run-report:v2\0";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReportV2Error {
    #[error(
        "E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E: legacy afl-run-report@1 cannot establish the post-E 8-link chain; emit afl-run-report@2"
    )]
    LegacyReportVersionInsufficientPostE,
    #[error(
        "E_UNWAIVED_NATIVE_REPORT_FORBIDDEN: post-E af-task-report:v1 requires a consumed af-gap-waiver:v1 block"
    )]
    UnwaivedNativeReportForbidden,
    #[error(
        "E_PR_FORBIDDEN_QUARANTINE_BLOCK_PRESENT: PR body includes af-pr-quarantine:v1 when zero newly quarantined tests were added"
    )]
    ForbiddenQuarantineBlockPresent,
    #[error("missing valid report envelope in PR body")]
    MissingReport,
    #[error("invalid afl/run-report@2 payload: {0}")]
    Invalid(String),
    #[error("signature verification failed for afl/run-report@2")]
    InvalidSignature,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReportOrigin {
    Issue {
        issue_number: i64,
    },
    NonIssueTrigger {
        project_id: String,
        trigger_id: String,
        occurrence_digest: String,
    },
}

impl ReportOrigin {
    pub fn validate(&self) -> Result<(), ReportV2Error> {
        match self {
            Self::Issue { issue_number } => {
                if *issue_number <= 0 {
                    return Err(ReportV2Error::Invalid(
                        "issue_number must be positive".into(),
                    ));
                }
            }
            Self::NonIssueTrigger {
                project_id,
                trigger_id,
                occurrence_digest,
            } => {
                if project_id.trim().is_empty()
                    || trigger_id.trim().is_empty()
                    || !af_contracts::is_digest(occurrence_digest)
                {
                    return Err(ReportV2Error::Invalid(
                        "non-issue trigger origin requires non-empty project_id, trigger_id, and sha256 occurrence_digest".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReportAuthorization {
    HumanReceipt {
        decision_digest: String,
        signer_principals: BTreeSet<String>,
    },
    StandingGrantAuth {
        auth_id: String,
        grant_digest: String,
        workflow: String,
        trust_serial: i64,
        revocation_floor_epoch: u64,
        expires_at_ms: i64,
    },
}

impl ReportAuthorization {
    pub fn validate(&self, dispatched_at_ms: i64) -> Result<(), ReportV2Error> {
        match self {
            Self::HumanReceipt {
                decision_digest,
                signer_principals,
            } => {
                if !af_contracts::is_digest(decision_digest) || signer_principals.is_empty() {
                    return Err(ReportV2Error::Invalid(
                        "human_receipt requires valid decision_digest and >= 1 signer_principal"
                            .into(),
                    ));
                }
            }
            Self::StandingGrantAuth {
                auth_id,
                grant_digest,
                workflow,
                trust_serial,
                expires_at_ms,
                ..
            } => {
                if auth_id.trim().is_empty()
                    || !af_contracts::is_digest(grant_digest)
                    || workflow.trim().is_empty()
                    || *trust_serial <= 0
                {
                    return Err(ReportV2Error::Invalid(
                        "standing_grant_auth has invalid identity or trust_serial".into(),
                    ));
                }
                if dispatched_at_ms > *expires_at_ms {
                    return Err(ReportV2Error::Invalid(
                        "standing_grant_auth expired before report dispatch".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Complete mandatory 8-link evidence digest chain carried by `afl/run-report@2`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceChain8Link {
    pub pin_digest: String,
    pub source_digest: String,
    pub ir_digest: String,
    pub diff_digest: String,
    pub checks_digest: String,
    pub review_digest: String,
    pub authorization_digest: String,
    pub governance_proof_digest: String,
}

impl EvidenceChain8Link {
    pub fn validate(&self) -> Result<(), ReportV2Error> {
        for (name, val) in [
            ("pin_digest", &self.pin_digest),
            ("source_digest", &self.source_digest),
            ("ir_digest", &self.ir_digest),
            ("diff_digest", &self.diff_digest),
            ("checks_digest", &self.checks_digest),
            ("review_digest", &self.review_digest),
            ("authorization_digest", &self.authorization_digest),
            ("governance_proof_digest", &self.governance_proof_digest),
        ] {
            if !af_contracts::is_digest(val) {
                return Err(ReportV2Error::Invalid(format!(
                    "8-link chain field `{name}` must be a sha256 digest"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsignedReportV2 {
    pub schema: String,
    pub run_id: String,
    pub workflow: String,
    pub subject: Subject,
    pub origin: ReportOrigin,
    pub authorization: ReportAuthorization,
    pub evidence_chain: EvidenceChain8Link,
    pub publisher_login: String,
    pub dispatched_at_ms: i64,
}

impl UnsignedReportV2 {
    pub fn validate(&self) -> Result<(), ReportV2Error> {
        if self.schema != RUN_REPORT_V2_SCHEMA {
            return Err(ReportV2Error::Invalid(format!(
                "expected schema `{RUN_REPORT_V2_SCHEMA}`, got `{}`",
                self.schema
            )));
        }
        if self.run_id.trim().is_empty()
            || self.workflow.trim().is_empty()
            || self.publisher_login.trim().is_empty()
            || self.dispatched_at_ms < 0
        {
            return Err(ReportV2Error::Invalid(
                "run_id, workflow, publisher_login, and dispatched_at_ms must be valid".into(),
            ));
        }
        self.subject
            .check()
            .map_err(|_| ReportV2Error::Invalid("invalid Git publication subject".into()))?;
        self.origin.validate()?;
        self.authorization.validate(self.dispatched_at_ms)?;
        self.evidence_chain.validate()?;
        Ok(())
    }

    pub fn signing_bytes(&self) -> Result<Vec<u8>, ReportV2Error> {
        self.validate()?;
        let body = canonical(self)
            .map_err(|e| ReportV2Error::Invalid(format!("canonical encoding failed: {e}")))?;
        let mut out = Vec::with_capacity(REPORT_V2_DOMAIN_PREFIX.len() + body.len());
        out.extend_from_slice(REPORT_V2_DOMAIN_PREFIX);
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn attach(self, signature: String) -> Result<RunReportV2, ReportV2Error> {
        let bytes = self.signing_bytes()?;
        let digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(&bytes))
        );
        Ok(RunReportV2 {
            payload: self,
            digest,
            signature,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunReportV2 {
    pub payload: UnsignedReportV2,
    pub digest: String,
    pub signature: String,
}

impl RunReportV2 {
    pub fn encode_html_comment(&self) -> Result<String, ReportV2Error> {
        let bytes = canonical(self)
            .map_err(|e| ReportV2Error::Invalid(format!("canonical encoding failed: {e}")))?;
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        Ok(format!(
            "{RUN_REPORT_V2_BEGIN}{encoded}{RUN_REPORT_V2_END}\n"
        ))
    }

    pub fn parse_from_body(body: &str) -> Result<Option<Self>, ReportV2Error> {
        let Some(start) = body.find(RUN_REPORT_V2_BEGIN) else {
            return Ok(None);
        };
        let rest = &body[start + RUN_REPORT_V2_BEGIN.len()..];
        let Some(end) = rest.find(RUN_REPORT_V2_END) else {
            return Err(ReportV2Error::Invalid(
                "unterminated afl-run-report@2 HTML comment".into(),
            ));
        };
        let token = rest[..end].trim();
        let raw = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|e| ReportV2Error::Invalid(format!("invalid base64url envelope: {e}")))?;
        let report: Self = serde_json::from_slice(&raw)
            .map_err(|e| ReportV2Error::Invalid(format!("invalid report@2 JSON: {e}")))?;
        Ok(Some(report))
    }

    pub fn verify_offline(
        &self,
        publisher_public_key: &str,
        expected_subject: &Subject,
        expected_publisher_login: &str,
    ) -> Result<(), ReportV2Error> {
        let bytes = self.payload.signing_bytes()?;
        let computed_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(&bytes))
        );
        if self.digest != computed_digest {
            return Err(ReportV2Error::Invalid("report digest mismatch".into()));
        }
        if self.payload.subject != *expected_subject {
            return Err(ReportV2Error::Invalid(
                "report subject does not match PR base/head/repository".into(),
            ));
        }
        if self.payload.publisher_login != expected_publisher_login {
            return Err(ReportV2Error::Invalid(
                "report publisher_login mismatch".into(),
            ));
        }
        verify_signature(publisher_public_key, &self.signature, &bytes)
            .map_err(|_| ReportV2Error::InvalidSignature)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportEnvelopeRoute {
    SignedRunReportV2(Box<RunReportV2>),
    LegacyRunReportV1,
    WaivedNativeTaskReport,
    PreENativeTaskReport,
}

/// Inspect a PR body under pre-`E` or post-`E` enforcement rules (preserving ADR-0268 quarantine check).
pub fn inspect_pr_body_route(
    body: &str,
    added_quarantined_tests: usize,
    post_e_enforced: bool,
) -> Result<ReportEnvelopeRoute, ReportV2Error> {
    let has_quarantine_block = body.contains(QUARANTINE_BLOCK_BEGIN);
    if added_quarantined_tests == 0 && has_quarantine_block {
        return Err(ReportV2Error::ForbiddenQuarantineBlockPresent);
    }

    if let Some(v2) = RunReportV2::parse_from_body(body)? {
        v2.payload.validate()?;
        return Ok(ReportEnvelopeRoute::SignedRunReportV2(Box::new(v2)));
    }

    if body.contains(RUN_REPORT_V1_BEGIN) {
        if post_e_enforced {
            return Err(ReportV2Error::LegacyReportVersionInsufficientPostE);
        }
        return Ok(ReportEnvelopeRoute::LegacyRunReportV1);
    }

    if body.contains(NATIVE_TASK_REPORT_BEGIN) {
        if body.contains(GAP_WAIVER_BEGIN) {
            return Ok(ReportEnvelopeRoute::WaivedNativeTaskReport);
        }
        if post_e_enforced {
            return Err(ReportV2Error::UnwaivedNativeReportForbidden);
        }
        return Ok(ReportEnvelopeRoute::PreENativeTaskReport);
    }

    Err(ReportV2Error::MissingReport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn test_digest(tag: &str) -> String {
        format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(tag.as_bytes()))
        )
    }

    fn sample_subject() -> Subject {
        Subject {
            repository: "PakhomovAlexander/afactory".into(),
            base_branch: "main".into(),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
        }
    }

    fn sample_chain() -> EvidenceChain8Link {
        EvidenceChain8Link {
            pin_digest: test_digest("pin"),
            source_digest: test_digest("src"),
            ir_digest: test_digest("ir"),
            diff_digest: test_digest("diff"),
            checks_digest: test_digest("checks"),
            review_digest: test_digest("review"),
            authorization_digest: test_digest("auth"),
            governance_proof_digest: test_digest("gov"),
        }
    }

    #[test]
    fn signed_v2_cron_standing_grant_roundtrips_and_verifies_offline() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pk = format!(
            "ed25519:{}",
            af_contracts::hex::encode(&sk.verifying_key().to_bytes())
        );

        let unsigned = UnsignedReportV2 {
            schema: RUN_REPORT_V2_SCHEMA.into(),
            run_id: "run-cron-12345".into(),
            workflow: "green_ci".into(),
            subject: sample_subject(),
            origin: ReportOrigin::NonIssueTrigger {
                project_id: "PakhomovAlexander/afactory".into(),
                trigger_id: "green-ci".into(),
                occurrence_digest: test_digest("tick-1"),
            },
            authorization: ReportAuthorization::StandingGrantAuth {
                auth_id: "sga-001".into(),
                grant_digest: test_digest("grant"),
                workflow: "green_ci".into(),
                trust_serial: 4,
                revocation_floor_epoch: 12,
                expires_at_ms: 2_000_000_000_000,
            },
            evidence_chain: sample_chain(),
            publisher_login: "afactory-broker[bot]".into(),
            dispatched_at_ms: 1_900_000_000_000,
        };
        let bytes = unsigned.signing_bytes().unwrap();
        assert!(bytes.starts_with(REPORT_V2_DOMAIN_PREFIX));
        let sig = format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(sk.sign(&bytes).to_bytes())
        );
        let report = unsigned.attach(sig).unwrap();

        let body = format!(
            "## What\nGreen CI fix\n\n{}",
            report.encode_html_comment().unwrap()
        );
        let route = inspect_pr_body_route(&body, 0, true).unwrap();
        let ReportEnvelopeRoute::SignedRunReportV2(parsed) = route else {
            panic!("expected SignedRunReportV2");
        };
        parsed
            .verify_offline(&pk, &sample_subject(), "afactory-broker[bot]")
            .unwrap();
    }

    #[test]
    fn post_e_rejects_bare_v1_unwaived_native_and_unexpected_quarantine() {
        let v1_body = "<!-- afl-run-report@1 abc -->\n";
        assert_eq!(
            inspect_pr_body_route(v1_body, 0, false).unwrap(),
            ReportEnvelopeRoute::LegacyRunReportV1
        );
        assert_eq!(
            inspect_pr_body_route(v1_body, 0, true).unwrap_err(),
            ReportV2Error::LegacyReportVersionInsufficientPostE
        );

        let native_body = "<!-- af-task-report:v1 -->\n<!-- /af-task-report -->\n";
        assert_eq!(
            inspect_pr_body_route(native_body, 0, false).unwrap(),
            ReportEnvelopeRoute::PreENativeTaskReport
        );
        assert_eq!(
            inspect_pr_body_route(native_body, 0, true).unwrap_err(),
            ReportV2Error::UnwaivedNativeReportForbidden
        );

        let waived_body = "<!-- af-task-report:v1 -->\n<!-- af-gap-waiver:v1 -->\n";
        assert_eq!(
            inspect_pr_body_route(waived_body, 0, true).unwrap(),
            ReportEnvelopeRoute::WaivedNativeTaskReport
        );

        let bad_quarantine = format!("{waived_body}\n<!-- af-pr-quarantine:v1 -->\n");
        assert_eq!(
            inspect_pr_body_route(&bad_quarantine, 0, true).unwrap_err(),
            ReportV2Error::ForbiddenQuarantineBlockPresent
        );
    }
}
