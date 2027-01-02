//! Deterministic 11-level refusal contract for shared custodied providers
//! (`af/shared-provider-refusal@1`).

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::custody::CredentialRef;

/// Canonical schema identifier for [`SharedProviderRefusalV1`].
pub const SHARED_PROVIDER_REFUSAL_SCHEMA_V1: &str = "af/shared-provider-refusal@1";

/// Coarse refusal category emitted on `af/shared-provider-refusal@1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    AccessDenied,
    SharedExecutionUnsupported,
    ProviderFenced,
    ProviderAuthUnavailable,
    SharedAuthUnsupported,
    ProviderBillingChanged,
    ProviderBillingEvidenceUnavailable,
    TaskBudgetReconciliationRequired,
}

impl RefusalCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AccessDenied => "access_denied",
            Self::SharedExecutionUnsupported => "shared_execution_unsupported",
            Self::ProviderFenced => "provider_fenced",
            Self::ProviderAuthUnavailable => "provider_auth_unavailable",
            Self::SharedAuthUnsupported => "shared_auth_unsupported",
            Self::ProviderBillingChanged => "provider_billing_changed",
            Self::ProviderBillingEvidenceUnavailable => "provider_billing_evidence_unavailable",
            Self::TaskBudgetReconciliationRequired => "task_budget_reconciliation_required",
        }
    }
}

impl fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 11-level deterministic precedence table for shared provider refusals.
///
/// Lower numeric level (`1..=11`) wins deterministically over higher numeric levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum RefusalPrecedence {
    /// Level 1: `access_denied` / `unauthorized_caller`.
    AccessDenied = 1,
    /// Level 2: `shared_execution_unsupported` / `unproven_provider_bound` | `unproven_per_request_fence`.
    UnprovenHardCapBound = 2,
    /// Level 3: `provider_fenced` / `revoked` > `draining`.
    ProviderFenced = 3,
    /// Level 4: `provider_auth_unavailable` / `reconciliation_required`.
    AuthReconciliationRequired = 4,
    /// Level 5: `provider_auth_unavailable` / `login_pending` | `reauth_required`.
    OwnerLoginRequired = 5,
    /// Level 6: `shared_auth_unsupported` / `native_grant_interface_missing`.
    SharedAuthUnsupported = 6,
    /// Level 7: `provider_auth_unavailable` / `custody_audit_unavailable` >
    /// `degraded_redundancy_repair_overdue` > `renewal_policy_expired`.
    CustodyAuditOrPolicyUnavailable = 7,
    /// Level 8: `provider_billing_changed` / `account_changed` | `route_changed` |
    /// `payer_pool_changed` | `purchased_credit_changed` | `auto_reload_changed`.
    ProviderBillingChanged = 8,
    /// Level 9: `provider_billing_evidence_unavailable` / `required_field_missing` >
    /// `observation_expired` > `post_call_check_pending` > `mixed_balance_unresolved`.
    ProviderBillingEvidenceUnavailable = 9,
    /// Level 10: `shared_execution_unsupported` / `runner_platform_unqualified` >
    /// `tool_isolation_unqualified` > `billing_policy_unqualified` > `native_mode_unqualified`.
    SharedExecutionUnqualified = 10,
    /// Level 11: `task_budget_reconciliation_required` / `unresolved_accounting`.
    TaskBudgetReconciliationRequired = 11,
}

impl RefusalPrecedence {
    /// Exact numeric level (`1..=11`, where `1` is highest precedence).
    pub const fn level(self) -> u8 {
        self as u8
    }

