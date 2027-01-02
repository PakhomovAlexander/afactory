//! Pure custody domain primitives shared across provider interfaces and contracts.
//!
//! All types here are synchronous, dependency-neutral, and free of Telemetry or I/O authority.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Maximum byte length of a single `<context>` or `<alias>` segment inside a [`CredentialRef`].
pub const MAX_CREDENTIAL_SEGMENT_LEN: usize = 64;

/// Validation error returned when parsing or constructing a [`CredentialRef`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CredentialRefError {
    #[error("credential reference must start with `vault:` or `local:`")]
    MissingOrUnknownScheme,
    #[error("vault credential reference must have exact `vault:<context>/<alias>` structure")]
    InvalidVaultStructure,
    #[error("local credential reference must have exact `local:<alias>` structure without `/`")]
    InvalidLocalStructure,
    #[error(
        "credential reference {part} `{value}` is empty or exceeds {MAX_CREDENTIAL_SEGMENT_LEN} bytes"
    )]
    InvalidSegmentLength { part: &'static str, value: String },
    #[error("credential reference {part} `{value}` contains path traversal or invalid characters")]
    InvalidSegmentCharacters { part: &'static str, value: String },
}

/// Funding and custody boundary scheme of a [`CredentialRef`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialScheme {
    Vault,
    Local,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CredentialRefInner {
    Vault { context: String, alias: String },
    Local { alias: String },
}

/// Strict validated credential reference URI accepting ONLY `vault:<context>/<alias>`
/// or `local:<alias>`.
///
/// Inner fields are encapsulated behind validated constructors and accessors so Rust code
/// and serde deserialization can never bypass the URI grammar.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CredentialRef(CredentialRefInner);

impl CredentialRef {
    /// Parse a strict `vault:<context>/<alias>` or `local:<alias>` URI.
    pub fn parse(raw: &str) -> Result<Self, CredentialRefError> {
        if let Some(rest) = raw.strip_prefix("vault:") {
            let Some((context, alias)) = rest.split_once('/') else {
                return Err(CredentialRefError::InvalidVaultStructure);
            };
            if alias.contains('/') {
                return Err(CredentialRefError::InvalidVaultStructure);
            }
            Self::vault(context, alias)
        } else if let Some(alias) = raw.strip_prefix("local:") {
            if alias.contains('/') {
                return Err(CredentialRefError::InvalidLocalStructure);
            }
            Self::local(alias)
        } else {
            Err(CredentialRefError::MissingOrUnknownScheme)
        }
    }

    /// Construct a validated `vault:<context>/<alias>` reference.
    pub fn vault(
        context: impl Into<String>,
        alias: impl Into<String>,
    ) -> Result<Self, CredentialRefError> {
        let context = context.into();
        let alias = alias.into();
        validate_segment("context", &context)?;
        validate_segment("alias", &alias)?;
        Ok(Self(CredentialRefInner::Vault { context, alias }))
    }

    /// Construct a validated `local:<alias>` reference.
    pub fn local(alias: impl Into<String>) -> Result<Self, CredentialRefError> {
        let alias = alias.into();
        validate_segment("alias", &alias)?;
        Ok(Self(CredentialRefInner::Local { alias }))
    }

    /// Return whether this reference addresses a shared vault credential or a host-local one.
    pub fn scheme(&self) -> CredentialScheme {
        match &self.0 {
            CredentialRefInner::Vault { .. } => CredentialScheme::Vault,
            CredentialRefInner::Local { .. } => CredentialScheme::Local,
        }
    }

    /// Returns `true` iff this reference uses the `vault:` scheme.
    pub fn is_vault(&self) -> bool {
        self.scheme() == CredentialScheme::Vault
    }

    /// Returns `true` iff this reference uses the `local:` scheme.
    pub fn is_local(&self) -> bool {
        self.scheme() == CredentialScheme::Local
    }

    /// Returns `Some((context, alias))` for `vault:` references and `None` for `local:`.
    pub fn vault_parts(&self) -> Option<(&str, &str)> {
        match &self.0 {
            CredentialRefInner::Vault { context, alias } => {
                Some((context.as_str(), alias.as_str()))
            }
            CredentialRefInner::Local { .. } => None,
        }
    }

    /// Returns `Some(context)` for `vault:` references and `None` for `local:`.
    pub fn context(&self) -> Option<&str> {
        match &self.0 {
            CredentialRefInner::Vault { context, .. } => Some(context.as_str()),
            CredentialRefInner::Local { .. } => None,
        }
    }

    /// Returns the validated `<alias>` segment for both `vault:` and `local:` references.
    pub fn alias(&self) -> &str {
        match &self.0 {
            CredentialRefInner::Vault { alias, .. } | CredentialRefInner::Local { alias } => {
                alias.as_str()
            }
        }
    }

    /// Format the canonical URI spelling (`vault:<context>/<alias>` or `local:<alias>`).
    pub fn as_uri(&self) -> String {
        self.to_string()
    }
}

fn validate_segment(part: &'static str, value: &str) -> Result<(), CredentialRefError> {
    if value.is_empty() || value.len() > MAX_CREDENTIAL_SEGMENT_LEN {
        return Err(CredentialRefError::InvalidSegmentLength {
            part,
            value: value.to_string(),
        });
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || bytes.last().is_some_and(|&b| b == b'.')
        || value.contains("..")
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(CredentialRefError::InvalidSegmentCharacters {
            part,
            value: value.to_string(),
        });
    }
    Ok(())
}

impl fmt::Display for CredentialRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            CredentialRefInner::Vault { context, alias } => write!(f, "vault:{context}/{alias}"),
            CredentialRefInner::Local { alias } => write!(f, "local:{alias}"),
        }
    }
}

