//! Versioned wire contracts for unified provider shared credential custody and
//! `afl/remote-worker-dispatch@2`.
//!
//! All contracts follow ADR-0145 (strict version tags, `deny_unknown_fields`, fail-closed
//! validation) and I-JSON / RFC 8785 canonical JSON admission including rejecting floats such as
//! `1e16` that would format as integers outside `[-(2^53-1), 2^53-1]`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use af_provider_api::{
    BillingObservation, BillingPolicyKind, CredentialRef, ExecutionProfile, PayerPool,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::canonical_json::{CanonicalError, canonicalize};
use crate::is_digest;
use crate::json::{NumericDomainError, SAFE_INTEGER_MAX, admit};

/// Versioned wire schema tags for custody contracts and remote worker dispatch v2.
pub const CALL_ARM_REQUEST_SCHEMA_V1: &str = "af/custody-call-arm-request@1";
pub const CALL_ACCEPT_TICKET_SCHEMA_V1: &str = "af/custody-call-accept-ticket@1";
pub const SHARE_ACCEPT_TICKET_SCHEMA_V1: &str = "af/custody-share-accept-ticket@1";
pub const BILLING_OBSERVATION_RECORD_SCHEMA_V1: &str = "af/custody-billing-observation@1";
pub const STORE_EPOCH_RECORD_SCHEMA_V1: &str = "af/custody-store-epoch@1";
pub const CHECKPOINT_CONFIRMED_REQUEST_SCHEMA_V1: &str = "af/custody-checkpoint-confirmed@1";
pub const REHYDRATE_RESULT_REQUEST_SCHEMA_V1: &str = "af/custody-rehydrate-result@1";
pub const REMOTE_WORKER_DISPATCH_SCHEMA_V2: &str = "afl/remote-worker-dispatch@2";

/// Minimum threshold share tickets required for 2-of-3 Shamir reconstruction.
pub const MIN_SHARE_TICKETS: usize = 2;
/// Maximum active Custodians permitted in a `CallAcceptTicket`.
pub const MAX_SHARE_TICKETS: usize = 4;