    /// Construct from numeric precedence level `1..=11`.
    pub const fn from_level(level: u8) -> Option<Self> {
        match level {
            1 => Some(Self::AccessDenied),
            2 => Some(Self::UnprovenHardCapBound),
            3 => Some(Self::ProviderFenced),
            4 => Some(Self::AuthReconciliationRequired),
            5 => Some(Self::OwnerLoginRequired),
            6 => Some(Self::SharedAuthUnsupported),
            7 => Some(Self::CustodyAuditOrPolicyUnavailable),
            8 => Some(Self::ProviderBillingChanged),
            9 => Some(Self::ProviderBillingEvidenceUnavailable),
            10 => Some(Self::SharedExecutionUnqualified),
            11 => Some(Self::TaskBudgetReconciliationRequired),
            _ => None,
        }
    }
}

/// Exact refusal detail across all 11 precedence levels.
///
/// Each detail uniquely determines its [`RefusalCode`], its [`RefusalPrecedence`] level (`1..=11`),
/// and its deterministic intra-level tie-break rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalDetail {
    // Level 1
    UnauthorizedCaller,
    // Level 2
    UnprovenProviderBound,
    UnprovenPerRequestFence,
    // Level 3 (`revoked` > `draining`)
    Revoked,
    Draining,
    // Level 4
    ReconciliationRequired,
    // Level 5
    LoginPending,
    ReauthRequired,
    // Level 6
    NativeGrantInterfaceMissing,
    // Level 7 (`custody_audit_unavailable` > `degraded_redundancy_repair_overdue` > `renewal_policy_expired`)
    CustodyAuditUnavailable,
    DegradedRedundancyRepairOverdue,
    RenewalPolicyExpired,
    // Level 8
    AccountChanged,
    RouteChanged,
    PayerPoolChanged,
    PurchasedCreditChanged,
    AutoReloadChanged,
    // Level 9 (`required_field_missing` > `observation_expired` > `post_call_check_pending` > `mixed_balance_unresolved`)
    RequiredFieldMissing,
    ObservationExpired,
    PostCallCheckPending,
    MixedBalanceUnresolved,
    // Level 10 (`runner_platform_unqualified` > `tool_isolation_unqualified` > `billing_policy_unqualified` > `native_mode_unqualified`)
    RunnerPlatformUnqualified,
    ToolIsolationUnqualified,
    BillingPolicyUnqualified,
    NativeModeUnqualified,
    // Level 11
    UnresolvedAccounting,
}

