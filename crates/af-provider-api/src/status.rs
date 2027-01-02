//! Unified provider status projection (`af/provider-status@9`) and identity-free
//! billing observation types.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::custody::{
    BillingPolicyKind, CredentialCodecKind, CredentialRef, CustodyProviderState, CustodyStateError,
    ExecutionProfile, PayerPool,
};
use crate::refusal::{RefusalValidationError, SharedProviderRefusalV1, is_valid_provider_id};
use crate::valid_kind_id;

/// Canonical schema identifier for [`ProviderStatusV9`].
pub const PROVIDER_STATUS_SCHEMA_V9: &str = "af/provider-status@9";

/// Canonical exit codes emitted by `ProviderStatusV9`.
pub const EXIT_CODE_OK: u8 = 0;
pub const EXIT_CODE_CLI_UNUSABLE: u8 = 4;
pub const EXIT_CODE_PROVIDER_REFUSED: u8 = 6;
pub const EXIT_CODE_USAGE_UNAVAILABLE: u8 = 7;
pub const EXIT_CODE_PROBE_DENIED: u8 = 8;

/// Maximum rows, unregistered directories, and usage windows admitted in [`ProviderStatusV9`].
pub const MAX_STATUS_PROVIDERS: usize = 64;
pub const MAX_STATUS_UNREGISTERED: usize = 64;
pub const MAX_USAGE_WINDOWS: usize = 16;

/// Registry metadata included in [`ProviderStatusV9`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRegistryStatus {
    pub path: Option<String>,
    pub warning: Option<String>,
}

/// Authentication probe outcome for one provider row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthStatus {
    Authenticated,
    NotAuthenticated,
    Unknown,
    Unavailable,
    InstallationFailed,
    Incompatible,
    NotProbed,
    ProbeDenied,
}

/// Coarse credential kind without identifying any account or organization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCredentialKind {
    None,
    ApiKey,
    Subscription,
    Other,
}

/// Usability summary; status never claims proven end-to-end `usable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderUsability {
    UsableOrUntested,
    Unusable,
    Unknown,
}

/// Optional usage probe state, kept strictly separate from authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderUsageState {
    NotRequested,
    NotApplicable,
    Unsupported,
    Available,
    Unavailable,
}

/// One numeric quota window reported by a provider usage probe (no provider-authored labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsageWindow {
    pub window_minutes: Option<u64>,
    pub used_percent: u8,
    pub resets_at_unix: Option<u64>,
    pub reset_reported: bool,
}

impl ProviderUsageWindow {
    pub fn validate(&self) -> Result<(), ProviderStatusError> {
        if matches!(self.window_minutes, Some(0)) {
            return Err(ProviderStatusError::InvalidUsageWindow(
                "window_minutes must be >= 1 when present".to_string(),
            ));
        }
        if self.used_percent > 100 {
            return Err(ProviderStatusError::InvalidUsageWindow(format!(
                "used_percent {} exceeds 100",
                self.used_percent
            )));
        }
        if self.reset_reported != self.resets_at_unix.is_some() {
            return Err(ProviderStatusError::InvalidUsageWindow(
                "reset_reported must be true iff resets_at_unix is present".to_string(),
            ));
        }
        Ok(())
    }
}

/// Usage probe summary on a provider status row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsageSummary {
    pub state: ProviderUsageState,
    pub windows: Vec<ProviderUsageWindow>,
}

impl ProviderUsageSummary {
    pub fn validate(&self, usage_requested: bool) -> Result<(), ProviderStatusError> {
        if self.windows.len() > MAX_USAGE_WINDOWS {
            return Err(ProviderStatusError::TooManyUsageWindows {
                count: self.windows.len(),
            });
        }
        if !usage_requested
            && !matches!(
                self.state,
                ProviderUsageState::NotRequested | ProviderUsageState::NotApplicable
            )
        {
            return Err(ProviderStatusError::UnexpectedUsageState { state: self.state });
        }
        if self.state != ProviderUsageState::Available && !self.windows.is_empty() {
            return Err(ProviderStatusError::WindowsWithoutAvailableUsage);
        }
        for window in &self.windows {
            window.validate()?;
        }
        Ok(())
    }
}