/// Validation and canonicalization errors for provider custody contracts.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderCustodyContractError {
    #[error("unsupported schema `{actual}`; expected `{expected}`")]
    UnsupportedSchema {
        expected: &'static str,
        actual: String,
    },
    #[error("field `{field}` must not be empty")]
    EmptyField { field: &'static str },
    #[error("field `{field}` contains invalid path or identifier characters")]
    InvalidIdentifier { field: &'static str },
    #[error("field `{field}` must be a canonical `sha256:<64-lowercase-hex>` digest")]
    InvalidDigest { field: &'static str },
    #[error("field `{field}` must be >= 1 (got {value})")]
    MustBePositive { field: &'static str, value: u64 },
    #[error("field `{field}` value {value} exceeds I-JSON safe integer maximum {SAFE_INTEGER_MAX}")]
    IntegerOutOfSafeRange { field: &'static str, value: u64 },
    #[error("field `{field}` requires a `vault:` credential reference (got `{actual}`)")]
    VaultCredentialRefRequired { field: &'static str, actual: String },
    #[error("`custody_call_arm_id` requires an explicit `vault:` `credential_ref`")]
    MissingVaultCredentialRefForCallArm,
    #[error(
        "ticket monotonic_budget_ms ({ticket_budget_ms}) exceeds arm requested_budget_ms ({requested_budget_ms})"
    )]
    BudgetExceedsRequestedArm {
        ticket_budget_ms: u64,
        requested_budget_ms: u64,
    },
    #[error("ticket field `{field}` disagrees with bound CallArmRequest")]
    ArmBindingMismatch { field: &'static str },
    #[error(
        "share_tickets count {count} outside valid threshold range {MIN_SHARE_TICKETS}..={MAX_SHARE_TICKETS}"
    )]
    InvalidShareTicketCount { count: usize },
    #[error("duplicate custodian_id `{custodian_id}` in share_tickets")]
    DuplicateCustodian { custodian_id: String },
    #[error(
        "share ticket for custodian `{custodian_id}` disagrees with CallAcceptTicket `{field}`"
    )]
    ShareTicketMismatch {
        custodian_id: String,
        field: &'static str,
    },
    #[error("timestamp ordering violated: {detail}")]
    InvalidTimestampOrder { detail: &'static str },
    #[error("billing observation is not strictly post-cutoff within clock error bounds")]
    BillingObservationNotPostCutoff,
    #[error("store epoch state `{state:?}` requires a checkpoint_digest")]
    MissingCheckpointDigest { state: StoreEpochState },
    #[error("JSON numeric domain violation at `{pointer}`: {detail}")]
    InvalidJsonNumber { pointer: String, detail: String },
    #[error("canonical JSON encoding failed: {0}")]
    CanonicalEncoding(String),
    #[error("JSON serialization failed: {0}")]
    Serialization(String),
}

impl From<NumericDomainError> for ProviderCustodyContractError {
    fn from(error: NumericDomainError) -> Self {
        Self::InvalidJsonNumber {
            pointer: if error.pointer.is_empty() {
                "/".to_string()
            } else {
                error.pointer.clone()
            },
            detail: error.to_string(),
        }
    }
}

impl From<CanonicalError> for ProviderCustodyContractError {
    fn from(error: CanonicalError) -> Self {
        Self::CanonicalEncoding(error.to_string())
    }
}

/// Admit a JSON value against strict I-JSON and RFC 8785 custody numeric rules.
///
/// In addition to [`crate::json::admit`], this explicitly rejects IEEE-754 floats such as `1e16`
/// or `9007199254740992.0` that have zero fractional part and magnitude strictly above
/// `SAFE_INTEGER_MAX` (`2^53 - 1`), because RFC 8785 / `canonical_json` formats them as bare
/// integers outside the interoperable safe integer range.
pub fn admit_custody_json(value: &Value) -> Result<(), ProviderCustodyContractError> {
    admit(value)?;
    let mut pointer = String::new();
    check_custody_numbers(value, &mut pointer)
}

fn check_custody_numbers(
    value: &Value,
    pointer: &mut String,
) -> Result<(), ProviderCustodyContractError> {
    match value {
        Value::Number(n) => {
            if n.as_i64().is_none() && n.as_u64().is_none() {
                let ptr = if pointer.is_empty() {
                    "/".to_string()
                } else {
                    pointer.clone()
                };
                let f =
                    n.as_f64()
                        .ok_or_else(|| ProviderCustodyContractError::InvalidJsonNumber {
                            pointer: ptr.clone(),
                            detail: format!("{n}: non-representable float"),
                        })?;
                if !f.is_finite() {
                    return Err(ProviderCustodyContractError::InvalidJsonNumber {
                        pointer: ptr,
                        detail: format!("{n}: non-finite number"),
                    });
                }
                if f == 0.0 && f.is_sign_negative() {
                    return Err(ProviderCustodyContractError::InvalidJsonNumber {
                        pointer: ptr,
                        detail: "negative zero".to_string(),
                    });
                }
                let mag = f.abs();
                if f.fract() == 0.0 && mag > SAFE_INTEGER_MAX as f64 {
                    return Err(ProviderCustodyContractError::InvalidJsonNumber {
                        pointer: ptr,
                        detail: format!(
                            "{n}: float serializes as integer outside safe range [-(2^53-1), 2^53-1]"
                        ),
                    });
                }
                if f != 0.0 && !(1e-6..1e21).contains(&mag) {
                    return Err(ProviderCustodyContractError::InvalidJsonNumber {
                        pointer: ptr,
                        detail: format!(
                            "{n}: float outside canonical non-exponential range [1e-6, 1e21)"
                        ),
                    });
                }
            }
            Ok(())
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mark = pointer.len();
                pointer.push('/');
                write!(pointer, "{index}").expect("formatting JSON pointer cannot fail");
                check_custody_numbers(item, pointer)?;
                pointer.truncate(mark);
            }
            Ok(())
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                let mark = pointer.len();
                pointer.push('/');
                append_pointer_token(key, pointer);
                check_custody_numbers(field, pointer)?;
                pointer.truncate(mark);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn append_pointer_token(key: &str, pointer: &mut String) {
    let mut start = 0;
    for (index, byte) in key.bytes().enumerate() {
        let escaped = match byte {
            b'~' => "~0",
            b'/' => "~1",
            _ => continue,
        };
        pointer.push_str(&key[start..index]);
        pointer.push_str(escaped);
        start = index + 1;
    }
    pointer.push_str(&key[start..]);
}

/// Serialize any contract struct to RFC 8785 canonical JSON bytes after strict numeric admission.
pub fn to_canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ProviderCustodyContractError> {
    let json = serde_json::to_value(value)
        .map_err(|error| ProviderCustodyContractError::Serialization(error.to_string()))?;
    admit_custody_json(&json)?;
    Ok(canonicalize(&json)?)
}

/// Compute the canonical `sha256:<64-lowercase-hex>` digest of a custody contract struct.
pub fn canonical_digest<T: Serialize>(value: &T) -> Result<String, ProviderCustodyContractError> {
    let bytes = to_canonical_json(value)?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in digest {
        write!(&mut out, "{byte:02x}").expect("writing hex to String cannot fail");
    }
    Ok(out)
}

fn require_non_empty(field: &'static str, value: &str) -> Result<(), ProviderCustodyContractError> {
    if value.trim().is_empty() {
        return Err(ProviderCustodyContractError::EmptyField { field });
    }
    Ok(())
}

fn require_path_safe_id(
    field: &'static str,
    value: &str,
) -> Result<(), ProviderCustodyContractError> {
    require_non_empty(field, value)?;
    let bytes = value.as_bytes();
    if bytes.len() > 128
        || !bytes[0].is_ascii_alphanumeric()
        || value.contains("..")
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ProviderCustodyContractError::InvalidIdentifier { field });
    }
    Ok(())
}

fn require_safe_u64(field: &'static str, value: u64) -> Result<(), ProviderCustodyContractError> {
    if value > SAFE_INTEGER_MAX as u64 {
        return Err(ProviderCustodyContractError::IntegerOutOfSafeRange { field, value });
    }
    Ok(())
}

fn require_positive_safe_u64(
    field: &'static str,
    value: u64,
) -> Result<(), ProviderCustodyContractError> {
    if value == 0 {
        return Err(ProviderCustodyContractError::MustBePositive { field, value });
    }
    require_safe_u64(field, value)
}

fn require_vault_ref(
    field: &'static str,
    cred: &CredentialRef,
) -> Result<(), ProviderCustodyContractError> {
    if !cred.is_vault() {
        return Err(ProviderCustodyContractError::VaultCredentialRefRequired {
            field,
            actual: cred.as_uri(),
        });
    }
    Ok(())
}

/// Authenticated `CALL_ARM` request sent by `Capability::ProviderRunner` before `CALL_ACCEPT`.
///
/// Binds `(runner_id, runner_ephemeral_hpke_pubkey, lease_id)` to a `vault:` credential and
/// requested execution budget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallArmRequest {
    pub schema: String,
    pub call_arm_id: String,
    pub provider_id: String,
    pub credential_ref: CredentialRef,
    pub runner_id: String,
    pub runner_ephemeral_hpke_pubkey: String,
    pub lease_id: String,
    pub run_id: String,
    pub grant_id: String,
    pub execution_profile: ExecutionProfile,
    pub requested_budget_ms: u64,
    pub idempotency_key: String,
}