impl RefusalDetail {
    /// Canonical `snake_case` wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnauthorizedCaller => "unauthorized_caller",
            Self::UnprovenProviderBound => "unproven_provider_bound",
            Self::UnprovenPerRequestFence => "unproven_per_request_fence",
            Self::Revoked => "revoked",
            Self::Draining => "draining",
            Self::ReconciliationRequired => "reconciliation_required",
            Self::LoginPending => "login_pending",
            Self::ReauthRequired => "reauth_required",
            Self::NativeGrantInterfaceMissing => "native_grant_interface_missing",
            Self::CustodyAuditUnavailable => "custody_audit_unavailable",
            Self::DegradedRedundancyRepairOverdue => "degraded_redundancy_repair_overdue",
            Self::RenewalPolicyExpired => "renewal_policy_expired",
            Self::AccountChanged => "account_changed",
            Self::RouteChanged => "route_changed",
            Self::PayerPoolChanged => "payer_pool_changed",
            Self::PurchasedCreditChanged => "purchased_credit_changed",
            Self::AutoReloadChanged => "auto_reload_changed",
            Self::RequiredFieldMissing => "required_field_missing",
            Self::ObservationExpired => "observation_expired",
            Self::PostCallCheckPending => "post_call_check_pending",
            Self::MixedBalanceUnresolved => "mixed_balance_unresolved",
            Self::RunnerPlatformUnqualified => "runner_platform_unqualified",
            Self::ToolIsolationUnqualified => "tool_isolation_unqualified",
            Self::BillingPolicyUnqualified => "billing_policy_unqualified",
            Self::NativeModeUnqualified => "native_mode_unqualified",
            Self::UnresolvedAccounting => "unresolved_accounting",
        }
    }

    /// Canonical [`RefusalCode`] paired with this detail.
    pub const fn code(self) -> RefusalCode {
        match self {
            Self::UnauthorizedCaller => RefusalCode::AccessDenied,
            Self::UnprovenProviderBound
            | Self::UnprovenPerRequestFence
            | Self::RunnerPlatformUnqualified
            | Self::ToolIsolationUnqualified
            | Self::BillingPolicyUnqualified
            | Self::NativeModeUnqualified => RefusalCode::SharedExecutionUnsupported,
            Self::Revoked | Self::Draining => RefusalCode::ProviderFenced,
            Self::ReconciliationRequired
            | Self::LoginPending
            | Self::ReauthRequired
            | Self::CustodyAuditUnavailable
            | Self::DegradedRedundancyRepairOverdue
            | Self::RenewalPolicyExpired => RefusalCode::ProviderAuthUnavailable,
            Self::NativeGrantInterfaceMissing => RefusalCode::SharedAuthUnsupported,
            Self::AccountChanged
            | Self::RouteChanged
            | Self::PayerPoolChanged
            | Self::PurchasedCreditChanged
            | Self::AutoReloadChanged => RefusalCode::ProviderBillingChanged,
            Self::RequiredFieldMissing
            | Self::ObservationExpired
            | Self::PostCallCheckPending
            | Self::MixedBalanceUnresolved => RefusalCode::ProviderBillingEvidenceUnavailable,
            Self::UnresolvedAccounting => RefusalCode::TaskBudgetReconciliationRequired,
        }
    }

    /// Exact precedence level (`1..=11`) of this detail.
    pub const fn precedence(self) -> RefusalPrecedence {
        match self {
            Self::UnauthorizedCaller => RefusalPrecedence::AccessDenied,
            Self::UnprovenProviderBound | Self::UnprovenPerRequestFence => {
                RefusalPrecedence::UnprovenHardCapBound
            }
            Self::Revoked | Self::Draining => RefusalPrecedence::ProviderFenced,
            Self::ReconciliationRequired => RefusalPrecedence::AuthReconciliationRequired,
            Self::LoginPending | Self::ReauthRequired => RefusalPrecedence::OwnerLoginRequired,
            Self::NativeGrantInterfaceMissing => RefusalPrecedence::SharedAuthUnsupported,
            Self::CustodyAuditUnavailable
            | Self::DegradedRedundancyRepairOverdue
            | Self::RenewalPolicyExpired => RefusalPrecedence::CustodyAuditOrPolicyUnavailable,
            Self::AccountChanged
            | Self::RouteChanged
            | Self::PayerPoolChanged
            | Self::PurchasedCreditChanged
            | Self::AutoReloadChanged => RefusalPrecedence::ProviderBillingChanged,
            Self::RequiredFieldMissing
            | Self::ObservationExpired
            | Self::PostCallCheckPending
            | Self::MixedBalanceUnresolved => RefusalPrecedence::ProviderBillingEvidenceUnavailable,
            Self::RunnerPlatformUnqualified
            | Self::ToolIsolationUnqualified
            | Self::BillingPolicyUnqualified
            | Self::NativeModeUnqualified => RefusalPrecedence::SharedExecutionUnqualified,
            Self::UnresolvedAccounting => RefusalPrecedence::TaskBudgetReconciliationRequired,
        }
    }

    /// Exact numeric level (`1..=11`, lower wins).
    pub const fn level(self) -> u8 {
        self.precedence().level()
    }

    /// Deterministic intra-level tie-break rank (`0` wins over `1`, `1` over `2`, etc.).
    pub const fn tie_break_rank(self) -> u8 {
        match self {
            Self::UnauthorizedCaller => 0,
            Self::UnprovenProviderBound => 0,
            Self::UnprovenPerRequestFence => 1,
            Self::Revoked => 0,
            Self::Draining => 1,
            Self::ReconciliationRequired => 0,
            Self::LoginPending => 0,
            Self::ReauthRequired => 1,
            Self::NativeGrantInterfaceMissing => 0,
            Self::CustodyAuditUnavailable => 0,
            Self::DegradedRedundancyRepairOverdue => 1,
            Self::RenewalPolicyExpired => 2,
            Self::AccountChanged => 0,
            Self::RouteChanged => 1,
            Self::PayerPoolChanged => 2,
            Self::PurchasedCreditChanged => 3,
            Self::AutoReloadChanged => 4,
            Self::RequiredFieldMissing => 0,
            Self::ObservationExpired => 1,
            Self::PostCallCheckPending => 2,
            Self::MixedBalanceUnresolved => 3,
            Self::RunnerPlatformUnqualified => 0,
            Self::ToolIsolationUnqualified => 1,
            Self::BillingPolicyUnqualified => 2,
            Self::NativeModeUnqualified => 3,
            Self::UnresolvedAccounting => 0,
        }
    }

    /// Deterministic `(level, tie_break_rank)` sort key where smaller wins.
    pub const fn precedence_key(self) -> (u8, u8) {
        (self.level(), self.tie_break_rank())
    }

    /// Compare two details by exact precedence (`Ordering::Less` means `self` outranks `other`).
    pub fn cmp_precedence(self, other: Self) -> Ordering {
        self.precedence_key().cmp(&other.precedence_key())
    }
}