/// Machine-local suspension expiry timestamp (`unix_seconds` + `nanoseconds`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisabledUntil {
    pub unix_seconds: u64,
    pub nanoseconds: u32,
}

impl DisabledUntil {
    pub fn validate(&self) -> Result<(), ProviderStatusError> {
        if self.nanoseconds >= 1_000_000_000 {
            return Err(ProviderStatusError::InvalidDisabledNanoseconds {
                nanoseconds: self.nanoseconds,
            });
        }
        Ok(())
    }
}

/// Identity-free billing observation projection for [`ProviderStatusV9`].
///
/// Deliberately omits `account_id`, email, organization ID, and provider-authored free text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingObservation {
    pub policy: BillingPolicyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer_pool: Option<PayerPool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchased_credit_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reload_enabled: Option<bool>,
    pub observed_at_utc_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutoff_utc_ms: Option<u64>,
    pub cutoff_clock_err_ms: u64,
    pub provider_clock_err_ms: u64,
    pub expires_at_utc_ms: u64,
    pub post_call_check_pending: bool,
    pub mixed_balance_unresolved: bool,
}

impl BillingObservation {
    /// Returns `true` iff no cutoff is required or `observed_at_utc_ms` strictly exceeds
    /// `cutoff_utc_ms + cutoff_clock_err_ms + provider_clock_err_ms` without overflow.
    pub fn is_post_cutoff(&self) -> bool {
        let Some(cutoff) = self.cutoff_utc_ms else {
            return true;
        };
        cutoff
            .checked_add(self.cutoff_clock_err_ms)
            .and_then(|v| v.checked_add(self.provider_clock_err_ms))
            .is_some_and(|bound| self.observed_at_utc_ms > bound)
    }

    pub fn validate(&self) -> Result<(), ProviderStatusError> {
        if self.expires_at_utc_ms < self.observed_at_utc_ms {
            return Err(ProviderStatusError::InvalidBillingObservation(
                "expires_at_utc_ms precedes observed_at_utc_ms".to_string(),
            ));
        }
        if !self.is_post_cutoff() {
            return Err(ProviderStatusError::InvalidBillingObservation(
                "observed_at_utc_ms does not strictly exceed cutoff_utc_ms + cutoff_clock_err_ms + provider_clock_err_ms"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Validation errors for [`ProviderStatusV9`] and its nested records.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderStatusError {
    #[error(
        "unsupported provider status schema `{actual}`; expected `{PROVIDER_STATUS_SCHEMA_V9}`"
    )]
    UnsupportedSchema { actual: String },
    #[error("provider status exit_code {actual} disagrees with expected {expected}")]
    InconsistentExitCode { actual: u8, expected: u8 },
    #[error("registry.{field} must not be empty when present")]
    EmptyRegistryField { field: &'static str },
    #[error("provider list length {count} exceeds maximum {MAX_STATUS_PROVIDERS}")]
    TooManyProviders { count: usize },
    #[error("found_unregistered length {count} exceeds maximum {MAX_STATUS_UNREGISTERED}")]
    TooManyUnregistered { count: usize },
    #[error("found_unregistered entry must not be empty")]
    EmptyUnregisteredEntry,
    #[error(
        "next_action `{actual:?}` disagrees with found_unregistered state (expected `{expected:?}`)"
    )]
    InconsistentNextAction {
        actual: Option<String>,
        expected: Option<&'static str>,
    },
    #[error("duplicate provider id `{id}` in status document")]
    DuplicateProviderId { id: String },
    #[error("provider row has invalid id `{id}`")]
    InvalidProviderId { id: String },
    #[error("provider row `{id}` has invalid kind `{kind}`")]
    InvalidProviderKind { id: String, kind: String },
    #[error("provider row `{id}` has empty auth_context")]
    EmptyAuthContext { id: String },
    #[error("provider row `{id}` has inconsistent auth/usability/credential state: {detail}")]
    InconsistentRowState { id: String, detail: String },
    #[error("disabled_until nanoseconds {nanoseconds} >= 1_000_000_000")]
    InvalidDisabledNanoseconds { nanoseconds: u32 },
    #[error("invalid usage window: {0}")]
    InvalidUsageWindow(String),
    #[error("usage window count {count} exceeds maximum {MAX_USAGE_WINDOWS}")]
    TooManyUsageWindows { count: usize },
    #[error("usage state `{state:?}` is invalid when usage_requested is false")]
    UnexpectedUsageState { state: ProviderUsageState },
    #[error("usage windows may only be populated when usage.state is available")]
    WindowsWithoutAvailableUsage,
    #[error("invalid billing observation: {0}")]
    InvalidBillingObservation(String),
    #[error("invalid custody state for provider `{id}`: {source}")]
    InvalidCustodyState {
        id: String,
        #[source]
        source: CustodyStateError,
    },
    #[error("invalid active refusal for provider `{id}`: {source}")]
    InvalidRefusal {
        id: String,
        #[source]
        source: RefusalValidationError,
    },
    #[error(
        "active refusal on provider row `{row_id}` names different provider `{refusal_provider_id}`"
    )]
    RefusalProviderIdMismatch {
        row_id: String,
        refusal_provider_id: String,
    },
    #[error(
        "active refusal credential_ref on provider row `{row_id}` disagrees with row credential_ref"
    )]
    RefusalCredentialRefMismatch { row_id: String },
}