impl FromStr for CredentialRef {
    type Err = CredentialRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for CredentialRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.as_uri())
    }
}

impl<'de> Deserialize<'de> for CredentialRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Native credential materialization codec used by stock unmodified provider CLIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialCodecKind {
    CodexFileTree,
    LinuxSecretService,
    OAuthFileTree,
    OpaqueBearer,
}

impl CredentialCodecKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CodexFileTree => "codex_file_tree",
            Self::LinuxSecretService => "linux_secret_service",
            Self::OAuthFileTree => "oauth_file_tree",
            Self::OpaqueBearer => "opaque_bearer",
        }
    }
}

impl fmt::Display for CredentialCodecKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Requested execution funding/fencing profile for a provider invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionProfile {
    AflStandard,
    BoundedDistributedHardCap,
}

impl ExecutionProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AflStandard => "afl_standard",
            Self::BoundedDistributedHardCap => "bounded_distributed_hard_cap",
        }
    }
}

impl fmt::Display for ExecutionProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Billing model classification for fail-closed hard-cap and billing-drift evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingPolicyKind {
    /// Subscription plan / CLI quota (cannot prove distributed per-request hard caps).
    Subscription,
    /// Metered pay-as-you-go API billing.
    MeteredApi,
    /// Prepaid or purchased credit balance without subscription mixing.
    PrepaidCredit,
    /// Mixed subscription quota plus purchased credit or auto-reload balance.
    MixedSubscriptionAndCredit,
    /// Unresolved or unverified billing policy (fails closed).
    Unknown,
}

impl BillingPolicyKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::MeteredApi => "metered_api",
            Self::PrepaidCredit => "prepaid_credit",
            Self::MixedSubscriptionAndCredit => "mixed_subscription_and_credit",
            Self::Unknown => "unknown",
        }
    }

    /// Returns `true` only for billing policies that can enforce bounded distributed hard caps.
    pub const fn supports_bounded_distributed_hard_cap(self) -> bool {
        matches!(self, Self::MeteredApi | Self::PrepaidCredit)
    }
}

impl fmt::Display for BillingPolicyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Payer pool classification for Antigravity and multi-seat billing observation pinning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayerPool {
    Individual,
    FamilyPool,
}

impl PayerPool {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Individual => "individual",
            Self::FamilyPool => "family_pool",
        }
    }
}

impl fmt::Display for PayerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validation errors for custody concurrency policy and provider state transitions.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CustodyStateError {
    #[error("bounded_shared_read requires max_concurrent_leases >= 1")]
    ZeroMaxConcurrentLeases,
    #[error("active_reader_leases ({active}) exceeds configured concurrency cap ({max})")]
    ActiveReadersExceedCap { active: u16, max: u16 },
    #[error("exclusive state `{state}` requires active_reader_leases == 0 (found {active})")]
    ExclusiveStateHasActiveReaders { state: &'static str, active: u16 },
}

/// RW lease concurrency policy for a custodied provider registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConcurrencyPolicy {
    StrictSerial,
    BoundedSharedRead { max_concurrent_leases: u16 },
}