impl fmt::Display for RefusalDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validation errors for [`SharedProviderRefusalV1`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum RefusalValidationError {
    #[error(
        "unsupported refusal schema `{actual}`; expected `{SHARED_PROVIDER_REFUSAL_SCHEMA_V1}`"
    )]
    UnsupportedSchema { actual: String },
    #[error("refusal provider_id `{value}` is empty or invalid")]
    InvalidProviderId { value: String },
    #[error("refusal code `{actual}` does not match detail `{detail}` (expected `{expected}`)")]
    CodeDetailMismatch {
        actual: RefusalCode,
        expected: RefusalCode,
        detail: RefusalDetail,
    },
    #[error(
        "refusal precedence `{actual}` does not match detail `{detail}` (expected `{expected}`)"
    )]
    PrecedenceMismatch {
        actual: u8,
        expected: u8,
        detail: RefusalDetail,
    },
    #[error("refusal message must not be empty when present")]
    EmptyMessage,
}

/// Versioned refusal payload for shared custodied providers (`af/shared-provider-refusal@1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedProviderRefusalV1 {
    pub schema: String,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<CredentialRef>,
    pub code: RefusalCode,
    pub detail: RefusalDetail,
    pub precedence: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl SharedProviderRefusalV1 {
    /// Construct a refusal whose `schema`, `code`, and `precedence` are derived from `detail`.
    pub fn new(provider_id: impl Into<String>, detail: RefusalDetail) -> Self {
        Self {
            schema: SHARED_PROVIDER_REFUSAL_SCHEMA_V1.to_string(),
            provider_id: provider_id.into(),
            credential_ref: None,
            code: detail.code(),
            detail,
            precedence: detail.level(),
            message: None,
        }
    }

    pub fn with_credential_ref(mut self, credential_ref: CredentialRef) -> Self {
        self.credential_ref = Some(credential_ref);
        self
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Deterministic `(level, tie_break_rank)` key where lower wins.
    pub const fn precedence_key(&self) -> (u8, u8) {
        self.detail.precedence_key()
    }

    /// Validate schema tag, provider ID spelling, and `(code, detail, precedence)` consistency.
    pub fn validate(&self) -> Result<(), RefusalValidationError> {
        if self.schema != SHARED_PROVIDER_REFUSAL_SCHEMA_V1 {
            return Err(RefusalValidationError::UnsupportedSchema {
                actual: self.schema.clone(),
            });
        }
        if !is_valid_provider_id(&self.provider_id) {
            return Err(RefusalValidationError::InvalidProviderId {
                value: self.provider_id.clone(),
            });
        }
        let expected_code = self.detail.code();
        if self.code != expected_code {
            return Err(RefusalValidationError::CodeDetailMismatch {
                actual: self.code,
                expected: expected_code,
                detail: self.detail,
            });
        }
        let expected_level = self.detail.level();
        if self.precedence != expected_level {
            return Err(RefusalValidationError::PrecedenceMismatch {
                actual: self.precedence,
                expected: expected_level,
                detail: self.detail,
            });
        }
        if let Some(message) = &self.message
            && message.trim().is_empty()
        {
            return Err(RefusalValidationError::EmptyMessage);
        }
        Ok(())
    }
}

/// Deterministic total comparator for [`SharedProviderRefusalV1`].
///
/// `Ordering::Less` means `a` has higher precedence and wins over `b`.
/// Compares by exact 11-level precedence, intra-level tie-break order, then `provider_id`,
/// `credential_ref`, and `message` for total determinism.
pub fn compare_refusal_precedence(
    a: &SharedProviderRefusalV1,
    b: &SharedProviderRefusalV1,
) -> Ordering {
    a.precedence_key()
        .cmp(&b.precedence_key())
        .then_with(|| a.provider_id.cmp(&b.provider_id))
        .then_with(|| a.credential_ref.cmp(&b.credential_ref))
        .then_with(|| a.message.cmp(&b.message))
}

/// Select the single highest-precedence refusal from a collection deterministically.
pub fn select_winning_refusal<'a>(
    refusals: impl IntoIterator<Item = &'a SharedProviderRefusalV1>,
) -> Option<&'a SharedProviderRefusalV1> {
    refusals
        .into_iter()
        .min_by(|a, b| compare_refusal_precedence(a, b))
}