/// One provider entry inside [`ProviderStatusV9`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderStatusRowV9 {
    pub id: String,
    pub kind: String,
    pub registered: bool,
    pub auth_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<CredentialRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_codec: Option<CredentialCodecKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<ExecutionProfile>,
    pub auth: ProviderAuthStatus,
    pub credential: ProviderCredentialKind,
    pub usability: ProviderUsability,
    pub usage: ProviderUsageSummary,
    pub disabled_until: Option<DisabledUntil>,
    pub enable_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_state: Option<CustodyProviderState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_refusal: Option<SharedProviderRefusalV1>,
}

impl ProviderStatusRowV9 {
    pub fn validate(&self, usage_requested: bool) -> Result<(), ProviderStatusError> {
        if !is_valid_provider_id(&self.id) {
            return Err(ProviderStatusError::InvalidProviderId {
                id: self.id.clone(),
            });
        }
        if !valid_kind_id(&self.kind) {
            return Err(ProviderStatusError::InvalidProviderKind {
                id: self.id.clone(),
                kind: self.kind.clone(),
            });
        }
        if let Some(ctx) = &self.auth_context
            && ctx.is_empty()
        {
            return Err(ProviderStatusError::EmptyAuthContext {
                id: self.id.clone(),
            });
        }

        self.usage.validate(usage_requested)?;

        // Disabled-row invariants (matching provider-status@8).
        if let Some(disabled) = self.disabled_until {
            disabled.validate()?;
            let expected_enable = format!("af provider enable {}", self.id);
            if self.auth != ProviderAuthStatus::NotProbed
                || self.usability != ProviderUsability::Unusable
                || self.credential != ProviderCredentialKind::None
                || self.usage.state != ProviderUsageState::NotApplicable
                || !self.usage.windows.is_empty()
                || self.enable_command.as_deref() != Some(expected_enable.as_str())
            {
                return Err(ProviderStatusError::InconsistentRowState {
                    id: self.id.clone(),
                    detail: "disabled row must have auth=not_probed, usability=unusable, credential=none, usage=not_applicable with no windows, and exact enable_command".to_string(),
                });
            }
        } else if self.enable_command.is_some() {
            return Err(ProviderStatusError::InconsistentRowState {
                id: self.id.clone(),
                detail: "enable_command must be null when disabled_until is null".to_string(),
            });
        }

        // Probe-denied and CLI-unusable invariants.
        if self.auth == ProviderAuthStatus::ProbeDenied
            && (self.credential != ProviderCredentialKind::None
                || self.usability != ProviderUsability::Unusable)
        {
            return Err(ProviderStatusError::InconsistentRowState {
                id: self.id.clone(),
                detail: "probe_denied row must have credential=none and usability=unusable"
                    .to_string(),
            });
        }
        if matches!(
            self.auth,
            ProviderAuthStatus::InstallationFailed
                | ProviderAuthStatus::Incompatible
                | ProviderAuthStatus::ProbeDenied
        ) && self.usability != ProviderUsability::Unusable
        {
            return Err(ProviderStatusError::InconsistentRowState {
                id: self.id.clone(),
                detail: "installation_failed, incompatible, and probe_denied rows must be unusable"
                    .to_string(),
            });
        }

        // Non-authenticated rows cannot claim usable_or_untested or populated usage states.
        if self.auth != ProviderAuthStatus::Authenticated {
            if self.usability == ProviderUsability::UsableOrUntested {
                return Err(ProviderStatusError::InconsistentRowState {
                    id: self.id.clone(),
                    detail: "non-authenticated row cannot claim usable_or_untested".to_string(),
                });
            }
            if !matches!(
                self.usage.state,
                ProviderUsageState::NotApplicable | ProviderUsageState::NotRequested
            ) {
                return Err(ProviderStatusError::InconsistentRowState {
                    id: self.id.clone(),
                    detail: "non-authenticated row must have usage state not_applicable or not_requested".to_string(),
                });
            }
        } else if self.active_refusal.is_none()
            && self.usability != ProviderUsability::UsableOrUntested
        {
            return Err(ProviderStatusError::InconsistentRowState {
                id: self.id.clone(),
                detail: "authenticated row without active refusal must have usability=usable_or_untested".to_string(),
            });
        }

        if let Some(custody) = &self.custody_state {
            custody
                .validate()
                .map_err(|source| ProviderStatusError::InvalidCustodyState {
                    id: self.id.clone(),
                    source,
                })?;
        }

        if let Some(billing) = &self.billing {
            billing.validate()?;
        }

        if let Some(refusal) = &self.active_refusal {
            refusal
                .validate()
                .map_err(|source| ProviderStatusError::InvalidRefusal {
                    id: self.id.clone(),
                    source,
                })?;
            if refusal.provider_id != self.id {
                return Err(ProviderStatusError::RefusalProviderIdMismatch {
                    row_id: self.id.clone(),
                    refusal_provider_id: refusal.provider_id.clone(),
                });
            }
            if let (Some(row_ref), Some(refusal_ref)) =
                (&self.credential_ref, &refusal.credential_ref)
                && row_ref != refusal_ref
            {
                return Err(ProviderStatusError::RefusalCredentialRefMismatch {
                    row_id: self.id.clone(),
                });
            }
            if self.usability != ProviderUsability::Unusable {
                return Err(ProviderStatusError::InconsistentRowState {
                    id: self.id.clone(),
                    detail: "row with an active refusal must have usability=unusable".to_string(),
                });
            }
        }

        Ok(())
    }
}