impl ConcurrencyPolicy {
    /// Validate concurrency bounds.
    pub fn validate(&self) -> Result<(), CustodyStateError> {
        match *self {
            Self::StrictSerial => Ok(()),
            Self::BoundedSharedRead {
                max_concurrent_leases,
            } => {
                if max_concurrent_leases == 0 {
                    return Err(CustodyStateError::ZeroMaxConcurrentLeases);
                }
                Ok(())
            }
        }
    }

    /// Maximum concurrent reader leases permitted by this policy.
    pub const fn max_concurrent_leases(self) -> u16 {
        match self {
            Self::StrictSerial => 1,
            Self::BoundedSharedRead {
                max_concurrent_leases,
            } => max_concurrent_leases,
        }
    }
}

/// Custody lifecycle state persisted under `/providers/<id>/state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustodyLifecycleState {
    Active,
    MaintenanceActive,
    BillingHold,
    ReconciliationRequired,
    LoginPending,
    ReauthRequired,
    VetoDraining,
    Revoked,
}

impl CustodyLifecycleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::MaintenanceActive => "maintenance_active",
            Self::BillingHold => "billing_hold",
            Self::ReconciliationRequired => "reconciliation_required",
            Self::LoginPending => "login_pending",
            Self::ReauthRequired => "reauth_required",
            Self::VetoDraining => "veto_draining",
            Self::Revoked => "revoked",
        }
    }
}

impl fmt::Display for CustodyLifecycleState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Projected custody coordination state for one registered provider.
///
/// `rw_writer_pending` is strictly separated from `CustodyLifecycleState::VetoDraining` so
/// routine RW writer queuing gates only new admissions without blocking already-accepted
/// readers or exclusive maintenance unsealing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustodyProviderState {
    pub lifecycle: CustodyLifecycleState,
    pub veto_gen: u64,
    pub revision: u64,
    pub wrap_gen: u64,
    pub active_reader_leases: u16,
    pub rw_writer_pending: bool,
    pub concurrency_policy: ConcurrencyPolicy,
}