impl CallArmRequest {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != CALL_ARM_REQUEST_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: CALL_ARM_REQUEST_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_non_empty("call_arm_id", &self.call_arm_id)?;
        require_non_empty("provider_id", &self.provider_id)?;
        require_vault_ref("credential_ref", &self.credential_ref)?;
        require_non_empty("runner_id", &self.runner_id)?;
        require_non_empty(
            "runner_ephemeral_hpke_pubkey",
            &self.runner_ephemeral_hpke_pubkey,
        )?;
        require_non_empty("lease_id", &self.lease_id)?;
        require_non_empty("run_id", &self.run_id)?;
        require_non_empty("grant_id", &self.grant_id)?;
        require_positive_safe_u64("requested_budget_ms", self.requested_budget_ms)?;
        require_non_empty("idempotency_key", &self.idempotency_key)?;
        Ok(())
    }
}

/// One-use Custodian share redemption ticket minted directly to the authenticated `ProviderRunner`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShareAcceptTicket {
    pub schema: String,
    pub share_ticket_id: String,
    pub call_arm_id: String,
    pub custodian_id: String,
    pub credential_ref: CredentialRef,
    pub runner_id: String,
    pub runner_ephemeral_hpke_pubkey: String,
    pub lease_id: String,
    pub revision: u64,
    pub wrap_gen: u64,
    pub veto_gen: u64,
    pub expires_at_utc_ms: u64,
    pub nonce: String,
    pub controller_signature: String,
}

impl ShareAcceptTicket {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != SHARE_ACCEPT_TICKET_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: SHARE_ACCEPT_TICKET_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_non_empty("share_ticket_id", &self.share_ticket_id)?;
        require_non_empty("call_arm_id", &self.call_arm_id)?;
        require_non_empty("custodian_id", &self.custodian_id)?;
        require_vault_ref("credential_ref", &self.credential_ref)?;
        require_non_empty("runner_id", &self.runner_id)?;
        require_non_empty(
            "runner_ephemeral_hpke_pubkey",
            &self.runner_ephemeral_hpke_pubkey,
        )?;
        require_non_empty("lease_id", &self.lease_id)?;
        require_positive_safe_u64("revision", self.revision)?;
        require_positive_safe_u64("wrap_gen", self.wrap_gen)?;
        require_safe_u64("veto_gen", self.veto_gen)?;
        require_positive_safe_u64("expires_at_utc_ms", self.expires_at_utc_ms)?;
        require_non_empty("nonce", &self.nonce)?;
        require_non_empty("controller_signature", &self.controller_signature)?;
        Ok(())
    }
}

/// Controller-minted `CALL_ACCEPT` ticket granting threshold share redemption to one armed runner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallAcceptTicket {
    pub schema: String,
    pub ticket_id: String,
    pub call_arm_id: String,
    pub provider_id: String,
    pub credential_ref: CredentialRef,
    pub runner_id: String,
    pub runner_ephemeral_hpke_pubkey: String,
    pub lease_id: String,
    pub revision: u64,
    pub wrap_gen: u64,
    pub veto_gen: u64,
    pub envelope_digest: String,
    pub monotonic_budget_ms: u64,
    pub issued_at_utc_ms: u64,
    pub expires_at_utc_ms: u64,
    pub share_tickets: Vec<ShareAcceptTicket>,
    pub controller_signature: String,
}

impl CallAcceptTicket {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != CALL_ACCEPT_TICKET_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: CALL_ACCEPT_TICKET_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_non_empty("ticket_id", &self.ticket_id)?;
        require_non_empty("call_arm_id", &self.call_arm_id)?;
        require_non_empty("provider_id", &self.provider_id)?;
        require_vault_ref("credential_ref", &self.credential_ref)?;
        require_non_empty("runner_id", &self.runner_id)?;
        require_non_empty(
            "runner_ephemeral_hpke_pubkey",
            &self.runner_ephemeral_hpke_pubkey,
        )?;
        require_non_empty("lease_id", &self.lease_id)?;
        require_positive_safe_u64("revision", self.revision)?;
        require_positive_safe_u64("wrap_gen", self.wrap_gen)?;
        require_safe_u64("veto_gen", self.veto_gen)?;
        if !is_digest(&self.envelope_digest) {
            return Err(ProviderCustodyContractError::InvalidDigest {
                field: "envelope_digest",
            });
        }
        require_positive_safe_u64("monotonic_budget_ms", self.monotonic_budget_ms)?;
        require_positive_safe_u64("issued_at_utc_ms", self.issued_at_utc_ms)?;
        require_positive_safe_u64("expires_at_utc_ms", self.expires_at_utc_ms)?;
        if self.expires_at_utc_ms <= self.issued_at_utc_ms {
            return Err(ProviderCustodyContractError::InvalidTimestampOrder {
                detail: "expires_at_utc_ms must strictly exceed issued_at_utc_ms",
            });
        }
        require_non_empty("controller_signature", &self.controller_signature)?;