/// Unified provider status document (`af/provider-status@9`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderStatusV9 {
    pub schema: String,
    pub exit_code: u8,
    pub usage_requested: bool,
    pub registry: ProviderRegistryStatus,
    pub providers: Vec<ProviderStatusRowV9>,
    pub found_unregistered: Vec<String>,
    pub next_action: Option<String>,
}

impl ProviderStatusV9 {
    /// Compute the canonical exit code implied by the rows and `usage_requested`:
    /// - `8` if any row is `probe_denied`,
    /// - else `4` if any row is `installation_failed` or `incompatible`,
    /// - else `6` if any row carries an `active_refusal`,
    /// - else `7` if `usage_requested` and any row has `usage.state == unavailable`,
    /// - else `0`.
    pub fn expected_exit_code(&self) -> u8 {
        if self
            .providers
            .iter()
            .any(|row| row.auth == ProviderAuthStatus::ProbeDenied)
        {
            EXIT_CODE_PROBE_DENIED
        } else if self.providers.iter().any(|row| {
            matches!(
                row.auth,
                ProviderAuthStatus::InstallationFailed | ProviderAuthStatus::Incompatible
            )
        }) {
            EXIT_CODE_CLI_UNUSABLE
        } else if self
            .providers
            .iter()
            .any(|row| row.active_refusal.is_some())
        {
            EXIT_CODE_PROVIDER_REFUSED
        } else if self.usage_requested
            && self
                .providers
                .iter()
                .any(|row| row.usage.state == ProviderUsageState::Unavailable)
        {
            EXIT_CODE_USAGE_UNAVAILABLE
        } else {
            EXIT_CODE_OK
        }
    }