impl CustodyProviderState {
    /// Validate invariants on provider custody state:
    /// - `concurrency_policy` must be valid (`max_concurrent_leases >= 1`),
    /// - `active_reader_leases` must not exceed the configured concurrency cap,
    /// - exclusive `MaintenanceActive` (and terminal `Revoked`) require `active_reader_leases == 0`,
    /// - `rw_writer_pending == true` with `active_reader_leases > 0` remains valid while accepted
    ///   readers finish under non-exclusive states such as `Active`.
    pub fn validate(&self) -> Result<(), CustodyStateError> {
        self.concurrency_policy.validate()?;
        let max_leases = self.concurrency_policy.max_concurrent_leases();
        if self.active_reader_leases > max_leases {
            return Err(CustodyStateError::ActiveReadersExceedCap {
                active: self.active_reader_leases,
                max: max_leases,
            });
        }
        if matches!(
            self.lifecycle,
            CustodyLifecycleState::MaintenanceActive | CustodyLifecycleState::Revoked
        ) && self.active_reader_leases > 0
        {
            return Err(CustodyStateError::ExclusiveStateHasActiveReaders {
                state: self.lifecycle.as_str(),
                active: self.active_reader_leases,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_ref_accepts_strict_vault_and_local_uris() {
        let vault = CredentialRef::parse("vault:prod-us_1/codex-shared.1").unwrap();
        assert!(vault.is_vault());
        assert!(!vault.is_local());
        assert_eq!(vault.scheme(), CredentialScheme::Vault);
        assert_eq!(vault.context(), Some("prod-us_1"));
        assert_eq!(vault.alias(), "codex-shared.1");
        assert_eq!(vault.vault_parts(), Some(("prod-us_1", "codex-shared.1")));
        assert_eq!(vault.as_uri(), "vault:prod-us_1/codex-shared.1");

        let local = CredentialRef::parse("local:codex_main-0").unwrap();
        assert!(local.is_local());
        assert!(!local.is_vault());
        assert_eq!(local.scheme(), CredentialScheme::Local);
        assert_eq!(local.context(), None);
        assert_eq!(local.alias(), "codex_main-0");
        assert_eq!(local.vault_parts(), None);
        assert_eq!(local.as_uri(), "local:codex_main-0");

        let json = serde_json::to_string(&vault).unwrap();
        assert_eq!(json, "\"vault:prod-us_1/codex-shared.1\"");
        let parsed: CredentialRef = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, vault);
    }

    #[test]
    fn credential_ref_rejects_bare_strings_traversal_and_invalid_chars() {
        let long_seg = "a".repeat(MAX_CREDENTIAL_SEGMENT_LEN + 1);
        let long_local = format!("local:{long_seg}");
        let long_vault_ctx = format!("vault:{long_seg}/alias");
        let long_vault_alias = format!("vault:ctx/{long_seg}");

        for invalid in [
            "",
            "codex-main",
            "prod/codex-main",
            "file:codex-main",
            "VAULT:prod/codex",
            "LOCAL:codex",
            "vault:",
            "vault:prod",
            "vault:prod/",
            "vault:/codex",
            "vault:prod/codex/extra",
            "vault:../prod/codex",
            "vault:prod/..",
            "vault:./prod",
            "vault:prod/.",
            "vault:prod/a..b",
            "vault:prod./alias",
            "vault:.prod/alias",
            "vault:-prod/alias",
            "vault:_prod/alias",
            "vault:prod/alias.",
            "vault:prod/alias name",
            "vault:prod/alias\n",
            "vault:prod/alias\\x",
            "vault:prod/alias%2e%2e",
            "vault:prod/café",
            "local:",
            "local:.",
            "local:..",
            "local:../etc",
            "local:a/b",
            "local:a\\b",
            "local:a..b",
            "local:.hidden",
            "local:trailing.",
            "local:-dash",
            "local:with space",
            "local:with:colon",
            "local:with?query",
            "local:with#frag",
            "local:with\0null",
            long_local.as_str(),
            long_vault_ctx.as_str(),
            long_vault_alias.as_str(),
        ] {
            assert!(
                CredentialRef::parse(invalid).is_err(),
                "expected rejection for `{invalid:?}`"
            );
            let encoded = serde_json::to_string(invalid).unwrap();
            assert!(
                serde_json::from_str::<CredentialRef>(&encoded).is_err(),
                "expected serde rejection for `{invalid:?}`"
            );
        }

        assert!(CredentialRef::vault("..", "alias").is_err());
        assert!(CredentialRef::vault("ctx", "../alias").is_err());
        assert!(CredentialRef::local("..").is_err());
        assert!(CredentialRef::local("ctx/alias").is_err());
    }

    #[test]
    fn custody_provider_state_rejects_maintenance_with_readers_and_accepts_rw_writer_pending() {
        let maintenance_with_readers = CustodyProviderState {
            lifecycle: CustodyLifecycleState::MaintenanceActive,
            veto_gen: 1,
            revision: 3,
            wrap_gen: 2,
            active_reader_leases: 1,
            rw_writer_pending: true,
            concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                max_concurrent_leases: 4,
            },
        };
        assert_eq!(
            maintenance_with_readers.validate(),
            Err(CustodyStateError::ExclusiveStateHasActiveReaders {
                state: "maintenance_active",
                active: 1,
            })
        );

        let maintenance_idle = CustodyProviderState {
            active_reader_leases: 0,
            ..maintenance_with_readers.clone()
        };
        assert!(maintenance_idle.validate().is_ok());

        let writer_pending_with_readers = CustodyProviderState {
            lifecycle: CustodyLifecycleState::Active,
            veto_gen: 1,
            revision: 3,
            wrap_gen: 2,
            active_reader_leases: 3,
            rw_writer_pending: true,
            concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                max_concurrent_leases: 4,
            },
        };
        assert!(writer_pending_with_readers.validate().is_ok());

        let revoked_with_readers = CustodyProviderState {
            lifecycle: CustodyLifecycleState::Revoked,
            active_reader_leases: 1,
            ..writer_pending_with_readers.clone()
        };
        assert!(matches!(
            revoked_with_readers.validate(),
            Err(CustodyStateError::ExclusiveStateHasActiveReaders {
                state: "revoked",
                active: 1
            })
        ));

        let zero_cap = CustodyProviderState {
            concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                max_concurrent_leases: 0,
            },
            active_reader_leases: 0,
            ..writer_pending_with_readers
        };
        assert_eq!(
            zero_cap.validate(),
            Err(CustodyStateError::ZeroMaxConcurrentLeases)
        );
    }
}