        if !(MIN_SHARE_TICKETS..=MAX_SHARE_TICKETS).contains(&self.share_tickets.len()) {
            return Err(ProviderCustodyContractError::InvalidShareTicketCount {
                count: self.share_tickets.len(),
            });
        }
        let mut seen_custodians = BTreeSet::new();
        for share in &self.share_tickets {
            share.validate()?;
            if !seen_custodians.insert(share.custodian_id.as_str()) {
                return Err(ProviderCustodyContractError::DuplicateCustodian {
                    custodian_id: share.custodian_id.clone(),
                });
            }
            if share.call_arm_id != self.call_arm_id {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "call_arm_id",
                });
            }
            if share.credential_ref != self.credential_ref {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "credential_ref",
                });
            }
            if share.runner_id != self.runner_id {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "runner_id",
                });
            }
            if share.runner_ephemeral_hpke_pubkey != self.runner_ephemeral_hpke_pubkey {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "runner_ephemeral_hpke_pubkey",
                });
            }
            if share.lease_id != self.lease_id {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "lease_id",
                });
            }
            if share.revision != self.revision {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "revision",
                });
            }
            if share.wrap_gen != self.wrap_gen {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "wrap_gen",
                });
            }
            if share.veto_gen != self.veto_gen {
                return Err(ProviderCustodyContractError::ShareTicketMismatch {
                    custodian_id: share.custodian_id.clone(),
                    field: "veto_gen",
                });
            }
        }
        Ok(())
    }

    /// Validate that this ticket is well-formed and matches every binding of `arm`, including
    /// enforcing `monotonic_budget_ms <= arm.requested_budget_ms`.
    pub fn validate_for_arm(
        &self,
        arm: &CallArmRequest,
    ) -> Result<(), ProviderCustodyContractError> {
        arm.validate()?;
        self.validate()?;
        if self.call_arm_id != arm.call_arm_id {
            return Err(ProviderCustodyContractError::ArmBindingMismatch {
                field: "call_arm_id",
            });
        }
        if self.provider_id != arm.provider_id {
            return Err(ProviderCustodyContractError::ArmBindingMismatch {
                field: "provider_id",
            });
        }
        if self.credential_ref != arm.credential_ref {
            return Err(ProviderCustodyContractError::ArmBindingMismatch {
                field: "credential_ref",
            });
        }
        if self.runner_id != arm.runner_id {
            return Err(ProviderCustodyContractError::ArmBindingMismatch { field: "runner_id" });
        }
        if self.runner_ephemeral_hpke_pubkey != arm.runner_ephemeral_hpke_pubkey {
            return Err(ProviderCustodyContractError::ArmBindingMismatch {
                field: "runner_ephemeral_hpke_pubkey",
            });
        }
        if self.lease_id != arm.lease_id {
            return Err(ProviderCustodyContractError::ArmBindingMismatch { field: "lease_id" });
        }
        if self.monotonic_budget_ms > arm.requested_budget_ms {
            return Err(ProviderCustodyContractError::BudgetExceedsRequestedArm {
                ticket_budget_ms: self.monotonic_budget_ms,
                requested_budget_ms: arm.requested_budget_ms,
            });
        }
        Ok(())
    }
}

/// Custody-plane billing observation record persisted after `OBSERVE_BEGIN`.
///
/// Enforces skew-bounded post-cutoff ordering:
/// `provider_ts_utc_ms > cutoff_utc_ms + cutoff_clock_err_ms + provider_clock_err_ms`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingObservationRecord {
    pub schema: String,
    pub observation_id: String,
    pub provider_id: String,
    pub credential_ref: CredentialRef,
    pub observe_begin_rev: u64,
    pub billing_policy: BillingPolicyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer_pool: Option<PayerPool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purchased_credit_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reload_enabled: Option<bool>,
    pub provider_ts_utc_ms: u64,
    pub cutoff_utc_ms: u64,
    pub cutoff_clock_err_ms: u64,
    pub provider_clock_err_ms: u64,
    pub expires_at_utc_ms: u64,
    pub post_call_check_pending: bool,
    pub mixed_balance_unresolved: bool,
}

impl BillingObservationRecord {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != BILLING_OBSERVATION_RECORD_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: BILLING_OBSERVATION_RECORD_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_non_empty("observation_id", &self.observation_id)?;
        require_non_empty("provider_id", &self.provider_id)?;
        require_positive_safe_u64("observe_begin_rev", self.observe_begin_rev)?;
        if let Some(fp) = &self.account_fingerprint
            && !is_digest(fp)
        {
            return Err(ProviderCustodyContractError::InvalidDigest {
                field: "account_fingerprint",
            });
        }
        if let Some(fp) = &self.route_fingerprint
            && !is_digest(fp)
        {
            return Err(ProviderCustodyContractError::InvalidDigest {
                field: "route_fingerprint",
            });
        }
        require_positive_safe_u64("provider_ts_utc_ms", self.provider_ts_utc_ms)?;
        require_positive_safe_u64("cutoff_utc_ms", self.cutoff_utc_ms)?;
        require_safe_u64("cutoff_clock_err_ms", self.cutoff_clock_err_ms)?;
        require_safe_u64("provider_clock_err_ms", self.provider_clock_err_ms)?;
        require_positive_safe_u64("expires_at_utc_ms", self.expires_at_utc_ms)?;

        let cutoff_bound = self
            .cutoff_utc_ms
            .checked_add(self.cutoff_clock_err_ms)
            .and_then(|v| v.checked_add(self.provider_clock_err_ms));
        if cutoff_bound.is_none_or(|bound| self.provider_ts_utc_ms <= bound) {
            return Err(ProviderCustodyContractError::BillingObservationNotPostCutoff);
        }
        if self.expires_at_utc_ms <= self.provider_ts_utc_ms {
            return Err(ProviderCustodyContractError::InvalidTimestampOrder {
                detail: "expires_at_utc_ms must strictly exceed provider_ts_utc_ms",
            });
        }
        Ok(())
    }

    /// Project this custody record into an identity-free [`BillingObservation`] suitable for
    /// `ProviderStatusV9` (omitting `account_fingerprint` and `route_fingerprint`).
    pub fn to_status_projection(&self) -> BillingObservation {
        BillingObservation {
            policy: self.billing_policy,
            payer_pool: self.payer_pool,
            purchased_credit_enabled: self.purchased_credit_enabled,
            auto_reload_enabled: self.auto_reload_enabled,
            observed_at_utc_ms: self.provider_ts_utc_ms,
            cutoff_utc_ms: Some(self.cutoff_utc_ms),
            cutoff_clock_err_ms: self.cutoff_clock_err_ms,
            provider_clock_err_ms: self.provider_clock_err_ms,
            expires_at_utc_ms: self.expires_at_utc_ms,
            post_call_check_pending: self.post_call_check_pending,
            mixed_balance_unresolved: self.mixed_balance_unresolved,
        }
    }
}