    /// Validate all structural, exit-code, refusal-binding, billing, and custody invariants.
    pub fn validate(&self) -> Result<(), ProviderStatusError> {
        if self.schema != PROVIDER_STATUS_SCHEMA_V9 {
            return Err(ProviderStatusError::UnsupportedSchema {
                actual: self.schema.clone(),
            });
        }
        if let Some(path) = &self.registry.path
            && path.is_empty()
        {
            return Err(ProviderStatusError::EmptyRegistryField { field: "path" });
        }
        if let Some(warning) = &self.registry.warning
            && warning.is_empty()
        {
            return Err(ProviderStatusError::EmptyRegistryField { field: "warning" });
        }
        if self.providers.len() > MAX_STATUS_PROVIDERS {
            return Err(ProviderStatusError::TooManyProviders {
                count: self.providers.len(),
            });
        }
        if self.found_unregistered.len() > MAX_STATUS_UNREGISTERED {
            return Err(ProviderStatusError::TooManyUnregistered {
                count: self.found_unregistered.len(),
            });
        }
        if self.found_unregistered.iter().any(|entry| entry.is_empty()) {
            return Err(ProviderStatusError::EmptyUnregisteredEntry);
        }

        let expected_next_action = if self.found_unregistered.is_empty() {
            None
        } else {
            Some("af provider detect")
        };
        if self.next_action.as_deref() != expected_next_action {
            return Err(ProviderStatusError::InconsistentNextAction {
                actual: self.next_action.clone(),
                expected: expected_next_action,
            });
        }

        let mut seen_ids = BTreeSet::new();
        for row in &self.providers {
            if !seen_ids.insert(row.id.as_str()) {
                return Err(ProviderStatusError::DuplicateProviderId { id: row.id.clone() });
            }
            row.validate(self.usage_requested)?;
        }

        let expected_exit = self.expected_exit_code();
        if self.exit_code != expected_exit {
            return Err(ProviderStatusError::InconsistentExitCode {
                actual: self.exit_code,
                expected: expected_exit,
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custody::{ConcurrencyPolicy, CustodyLifecycleState};
    use crate::refusal::RefusalDetail;

    fn sample_active_row() -> ProviderStatusRowV9 {
        ProviderStatusRowV9 {
            id: "codex-shared".to_string(),
            kind: "codex".to_string(),
            registered: true,
            auth_context: None,
            credential_ref: Some(CredentialRef::vault("prod", "codex-shared").unwrap()),
            credential_codec: Some(CredentialCodecKind::CodexFileTree),
            execution_profile: Some(ExecutionProfile::AflStandard),
            auth: ProviderAuthStatus::Authenticated,
            credential: ProviderCredentialKind::Subscription,
            usability: ProviderUsability::UsableOrUntested,
            usage: ProviderUsageSummary {
                state: ProviderUsageState::Available,
                windows: vec![ProviderUsageWindow {
                    window_minutes: Some(300),
                    used_percent: 42,
                    resets_at_unix: Some(1_767_003_600),
                    reset_reported: true,
                }],
            },
            disabled_until: None,
            enable_command: None,
            custody_state: Some(CustodyProviderState {
                lifecycle: CustodyLifecycleState::Active,
                veto_gen: 2,
                revision: 5,
                wrap_gen: 3,
                active_reader_leases: 2,
                rw_writer_pending: true,
                concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                    max_concurrent_leases: 4,
                },
            }),
            billing: Some(BillingObservation {
                policy: BillingPolicyKind::Subscription,
                payer_pool: Some(PayerPool::Individual),
                purchased_credit_enabled: Some(false),
                auto_reload_enabled: Some(false),
                observed_at_utc_ms: 1_767_000_050_000,
                cutoff_utc_ms: Some(1_767_000_000_000),
                cutoff_clock_err_ms: 500,
                provider_clock_err_ms: 500,
                expires_at_utc_ms: 1_767_003_600_000,
                post_call_check_pending: false,
                mixed_balance_unresolved: false,
            }),
            active_refusal: None,
        }
    }

    fn sample_disabled_row() -> ProviderStatusRowV9 {
        ProviderStatusRowV9 {
            id: "agy-local".to_string(),
            kind: "antigravity".to_string(),
            registered: true,
            auth_context: Some("/srv/auth/agy".to_string()),
            credential_ref: Some(CredentialRef::local("agy-local").unwrap()),
            credential_codec: Some(CredentialCodecKind::LinuxSecretService),
            execution_profile: Some(ExecutionProfile::AflStandard),
            auth: ProviderAuthStatus::NotProbed,
            credential: ProviderCredentialKind::None,
            usability: ProviderUsability::Unusable,
            usage: ProviderUsageSummary {
                state: ProviderUsageState::NotApplicable,
                windows: Vec::new(),
            },
            disabled_until: Some(DisabledUntil {
                unix_seconds: 1_767_100_000,
                nanoseconds: 123_456_789,
            }),
            enable_command: Some("af provider enable agy-local".to_string()),
            custody_state: None,
            billing: None,
            active_refusal: None,
        }
    }

    #[test]
    fn status_v9_validates_active_usage_windows_disabled_until_and_rw_writer_pending() {
        let status = ProviderStatusV9 {
            schema: PROVIDER_STATUS_SCHEMA_V9.to_string(),
            exit_code: EXIT_CODE_OK,
            usage_requested: true,
            registry: ProviderRegistryStatus {
                path: Some("/etc/af/providers.toml".to_string()),
                warning: None,
            },
            providers: vec![sample_active_row(), sample_disabled_row()],
            found_unregistered: Vec::new(),
            next_action: None,
        };
        assert!(status.validate().is_ok());

        let encoded = serde_json::to_string(&status).unwrap();
        assert!(!encoded.contains("account_id"));
        let decoded: ProviderStatusV9 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, status);
    }

    #[test]
    fn status_v9_rejects_account_id_on_billing_observation_and_enforces_exit_code_and_refusal_id() {
        let billing_with_account_id = r#"{
            "policy": "subscription",
            "payer_pool": "family_pool",
            "observed_at_utc_ms": 1767000050000,
            "cutoff_clock_err_ms": 100,
            "provider_clock_err_ms": 100,
            "expires_at_utc_ms": 1767003600000,
            "post_call_check_pending": false,
            "mixed_balance_unresolved": false,
            "account_id": "acct-forbidden"
        }"#;
        assert!(serde_json::from_str::<BillingObservation>(billing_with_account_id).is_err());

        // Refusal naming a different provider ID must be refused.
        let mut bad_refusal_row = sample_active_row();
        bad_refusal_row.usability = ProviderUsability::Unusable;
        bad_refusal_row.active_refusal = Some(SharedProviderRefusalV1::new(
            "other-provider",
            RefusalDetail::Revoked,
        ));
        let bad_refusal_status = ProviderStatusV9 {
            schema: PROVIDER_STATUS_SCHEMA_V9.to_string(),
            exit_code: EXIT_CODE_PROVIDER_REFUSED,
            usage_requested: true,
            registry: ProviderRegistryStatus {
                path: None,
                warning: None,
            },
            providers: vec![bad_refusal_row],
            found_unregistered: Vec::new(),
            next_action: None,
        };
        assert!(matches!(
            bad_refusal_status.validate(),
            Err(ProviderStatusError::RefusalProviderIdMismatch { .. })
        ));

        // Refused row with exit_code 0 must be refused; exit_code 6 succeeds.
        let mut refused_row = sample_active_row();
        refused_row.usability = ProviderUsability::Unusable;
        refused_row.active_refusal = Some(
            SharedProviderRefusalV1::new("codex-shared", RefusalDetail::Draining)
                .with_credential_ref(CredentialRef::vault("prod", "codex-shared").unwrap()),
        );
        let mut refused_status = ProviderStatusV9 {
            schema: PROVIDER_STATUS_SCHEMA_V9.to_string(),
            exit_code: EXIT_CODE_OK,
            usage_requested: true,
            registry: ProviderRegistryStatus {
                path: None,
                warning: None,
            },
            providers: vec![refused_row],
            found_unregistered: Vec::new(),
            next_action: None,
        };
        assert_eq!(
            refused_status.validate(),
            Err(ProviderStatusError::InconsistentExitCode {
                actual: EXIT_CODE_OK,
                expected: EXIT_CODE_PROVIDER_REFUSED,
            })
        );
        refused_status.exit_code = EXIT_CODE_PROVIDER_REFUSED;
        assert!(refused_status.validate().is_ok());

        // ProbeDenied row requires exit_code 8 (outranking refused rows).
        let mut denied_row = sample_disabled_row();
        denied_row.id = "claude-host".to_string();
        denied_row.kind = "claude".to_string();
        denied_row.disabled_until = None;
        denied_row.enable_command = None;
        denied_row.auth = ProviderAuthStatus::ProbeDenied;
        refused_status.providers.push(denied_row);
        assert_eq!(
            refused_status.validate(),
            Err(ProviderStatusError::InconsistentExitCode {
                actual: EXIT_CODE_PROVIDER_REFUSED,
                expected: EXIT_CODE_PROBE_DENIED,
            })
        );
        refused_status.exit_code = EXIT_CODE_PROBE_DENIED;
        assert!(refused_status.validate().is_ok());
    }

    #[test]
    fn status_v9_rejects_maintenance_active_with_active_readers() {
        let mut row = sample_active_row();
        row.custody_state = Some(CustodyProviderState {
            lifecycle: CustodyLifecycleState::MaintenanceActive,
            veto_gen: 2,
            revision: 5,
            wrap_gen: 3,
            active_reader_leases: 1,
            rw_writer_pending: true,
            concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                max_concurrent_leases: 4,
            },
        });
        let status = ProviderStatusV9 {
            schema: PROVIDER_STATUS_SCHEMA_V9.to_string(),
            exit_code: EXIT_CODE_OK,
            usage_requested: true,
            registry: ProviderRegistryStatus {
                path: None,
                warning: None,
            },
            providers: vec![row],
            found_unregistered: Vec::new(),
            next_action: None,
        };
        assert!(matches!(
            status.validate(),
            Err(ProviderStatusError::InvalidCustodyState {
                source: CustodyStateError::ExclusiveStateHasActiveReaders {
                    state: "maintenance_active",
                    active: 1,
                },
                ..
            })
        ));
    }
}