pub(crate) fn is_valid_provider_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_eleven_precedence_levels_order_strictly_1_through_11() {
        let representatives = [
            (
                1,
                RefusalCode::AccessDenied,
                RefusalDetail::UnauthorizedCaller,
            ),
            (
                2,
                RefusalCode::SharedExecutionUnsupported,
                RefusalDetail::UnprovenProviderBound,
            ),
            (3, RefusalCode::ProviderFenced, RefusalDetail::Revoked),
            (
                4,
                RefusalCode::ProviderAuthUnavailable,
                RefusalDetail::ReconciliationRequired,
            ),
            (
                5,
                RefusalCode::ProviderAuthUnavailable,
                RefusalDetail::LoginPending,
            ),
            (
                6,
                RefusalCode::SharedAuthUnsupported,
                RefusalDetail::NativeGrantInterfaceMissing,
            ),
            (
                7,
                RefusalCode::ProviderAuthUnavailable,
                RefusalDetail::CustodyAuditUnavailable,
            ),
            (
                8,
                RefusalCode::ProviderBillingChanged,
                RefusalDetail::AccountChanged,
            ),
            (
                9,
                RefusalCode::ProviderBillingEvidenceUnavailable,
                RefusalDetail::RequiredFieldMissing,
            ),
            (
                10,
                RefusalCode::SharedExecutionUnsupported,
                RefusalDetail::RunnerPlatformUnqualified,
            ),
            (
                11,
                RefusalCode::TaskBudgetReconciliationRequired,
                RefusalDetail::UnresolvedAccounting,
            ),
        ];

        for (expected_level, expected_code, detail) in representatives {
            assert_eq!(detail.level(), expected_level);
            assert_eq!(detail.code(), expected_code);
            assert_eq!(
                RefusalPrecedence::from_level(expected_level),
                Some(detail.precedence())
            );
            let refusal = SharedProviderRefusalV1::new("codex-shared", detail);
            assert!(refusal.validate().is_ok());
            let encoded = serde_json::to_value(&refusal).unwrap();
            assert_eq!(encoded["code"], expected_code.as_str());
            assert_eq!(encoded["detail"], detail.as_str());
            assert_eq!(encoded["precedence"], expected_level);
        }
        assert_eq!(RefusalPrecedence::from_level(0), None);
        assert_eq!(RefusalPrecedence::from_level(12), None);

        let mut reversed: Vec<SharedProviderRefusalV1> = representatives
            .iter()
            .rev()
            .map(|(_, _, detail)| SharedProviderRefusalV1::new("codex-shared", *detail))
            .collect();
        reversed.sort_by(compare_refusal_precedence);
        let levels: Vec<u8> = reversed.iter().map(|r| r.precedence).collect();
        assert_eq!(levels, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn exact_tie_break_orders_for_levels_3_7_9_10_and_all_multi_detail_levels() {
        let groups: &[&[RefusalDetail]] = &[
            &[
                RefusalDetail::UnprovenProviderBound,
                RefusalDetail::UnprovenPerRequestFence,
            ],
            &[RefusalDetail::Revoked, RefusalDetail::Draining],
            &[RefusalDetail::LoginPending, RefusalDetail::ReauthRequired],
            // Level 7 exact tie-break order:
            &[
                RefusalDetail::CustodyAuditUnavailable,
                RefusalDetail::DegradedRedundancyRepairOverdue,
                RefusalDetail::RenewalPolicyExpired,
            ],
            // Level 8:
            &[
                RefusalDetail::AccountChanged,
                RefusalDetail::RouteChanged,
                RefusalDetail::PayerPoolChanged,
                RefusalDetail::PurchasedCreditChanged,
                RefusalDetail::AutoReloadChanged,
            ],
            // Level 9 exact tie-break order:
            &[
                RefusalDetail::RequiredFieldMissing,
                RefusalDetail::ObservationExpired,
                RefusalDetail::PostCallCheckPending,
                RefusalDetail::MixedBalanceUnresolved,
            ],
            // Level 10 exact tie-break order:
            &[
                RefusalDetail::RunnerPlatformUnqualified,
                RefusalDetail::ToolIsolationUnqualified,
                RefusalDetail::BillingPolicyUnqualified,
                RefusalDetail::NativeModeUnqualified,
            ],
        ];

        for expected_order in groups {
            let mut items: Vec<SharedProviderRefusalV1> = expected_order
                .iter()
                .rev()
                .map(|&detail| SharedProviderRefusalV1::new("agy-shared", detail))
                .collect();
            items.sort_by(compare_refusal_precedence);
            let actual: Vec<RefusalDetail> = items.iter().map(|r| r.detail).collect();
            assert_eq!(actual.as_slice(), *expected_order);
            assert_eq!(
                select_winning_refusal(items.iter()).map(|r| r.detail),
                Some(expected_order[0])
            );
            // Pairwise strict ordering within each level
            for pair in expected_order.windows(2) {
                assert_eq!(pair[0].cmp_precedence(pair[1]), Ordering::Less);
                assert_eq!(pair[1].cmp_precedence(pair[0]), Ordering::Greater);
            }
        }
    }

    #[test]
    fn refusal_validation_rejects_mismatched_code_precedence_or_schema() {
        let mut bad_code = SharedProviderRefusalV1::new("codex-shared", RefusalDetail::Revoked);
        bad_code.code = RefusalCode::AccessDenied;
        assert!(matches!(
            bad_code.validate(),
            Err(RefusalValidationError::CodeDetailMismatch { .. })
        ));

        let mut bad_prec = SharedProviderRefusalV1::new("codex-shared", RefusalDetail::Revoked);
        bad_prec.precedence = 1;
        assert!(matches!(
            bad_prec.validate(),
            Err(RefusalValidationError::PrecedenceMismatch {
                actual: 1,
                expected: 3,
                ..
            })
        ));

        let mut bad_schema = SharedProviderRefusalV1::new("codex-shared", RefusalDetail::Revoked);
        bad_schema.schema = "af/shared-provider-refusal@2".to_string();
        assert!(matches!(
            bad_schema.validate(),
            Err(RefusalValidationError::UnsupportedSchema { .. })
        ));
    }
}