/// Lifecycle state of one fenced store recovery epoch (`store-epochs/<store_id>/<run_id>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreEpochState {
    Active,
    Fenced,
    CheckpointConfirmed,
    Rehydrated,
}

/// Fenced store recovery epoch persisted at `store-epochs/<store_id>/<run_id>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreEpochRecord {
    pub schema: String,
    pub store_id: String,
    pub run_id: String,
    pub epoch: u64,
    pub fencing_token: u64,
    pub recovery_key_wrap_gen: u64,
    pub state: StoreEpochState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_digest: Option<String>,
    pub updated_at_utc_ms: u64,
}

impl StoreEpochRecord {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != STORE_EPOCH_RECORD_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: STORE_EPOCH_RECORD_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_path_safe_id("store_id", &self.store_id)?;
        require_path_safe_id("run_id", &self.run_id)?;
        require_positive_safe_u64("epoch", self.epoch)?;
        require_positive_safe_u64("fencing_token", self.fencing_token)?;
        require_positive_safe_u64("recovery_key_wrap_gen", self.recovery_key_wrap_gen)?;
        require_positive_safe_u64("updated_at_utc_ms", self.updated_at_utc_ms)?;
        match &self.checkpoint_digest {
            Some(digest) => {
                if !is_digest(digest) {
                    return Err(ProviderCustodyContractError::InvalidDigest {
                        field: "checkpoint_digest",
                    });
                }
            }
            None if matches!(
                self.state,
                StoreEpochState::CheckpointConfirmed | StoreEpochState::Rehydrated
            ) =>
            {
                return Err(ProviderCustodyContractError::MissingCheckpointDigest {
                    state: self.state,
                });
            }
            None => {}
        }
        Ok(())
    }
}

/// `CHECKPOINT_CONFIRMED` spool release gate request for uniform store recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointConfirmedRequest {
    pub schema: String,
    pub store_id: String,
    pub run_id: String,
    pub epoch: u64,
    pub fencing_token: u64,
    pub checkpoint_digest: String,
    pub spool_sequence: u64,
    pub confirmed_at_utc_ms: u64,
}

impl CheckpointConfirmedRequest {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != CHECKPOINT_CONFIRMED_REQUEST_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: CHECKPOINT_CONFIRMED_REQUEST_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_path_safe_id("store_id", &self.store_id)?;
        require_path_safe_id("run_id", &self.run_id)?;
        require_positive_safe_u64("epoch", self.epoch)?;
        require_positive_safe_u64("fencing_token", self.fencing_token)?;
        if !is_digest(&self.checkpoint_digest) {
            return Err(ProviderCustodyContractError::InvalidDigest {
                field: "checkpoint_digest",
            });
        }
        require_safe_u64("spool_sequence", self.spool_sequence)?;
        require_positive_safe_u64("confirmed_at_utc_ms", self.confirmed_at_utc_ms)?;
        Ok(())
    }
}

/// `REHYDRATE_RESULT` request using custodian-backed `(run_id, store_id)` recovery keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehydrateResultRequest {
    pub schema: String,
    pub store_id: String,
    pub run_id: String,
    pub epoch: u64,
    pub fencing_token: u64,
    pub runner_id: String,
    pub runner_ephemeral_hpke_pubkey: String,
    pub result_envelope_digest: String,
    pub idempotency_key: String,
}

impl RehydrateResultRequest {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != REHYDRATE_RESULT_REQUEST_SCHEMA_V1 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: REHYDRATE_RESULT_REQUEST_SCHEMA_V1,
                actual: self.schema.clone(),
            });
        }
        require_path_safe_id("store_id", &self.store_id)?;
        require_path_safe_id("run_id", &self.run_id)?;
        require_positive_safe_u64("epoch", self.epoch)?;
        require_positive_safe_u64("fencing_token", self.fencing_token)?;
        require_non_empty("runner_id", &self.runner_id)?;
        require_non_empty(
            "runner_ephemeral_hpke_pubkey",
            &self.runner_ephemeral_hpke_pubkey,
        )?;
        if !is_digest(&self.result_envelope_digest) {
            return Err(ProviderCustodyContractError::InvalidDigest {
                field: "result_envelope_digest",
            });
        }
        require_non_empty("idempotency_key", &self.idempotency_key)?;
        Ok(())
    }
}

/// Token and cost ceiling attached to a [`RemoteWorkerDispatchV2`] request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDispatchAllowance {
    pub tokens: u64,
    pub cost_microusd: u64,
}

impl RemoteDispatchAllowance {
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        require_safe_u64("ceiling.tokens", self.tokens)?;
        require_safe_u64("ceiling.cost_microusd", self.cost_microusd)?;
        Ok(())
    }
}

/// Versioned remote worker dispatch envelope (`afl/remote-worker-dispatch@2`).
///
/// Extends `afl/remote-worker-dispatch@1` with explicit `credential_ref`, `execution_profile`,
/// `custody_call_arm_id`, and `grant_id` fields without mutating the retired `@1` schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorkerDispatchV2 {
    pub schema: String,
    pub pool_id: String,
    pub worker_fingerprint: String,
    pub lease_id: String,
    pub adapter_digest: String,
    pub run_id: String,
    pub frame: String,
    pub idempotency_key: String,
    pub operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<CredentialRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<ExecutionProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_call_arm_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling: Option<RemoteDispatchAllowance>,
    pub timeout_ms: u64,
}

impl RemoteWorkerDispatchV2 {
    /// Validate structural, numeric-domain, and custody-binding invariants.
    ///
    /// Whenever `custody_call_arm_id` is present, it must be non-empty and `credential_ref` MUST
    /// be an explicit `vault:` reference (both `None` and `local:` references are rejected).
    pub fn validate(&self) -> Result<(), ProviderCustodyContractError> {
        if self.schema != REMOTE_WORKER_DISPATCH_SCHEMA_V2 {
            return Err(ProviderCustodyContractError::UnsupportedSchema {
                expected: REMOTE_WORKER_DISPATCH_SCHEMA_V2,
                actual: self.schema.clone(),
            });
        }
        require_non_empty("pool_id", &self.pool_id)?;
        require_non_empty("worker_fingerprint", &self.worker_fingerprint)?;
        require_non_empty("adapter_digest", &self.adapter_digest)?;
        require_non_empty("run_id", &self.run_id)?;
        require_non_empty("frame", &self.frame)?;
        require_non_empty("idempotency_key", &self.idempotency_key)?;
        require_non_empty("operation", &self.operation)?;
        if let Some(provider) = &self.provider {
            require_non_empty("provider", provider)?;
        }
        if let Some(grant_id) = &self.grant_id {
            require_non_empty("grant_id", grant_id)?;
        }
        if let Some(arm_id) = &self.custody_call_arm_id {
            require_non_empty("custody_call_arm_id", arm_id)?;
            match &self.credential_ref {
                Some(cred) if cred.is_vault() => {}
                Some(cred) => {
                    return Err(ProviderCustodyContractError::VaultCredentialRefRequired {
                        field: "credential_ref",
                        actual: cred.as_uri(),
                    });
                }
                None => {
                    return Err(ProviderCustodyContractError::MissingVaultCredentialRefForCallArm);
                }
            }
        }
        if let Some(ceiling) = &self.ceiling {
            ceiling.validate()?;
        }
        require_positive_safe_u64("timeout_ms", self.timeout_ms)?;
        admit_custody_json(&self.arguments)?;
        for tool in &self.tools {
            admit_custody_json(tool)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_provider_api::{
        ConcurrencyPolicy, CredentialCodecKind, CustodyLifecycleState, CustodyProviderState,
        DisabledUntil, EXIT_CODE_OK, PROVIDER_STATUS_SCHEMA_V9, ProviderAuthStatus,
        ProviderCredentialKind, ProviderRegistryStatus, ProviderStatusRowV9, ProviderStatusV9,
        ProviderUsability, ProviderUsageState, ProviderUsageSummary, ProviderUsageWindow,
        RefusalDetail, SharedProviderRefusalV1,
    };
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn sample_digest(ch: char) -> String {
        format!("sha256:{}", ch.to_string().repeat(64))
    }

    fn sample_arm() -> CallArmRequest {
        CallArmRequest {
            schema: CALL_ARM_REQUEST_SCHEMA_V1.to_string(),
            call_arm_id: "arm-01".to_string(),
            provider_id: "codex-shared".to_string(),
            credential_ref: CredentialRef::vault("prod", "codex-shared").unwrap(),
            runner_id: "runner-lab-1".to_string(),
            runner_ephemeral_hpke_pubkey: "hpke-pk-base64-sample-01".to_string(),
            lease_id: "lease-42".to_string(),
            run_id: "run-001".to_string(),
            grant_id: "grant-001".to_string(),
            execution_profile: ExecutionProfile::AflStandard,
            requested_budget_ms: 90_000,
            idempotency_key: "idem-arm-01".to_string(),
        }
    }

    fn sample_share(custodian_id: &str, id: &str) -> ShareAcceptTicket {
        ShareAcceptTicket {
            schema: SHARE_ACCEPT_TICKET_SCHEMA_V1.to_string(),
            share_ticket_id: id.to_string(),
            call_arm_id: "arm-01".to_string(),
            custodian_id: custodian_id.to_string(),
            credential_ref: CredentialRef::vault("prod", "codex-shared").unwrap(),
            runner_id: "runner-lab-1".to_string(),
            runner_ephemeral_hpke_pubkey: "hpke-pk-base64-sample-01".to_string(),
            lease_id: "lease-42".to_string(),
            revision: 7,
            wrap_gen: 3,
            veto_gen: 2,
            expires_at_utc_ms: 1_767_000_120_000,
            nonce: format!("nonce-{custodian_id}"),
            controller_signature: "ed25519:sig-placeholder-share".to_string(),
        }
    }

    fn sample_ticket() -> CallAcceptTicket {
        CallAcceptTicket {
            schema: CALL_ACCEPT_TICKET_SCHEMA_V1.to_string(),
            ticket_id: "ticket-01".to_string(),
            call_arm_id: "arm-01".to_string(),
            provider_id: "codex-shared".to_string(),
            credential_ref: CredentialRef::vault("prod", "codex-shared").unwrap(),
            runner_id: "runner-lab-1".to_string(),
            runner_ephemeral_hpke_pubkey: "hpke-pk-base64-sample-01".to_string(),
            lease_id: "lease-42".to_string(),
            revision: 7,
            wrap_gen: 3,
            veto_gen: 2,
            envelope_digest: sample_digest('a'),
            monotonic_budget_ms: 85_000,
            issued_at_utc_ms: 1_767_000_000_000,
            expires_at_utc_ms: 1_767_000_120_000,
            share_tickets: vec![
                sample_share("custodian-1", "st-1"),
                sample_share("custodian-2", "st-2"),
            ],
            controller_signature: "ed25519:sig-placeholder-ticket".to_string(),
        }
    }

    fn sample_billing_record() -> BillingObservationRecord {
        BillingObservationRecord {
            schema: BILLING_OBSERVATION_RECORD_SCHEMA_V1.to_string(),
            observation_id: "obs-01".to_string(),
            provider_id: "agy-shared".to_string(),
            credential_ref: CredentialRef::vault("prod", "agy-shared").unwrap(),
            observe_begin_rev: 12,
            billing_policy: BillingPolicyKind::Subscription,
            payer_pool: Some(PayerPool::FamilyPool),
            account_fingerprint: Some(sample_digest('b')),
            route_fingerprint: Some(sample_digest('c')),
            purchased_credit_enabled: Some(false),
            auto_reload_enabled: Some(false),
            provider_ts_utc_ms: 1_767_000_050_000,
            cutoff_utc_ms: 1_767_000_000_000,
            cutoff_clock_err_ms: 1_000,
            provider_clock_err_ms: 2_000,
            expires_at_utc_ms: 1_767_003_600_000,
            post_call_check_pending: false,
            mixed_balance_unresolved: false,
        }
    }

    fn sample_store_epoch() -> StoreEpochRecord {
        StoreEpochRecord {
            schema: STORE_EPOCH_RECORD_SCHEMA_V1.to_string(),
            store_id: "store-main-1".to_string(),
            run_id: "run-001".to_string(),
            epoch: 3,
            fencing_token: 9,
            recovery_key_wrap_gen: 2,
            state: StoreEpochState::CheckpointConfirmed,
            checkpoint_digest: Some(sample_digest('d')),
            updated_at_utc_ms: 1_767_000_200_000,
        }
    }

    fn sample_checkpoint_confirmed() -> CheckpointConfirmedRequest {
        CheckpointConfirmedRequest {
            schema: CHECKPOINT_CONFIRMED_REQUEST_SCHEMA_V1.to_string(),
            store_id: "store-main-1".to_string(),
            run_id: "run-001".to_string(),
            epoch: 3,
            fencing_token: 9,
            checkpoint_digest: sample_digest('d'),
            spool_sequence: 17,
            confirmed_at_utc_ms: 1_767_000_200_500,
        }
    }

    fn sample_rehydrate() -> RehydrateResultRequest {
        RehydrateResultRequest {
            schema: REHYDRATE_RESULT_REQUEST_SCHEMA_V1.to_string(),
            store_id: "store-main-1".to_string(),
            run_id: "run-001".to_string(),
            epoch: 3,
            fencing_token: 9,
            runner_id: "runner-lab-2".to_string(),
            runner_ephemeral_hpke_pubkey: "hpke-pk-base64-sample-02".to_string(),
            result_envelope_digest: sample_digest('e'),
            idempotency_key: "idem-rehydrate-01".to_string(),
        }
    }

    fn sample_dispatch_v2() -> RemoteWorkerDispatchV2 {
        RemoteWorkerDispatchV2 {
            schema: REMOTE_WORKER_DISPATCH_SCHEMA_V2.to_string(),
            pool_id: "pool-shared".to_string(),
            worker_fingerprint: "fp-worker-01".to_string(),
            lease_id: "lease-42".to_string(),
            adapter_digest: sample_digest('f'),
            run_id: "run-001".to_string(),
            frame: "frame-0".to_string(),
            idempotency_key: "idem-dispatch-01".to_string(),
            operation: "review".to_string(),
            provider: Some("codex-shared".to_string()),
            credential_ref: Some(CredentialRef::vault("prod", "codex-shared").unwrap()),
            execution_profile: Some(ExecutionProfile::AflStandard),
            custody_call_arm_id: Some("arm-01".to_string()),
            grant_id: Some("grant-001".to_string()),
            arguments: json!({"prompt_id": "p-1", "temperature": 0.25}),
            tools: vec![json!({"name": "read_file", "max_bytes": 4096})],
            read_only: true,
            ceiling: Some(RemoteDispatchAllowance {
                tokens: 50_000,
                cost_microusd: 250_000,
            }),
            timeout_ms: 120_000,
        }
    }

    fn assert_canonical_round_trip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let canonical_1 = to_canonical_json(value).expect("initial canonical JSON");
        let parsed: T = serde_json::from_slice(&canonical_1).expect("round-trip deserialize");
        assert_eq!(&parsed, value);
        let canonical_2 = to_canonical_json(&parsed).expect("second canonical JSON");
        assert_eq!(canonical_1, canonical_2);
        let digest_1 = canonical_digest(value).unwrap();
        let digest_2 = canonical_digest(&parsed).unwrap();
        assert_eq!(digest_1, digest_2);
        assert!(is_digest(&digest_1));
    }

    #[test]
    fn call_accept_ticket_validate_for_arm_rejects_budget_exceeding_requested_and_mismatches() {
        let arm = sample_arm();
        let mut ticket = sample_ticket();
        assert!(ticket.validate_for_arm(&arm).is_ok());

        ticket.monotonic_budget_ms = arm.requested_budget_ms;
        assert!(ticket.validate_for_arm(&arm).is_ok());

        ticket.monotonic_budget_ms = arm.requested_budget_ms + 1;
        assert_eq!(
            ticket.validate_for_arm(&arm),
            Err(ProviderCustodyContractError::BudgetExceedsRequestedArm {
                ticket_budget_ms: 90_001,
                requested_budget_ms: 90_000,
            })
        );

        let mut wrong_runner = sample_ticket();
        wrong_runner.runner_id = "runner-other".to_string();
        for share in &mut wrong_runner.share_tickets {
            share.runner_id = "runner-other".to_string();
        }
        assert_eq!(
            wrong_runner.validate_for_arm(&arm),
            Err(ProviderCustodyContractError::ArmBindingMismatch { field: "runner_id" })
        );
    }

    #[test]
    fn remote_worker_dispatch_v2_requires_vault_credential_ref_when_custody_call_arm_id_present() {
        let valid = sample_dispatch_v2();
        assert!(valid.validate().is_ok());

        // Reject missing credential_ref when custody_call_arm_id is present.
        let mut missing_ref = valid.clone();
        missing_ref.credential_ref = None;
        assert_eq!(
            missing_ref.validate(),
            Err(ProviderCustodyContractError::MissingVaultCredentialRefForCallArm)
        );

        // Reject local: credential_ref when custody_call_arm_id is present.
        let mut local_ref = valid.clone();
        local_ref.credential_ref = Some(CredentialRef::local("codex-local").unwrap());
        assert_eq!(
            local_ref.validate(),
            Err(ProviderCustodyContractError::VaultCredentialRefRequired {
                field: "credential_ref",
                actual: "local:codex-local".to_string(),
            })
        );

        // Reject empty custody_call_arm_id string.
        let mut empty_arm = valid.clone();
        empty_arm.custody_call_arm_id = Some(String::new());
        assert_eq!(
            empty_arm.validate(),
            Err(ProviderCustodyContractError::EmptyField {
                field: "custody_call_arm_id",
            })
        );

        // Local ref is allowed when custody_call_arm_id is absent.
        let mut local_without_arm = valid;
        local_without_arm.custody_call_arm_id = None;
        local_without_arm.credential_ref = Some(CredentialRef::local("codex-local").unwrap());
        assert!(local_without_arm.validate().is_ok());
    }

    #[test]
    fn canonical_json_numeric_validation_rejects_1e16_and_unsafe_integer_floats() {
        for raw in [
            r#"{"n": 1e16}"#,
            r#"{"n": -1e16}"#,
            r#"{"n": 9007199254740992.0}"#,
            r#"{"n": 1e20}"#,
            r#"{"n": 9007199254740993}"#,
            r#"{"n": -0.0}"#,
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert!(
                admit_custody_json(&value).is_err(),
                "expected numeric rejection for `{raw}`"
            );
        }

        // Dispatch payload containing 1e16 in arguments must fail validation and canonicalization.
        let mut bad_dispatch = sample_dispatch_v2();
        bad_dispatch.arguments = serde_json::from_str(r#"{"budget_hint": 1e16}"#).unwrap();
        assert!(bad_dispatch.validate().is_err());
        assert!(to_canonical_json(&bad_dispatch).is_err());

        // Safe integers and finite decimals inside [1e-6, 1e21) pass.
        for raw in [
            r#"{"n": 0}"#,
            r#"{"n": 0.0}"#,
            r#"{"n": 0.25}"#,
            r#"{"n": 9007199254740991}"#,
            r#"{"n": -9007199254740991}"#,
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert!(
                admit_custody_json(&value).is_ok(),
                "expected acceptance for `{raw}`"
            );
        }
    }

    #[test]
    fn canonical_json_round_trip_covers_every_contract_struct_usage_windows_and_disabled_until() {
        let arm = sample_arm();
        arm.validate().unwrap();
        assert_canonical_round_trip(&arm);

        let share = sample_share("custodian-1", "st-1");
        share.validate().unwrap();
        assert_canonical_round_trip(&share);

        let ticket = sample_ticket();
        ticket.validate_for_arm(&arm).unwrap();
        assert_canonical_round_trip(&ticket);

        let billing_record = sample_billing_record();
        billing_record.validate().unwrap();
        assert_canonical_round_trip(&billing_record);

        let billing_projection = billing_record.to_status_projection();
        billing_projection.validate().unwrap();
        assert_canonical_round_trip(&billing_projection);

        let store_epoch = sample_store_epoch();
        store_epoch.validate().unwrap();
        assert_canonical_round_trip(&store_epoch);

        let checkpoint = sample_checkpoint_confirmed();
        checkpoint.validate().unwrap();
        assert_canonical_round_trip(&checkpoint);

        let rehydrate = sample_rehydrate();
        rehydrate.validate().unwrap();
        assert_canonical_round_trip(&rehydrate);

        let dispatch = sample_dispatch_v2();
        dispatch.validate().unwrap();
        assert_canonical_round_trip(&dispatch);

        let refusal = SharedProviderRefusalV1::new("codex-shared", RefusalDetail::Revoked)
            .with_credential_ref(CredentialRef::vault("prod", "codex-shared").unwrap())
            .with_message("credential revoked by operator");
        refusal.validate().unwrap();
        assert_canonical_round_trip(&refusal);

        let status = ProviderStatusV9 {
            schema: PROVIDER_STATUS_SCHEMA_V9.to_string(),
            exit_code: EXIT_CODE_OK,
            usage_requested: true,
            registry: ProviderRegistryStatus {
                path: Some("/etc/af/providers.toml".to_string()),
                warning: None,
            },
            providers: vec![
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
                        windows: vec![
                            ProviderUsageWindow {
                                window_minutes: Some(300),
                                used_percent: 35,
                                resets_at_unix: Some(1_767_003_600),
                                reset_reported: true,
                            },
                            ProviderUsageWindow {
                                window_minutes: Some(10_080),
                                used_percent: 12,
                                resets_at_unix: None,
                                reset_reported: false,
                            },
                        ],
                    },
                    disabled_until: None,
                    enable_command: None,
                    custody_state: Some(CustodyProviderState {
                        lifecycle: CustodyLifecycleState::Active,
                        veto_gen: 2,
                        revision: 7,
                        wrap_gen: 3,
                        active_reader_leases: 2,
                        rw_writer_pending: true,
                        concurrency_policy: ConcurrencyPolicy::BoundedSharedRead {
                            max_concurrent_leases: 4,
                        },
                    }),
                    billing: Some(billing_projection),
                    active_refusal: None,
                },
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
                        nanoseconds: 500_000_000,
                    }),
                    enable_command: Some("af provider enable agy-local".to_string()),
                    custody_state: None,
                    billing: None,
                    active_refusal: None,
                },
            ],
            found_unregistered: Vec::new(),
            next_action: None,
        };
        status.validate().unwrap();
        assert_canonical_round_trip(&status);
    }

    #[test]
    fn billing_observation_record_enforces_post_cutoff_clock_error_bound() {
        let mut record = sample_billing_record();
        // Equal to cutoff + cutoff_err + provider_err must fail (must be strictly greater).
        record.provider_ts_utc_ms =
            record.cutoff_utc_ms + record.cutoff_clock_err_ms + record.provider_clock_err_ms;
        assert_eq!(
            record.validate(),
            Err(ProviderCustodyContractError::BillingObservationNotPostCutoff)
        );

        record.provider_ts_utc_ms += 1;
        assert!(record.validate().is_ok());
    }
}
