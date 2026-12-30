//! Shared versioned contracts for the native single-active AFactory `controller` node
//! (`af-controller`) and the signed Linux cgroup v2 `PoolWorkerServer` wire protocol.
//!
//! Scope locked per `ADR-2026-12-28-native-controller-node`:
//! - Single-active SQLite WAL controller (`af-controller/store@1`); Etcd HA is deferred.
//! - `af ant` is an external scheduling workflow, not a controller client; no scheduled-occurrence
//!   contracts live here and `ant:`-prefixed keys are rejected.
//! - This module owns closed versioned DTO schemas, canonical digest/signing-payload helpers,
//!   Ed25519 signature verification hooks, and single-object structural `.validate()` invariants.
//!   Stateful multi-step fencing, checkpoint-merge, and SQLite transaction transitions live in
//!   `crates/af-controller`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::is_digest;

/// Durable SQLite store schema identity for `crates/af-controller`.
pub const CONTROLLER_STORE_SCHEMA: &str = "af-controller/store@1";

/// Versioned controller contract schema strings.
pub const CONTROLLER_JOB_V1: &str = "af/controller-job@1";
pub const CONTROLLER_WORKER_V1: &str = "af/controller-worker@1";
pub const CONTROLLER_GRANT_V1: &str = "af/controller-grant@1";
pub const CONTROLLER_INTENT_V1: &str = "af/controller-intent@1";
pub const CONTROLLER_EVENT_V1: &str = "af/controller-event@1";
pub const CONTROLLER_POLICY_V1: &str = "af/controller-policy@1";
pub const CONTROLLER_REVIEW_RECEIPT_V1: &str = "af/controller-review-receipt@1";

/// Versioned signed worker wire protocol envelope schema strings.
pub const WORKER_FENCE_RESPONSE_V1: &str = "af/controller-worker-fence-response@1";
pub const WORKER_FENCE_CONFLICT_V1: &str = "af/controller-worker-fence-conflict@1";
pub const WORKER_LEASE_RESPONSE_V1: &str = "af/controller-worker-lease-response@1";
pub const WORKER_ATTEMPT_RECEIPT_V1: &str = "af/controller-worker-attempt-receipt@1";
pub const WORKER_ATTEMPT_RPC_RESPONSE_V1: &str = "af/controller-worker-attempt-rpc-response@1";
pub const WORKER_RECLAIM_RECORD_V1: &str = "af/controller-worker-reclaim-record@1";
pub const WORKER_ACK_RESPONSE_V1: &str = "af/controller-worker-ack@1";
pub const WORKER_HEARTBEAT_V1: &str = "af/controller-worker-heartbeat@1";

/// Steady-state maximum HTTP/Unix API request size (`4 MiB`; requests above cap return `413`).
pub const MAX_CONTROLLER_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// Validation errors for controller contracts and worker wire messages.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ControllerContractError {
    #[error("unsupported schema {actual:?}; expected {expected:?}")]
    UnsupportedSchema {
        expected: &'static str,
        actual: String,
    },
    #[error("field `{field}` must not be empty")]
    EmptyField { field: &'static str },
    #[error("field `{field}` uses forbidden `ant:` prefix (`af ant` is outside controller scope)")]
    ForbiddenAntPrefix { field: &'static str },
    #[error("field `{field}` must be a canonical sha256:<64-lowercase-hex> digest")]
    InvalidDigest { field: &'static str },
    #[error(
        "field `verifying_key` must be canonical `ed25519:<64-lowercase-hex>` (32-byte Ed25519 public key)"
    )]
    InvalidEd25519VerifyingKey,
    #[error(
        "field `signature` must be canonical `ed25519:<128-lowercase-hex>` (64-byte Ed25519 detached signature)"
    )]
    InvalidEd25519Signature,
    #[error("funded job (`grant_id` set) requires `max_tokens > 0`")]
    FundedJobRequiresPositiveMaxTokens,
    #[error("unfunded job (`grant_id = None`) requires `max_tokens = 0` (got {max_tokens})")]
    UnfundedJobHasPositiveMaxTokens { max_tokens: u64 },
    #[error("diagnostic job requires `grant_id = None` and `max_tokens = 0`")]
    DiagnosticJobMustBeUnfunded,
    #[error("`max_attempts` and `max_starts` must be >= 1")]
    InvalidAttemptBounds,
    #[error("`max_starts` ({max_starts}) must not exceed `max_attempts` ({max_attempts})")]
    MaxStartsExceedsMaxAttempts { max_starts: u32, max_attempts: u32 },
    #[error("`start_count` ({start_count}) must not exceed `attempt_count` ({attempt_count})")]
    StartCountExceedsAttemptCount {
        start_count: u32,
        attempt_count: u32,
    },
    #[error("`attempt_count` ({attempt_count}) must not exceed `max_attempts` ({max_attempts})")]
    AttemptCountExceedsMaxAttempts {
        attempt_count: u32,
        max_attempts: u32,
    },
    #[error("`start_count` ({start_count}) must not exceed `max_starts` ({max_starts})")]
    StartCountExceedsMaxStarts { start_count: u32, max_starts: u32 },
    #[error(
        "`queued_after_attempt_no` ({queued_after}) must not exceed durable attempt sequence ({durable_attempt_seq})"
    )]
    QueuedAfterExceedsAttemptCount {
        queued_after: u32,
        durable_attempt_seq: u32,
    },
    #[error("durable attempt sequence (`attempt_count + prelaunch_abort_count`) overflowed u32")]
    AttemptSequenceOverflow,
    #[error("dispatch payload disagrees with declared `{field}`")]
    DispatchBindingMismatch { field: &'static str },
    #[error("`single_start` retry policy requires `max_starts == 1` (got {max_starts})")]
    SingleStartPolicyExceedsMaxStarts { max_starts: u32 },
    #[error("fenced worker (`fence_access != none`) requires a non-empty `journal_id`")]
    FencedWorkerMissingJournalId,
    #[error(
        "`winning_succeeded_attempt_no` ({winning_attempt}) must equal `effective_max_attempt_no` ({effective_max}) in ({queued_after}..={durable_attempt_seq}] with `start_count >= 1`"
    )]
    InvalidWinningAttempt {
        winning_attempt: u32,
        effective_max: u32,
        queued_after: u32,
        durable_attempt_seq: u32,
    },
    #[error(
        "`effective_max_attempt_no` ({effective_max}) disagrees with durable attempt sequence ({durable_attempt_seq})"
    )]
    InvalidEffectiveMaxAttempt {
        effective_max: u32,
        durable_attempt_seq: u32,
    },
    #[error("signed receipt disposition disagrees with outcome/reason fields: {reason}")]
    InconsistentReceiptDisposition { reason: &'static str },
    #[error("durable intent state disagrees with dispatch lifecycle fields: {reason}")]
    InconsistentIntentState { reason: &'static str },
    #[error(
        "fence snapshot contains duplicate or conflicting attempt entry ({job_id}, attempt {attempt_no}, intent {intent_id})"
    )]
    DuplicateAttemptInFenceSnapshot {
        job_id: String,
        attempt_no: u32,
        intent_id: String,
    },
    #[error(
        "fence snapshot contains an exclusive active claim overlapping with another live claim"
    )]
    ExclusiveClaimOverlapInFenceSnapshot,
    #[error(
        "fence snapshot contains conflicting job-level metadata for job `{job_id}` across entries"
    )]
    ConflictingJobIdentityInFenceSnapshot { job_id: String },
    #[error(
        "fence snapshot contains duplicate or conflicting reclaim entry (generation {claim_generation}, reclaim {reclaim_id})"
    )]
    DuplicateReclaimInFenceSnapshot {
        claim_generation: u64,
        reclaim_id: String,
    },
    #[error(
        "fence snapshot contains more than one live (`launching`/`active`) reclaim claiming the worker's single reclaim lock"
    )]
    MultipleLiveReclaimsInFenceSnapshot,
    #[error("attempt reservation tokens ({reserved_tokens}) require a non-empty `grant_id`")]
    UnfundedAttemptHasReservedTokens { reserved_tokens: u64 },
    #[error("funded attempt (`grant_id` set) requires `reserved_tokens > 0`")]
    FundedAttemptRequiresPositiveReservation,
    #[error("terminal or settled reclaim record `{reclaim_id}` requires `receipt_digest`")]
    MissingReclaimReceiptDigest { reclaim_id: String },
    #[error("nonterminal reclaim record `{reclaim_id}` cannot be marked `settled`")]
    NonterminalReclaimSettled { reclaim_id: String },
    #[error(
        "`succeeded` job requires `winning_succeeded_attempt_no`, `terminal_outcome = succeeded`, and `outcome_verification = verified`"
    )]
    SucceededJobMissingEvidence,
    #[error("job state, `terminal_outcome`, and `outcome_verification` disagree: {reason}")]
    InconsistentJobOutcome { reason: &'static str },
    #[error("`worker_floor` regressed or split incarnation relative to baseline")]
    FloorRegressed,
    #[error(
        "nested receipt journal `{receipt_journal}` does not match enclosing journal `{fence_journal}`"
    )]
    ReceiptOutsideFenceJournal {
        receipt_journal: String,
        fence_journal: String,
    },
    #[error("nested continuity exceeds enclosing envelope bounds: {reason}")]
    ReceiptExceedsFenceContinuity { reason: &'static str },
    #[error("grant token accounting overflowed u64 (`spent_tokens + reserved_tokens`)")]
    GrantAccountingOverflow,
    #[error("unfrozen grant committed tokens ({committed}) exceed `token_cap` ({token_cap})")]
    UnfrozenGrantExceedsCap { committed: u64, token_cap: u64 },
    #[error("`blocker_count` ({declared}) disagrees with typed blocker findings ({actual})")]
    BlockerCountMismatch { declared: u32, actual: u32 },
    #[error(
        "monotonic sequence fields (`boot_seq`, `daemon_seq`, `journal_seq`, etc.) must be >= 1"
    )]
    InvalidMonotonicSequence,
    #[error("field `{field}` must be > 0")]
    MustBePositive { field: &'static str },
    #[error("invalid retry backoff configuration: {reason}")]
    InvalidRetryPolicy { reason: &'static str },
    #[error("invalid policy or state configuration: {reason}")]
    InvalidPolicy { reason: &'static str },
}

type Result<T> = std::result::Result<T, ControllerContractError>;

fn require_schema(expected: &'static str, actual: &str) -> Result<()> {
    if actual != expected {
        return Err(ControllerContractError::UnsupportedSchema {
            expected,
            actual: actual.to_owned(),
        });
    }
    Ok(())
}

fn require_non_empty(field: &'static str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(ControllerContractError::EmptyField { field });
    }
    Ok(())
}

fn forbid_ant_prefix(field: &'static str, value: &str) -> Result<()> {
    if value
        .trim()
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ant:"))
    {
        return Err(ControllerContractError::ForbiddenAntPrefix { field });
    }
    Ok(())
}

fn require_digest(field: &'static str, value: &str) -> Result<()> {
    if !is_digest(value) {
        return Err(ControllerContractError::InvalidDigest { field });
    }
    Ok(())
}

fn is_lower_hex_with_len(hex: &str, expected_len: usize) -> bool {
    hex.len() == expected_len && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Returns `true` when `value` is a canonical `ed25519:<64-lowercase-hex>` 32-byte public key.
pub fn is_ed25519_verifying_key(value: &str) -> bool {
    value
        .strip_prefix("ed25519:")
        .is_some_and(|hex| is_lower_hex_with_len(hex, 64))
}

/// Returns `true` when `value` is a canonical `ed25519:<128-lowercase-hex>` 64-byte signature.
pub fn is_ed25519_signature(value: &str) -> bool {
    value
        .strip_prefix("ed25519:")
        .is_some_and(|hex| is_lower_hex_with_len(hex, 128))
}

fn require_ed25519_verifying_key(value: &str) -> Result<()> {
    if !is_ed25519_verifying_key(value) {
        return Err(ControllerContractError::InvalidEd25519VerifyingKey);
    }
    Ok(())
}

fn require_ed25519_signature(value: &str) -> Result<()> {
    if !is_ed25519_signature(value) {
        return Err(ControllerContractError::InvalidEd25519Signature);
    }
    Ok(())
}

fn validate_authority_against_baseline(
    acting_authority: &WorkerFloor,
    baseline: &ContinuityBaseline,
) -> Result<()> {
    if !acting_authority.is_at_least(&baseline.expected_min_floor) {
        return Err(ControllerContractError::FloorRegressed);
    }
    Ok(())
}

fn validate_post_fence_authority_against_baseline(
    acting_authority: &WorkerFloor,
    baseline: &ContinuityBaseline,
) -> Result<()> {
    validate_authority_against_baseline(acting_authority, baseline)?;
    if acting_authority != &baseline.expected_min_floor {
        return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
            reason: "post-fence worker RPC `acting_authority` must equal `continuity_baseline.expected_min_floor`",
        });
    }
    Ok(())
}

/// Recursively canonicalize a JSON value so object keys are emitted in lexicographic order
/// independently of `serde_json`'s `preserve_order` feature.
fn write_canonical_json(value: &serde_json::Value, out: &mut Vec<u8>) {
    match value {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {
            serde_json::to_writer(out, value).expect("canonical JSON primitive serialization");
        }
        serde_json::Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&str, &serde_json::Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_by_key(|(k, _)| *k);
            out.push(b'{');
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k).expect("canonical JSON key serialization");
                out.push(b':');
                write_canonical_json(v, out);
            }
            out.push(b'}');
        }
    }
}

/// Compute the canonical `sha256:<64-lowercase-hex>` digest of an execution `spec_json` payload.
pub fn canonical_spec_digest(spec_json: &serde_json::Value) -> String {
    let mut canonical = Vec::new();
    write_canonical_json(spec_json, &mut canonical);
    format!("sha256:{}", crate::hex::encode(&Sha256::digest(&canonical)))
}

fn canonical_tagged_digest<T: Serialize>(domain: &str, payload: &T) -> String {
    let value = serde_json::to_value(payload).expect("contract request serializes to JSON");
    let mut canonical = Vec::new();
    canonical.extend_from_slice(domain.as_bytes());
    canonical.push(0);
    write_canonical_json(&value, &mut canonical);
    format!("sha256:{}", crate::hex::encode(&Sha256::digest(&canonical)))
}

fn canonical_signing_bytes<T: Serialize>(domain: &str, payload: &T) -> Vec<u8> {
    let value =
        serde_json::to_value(payload).expect("canonical signing payload serializes to JSON");
    let mut out = Vec::with_capacity(domain.len() + 1 + 128);
    out.extend_from_slice(domain.as_bytes());
    out.push(b'\n');
    write_canonical_json(&value, &mut out);
    out
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    format!("sha256:{}", crate::hex::encode(&Sha256::digest(bytes)))
}

/// Compute the canonical domain-separated `sha256:<64-lowercase-hex>` dispatch binding digest
/// binding `spec_digest` and sorted `env_overrides` to a worker lease.
pub fn canonical_dispatch_binding_digest(
    spec_digest: &str,
    env_overrides: &BTreeMap<String, String>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"af/controller-dispatch-binding@1\0");
    hasher.update((spec_digest.len() as u64).to_le_bytes());
    hasher.update(spec_digest.as_bytes());
    hasher.update((env_overrides.len() as u64).to_le_bytes());
    for (k, v) in env_overrides {
        hasher.update((k.len() as u64).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u64).to_le_bytes());
        hasher.update(v.as_bytes());
    }
    format!("sha256:{}", crate::hex::encode(&hasher.finalize()))
}

/// Cluster node capability roles, extended with `Controller`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeCapability {
    Compute,
    Build,
    Controller,
}

impl NodeCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Build => "build",
            Self::Controller => "controller",
        }
    }
}

/// Unified job kinds admitted by `af-controller`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Task,
    Review,
    AflWorkflow,
    Scenario,
    Diagnostic,
}

/// Durable job lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Blocked,
    Submitting,
    Running,
    Canceling,
    Succeeded,
    Failed,
    Canceled,
    Skipped,
    DependencyFailed,
    ReconstructedTerminal,
}

impl JobState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::Failed
                | Self::Canceled
                | Self::Skipped
                | Self::DependencyFailed
                | Self::ReconstructedTerminal
        )
    }
}

/// DAG dependency edge semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyMode {
    WaitTerminal,
    RequireSucceeded,
}

/// Queue priority classes ordered from highest (`Urgent = 0`) to lowest (`BackgroundDiagnostic = 4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityClass {
    Urgent = 0,
    FullReview = 1,
    PriorityStage = 2,
    Normal = 3,
    BackgroundDiagnostic = 4,
}

impl PriorityClass {
    pub const fn rank(self) -> u8 {
        self as u8
    }
}

/// Per-job restart and backoff policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RetryPolicy {
    SingleStart {},
    BoundedBackoff {
        max_retries: u32,
        base_delay_ms: u64,
        max_delay_ms: u64,
        jitter: bool,
    },
    QuotaAware {
        max_retries: u32,
        base_delay_ms: u64,
        max_delay_ms: u64,
    },
}

impl RetryPolicy {
    /// Maximum number of execution starts permitted within a single queue period.
    pub const fn max_starts_per_queue_period(&self) -> u32 {
        match *self {
            Self::SingleStart {} => 1,
            Self::BoundedBackoff { max_retries, .. } | Self::QuotaAware { max_retries, .. } => {
                max_retries.saturating_add(1)
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::SingleStart {} => Ok(()),
            Self::BoundedBackoff {
                base_delay_ms,
                max_delay_ms,
                ..
            }
            | Self::QuotaAware {
                base_delay_ms,
                max_delay_ms,
                ..
            } => {
                if base_delay_ms == 0 || max_delay_ms < base_delay_ms {
                    return Err(ControllerContractError::InvalidRetryPolicy {
                        reason: "base_delay_ms must be > 0 and <= max_delay_ms",
                    });
                }
                Ok(())
            }
        }
    }
}

/// Monotonic dispatch-intent states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentState {
    Submitting,
    Running,
    Canceling,
    ExitedAmbiguous,
    ReconciledDone,
    ReconciledRejected,
    Failed,
    Canceled,
}

impl IntentState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ExitedAmbiguous
                | Self::ReconciledDone
                | Self::ReconciledRejected
                | Self::Failed
                | Self::Canceled
        )
    }

    pub const fn is_verified_terminal(self) -> bool {
        matches!(
            self,
            Self::ReconciledDone | Self::ReconciledRejected | Self::Failed | Self::Canceled
        )
    }
}

/// Settlement acknowledgement state for worker attempts, reclaims, and handoff records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerSettleState {
    Pending,
    DeferredIsolated,
    IsolationCleared,
    LocalOnly,
    Acked,
}

/// Worker registry lifecycle state (`Excluded` is sticky until explicit `unexclude`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Discovered,
    Probing,
    Qualified,
    Unqualified,
    Offline,
    Excluded,
}

/// Explicit per-worker fence access gate (`fenced = (fence_access != FenceAccess::None)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceAccess {
    None,
    SettleOnly,
    ScopedRecovery,
    Full,
}

impl FenceAccess {
    pub const fn is_fenced(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Grant reservation settlement lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementState {
    Reserved,
    HeldUnknown,
    SettledObserved,
    SettledConservative,
    Refunded,
}

/// Shared migration dispatch authority mode (`ADR-2026-12-28-native-controller-node`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedAuthorityMode {
    Legacy,
    Held,
    Controller,
}

/// Explicit parent outcome verification state (Guardrail M2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeVerification {
    Verified,
    Unverified,
}

impl OutcomeVerification {
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// 4-tuple worker fencing floor `(G, E, I, fence_seq)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFloor {
    pub cutover_generation: u64,
    pub controller_epoch: u64,
    pub state_incarnation: String,
    pub fence_seq: u64,
}

impl WorkerFloor {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("state_incarnation", &self.state_incarnation)?;
        forbid_ant_prefix("state_incarnation", &self.state_incarnation)
    }

    /// Compare two floors for fencing authorization:
    /// - `Equal`: exact 4-tuple match.
    /// - `Greater`: `(G, E)` strictly greater, or same `(G, E, I)` with strictly greater `fence_seq`.
    /// - `Less` / `None`: downgrade or split-incarnation conflict (`(G, E)` equal with `I != I'`).
    pub fn partial_fence_cmp(&self, current: &Self) -> Option<Ordering> {
        match (self.cutover_generation, self.controller_epoch)
            .cmp(&(current.cutover_generation, current.controller_epoch))
        {
            Ordering::Greater => Some(Ordering::Greater),
            Ordering::Less => Some(Ordering::Less),
            Ordering::Equal => {
                if self.state_incarnation != current.state_incarnation {
                    None
                } else {
                    Some(self.fence_seq.cmp(&current.fence_seq))
                }
            }
        }
    }

    /// Monotonic floor comparison rejecting downgrades and split-incarnation conflicts.
    pub fn is_at_least(&self, floor: &Self) -> bool {
        matches!(
            self.partial_fence_cmp(floor),
            Some(Ordering::Equal | Ordering::Greater)
        )
    }
}

/// Full continuity checkpoint carried on the wire on mutating worker RPCs once `journal_id` is
/// bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuityBaseline {
    pub expected_journal_id: String,
    pub expected_boot_id: String,
    pub expected_min_floor: WorkerFloor,
    pub expected_min_boot_seq: u64,
    pub expected_min_daemon_seq: u64,
    pub expected_min_journal_seq: u64,
}

impl ContinuityBaseline {
    pub fn from_incarnation(inc: &WorkerIncarnation) -> Self {
        Self {
            expected_journal_id: inc.journal_id.clone(),
            expected_boot_id: inc.boot_id.clone(),
            expected_min_floor: inc.worker_floor.clone(),
            expected_min_boot_seq: inc.boot_seq,
            expected_min_daemon_seq: inc.daemon_seq,
            expected_min_journal_seq: inc.journal_seq,
        }
    }

    pub fn matches_incarnation(&self, inc: &WorkerIncarnation) -> bool {
        inc.journal_id == self.expected_journal_id
            && inc.boot_id == self.expected_boot_id
            && inc.boot_seq == self.expected_min_boot_seq
            && inc.daemon_seq == self.expected_min_daemon_seq
            && inc.journal_seq == self.expected_min_journal_seq
            && inc.worker_floor == self.expected_min_floor
    }

    pub fn validate(&self) -> Result<()> {
        require_non_empty("expected_journal_id", &self.expected_journal_id)?;
        forbid_ant_prefix("expected_journal_id", &self.expected_journal_id)?;
        require_non_empty("expected_boot_id", &self.expected_boot_id)?;
        forbid_ant_prefix("expected_boot_id", &self.expected_boot_id)?;
        self.expected_min_floor.validate()?;
        if self.expected_min_boot_seq == 0
            || self.expected_min_daemon_seq == 0
            || self.expected_min_journal_seq == 0
        {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        Ok(())
    }
}

/// Standardized worker incarnation and journal continuity tuple signed in replies, heartbeats,
/// pushed receipts, and `409` conflict responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerIncarnation {
    pub journal_id: String,
    pub boot_id: String,
    pub boot_seq: u64,
    pub daemon_seq: u64,
    pub worker_floor: WorkerFloor,
    pub journal_seq: u64,
}

impl WorkerIncarnation {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("journal_id", &self.journal_id)?;
        forbid_ant_prefix("journal_id", &self.journal_id)?;
        require_non_empty("boot_id", &self.boot_id)?;
        forbid_ant_prefix("boot_id", &self.boot_id)?;
        self.worker_floor.validate()?;
        if self.boot_seq == 0 || self.daemon_seq == 0 || self.journal_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        Ok(())
    }
}

/// Typed durable terminal outcome for [`ControllerJobV1`], paired with [`JobState`] and
/// [`OutcomeVerification`] (M2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobTerminalOutcome {
    Succeeded,
    Failed,
    SpecRejected,
    BudgetExhausted,
    Canceled,
    Skipped,
    DependencyFailed,
    ExitedAmbiguous,
}

/// Typed job contract (`af/controller-job@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerJobV1 {
    pub schema: String,
    pub job_id: String,
    pub submitter_owner: String,
    pub idempotency_key: String,
    pub kind: JobKind,
    pub spec_digest: String,
    pub grant_id: Option<String>,
    pub max_tokens: u64,
    pub plan_digest: Option<String>,
    pub base_commit: Option<String>,
    pub priority_class: PriorityClass,
    pub state: JobState,
    pub pinned_worker: Option<String>,
    pub required_labels: Vec<String>,
    pub exclusive: bool,
    pub retry_policy: RetryPolicy,
    pub max_attempts: u32,
    pub max_starts: u32,
    pub attempt_count: u32,
    pub start_count: u32,
    #[serde(default)]
    pub current_period_attempts: u32,
    #[serde(default)]
    pub current_period_starts: u32,
    #[serde(default)]
    pub prelaunch_abort_count: u32,
    #[serde(default)]
    pub effective_max_attempt_no: u32,
    pub queued_after_attempt_no: u32,
    pub winning_succeeded_attempt_no: Option<u32>,
    pub outcome_verification: OutcomeVerification,
    pub terminal_outcome: Option<JobTerminalOutcome>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl ControllerJobV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_JOB_V1, &self.schema)?;
        require_non_empty("job_id", &self.job_id)?;
        forbid_ant_prefix("job_id", &self.job_id)?;
        require_non_empty("submitter_owner", &self.submitter_owner)?;
        forbid_ant_prefix("submitter_owner", &self.submitter_owner)?;
        require_non_empty("idempotency_key", &self.idempotency_key)?;
        forbid_ant_prefix("idempotency_key", &self.idempotency_key)?;
        require_digest("spec_digest", &self.spec_digest)?;
        if let Some(ref plan_digest) = self.plan_digest {
            require_digest("plan_digest", plan_digest)?;
        }
        if let Some(ref base_commit) = self.base_commit {
            require_non_empty("base_commit", base_commit)?;
            forbid_ant_prefix("base_commit", base_commit)?;
        }
        if self.kind == JobKind::Review && self.base_commit.is_none() {
            return Err(ControllerContractError::DispatchBindingMismatch {
                field: "base_commit",
            });
        }
        if let Some(ref pinned_worker) = self.pinned_worker {
            require_non_empty("pinned_worker", pinned_worker)?;
            forbid_ant_prefix("pinned_worker", pinned_worker)?;
        }
        for label in &self.required_labels {
            require_non_empty("required_labels", label)?;
        }
        if let Some(ref grant_id) = self.grant_id {
            require_non_empty("grant_id", grant_id)?;
            forbid_ant_prefix("grant_id", grant_id)?;
        }
        if self.kind == JobKind::Diagnostic {
            if self.grant_id.is_some() || self.max_tokens != 0 {
                return Err(ControllerContractError::DiagnosticJobMustBeUnfunded);
            }
        } else if self.grant_id.is_some() {
            if self.max_tokens == 0 {
                return Err(ControllerContractError::FundedJobRequiresPositiveMaxTokens);
            }
        } else if self.max_tokens > 0 {
            return Err(ControllerContractError::UnfundedJobHasPositiveMaxTokens {
                max_tokens: self.max_tokens,
            });
        }
        self.retry_policy.validate()?;
        if self.max_attempts == 0 || self.max_starts == 0 {
            return Err(ControllerContractError::InvalidAttemptBounds);
        }
        if self.max_starts > self.max_attempts {
            return Err(ControllerContractError::MaxStartsExceedsMaxAttempts {
                max_starts: self.max_starts,
                max_attempts: self.max_attempts,
            });
        }
        if matches!(self.retry_policy, RetryPolicy::SingleStart {}) && self.max_starts != 1 {
            return Err(ControllerContractError::SingleStartPolicyExceedsMaxStarts {
                max_starts: self.max_starts,
            });
        }
        if self.attempt_count > self.max_attempts {
            return Err(ControllerContractError::AttemptCountExceedsMaxAttempts {
                attempt_count: self.attempt_count,
                max_attempts: self.max_attempts,
            });
        }
        if self.start_count > self.max_starts {
            return Err(ControllerContractError::StartCountExceedsMaxStarts {
                start_count: self.start_count,
                max_starts: self.max_starts,
            });
        }
        if self.start_count > self.attempt_count {
            return Err(ControllerContractError::StartCountExceedsAttemptCount {
                start_count: self.start_count,
                attempt_count: self.attempt_count,
            });
        }
        if self.current_period_attempts > self.attempt_count
            || self.current_period_starts > self.current_period_attempts
            || self.current_period_starts > self.start_count
            || self.current_period_starts > self.retry_policy.max_starts_per_queue_period()
        {
            return Err(ControllerContractError::InconsistentJobOutcome {
                reason: "current-period counters cannot exceed lifetime counters or retry_policy per-period start limit",
            });
        }
        let durable_attempt_seq = self
            .attempt_count
            .checked_add(self.prelaunch_abort_count)
            .ok_or(ControllerContractError::AttemptSequenceOverflow)?;
        if self.queued_after_attempt_no > durable_attempt_seq {
            return Err(ControllerContractError::QueuedAfterExceedsAttemptCount {
                queued_after: self.queued_after_attempt_no,
                durable_attempt_seq,
            });
        }
        let prior_attempts = self.attempt_count - self.current_period_attempts;
        let prior_starts = self.start_count - self.current_period_starts;
        if prior_attempts > self.queued_after_attempt_no || prior_starts > prior_attempts {
            return Err(ControllerContractError::InconsistentJobOutcome {
                reason: "prior-period attempts/starts cannot exceed `queued_after_attempt_no` or each other",
            });
        }
        let current_period_seq_span =
            durable_attempt_seq.saturating_sub(self.queued_after_attempt_no);
        if self.current_period_attempts > current_period_seq_span {
            return Err(ControllerContractError::InconsistentJobOutcome {
                reason: "`current_period_attempts` exceeds attempts after `queued_after_attempt_no`",
            });
        }
        let effective_max_valid = if self.attempt_count == 0 {
            self.effective_max_attempt_no == 0
        } else if self.current_period_attempts > 0 {
            let min_effective = self
                .queued_after_attempt_no
                .saturating_add(self.current_period_attempts);
            self.effective_max_attempt_no >= min_effective
                && self.effective_max_attempt_no <= durable_attempt_seq
        } else {
            self.effective_max_attempt_no >= self.attempt_count
                && self.effective_max_attempt_no <= self.queued_after_attempt_no
        };
        if !effective_max_valid {
            return Err(ControllerContractError::InvalidEffectiveMaxAttempt {
                effective_max: self.effective_max_attempt_no,
                durable_attempt_seq,
            });
        }
        // Note: `created_at_ms` and `updated_at_ms` are wall-clock audit timestamps from
        // `ClockSource::now_wall_ms()`, which explicitly allows backward NTP steps; never reject
        // legitimate state transitions or replays when wall time moves backward.
        if self.terminal_outcome == Some(JobTerminalOutcome::ExitedAmbiguous)
            && self.outcome_verification.is_verified()
        {
            return Err(ControllerContractError::InconsistentJobOutcome {
                reason: "`exited_ambiguous` outcome must carry `outcome_verification = unverified` (M2)",
            });
        }

        match self.state {
            JobState::Queued
            | JobState::Blocked
            | JobState::Submitting
            | JobState::Running
            | JobState::Canceling => {
                if self.terminal_outcome.is_some() || self.winning_succeeded_attempt_no.is_some() {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "nonterminal job must not carry `terminal_outcome` or `winning_succeeded_attempt_no`",
                    });
                }
                if self.state == JobState::Running && self.current_period_starts == 0 {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`running` job requires at least one start in the current queue period (`current_period_starts >= 1`)",
                    });
                }
            }
            JobState::Succeeded => {
                let Some(winning) = self.winning_succeeded_attempt_no else {
                    return Err(ControllerContractError::SucceededJobMissingEvidence);
                };
                if self.terminal_outcome != Some(JobTerminalOutcome::Succeeded)
                    || !self.outcome_verification.is_verified()
                {
                    return Err(ControllerContractError::SucceededJobMissingEvidence);
                }
                if winning == 0
                    || winning != self.effective_max_attempt_no
                    || winning <= self.queued_after_attempt_no
                    || winning > durable_attempt_seq
                    || self.start_count == 0
                    || self.current_period_starts == 0
                {
                    return Err(ControllerContractError::InvalidWinningAttempt {
                        winning_attempt: winning,
                        effective_max: self.effective_max_attempt_no,
                        queued_after: self.queued_after_attempt_no,
                        durable_attempt_seq,
                    });
                }
            }
            JobState::Failed => {
                if self.winning_succeeded_attempt_no.is_some() {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "failed job must not carry `winning_succeeded_attempt_no`",
                    });
                }
                if !matches!(
                    self.terminal_outcome,
                    Some(
                        JobTerminalOutcome::Failed
                            | JobTerminalOutcome::SpecRejected
                            | JobTerminalOutcome::BudgetExhausted
                    )
                ) {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`failed` state requires `terminal_outcome` in {failed, spec_rejected, budget_exhausted}",
                    });
                }
            }
            JobState::Canceled => {
                if self.winning_succeeded_attempt_no.is_some()
                    || self.terminal_outcome != Some(JobTerminalOutcome::Canceled)
                {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`canceled` state requires `terminal_outcome = canceled` and no winning attempt",
                    });
                }
            }
            JobState::Skipped => {
                if self.winning_succeeded_attempt_no.is_some()
                    || self.terminal_outcome != Some(JobTerminalOutcome::Skipped)
                {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`skipped` state requires `terminal_outcome = skipped` and no winning attempt",
                    });
                }
            }
            JobState::DependencyFailed => {
                if self.winning_succeeded_attempt_no.is_some()
                    || self.terminal_outcome != Some(JobTerminalOutcome::DependencyFailed)
                {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`dependency_failed` state requires `terminal_outcome = dependency_failed` and no winning attempt",
                    });
                }
            }
            JobState::ReconstructedTerminal => {
                if self.winning_succeeded_attempt_no.is_some() {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`reconstructed_terminal` state must not carry `winning_succeeded_attempt_no`",
                    });
                }
                if !matches!(
                    self.terminal_outcome,
                    Some(
                        JobTerminalOutcome::Failed
                            | JobTerminalOutcome::Canceled
                            | JobTerminalOutcome::ExitedAmbiguous
                    )
                ) {
                    return Err(ControllerContractError::InconsistentJobOutcome {
                        reason: "`reconstructed_terminal` state requires `terminal_outcome` in {failed, canceled, exited_ambiguous}",
                    });
                }
            }
        }
        Ok(())
    }
}

/// Typed worker registry contract (`af/controller-worker@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerWorkerV1 {
    pub schema: String,
    pub worker_id: String,
    pub endpoint: String,
    pub verifying_key: String,
    pub journal_id: Option<String>,
    pub labels: Vec<String>,
    pub max_lanes: u32,
    pub state: WorkerState,
    pub draining: bool,
    pub excluded_reason: Option<String>,
    pub continuity_loss_isolation_pending: bool,
    pub fence_seq: u64,
    pub fence_access: FenceAccess,
    pub isolation_requires_fence: bool,
    pub isolation_proof_fresh: bool,
    pub active_lanes: u32,
    pub free_disk_bytes: u64,
    pub mem_available_bytes: u64,
}

impl ControllerWorkerV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_WORKER_V1, &self.schema)?;
        require_non_empty("worker_id", &self.worker_id)?;
        forbid_ant_prefix("worker_id", &self.worker_id)?;
        require_non_empty("endpoint", &self.endpoint)?;
        require_ed25519_verifying_key(&self.verifying_key)?;
        if let Some(ref journal_id) = self.journal_id {
            require_non_empty("journal_id", journal_id)?;
            forbid_ant_prefix("journal_id", journal_id)?;
        } else if self.fence_access.is_fenced() || self.state == WorkerState::Qualified {
            return Err(ControllerContractError::FencedWorkerMissingJournalId);
        }
        if self.max_lanes == 0 {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "worker max_lanes must be >= 1",
            });
        }
        for label in &self.labels {
            require_non_empty("labels", label)?;
        }
        if let Some(ref reason) = self.excluded_reason {
            require_non_empty("excluded_reason", reason)?;
        }
        if self.continuity_loss_isolation_pending
            && (self.state != WorkerState::Excluded
                || self.fence_access != FenceAccess::None
                || self.isolation_proof_fresh)
        {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "worker with `continuity_loss_isolation_pending = true` must be `excluded` with `fence_access = none` and `isolation_proof_fresh = false`",
            });
        }
        if self.isolation_proof_fresh
            && (self.state != WorkerState::Excluded
                || self.fence_access != FenceAccess::None
                || !self.isolation_requires_fence)
        {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "worker with `isolation_proof_fresh = true` must be `excluded` with `fence_access = none` and `isolation_requires_fence = true`",
            });
        }
        if self.isolation_requires_fence && self.state != WorkerState::Excluded {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "worker with `isolation_requires_fence = true` must remain `excluded` until post-isolation fencing completes",
            });
        }
        if self.state == WorkerState::Excluded {
            if self.fence_access == FenceAccess::Full {
                return Err(ControllerContractError::InvalidPolicy {
                    reason: "`excluded` worker cannot hold `fence_access = full`",
                });
            }
        } else {
            if self.excluded_reason.is_some() {
                return Err(ControllerContractError::InvalidPolicy {
                    reason: "non-excluded worker must not carry `excluded_reason`",
                });
            }
            if self.fence_access == FenceAccess::SettleOnly {
                return Err(ControllerContractError::InvalidPolicy {
                    reason: "`fence_access = settle_only` is valid only on an `excluded` worker during `unexclude` drain",
                });
            }
        }
        Ok(())
    }
}

/// Typed grant contract (`af/controller-grant@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerGrantV1 {
    pub schema: String,
    pub grant_id: String,
    pub token_cap: u64,
    pub spent_tokens: u64,
    pub reserved_tokens: u64,
    pub frozen: bool,
}

impl ControllerGrantV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_GRANT_V1, &self.schema)?;
        require_non_empty("grant_id", &self.grant_id)?;
        forbid_ant_prefix("grant_id", &self.grant_id)?;
        let committed = self
            .spent_tokens
            .checked_add(self.reserved_tokens)
            .ok_or(ControllerContractError::GrantAccountingOverflow)?;
        if !self.frozen && committed > self.token_cap {
            return Err(ControllerContractError::UnfrozenGrantExceedsCap {
                committed,
                token_cap: self.token_cap,
            });
        }
        Ok(())
    }
}

/// Durable worker checkpoint and signer provenance `(verifying_key, incarnation,
/// fenced_journal_seq)` captured alongside `terminal_receipt_digest` before settlement ACK (G6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCheckpointProvenanceV1 {
    pub verifying_key: String,
    pub incarnation: WorkerIncarnation,
    pub fenced_journal_seq: u64,
}

impl WorkerCheckpointProvenanceV1 {
    pub fn validate(&self) -> Result<()> {
        require_ed25519_verifying_key(&self.verifying_key)?;
        self.incarnation.validate()?;
        if self.fenced_journal_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if self.fenced_journal_seq > self.incarnation.journal_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "persisted `fenced_journal_seq` cannot exceed `incarnation.journal_seq`",
            });
        }
        Ok(())
    }
}

/// Typed dispatch-intent contract (`af/controller-intent@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerIntentV1 {
    pub schema: String,
    pub intent_id: String,
    pub job_id: String,
    pub attempt_no: u32,
    #[serde(default)]
    pub queue_watermark: u32,
    pub worker_id: String,
    pub claim_generation: u64,
    pub controller_epoch: u64,
    pub state_incarnation: String,
    pub fence_seq: u64,
    pub wire_sent: bool,
    #[serde(default)]
    pub worker_journal_id: Option<String>,
    pub worker_boot_seq: Option<u64>,
    pub lease_id: Option<String>,
    pub lease_expires_at_ms: Option<u64>,
    #[serde(default)]
    pub lease_issued_journal_seq: Option<u64>,
    #[serde(default)]
    pub lease_journal_seq: Option<u64>,
    pub effective_exclusive: bool,
    pub spec_digest: String,
    pub binding_digest: String,
    pub launched: bool,
    pub attempt_charged: bool,
    #[serde(default)]
    pub charge_preserved_by_restore: bool,
    #[serde(default)]
    pub not_started_reason: Option<WorkerNotStartedReason>,
    #[serde(default)]
    pub terminal_receipt_digest: Option<String>,
    #[serde(default)]
    pub receipt_checkpoint_provenance: Option<WorkerCheckpointProvenanceV1>,
    #[serde(default)]
    pub cancel_requested: bool,
    pub worker_settle_state: WorkerSettleState,
    pub state: IntentState,
}

impl ControllerIntentV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_INTENT_V1, &self.schema)?;
        require_non_empty("intent_id", &self.intent_id)?;
        forbid_ant_prefix("intent_id", &self.intent_id)?;
        require_non_empty("job_id", &self.job_id)?;
        forbid_ant_prefix("job_id", &self.job_id)?;
        require_non_empty("worker_id", &self.worker_id)?;
        forbid_ant_prefix("worker_id", &self.worker_id)?;
        require_non_empty("state_incarnation", &self.state_incarnation)?;
        forbid_ant_prefix("state_incarnation", &self.state_incarnation)?;
        require_digest("spec_digest", &self.spec_digest)?;
        require_digest("binding_digest", &self.binding_digest)?;
        if self.attempt_no == 0 {
            return Err(ControllerContractError::InvalidAttemptBounds);
        }
        if self.queue_watermark >= self.attempt_no {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "intent `queue_watermark` must be strictly less than `attempt_no`",
            });
        }
        if let Some(ref journal_id) = self.worker_journal_id {
            require_non_empty("worker_journal_id", journal_id)?;
            forbid_ant_prefix("worker_journal_id", journal_id)?;
        }
        if let Some(boot_seq) = self.worker_boot_seq
            && boot_seq == 0
        {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if let Some(ref lease_id) = self.lease_id {
            require_non_empty("lease_id", lease_id)?;
            forbid_ant_prefix("lease_id", lease_id)?;
        }
        if self.lease_id.is_some() != self.worker_boot_seq.is_some() {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "`lease_id` and `worker_boot_seq` must be either both present or both absent",
            });
        }
        if self.wire_sent && self.worker_journal_id.is_none() {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "sent intent (`wire_sent = true`) must record `worker_journal_id`",
            });
        }
        if !self.wire_sent
            && (self.launched || self.lease_id.is_some() || self.terminal_receipt_digest.is_some())
        {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "unsent intent (`wire_sent = false`) cannot be launched or carry a worker lease or receipt",
            });
        }
        if self.launched && (!self.wire_sent || self.lease_id.is_none()) {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "launched intent (`launched = true`) requires `wire_sent = true` and lease binding (`lease_id` and `worker_boot_seq`)",
            });
        }
        if let Some(expires_at_ms) = self.lease_expires_at_ms {
            if self.lease_id.is_none() {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`lease_expires_at_ms` requires `lease_id`",
                });
            }
            if expires_at_ms == 0 {
                return Err(ControllerContractError::MustBePositive {
                    field: "lease_expires_at_ms",
                });
            }
        }
        if let Some(issued_jseq) = self.lease_issued_journal_seq {
            if self.lease_id.is_none() {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`lease_issued_journal_seq` requires `lease_id`",
                });
            }
            if issued_jseq == 0 {
                return Err(ControllerContractError::InvalidMonotonicSequence);
            }
        }
        if let Some(lease_jseq) = self.lease_journal_seq {
            if self.lease_id.is_none() {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`lease_journal_seq` requires `lease_id`",
                });
            }
            if lease_jseq == 0 {
                return Err(ControllerContractError::InvalidMonotonicSequence);
            }
            if let Some(issued_jseq) = self.lease_issued_journal_seq
                && lease_jseq < issued_jseq
            {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`lease_journal_seq` must be >= `lease_issued_journal_seq`",
                });
            }
        }
        match (
            &self.terminal_receipt_digest,
            &self.receipt_checkpoint_provenance,
        ) {
            (Some(digest), Some(prov)) => {
                require_digest("terminal_receipt_digest", digest)?;
                prov.validate()?;
                if let Some(ref journal_id) = self.worker_journal_id
                    && prov.incarnation.journal_id != *journal_id
                {
                    return Err(ControllerContractError::ReceiptOutsideFenceJournal {
                        receipt_journal: prov.incarnation.journal_id.clone(),
                        fence_journal: journal_id.clone(),
                    });
                }
                if let Some(lease_boot_seq) = self.worker_boot_seq
                    && prov.incarnation.boot_seq < lease_boot_seq
                {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "receipt checkpoint `boot_seq` cannot predate intent `worker_boot_seq`",
                    });
                }
                if let Some(issued_jseq) = self.lease_issued_journal_seq
                    && prov.incarnation.journal_seq < issued_jseq
                {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "receipt checkpoint `journal_seq` cannot predate `lease_issued_journal_seq`",
                    });
                }
                if let Some(lease_jseq) = self.lease_journal_seq
                    && prov.incarnation.journal_seq < lease_jseq
                {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "receipt checkpoint `journal_seq` cannot predate `lease_journal_seq`",
                    });
                }
                let intent_floor = WorkerFloor {
                    cutover_generation: self.claim_generation,
                    controller_epoch: self.controller_epoch,
                    state_incarnation: self.state_incarnation.clone(),
                    fence_seq: self.fence_seq,
                };
                if !prov.incarnation.worker_floor.is_at_least(&intent_floor) {
                    return Err(ControllerContractError::FloorRegressed);
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`terminal_receipt_digest` and `receipt_checkpoint_provenance` must be either both present or both absent",
                });
            }
            (None, None) => {}
        }
        if let Some(ref cause) = self.not_started_reason {
            cause.validate()?;
            if self.launched {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`not_started_reason` is incompatible with `launched = true`",
                });
            }
            if !matches!(
                self.state,
                IntentState::ReconciledRejected | IntentState::Canceled | IntentState::Failed
            ) {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`not_started_reason` requires terminal non-launched state (`reconciled_rejected`, `canceled`, or `failed`)",
                });
            }
            if matches!(
                cause,
                WorkerNotStartedReason::SpecRejected { .. }
                    | WorkerNotStartedReason::LeaseExpiredUnclaimed {}
                    | WorkerNotStartedReason::FenceAbortedLaunching {}
            ) && (!self.wire_sent
                || self.lease_id.is_none()
                || self.worker_boot_seq.is_none()
                || self.terminal_receipt_digest.is_none())
            {
                return Err(ControllerContractError::InconsistentIntentState {
                    reason: "`spec_rejected`, `lease_expired_unclaimed`, and `fence_aborted_launching` require `wire_sent = true`, lease binding (`lease_id` and `worker_boot_seq`), and receipt evidence (`terminal_receipt_digest` + `receipt_checkpoint_provenance`)",
                });
            }
        }
        if self.worker_settle_state == WorkerSettleState::LocalOnly
            && (self.wire_sent || self.launched || !self.state.is_terminal())
        {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "`worker_settle_state = local_only` requires `wire_sent = false`, `launched = false`, and a terminal intent state",
            });
        }
        if self.worker_settle_state == WorkerSettleState::Acked
            && (!self.wire_sent
                || !self.state.is_terminal()
                || self.terminal_receipt_digest.is_none())
        {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "`worker_settle_state = acked` requires `wire_sent = true`, a terminal intent state, and `terminal_receipt_digest` + `receipt_checkpoint_provenance`",
            });
        }
        if matches!(
            self.worker_settle_state,
            WorkerSettleState::DeferredIsolated | WorkerSettleState::IsolationCleared
        ) && !self.wire_sent
        {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "`deferred_isolated` and `isolation_cleared` require `wire_sent = true`",
            });
        }
        if self.launched && !self.attempt_charged {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "launched intent (`launched = true`) requires `attempt_charged = true`",
            });
        }
        if self.charge_preserved_by_restore && !self.attempt_charged {
            return Err(ControllerContractError::InconsistentIntentState {
                reason: "`charge_preserved_by_restore = true` requires `attempt_charged = true`",
            });
        }
        match self.state {
            IntentState::Submitting => {
                if self.launched
                    || self.terminal_receipt_digest.is_some()
                    || self.worker_settle_state != WorkerSettleState::Pending
                {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`submitting` intent must have `launched = false`, no terminal receipt, and `worker_settle_state = pending`",
                    });
                }
            }
            IntentState::Running => {
                if !self.wire_sent
                    || !self.launched
                    || self.lease_id.is_none()
                    || self.terminal_receipt_digest.is_some()
                    || self.worker_settle_state != WorkerSettleState::Pending
                {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`running` intent requires `wire_sent = true`, `launched = true`, `lease_id`, no terminal receipt, and `worker_settle_state = pending`",
                    });
                }
            }
            IntentState::Canceling => {
                if !self.wire_sent
                    || self.terminal_receipt_digest.is_some()
                    || self.worker_settle_state != WorkerSettleState::Pending
                {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`canceling` intent requires `wire_sent = true`, no terminal receipt, and `worker_settle_state = pending`",
                    });
                }
            }
            IntentState::ReconciledDone => {
                if !self.wire_sent || !self.launched || self.terminal_receipt_digest.is_none() {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`reconciled_done` intent requires `wire_sent = true`, `launched = true`, and `terminal_receipt_digest`",
                    });
                }
            }
            IntentState::ReconciledRejected => {
                if self.launched {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`reconciled_rejected` intent must have `launched = false`",
                    });
                }
            }
            IntentState::ExitedAmbiguous => {
                if !self.wire_sent || !self.launched {
                    return Err(ControllerContractError::InconsistentIntentState {
                        reason: "`exited_ambiguous` intent requires `wire_sent = true` and `launched = true`",
                    });
                }
            }
            IntentState::Failed | IntentState::Canceled => {}
        }
        Ok(())
    }
}

/// Typed audit/SSE event contract (`af/controller-event@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerEventV1 {
    pub schema: String,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub kind: String,
    pub actor: String,
    pub subject_id: String,
    pub summary: String,
}

impl ControllerEventV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_EVENT_V1, &self.schema)?;
        require_non_empty("kind", &self.kind)?;
        forbid_ant_prefix("kind", &self.kind)?;
        require_non_empty("actor", &self.actor)?;
        forbid_ant_prefix("actor", &self.actor)?;
        require_non_empty("subject_id", &self.subject_id)?;
        forbid_ant_prefix("subject_id", &self.subject_id)
    }
}

/// Typed controller operational policy (`af/controller-policy@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerPolicyV1 {
    pub schema: String,
    pub max_concurrent_runs: u32,
    pub disk_floor_bytes: u64,
    pub disk_reclaim_trigger_bytes: u64,
    pub ram_floor_bytes: u64,
    pub lease_ttl_ms: u64,
    pub max_lease_ttl_ms: u64,
    pub rpc_timestamp_skew_ms: u64,
    pub retention_horizon_hours: u64,
}

impl ControllerPolicyV1 {
    /// Default production policy matching Revision 33 / `AGENTS.md`.
    pub fn default_v1() -> Self {
        Self {
            schema: CONTROLLER_POLICY_V1.to_owned(),
            max_concurrent_runs: 8,
            disk_floor_bytes: 50 * 1024 * 1024 * 1024,
            disk_reclaim_trigger_bytes: 62 * 1024 * 1024 * 1024,
            ram_floor_bytes: 5 * 1024 * 1024 * 1024,
            lease_ttl_ms: 90_000,
            max_lease_ttl_ms: 300_000,
            rpc_timestamp_skew_ms: 300_000,
            retention_horizon_hours: 72,
        }
    }

    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_POLICY_V1, &self.schema)?;
        const MIN_DISK_FLOOR: u64 = 12 * 1024 * 1024 * 1024;
        if self.max_concurrent_runs == 0 {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "max_concurrent_runs must be >= 1",
            });
        }
        if self.disk_floor_bytes < MIN_DISK_FLOOR {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "disk_floor_bytes must be >= 12 GiB",
            });
        }
        if self.disk_reclaim_trigger_bytes < self.disk_floor_bytes {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "disk_reclaim_trigger_bytes must be >= disk_floor_bytes",
            });
        }
        if self.lease_ttl_ms == 0 || self.max_lease_ttl_ms < self.lease_ttl_ms {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "lease_ttl_ms must be > 0 and <= max_lease_ttl_ms",
            });
        }
        if self.retention_horizon_hours < 72 {
            return Err(ControllerContractError::InvalidPolicy {
                reason: "retention_horizon_hours must be >= 72",
            });
        }
        Ok(())
    }
}

/// Finding severity in a mechanical continuation review receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewFindingSeverity {
    Blocker,
    Major,
    Minor,
}

/// Typed finding entry inside `af/controller-review-receipt@1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFindingV1 {
    pub finding_id: String,
    pub severity: ReviewFindingSeverity,
    pub scope_path: String,
    pub rule_category: String,
}

impl ReviewFindingV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("finding_id", &self.finding_id)?;
        forbid_ant_prefix("finding_id", &self.finding_id)?;
        require_non_empty("scope_path", &self.scope_path)?;
        require_non_empty("rule_category", &self.rule_category)
    }
}

/// Typed mechanical continuation review receipt (`af/controller-review-receipt@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerReviewReceiptV1 {
    pub schema: String,
    pub receipt_digest: String,
    pub base_commit: String,
    pub head_commit: String,
    pub tree_digest: String,
    pub policy_digest: String,
    pub blocker_count: u32,
    pub findings: Vec<ReviewFindingV1>,
    pub changed_files: Vec<String>,
}

impl ControllerReviewReceiptV1 {
    /// Canonical domain-separated `sha256:<64-hex>` digest binding all review-receipt content
    /// fields (excluding `receipt_digest`).
    pub fn canonical_content_digest(&self) -> String {
        #[derive(Serialize)]
        struct CanonicalReviewReceiptDigestPayload<'a> {
            schema: &'a str,
            base_commit: &'a str,
            head_commit: &'a str,
            tree_digest: &'a str,
            policy_digest: &'a str,
            blocker_count: u32,
            findings: &'a [ReviewFindingV1],
            changed_files: &'a [String],
        }
        canonical_tagged_digest(
            "af/controller-review-receipt@1:digest",
            &CanonicalReviewReceiptDigestPayload {
                schema: &self.schema,
                base_commit: &self.base_commit,
                head_commit: &self.head_commit,
                tree_digest: &self.tree_digest,
                policy_digest: &self.policy_digest,
                blocker_count: self.blocker_count,
                findings: &self.findings,
                changed_files: &self.changed_files,
            },
        )
    }

    pub fn validate(&self) -> Result<()> {
        require_schema(CONTROLLER_REVIEW_RECEIPT_V1, &self.schema)?;
        require_digest("receipt_digest", &self.receipt_digest)?;
        require_non_empty("base_commit", &self.base_commit)?;
        forbid_ant_prefix("base_commit", &self.base_commit)?;
        require_non_empty("head_commit", &self.head_commit)?;
        forbid_ant_prefix("head_commit", &self.head_commit)?;
        require_digest("tree_digest", &self.tree_digest)?;
        require_digest("policy_digest", &self.policy_digest)?;
        let mut actual_blockers = 0u32;
        let mut seen_findings = BTreeSet::new();
        for f in &self.findings {
            f.validate()?;
            if !seen_findings.insert(f.finding_id.as_str()) {
                return Err(ControllerContractError::InvalidPolicy {
                    reason: "review receipt contains duplicate `finding_id`",
                });
            }
            if f.severity == ReviewFindingSeverity::Blocker {
                actual_blockers = actual_blockers.saturating_add(1);
            }
        }
        if actual_blockers != self.blocker_count {
            return Err(ControllerContractError::BlockerCountMismatch {
                declared: self.blocker_count,
                actual: actual_blockers,
            });
        }
        let mut seen_paths = BTreeSet::new();
        for path in &self.changed_files {
            require_non_empty("changed_files", path)?;
            if !seen_paths.insert(path.as_str()) {
                return Err(ControllerContractError::InvalidPolicy {
                    reason: "review receipt contains duplicate `changed_files` entry",
                });
            }
        }
        if self.receipt_digest != self.canonical_content_digest() {
            return Err(ControllerContractError::DispatchBindingMismatch {
                field: "receipt_digest",
            });
        }
        Ok(())
    }
}

/// Kind of settlement target for `POST /v1/worker/settle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerSettleKind {
    Attempt,
    Reclaim,
}

/// Signed disposition returned by `dispatch`, `cancel`, and `reconcile-abort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerDisposition {
    Spawned,
    Expiring,
    Terminal,
    NotStarted,
}

/// Attempt reconstruction metadata carried on worker leases, claims, tombstones, and receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptMetadataV1 {
    pub job_id: String,
    pub submitter_owner: String,
    pub idempotency_key: String,
    pub attempt_no: u32,
    pub intent_id: String,
    pub spec_digest: String,
    pub grant_id: Option<String>,
    pub reserved_tokens: u64,
    pub exclusive: bool,
    pub claim_generation: u64,
    pub binding_digest: String,
}

impl AttemptMetadataV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("job_id", &self.job_id)?;
        forbid_ant_prefix("job_id", &self.job_id)?;
        require_non_empty("submitter_owner", &self.submitter_owner)?;
        forbid_ant_prefix("submitter_owner", &self.submitter_owner)?;
        require_non_empty("idempotency_key", &self.idempotency_key)?;
        forbid_ant_prefix("idempotency_key", &self.idempotency_key)?;
        if self.attempt_no == 0 {
            return Err(ControllerContractError::InvalidAttemptBounds);
        }
        require_non_empty("intent_id", &self.intent_id)?;
        forbid_ant_prefix("intent_id", &self.intent_id)?;
        require_digest("spec_digest", &self.spec_digest)?;
        match self.grant_id {
            Some(ref grant_id) => {
                require_non_empty("grant_id", grant_id)?;
                forbid_ant_prefix("grant_id", grant_id)?;
                if self.reserved_tokens == 0 {
                    return Err(ControllerContractError::FundedAttemptRequiresPositiveReservation);
                }
            }
            None => {
                if self.reserved_tokens > 0 {
                    return Err(ControllerContractError::UnfundedAttemptHasReservedTokens {
                        reserved_tokens: self.reserved_tokens,
                    });
                }
            }
        }
        require_digest("binding_digest", &self.binding_digest)
    }
}

/// `POST /v1/worker/fence` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFenceRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: Option<ContinuityBaseline>,
}

impl WorkerFenceRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        if let Some(ref baseline) = self.continuity_baseline {
            baseline.validate()?;
            validate_authority_against_baseline(&self.acting_authority, baseline)?;
        }
        Ok(())
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-fence-request@1",
            self,
        ))
    }
}

/// `POST /v1/worker/lease` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLeaseRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub metadata: AttemptMetadataV1,
    pub lease_ttl_ms: u64,
}

impl WorkerLeaseRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        self.metadata.validate()?;
        if self.metadata.claim_generation != self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "lease request claim_generation must equal acting_authority cutover_generation",
            });
        }
        if self.lease_ttl_ms == 0 {
            return Err(ControllerContractError::MustBePositive {
                field: "lease_ttl_ms",
            });
        }
        Ok(())
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-lease-request@1",
            self,
        ))
    }
}

/// `POST /v1/worker/lease-renew` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLeaseRenewRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub claim_generation: u64,
    pub job_id: String,
    pub attempt_no: u32,
    pub intent_id: String,
    pub lease_id: String,
    pub lease_boot_seq: u64,
    pub extend_by_ms: u64,
}

impl WorkerLeaseRenewRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        if self.claim_generation != self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "lease-renew request claim_generation must equal acting_authority cutover_generation",
            });
        }
        require_non_empty("job_id", &self.job_id)?;
        forbid_ant_prefix("job_id", &self.job_id)?;
        if self.attempt_no == 0 {
            return Err(ControllerContractError::InvalidAttemptBounds);
        }
        require_non_empty("intent_id", &self.intent_id)?;
        forbid_ant_prefix("intent_id", &self.intent_id)?;
        require_non_empty("lease_id", &self.lease_id)?;
        forbid_ant_prefix("lease_id", &self.lease_id)?;
        if self.lease_boot_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if self.lease_boot_seq != self.continuity_baseline.expected_min_boot_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "lease-renew request lease_boot_seq must match continuity_baseline.expected_min_boot_seq",
            });
        }
        if self.extend_by_ms == 0 {
            return Err(ControllerContractError::MustBePositive {
                field: "extend_by_ms",
            });
        }
        Ok(())
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-lease-renew-request@1",
            self,
        ))
    }
}

/// `POST /v1/worker/dispatch` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerDispatchRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub lease_id: String,
    pub lease_boot_seq: u64,
    pub lease_issued_journal_seq: u64,
    pub metadata: AttemptMetadataV1,
    pub spec_json: serde_json::Value,
    pub env_overrides: BTreeMap<String, String>,
}

impl WorkerDispatchRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        require_non_empty("lease_id", &self.lease_id)?;
        forbid_ant_prefix("lease_id", &self.lease_id)?;
        if self.lease_boot_seq == 0 || self.lease_issued_journal_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if self.lease_boot_seq != self.continuity_baseline.expected_min_boot_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "dispatch request lease_boot_seq must match continuity_baseline.expected_min_boot_seq",
            });
        }
        if self.lease_issued_journal_seq > self.continuity_baseline.expected_min_journal_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "dispatch request `lease_issued_journal_seq` cannot exceed `expected_min_journal_seq`",
            });
        }
        self.metadata.validate()?;
        if self.metadata.claim_generation != self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "dispatch request claim_generation must equal acting_authority cutover_generation",
            });
        }
        let actual_spec_digest = canonical_spec_digest(&self.spec_json);
        if actual_spec_digest != self.metadata.spec_digest {
            return Err(ControllerContractError::DispatchBindingMismatch {
                field: "spec_digest",
            });
        }
        let actual_binding_digest =
            canonical_dispatch_binding_digest(&self.metadata.spec_digest, &self.env_overrides);
        if actual_binding_digest != self.metadata.binding_digest {
            return Err(ControllerContractError::DispatchBindingMismatch {
                field: "binding_digest",
            });
        }
        Ok(())
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-dispatch-request@1",
            self,
        ))
    }
}

/// Operation discriminator for `POST /v1/worker/cancel` vs `POST /v1/worker/reconcile-abort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerAttemptControlOp {
    Cancel,
    ReconcileAbort,
}

impl WorkerAttemptControlOp {
    const fn digest_domain(self) -> &'static str {
        match self {
            Self::Cancel => "af/controller-worker-cancel-request@1",
            Self::ReconcileAbort => "af/controller-worker-reconcile-abort-request@1",
        }
    }
}

/// `POST /v1/worker/cancel` and `POST /v1/worker/reconcile-abort` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAttemptControlRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub expected_lease_id: Option<String>,
    pub expected_lease_boot_seq: Option<u64>,
    pub metadata: AttemptMetadataV1,
}

impl WorkerAttemptControlRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        match (&self.expected_lease_id, self.expected_lease_boot_seq) {
            (Some(lease_id), Some(boot_seq)) => {
                require_non_empty("expected_lease_id", lease_id)?;
                forbid_ant_prefix("expected_lease_id", lease_id)?;
                if boot_seq == 0 {
                    return Err(ControllerContractError::InvalidMonotonicSequence);
                }
                if boot_seq > self.continuity_baseline.expected_min_boot_seq {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "control request `expected_lease_boot_seq` cannot exceed `expected_min_boot_seq`",
                    });
                }
            }
            (None, None) => {}
            _ => {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`expected_lease_id` and `expected_lease_boot_seq` must be either both present or both absent",
                });
            }
        }
        self.metadata.validate()?;
        if self.metadata.claim_generation > self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "attempt control request claim_generation exceeds acting_authority cutover_generation",
            });
        }
        Ok(())
    }

    pub fn canonical_request_digest(&self, op: WorkerAttemptControlOp) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(op.digest_domain(), self))
    }

    pub fn canonical_cancel_request_digest(&self) -> Result<String> {
        self.canonical_request_digest(WorkerAttemptControlOp::Cancel)
    }

    pub fn canonical_reconcile_abort_request_digest(&self) -> Result<String> {
        self.canonical_request_digest(WorkerAttemptControlOp::ReconcileAbort)
    }
}

/// `POST /v1/worker/settle` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSettleRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub kind: WorkerSettleKind,
    pub claim_generation: u64,
    pub id: String,
    pub outcome_digest: String,
}

impl WorkerSettleRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        if self.claim_generation > self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "settle request claim_generation exceeds acting_authority cutover_generation",
            });
        }
        require_non_empty("id", &self.id)?;
        forbid_ant_prefix("id", &self.id)?;
        require_digest("outcome_digest", &self.outcome_digest)
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-settle-request@1",
            self,
        ))
    }
}

/// `POST /v1/worker/reclaim` request payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReclaimRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub claim_generation: u64,
    pub reclaim_id: String,
}

impl WorkerReclaimRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        if self.claim_generation != self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "reclaim request claim_generation must equal acting_authority cutover_generation",
            });
        }
        require_non_empty("reclaim_id", &self.reclaim_id)?;
        forbid_ant_prefix("reclaim_id", &self.reclaim_id)
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-reclaim-request@1",
            self,
        ))
    }
}

/// `POST /v1/worker/reclaim-abort` request payload (G5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReclaimAbortRequestV1 {
    pub timestamp_utc_ms: u64,
    pub request_nonce: String,
    pub acting_authority: WorkerFloor,
    pub continuity_baseline: ContinuityBaseline,
    pub claim_generation: u64,
    pub reclaim_id: String,
}

impl WorkerReclaimAbortRequestV1 {
    pub fn validate(&self) -> Result<()> {
        require_non_empty("request_nonce", &self.request_nonce)?;
        forbid_ant_prefix("request_nonce", &self.request_nonce)?;
        self.acting_authority.validate()?;
        self.continuity_baseline.validate()?;
        validate_post_fence_authority_against_baseline(
            &self.acting_authority,
            &self.continuity_baseline,
        )?;
        if self.claim_generation > self.acting_authority.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "reclaim-abort request claim_generation exceeds acting_authority cutover_generation",
            });
        }
        require_non_empty("reclaim_id", &self.reclaim_id)?;
        forbid_ant_prefix("reclaim_id", &self.reclaim_id)
    }

    pub fn canonical_request_digest(&self) -> Result<String> {
        self.validate()?;
        Ok(canonical_tagged_digest(
            "af/controller-worker-reclaim-abort-request@1",
            self,
        ))
    }
}

/// Signed worker-pushed `POST /v1/workers/{id}/heartbeat` payload
/// (`af/controller-worker-heartbeat@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerHeartbeatV1 {
    pub schema: String,
    pub incarnation: WorkerIncarnation,
    pub telemetry_seq: u64,
    pub oom_kill_count: u64,
    pub mem_available_bytes: u64,
    pub free_disk_bytes: u64,
    pub cpu_count: u32,
    pub active_attempts: Vec<(String, String)>,
    pub active_reclaim_lock_id: Option<String>,
    pub signature: String,
}

impl WorkerHeartbeatV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_HEARTBEAT_V1, &self.schema)?;
        self.incarnation.validate()?;
        if self.telemetry_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        let mut seen_jobs: BTreeSet<&str> = BTreeSet::new();
        let mut seen_intents: BTreeSet<&str> = BTreeSet::new();
        for (job_id, intent_id) in &self.active_attempts {
            require_non_empty("active_attempts.job_id", job_id)?;
            forbid_ant_prefix("active_attempts.job_id", job_id)?;
            require_non_empty("active_attempts.intent_id", intent_id)?;
            forbid_ant_prefix("active_attempts.intent_id", intent_id)?;
            if !seen_jobs.insert(job_id.as_str()) || !seen_intents.insert(intent_id.as_str()) {
                return Err(ControllerContractError::DuplicateAttemptInFenceSnapshot {
                    job_id: job_id.clone(),
                    attempt_no: 0,
                    intent_id: intent_id.clone(),
                });
            }
        }
        if let Some(ref lock_id) = self.active_reclaim_lock_id {
            require_non_empty("active_reclaim_lock_id", lock_id)?;
            forbid_ant_prefix("active_reclaim_lock_id", lock_id)?;
        }
        require_ed25519_signature(&self.signature)
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalHeartbeatPayload<'a> {
            schema: &'a str,
            incarnation: &'a WorkerIncarnation,
            telemetry_seq: u64,
            oom_kill_count: u64,
            mem_available_bytes: u64,
            free_disk_bytes: u64,
            cpu_count: u32,
            active_attempts: &'a [(String, String)],
            active_reclaim_lock_id: Option<&'a str>,
        }
        Ok(canonical_signing_bytes(
            WORKER_HEARTBEAT_V1,
            &CanonicalHeartbeatPayload {
                schema: &self.schema,
                incarnation: &self.incarnation,
                telemetry_seq: self.telemetry_seq,
                oom_kill_count: self.oom_kill_count,
                mem_available_bytes: self.mem_available_bytes,
                free_disk_bytes: self.free_disk_bytes,
                cpu_count: self.cpu_count,
                active_attempts: &self.active_attempts,
                active_reclaim_lock_id: self.active_reclaim_lock_id.as_deref(),
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, verifier: F) -> Result<()>
    where
        F: FnOnce(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)
    }
}

/// Reason a worker rejected a fencing or mutating RPC with `409 Conflict`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerConflictKind {
    FloorDowngrade,
    SplitIncarnation,
    JournalContinuityLost,
    BootFenceRequired,
    StaleFenceCheckpoint,
    ActiveLeaseConflict,
}

/// Signed `409 Conflict` / continuity-loss response envelope (`af/controller-worker-fence-conflict@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFenceConflictV1 {
    pub schema: String,
    pub request_digest: String,
    pub conflict_kind: WorkerConflictKind,
    pub incarnation: WorkerIncarnation,
    pub signature: String,
}

impl WorkerFenceConflictV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_FENCE_CONFLICT_V1, &self.schema)?;
        require_digest("request_digest", &self.request_digest)?;
        self.incarnation.validate()?;
        require_ed25519_signature(&self.signature)
    }

    pub fn matches_request(&self, expected_request_digest: &str) -> bool {
        self.request_digest == expected_request_digest
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalFenceConflictPayload<'a> {
            schema: &'a str,
            request_digest: &'a str,
            conflict_kind: WorkerConflictKind,
            incarnation: &'a WorkerIncarnation,
        }
        Ok(canonical_signing_bytes(
            WORKER_FENCE_CONFLICT_V1,
            &CanonicalFenceConflictPayload {
                schema: &self.schema,
                request_digest: &self.request_digest,
                conflict_kind: self.conflict_kind,
                incarnation: &self.incarnation,
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, verifier: F) -> Result<()>
    where
        F: FnOnce(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)
    }
}

/// Authenticated terminal outcome for `WorkerDisposition::Terminal` receipts (M2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerTerminalOutcome {
    Succeeded {},
    Failed { reason: String },
    Canceled { reason: String },
    ExitedAmbiguous { reason: String },
}

impl WorkerTerminalOutcome {
    pub const fn is_verified_outcome(&self) -> bool {
        !matches!(self, Self::ExitedAmbiguous { .. })
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Succeeded {} => Ok(()),
            Self::Failed { reason }
            | Self::Canceled { reason }
            | Self::ExitedAmbiguous { reason } => {
                require_non_empty("terminal_outcome.reason", reason)
            }
        }
    }
}

/// Authenticated reason for `WorkerDisposition::NotStarted` tombstones (G3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerNotStartedReason {
    SpecRejected { reason: String },
    LeaseExpiredUnclaimed {},
    FenceAbortedLaunching {},
    ReconcileAbortedPreLaunch {},
    CanceledPreLaunch {},
}

impl WorkerNotStartedReason {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SpecRejected { reason } => require_non_empty("not_started_reason.reason", reason),
            Self::LeaseExpiredUnclaimed {}
            | Self::FenceAbortedLaunching {}
            | Self::ReconcileAbortedPreLaunch {}
            | Self::CanceledPreLaunch {} => Ok(()),
        }
    }
}

/// Signed attempt disposition / receipt envelope (`af/controller-worker-attempt-receipt@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAttemptReceiptV1 {
    pub schema: String,
    pub disposition: WorkerDisposition,
    pub terminal_outcome: Option<WorkerTerminalOutcome>,
    pub not_started_reason: Option<WorkerNotStartedReason>,
    pub attempt: AttemptMetadataV1,
    pub incarnation: WorkerIncarnation,
    pub lease_id: Option<String>,
    pub lease_boot_seq: Option<u64>,
    pub receipt_digest: String,
    pub observed_tokens: Option<u64>,
    pub review_receipt: Option<ControllerReviewReceiptV1>,
    pub signature: String,
}

impl WorkerAttemptReceiptV1 {
    pub fn canonical_content_digest(&self) -> String {
        #[derive(Serialize)]
        struct CanonicalAttemptReceiptDigestPayload<'a> {
            schema: &'a str,
            disposition: WorkerDisposition,
            terminal_outcome: Option<&'a WorkerTerminalOutcome>,
            not_started_reason: Option<&'a WorkerNotStartedReason>,
            attempt: &'a AttemptMetadataV1,
            incarnation: &'a WorkerIncarnation,
            lease_id: Option<&'a str>,
            lease_boot_seq: Option<u64>,
            observed_tokens: Option<u64>,
            review_receipt: Option<&'a ControllerReviewReceiptV1>,
        }
        canonical_tagged_digest(
            "af/controller-worker-attempt-receipt@1:digest",
            &CanonicalAttemptReceiptDigestPayload {
                schema: &self.schema,
                disposition: self.disposition,
                terminal_outcome: self.terminal_outcome.as_ref(),
                not_started_reason: self.not_started_reason.as_ref(),
                attempt: &self.attempt,
                incarnation: &self.incarnation,
                lease_id: self.lease_id.as_deref(),
                lease_boot_seq: self.lease_boot_seq,
                observed_tokens: self.observed_tokens,
                review_receipt: self.review_receipt.as_ref(),
            },
        )
    }

    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_ATTEMPT_RECEIPT_V1, &self.schema)?;
        self.attempt.validate()?;
        self.incarnation.validate()?;
        match (&self.lease_id, self.lease_boot_seq) {
            (Some(lease_id), Some(lease_boot_seq)) => {
                require_non_empty("lease_id", lease_id)?;
                forbid_ant_prefix("lease_id", lease_id)?;
                if lease_boot_seq == 0 {
                    return Err(ControllerContractError::InvalidMonotonicSequence);
                }
                if lease_boot_seq > self.incarnation.boot_seq {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "lease_boot_seq exceeds receipt incarnation boot_seq",
                    });
                }
            }
            (None, None) => {}
            _ => {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`lease_id` and `lease_boot_seq` must be either both present or both absent",
                });
            }
        }
        require_digest("receipt_digest", &self.receipt_digest)?;
        match self.disposition {
            WorkerDisposition::Terminal => {
                if self.lease_id.is_none() {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "terminal disposition requires `lease_id` and `lease_boot_seq`",
                    });
                }
                let Some(ref outcome) = self.terminal_outcome else {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "terminal disposition requires `terminal_outcome`",
                    });
                };
                outcome.validate()?;
                if self.not_started_reason.is_some() {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "terminal disposition forbids `not_started_reason`",
                    });
                }
                if !outcome.is_verified_outcome()
                    && (self.review_receipt.is_some() || self.observed_tokens.is_some())
                {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "`exited_ambiguous` terminal outcome forbids `review_receipt` and `observed_tokens`",
                    });
                }
            }
            WorkerDisposition::NotStarted => {
                let Some(ref cause) = self.not_started_reason else {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "not_started disposition requires `not_started_reason`",
                    });
                };
                cause.validate()?;
                let requires_lease = matches!(
                    cause,
                    WorkerNotStartedReason::SpecRejected { .. }
                        | WorkerNotStartedReason::LeaseExpiredUnclaimed {}
                        | WorkerNotStartedReason::FenceAbortedLaunching {}
                );
                if requires_lease && self.lease_id.is_none() {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "lease-bound not_started cause requires `lease_id` and `lease_boot_seq`",
                    });
                }
                if matches!(cause, WorkerNotStartedReason::SpecRejected { .. })
                    && self.lease_boot_seq != Some(self.incarnation.boot_seq)
                {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "`spec_rejected` tombstone must share the OS boot of its lease",
                    });
                }
                if self.terminal_outcome.is_some()
                    || self.review_receipt.is_some()
                    || self.observed_tokens.is_some()
                {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "not_started disposition forbids `terminal_outcome`, `review_receipt`, and `observed_tokens`",
                    });
                }
            }
            WorkerDisposition::Spawned | WorkerDisposition::Expiring => {
                if self.lease_id.is_none() {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "active (`spawned`/`expiring`) disposition requires `lease_id` and `lease_boot_seq`",
                    });
                }
                if self.lease_boot_seq != Some(self.incarnation.boot_seq) {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "active (`spawned`/`expiring`) receipt must bind a lease from the signing incarnation's current OS boot",
                    });
                }
                if self.terminal_outcome.is_some()
                    || self.not_started_reason.is_some()
                    || self.review_receipt.is_some()
                {
                    return Err(ControllerContractError::InconsistentReceiptDisposition {
                        reason: "nonterminal disposition forbids terminal outcome, not_started reason, and review receipt",
                    });
                }
            }
        }
        if let Some(ref review) = self.review_receipt {
            review.validate()?;
        }
        if self.attempt.claim_generation > self.incarnation.worker_floor.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "attempt claim_generation exceeds receipt incarnation cutover_generation",
            });
        }
        require_ed25519_signature(&self.signature)?;
        if self.receipt_digest != self.canonical_content_digest() {
            return Err(ControllerContractError::DispatchBindingMismatch {
                field: "receipt_digest",
            });
        }
        Ok(())
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalAttemptReceiptPayload<'a> {
            schema: &'a str,
            disposition: WorkerDisposition,
            terminal_outcome: Option<&'a WorkerTerminalOutcome>,
            not_started_reason: Option<&'a WorkerNotStartedReason>,
            attempt: &'a AttemptMetadataV1,
            incarnation: &'a WorkerIncarnation,
            lease_id: Option<&'a str>,
            lease_boot_seq: Option<u64>,
            receipt_digest: &'a str,
            observed_tokens: Option<u64>,
            review_receipt: Option<&'a ControllerReviewReceiptV1>,
        }
        Ok(canonical_signing_bytes(
            WORKER_ATTEMPT_RECEIPT_V1,
            &CanonicalAttemptReceiptPayload {
                schema: &self.schema,
                disposition: self.disposition,
                terminal_outcome: self.terminal_outcome.as_ref(),
                not_started_reason: self.not_started_reason.as_ref(),
                attempt: &self.attempt,
                incarnation: &self.incarnation,
                lease_id: self.lease_id.as_deref(),
                lease_boot_seq: self.lease_boot_seq,
                receipt_digest: &self.receipt_digest,
                observed_tokens: self.observed_tokens,
                review_receipt: self.review_receipt.as_ref(),
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, verifier: F) -> Result<()>
    where
        F: FnOnce(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)
    }
}

/// Operation discriminator for request-bound synchronous attempt RPC replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAttemptRpcOp {
    Dispatch,
    Cancel,
    ReconcileAbort,
}

impl From<WorkerAttemptControlOp> for WorkerAttemptRpcOp {
    fn from(op: WorkerAttemptControlOp) -> Self {
        match op {
            WorkerAttemptControlOp::Cancel => Self::Cancel,
            WorkerAttemptControlOp::ReconcileAbort => Self::ReconcileAbort,
        }
    }
}

/// Signed request-bound synchronous HTTP 200 response envelope for `dispatch`, `cancel`, and
/// `reconcile-abort` (`af/controller-worker-attempt-rpc-response@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAttemptRpcResponseV1 {
    pub schema: String,
    pub operation: WorkerAttemptRpcOp,
    pub request_digest: String,
    pub incarnation: WorkerIncarnation,
    pub receipt: WorkerAttemptReceiptV1,
    pub signature: String,
}

impl WorkerAttemptRpcResponseV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_ATTEMPT_RPC_RESPONSE_V1, &self.schema)?;
        require_digest("request_digest", &self.request_digest)?;
        self.incarnation.validate()?;
        self.receipt.validate()?;
        if self.receipt.incarnation.journal_id != self.incarnation.journal_id {
            return Err(ControllerContractError::ReceiptOutsideFenceJournal {
                receipt_journal: self.receipt.incarnation.journal_id.clone(),
                fence_journal: self.incarnation.journal_id.clone(),
            });
        }
        if self.receipt.incarnation.journal_seq > self.incarnation.journal_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "embedded receipt journal_seq exceeds enclosing attempt RPC reply journal_seq",
            });
        }
        if self.receipt.incarnation.journal_seq == self.incarnation.journal_seq
            && self.receipt.incarnation != self.incarnation
        {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "embedded receipt at identical journal_seq disagrees with enclosing attempt RPC reply incarnation",
            });
        }
        if self.receipt.incarnation.boot_seq > self.incarnation.boot_seq
            || self.receipt.incarnation.daemon_seq > self.incarnation.daemon_seq
            || !self
                .incarnation
                .worker_floor
                .is_at_least(&self.receipt.incarnation.worker_floor)
        {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "embedded receipt incarnation exceeds enclosing attempt RPC reply bounds",
            });
        }
        if self.receipt.incarnation.boot_seq == self.incarnation.boot_seq {
            if self.receipt.incarnation.boot_id != self.incarnation.boot_id {
                return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                    reason: "embedded receipt boot_id contradicts enclosing attempt RPC reply boot_id for identical boot_seq",
                });
            }
        } else if self.receipt.incarnation.boot_id == self.incarnation.boot_id {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "embedded receipt reuses enclosing boot_id across distinct boot_seq values",
            });
        }
        if matches!(
            self.receipt.disposition,
            WorkerDisposition::Spawned | WorkerDisposition::Expiring
        ) && (self.receipt.incarnation.boot_seq != self.incarnation.boot_seq
            || self.receipt.incarnation.boot_id != self.incarnation.boot_id
            || self.receipt.lease_boot_seq != Some(self.incarnation.boot_seq))
        {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "active (`spawned`/`expiring`) attempt RPC receipt must belong to the enclosing reply's current OS boot",
            });
        }
        require_ed25519_signature(&self.signature)
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalAttemptRpcResponsePayload<'a> {
            schema: &'a str,
            operation: WorkerAttemptRpcOp,
            request_digest: &'a str,
            incarnation: &'a WorkerIncarnation,
            receipt: &'a WorkerAttemptReceiptV1,
        }
        Ok(canonical_signing_bytes(
            WORKER_ATTEMPT_RPC_RESPONSE_V1,
            &CanonicalAttemptRpcResponsePayload {
                schema: &self.schema,
                operation: self.operation,
                request_digest: &self.request_digest,
                incarnation: &self.incarnation,
                receipt: &self.receipt,
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, mut verifier: F) -> Result<()>
    where
        F: FnMut(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)?;
        self.receipt.verify_signature_with(verifier)
    }
}

/// Worker-side reclaim lifecycle disposition carried in fencing journals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerReclaimDisposition {
    Launching,
    Active,
    Aborted,
    Completed,
}

/// Versioned reclaim record returned in worker fence journals (`af/controller-worker-reclaim-record@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerReclaimRecordV1 {
    pub schema: String,
    pub reclaim_id: String,
    pub claim_generation: u64,
    pub disposition: WorkerReclaimDisposition,
    pub receipt_digest: Option<String>,
    pub settled: bool,
}

impl WorkerReclaimRecordV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_RECLAIM_RECORD_V1, &self.schema)?;
        require_non_empty("reclaim_id", &self.reclaim_id)?;
        forbid_ant_prefix("reclaim_id", &self.reclaim_id)?;
        match self.disposition {
            WorkerReclaimDisposition::Aborted | WorkerReclaimDisposition::Completed => {
                let Some(ref digest) = self.receipt_digest else {
                    return Err(ControllerContractError::MissingReclaimReceiptDigest {
                        reclaim_id: self.reclaim_id.clone(),
                    });
                };
                require_digest("receipt_digest", digest)?;
            }
            WorkerReclaimDisposition::Launching | WorkerReclaimDisposition::Active => {
                if self.settled {
                    return Err(ControllerContractError::NonterminalReclaimSettled {
                        reclaim_id: self.reclaim_id.clone(),
                    });
                }
                if let Some(ref digest) = self.receipt_digest {
                    require_digest("receipt_digest", digest)?;
                }
            }
        }
        Ok(())
    }
}

/// Signed `POST /v1/worker/fence` 200 OK response envelope (`af/controller-worker-fence-response@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFenceResponseV1 {
    pub schema: String,
    pub request_digest: String,
    pub prev_worker_floor: Option<WorkerFloor>,
    pub incarnation: WorkerIncarnation,
    pub active_claims: Vec<WorkerAttemptReceiptV1>,
    pub tombstones: Vec<WorkerAttemptReceiptV1>,
    pub terminal_receipts: Vec<WorkerAttemptReceiptV1>,
    pub reclaims: Vec<WorkerReclaimRecordV1>,
    pub signature: String,
}

impl WorkerFenceResponseV1 {
    pub fn matches_request(&self, expected_request_digest: &str) -> bool {
        self.request_digest == expected_request_digest
    }

    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_FENCE_RESPONSE_V1, &self.schema)?;
        require_digest("request_digest", &self.request_digest)?;
        self.incarnation.validate()?;
        if let Some(ref prev) = self.prev_worker_floor {
            prev.validate()?;
            if !self.incarnation.worker_floor.is_at_least(prev) {
                return Err(ControllerContractError::FloorRegressed);
            }
        }

        let mut seen_attempts: BTreeSet<(&str, u32)> = BTreeSet::new();
        let mut seen_intents: BTreeSet<&str> = BTreeSet::new();
        let mut job_identity: BTreeMap<&str, (&str, &str, &str, Option<&str>)> = BTreeMap::new();
        let mut boot_seq_to_id: BTreeMap<u64, &str> = BTreeMap::new();
        let mut boot_id_to_seq: BTreeMap<&str, u64> = BTreeMap::new();
        let mut floor_incarnations: BTreeMap<(u64, u64), &str> = BTreeMap::new();
        boot_seq_to_id.insert(self.incarnation.boot_seq, self.incarnation.boot_id.as_str());
        boot_id_to_seq.insert(self.incarnation.boot_id.as_str(), self.incarnation.boot_seq);
        floor_incarnations.insert(
            (
                self.incarnation.worker_floor.cutover_generation,
                self.incarnation.worker_floor.controller_epoch,
            ),
            self.incarnation.worker_floor.state_incarnation.as_str(),
        );
        if let Some(ref prev) = self.prev_worker_floor {
            let key = (prev.cutover_generation, prev.controller_epoch);
            if let Some(&existing) = floor_incarnations.get(&key) {
                if existing != prev.state_incarnation.as_str() {
                    return Err(ControllerContractError::FloorRegressed);
                }
            } else {
                floor_incarnations.insert(key, prev.state_incarnation.as_str());
            }
        }
        let mut nested_incarnations: Vec<&WorkerIncarnation> = Vec::new();

        #[allow(clippy::type_complexity, clippy::too_many_arguments)]
        fn record_entry<'a>(
            incarnation: &WorkerIncarnation,
            receipt: &'a WorkerAttemptReceiptV1,
            active_boot_only: bool,
            seen_attempts: &mut BTreeSet<(&'a str, u32)>,
            seen_intents: &mut BTreeSet<&'a str>,
            job_identity: &mut BTreeMap<&'a str, (&'a str, &'a str, &'a str, Option<&'a str>)>,
            boot_seq_to_id: &mut BTreeMap<u64, &'a str>,
            boot_id_to_seq: &mut BTreeMap<&'a str, u64>,
            floor_incarnations: &mut BTreeMap<(u64, u64), &'a str>,
            nested_incarnations: &mut Vec<&'a WorkerIncarnation>,
        ) -> Result<()> {
            receipt.validate()?;
            if receipt.incarnation.journal_id != incarnation.journal_id {
                return Err(ControllerContractError::ReceiptOutsideFenceJournal {
                    receipt_journal: receipt.incarnation.journal_id.clone(),
                    fence_journal: incarnation.journal_id.clone(),
                });
            }
            if receipt.incarnation.journal_seq > incarnation.journal_seq
                || receipt.incarnation.boot_seq > incarnation.boot_seq
                || receipt.incarnation.daemon_seq > incarnation.daemon_seq
                || !incarnation
                    .worker_floor
                    .is_at_least(&receipt.incarnation.worker_floor)
            {
                return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                    reason: "nested receipt incarnation exceeds enclosing fence snapshot",
                });
            }
            let r_floor = &receipt.incarnation.worker_floor;
            let floor_key = (r_floor.cutover_generation, r_floor.controller_epoch);
            if let Some(&prev_inc_id) = floor_incarnations.get(&floor_key) {
                if prev_inc_id != r_floor.state_incarnation.as_str() {
                    return Err(ControllerContractError::FloorRegressed);
                }
            } else {
                floor_incarnations.insert(floor_key, r_floor.state_incarnation.as_str());
            }
            nested_incarnations.push(&receipt.incarnation);
            let r_bseq = receipt.incarnation.boot_seq;
            let r_bid = receipt.incarnation.boot_id.as_str();
            if let Some(&prev_bid) = boot_seq_to_id.get(&r_bseq) {
                if prev_bid != r_bid {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "fence snapshot contains contradictory boot_id values for the same boot_seq",
                    });
                }
            } else {
                boot_seq_to_id.insert(r_bseq, r_bid);
            }
            if let Some(&prev_bseq) = boot_id_to_seq.get(r_bid) {
                if prev_bseq != r_bseq {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "fence snapshot reuses a boot_id across distinct boot_seq values",
                    });
                }
            } else {
                boot_id_to_seq.insert(r_bid, r_bseq);
            }
            if active_boot_only
                && (receipt.incarnation.boot_seq != incarnation.boot_seq
                    || receipt.incarnation.boot_id != incarnation.boot_id)
            {
                return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                    reason: "active claim in fence snapshot must belong to current OS boot",
                });
            }
            let a = &receipt.attempt;
            if !seen_attempts.insert((a.job_id.as_str(), a.attempt_no))
                || !seen_intents.insert(a.intent_id.as_str())
            {
                return Err(ControllerContractError::DuplicateAttemptInFenceSnapshot {
                    job_id: a.job_id.clone(),
                    attempt_no: a.attempt_no,
                    intent_id: a.intent_id.clone(),
                });
            }
            let expected_id = (
                a.submitter_owner.as_str(),
                a.idempotency_key.as_str(),
                a.spec_digest.as_str(),
                a.grant_id.as_deref(),
            );
            if let Some(&prev_id) = job_identity.get(a.job_id.as_str()) {
                if prev_id != expected_id {
                    return Err(
                        ControllerContractError::ConflictingJobIdentityInFenceSnapshot {
                            job_id: a.job_id.clone(),
                        },
                    );
                }
            } else {
                job_identity.insert(a.job_id.as_str(), expected_id);
            }
            Ok(())
        }

        let mut has_exclusive_active = false;
        let mut seen_active_jobs: BTreeSet<&str> = BTreeSet::new();
        for receipt in &self.active_claims {
            if !matches!(
                receipt.disposition,
                WorkerDisposition::Spawned | WorkerDisposition::Expiring
            ) {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`active_claims` entries must have disposition `spawned` or `expiring`",
                });
            }
            record_entry(
                &self.incarnation,
                receipt,
                true,
                &mut seen_attempts,
                &mut seen_intents,
                &mut job_identity,
                &mut boot_seq_to_id,
                &mut boot_id_to_seq,
                &mut floor_incarnations,
                &mut nested_incarnations,
            )?;
            if !seen_active_jobs.insert(receipt.attempt.job_id.as_str()) {
                return Err(ControllerContractError::DuplicateAttemptInFenceSnapshot {
                    job_id: receipt.attempt.job_id.clone(),
                    attempt_no: receipt.attempt.attempt_no,
                    intent_id: receipt.attempt.intent_id.clone(),
                });
            }
            if receipt.attempt.exclusive {
                has_exclusive_active = true;
            }
        }
        if has_exclusive_active && self.active_claims.len() > 1 {
            return Err(ControllerContractError::ExclusiveClaimOverlapInFenceSnapshot);
        }

        for receipt in &self.tombstones {
            if receipt.disposition != WorkerDisposition::NotStarted {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`tombstones` entries must have disposition `not_started`",
                });
            }
            record_entry(
                &self.incarnation,
                receipt,
                false,
                &mut seen_attempts,
                &mut seen_intents,
                &mut job_identity,
                &mut boot_seq_to_id,
                &mut boot_id_to_seq,
                &mut floor_incarnations,
                &mut nested_incarnations,
            )?;
        }

        for receipt in &self.terminal_receipts {
            if receipt.disposition != WorkerDisposition::Terminal {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`terminal_receipts` entries must have disposition `terminal`",
                });
            }
            record_entry(
                &self.incarnation,
                receipt,
                false,
                &mut seen_attempts,
                &mut seen_intents,
                &mut job_identity,
                &mut boot_seq_to_id,
                &mut boot_id_to_seq,
                &mut floor_incarnations,
                &mut nested_incarnations,
            )?;
        }

        nested_incarnations.push(&self.incarnation);
        nested_incarnations.sort_by_key(|inc| inc.journal_seq);
        for pair in nested_incarnations.windows(2) {
            let earlier = pair[0];
            let later = pair[1];
            if earlier.journal_seq == later.journal_seq {
                if earlier != later {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "nested receipt and enclosing incarnation at identical journal_seq disagree",
                    });
                }
            } else if later.boot_seq < earlier.boot_seq
                || later.daemon_seq < earlier.daemon_seq
                || !later.worker_floor.is_at_least(&earlier.worker_floor)
            {
                return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                    reason: "nested receipts in fence snapshot violate monotonic boot_seq/daemon_seq/worker_floor ordering across journal_seq",
                });
            }
        }

        let mut seen_reclaims: BTreeSet<(u64, &str)> = BTreeSet::new();
        let mut live_reclaims = 0usize;
        for rec in &self.reclaims {
            rec.validate()?;
            if rec.claim_generation > self.incarnation.worker_floor.cutover_generation {
                return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                    reason: "reclaim record claim_generation exceeds fence snapshot cutover_generation",
                });
            }
            if !seen_reclaims.insert((rec.claim_generation, rec.reclaim_id.as_str())) {
                return Err(ControllerContractError::DuplicateReclaimInFenceSnapshot {
                    claim_generation: rec.claim_generation,
                    reclaim_id: rec.reclaim_id.clone(),
                });
            }
            if matches!(
                rec.disposition,
                WorkerReclaimDisposition::Launching | WorkerReclaimDisposition::Active
            ) {
                live_reclaims += 1;
            }
        }
        if live_reclaims > 1 {
            return Err(ControllerContractError::MultipleLiveReclaimsInFenceSnapshot);
        }

        require_ed25519_signature(&self.signature)
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalFenceResponsePayload<'a> {
            schema: &'a str,
            request_digest: &'a str,
            prev_worker_floor: Option<&'a WorkerFloor>,
            incarnation: &'a WorkerIncarnation,
            active_claims: &'a [WorkerAttemptReceiptV1],
            tombstones: &'a [WorkerAttemptReceiptV1],
            terminal_receipts: &'a [WorkerAttemptReceiptV1],
            reclaims: &'a [WorkerReclaimRecordV1],
        }
        Ok(canonical_signing_bytes(
            WORKER_FENCE_RESPONSE_V1,
            &CanonicalFenceResponsePayload {
                schema: &self.schema,
                request_digest: &self.request_digest,
                prev_worker_floor: self.prev_worker_floor.as_ref(),
                incarnation: &self.incarnation,
                active_claims: &self.active_claims,
                tombstones: &self.tombstones,
                terminal_receipts: &self.terminal_receipts,
                reclaims: &self.reclaims,
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, mut verifier: F) -> Result<()>
    where
        F: FnMut(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)?;
        for receipt in self
            .active_claims
            .iter()
            .chain(self.tombstones.iter())
            .chain(self.terminal_receipts.iter())
        {
            receipt.verify_signature_with(&mut verifier)?;
        }
        Ok(())
    }
}

/// Request-bound target authenticated inside `WorkerAckResponseV1` (G5/G6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerAckTarget {
    Settle {
        kind: WorkerSettleKind,
        claim_generation: u64,
        id: String,
        outcome_digest: String,
    },
    Reclaim {
        claim_generation: u64,
        reclaim_id: String,
    },
    ReclaimAbort {
        claim_generation: u64,
        reclaim_id: String,
    },
}

impl WorkerAckTarget {
    pub const fn claim_generation(&self) -> u64 {
        match *self {
            Self::Settle {
                claim_generation, ..
            }
            | Self::Reclaim {
                claim_generation, ..
            }
            | Self::ReclaimAbort {
                claim_generation, ..
            } => claim_generation,
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Settle {
                id, outcome_digest, ..
            } => {
                require_non_empty("target.id", id)?;
                forbid_ant_prefix("target.id", id)?;
                require_digest("target.outcome_digest", outcome_digest)
            }
            Self::Reclaim { reclaim_id, .. } | Self::ReclaimAbort { reclaim_id, .. } => {
                require_non_empty("target.reclaim_id", reclaim_id)?;
                forbid_ant_prefix("target.reclaim_id", reclaim_id)
            }
        }
    }
}

/// Signed request-bound response envelope for `POST /v1/worker/lease` and
/// `POST /v1/worker/lease-renew` (`af/controller-worker-lease-response@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerLeaseResponseV1 {
    pub schema: String,
    pub request_digest: String,
    pub job_id: String,
    pub attempt_no: u32,
    pub intent_id: String,
    pub claim_generation: u64,
    pub lease_id: String,
    pub lease_expires_at_ms: u64,
    pub lease_journal_seq: u64,
    pub incarnation: WorkerIncarnation,
    pub signature: String,
}

impl WorkerLeaseResponseV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_LEASE_RESPONSE_V1, &self.schema)?;
        require_digest("request_digest", &self.request_digest)?;
        require_non_empty("job_id", &self.job_id)?;
        forbid_ant_prefix("job_id", &self.job_id)?;
        if self.attempt_no == 0 {
            return Err(ControllerContractError::InvalidAttemptBounds);
        }
        require_non_empty("intent_id", &self.intent_id)?;
        forbid_ant_prefix("intent_id", &self.intent_id)?;
        require_non_empty("lease_id", &self.lease_id)?;
        forbid_ant_prefix("lease_id", &self.lease_id)?;
        if self.lease_expires_at_ms == 0 {
            return Err(ControllerContractError::MustBePositive {
                field: "lease_expires_at_ms",
            });
        }
        self.incarnation.validate()?;
        if self.lease_journal_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if self.lease_journal_seq > self.incarnation.journal_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "lease_journal_seq exceeds enclosing incarnation journal_seq",
            });
        }
        if self.claim_generation != self.incarnation.worker_floor.cutover_generation {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "lease response claim_generation must equal incarnation cutover_generation",
            });
        }
        require_ed25519_signature(&self.signature)
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalLeaseResponsePayload<'a> {
            schema: &'a str,
            request_digest: &'a str,
            job_id: &'a str,
            attempt_no: u32,
            intent_id: &'a str,
            claim_generation: u64,
            lease_id: &'a str,
            lease_expires_at_ms: u64,
            lease_journal_seq: u64,
            incarnation: &'a WorkerIncarnation,
        }
        Ok(canonical_signing_bytes(
            WORKER_LEASE_RESPONSE_V1,
            &CanonicalLeaseResponsePayload {
                schema: &self.schema,
                request_digest: &self.request_digest,
                job_id: &self.job_id,
                attempt_no: self.attempt_no,
                intent_id: &self.intent_id,
                claim_generation: self.claim_generation,
                lease_id: &self.lease_id,
                lease_expires_at_ms: self.lease_expires_at_ms,
                lease_journal_seq: self.lease_journal_seq,
                incarnation: &self.incarnation,
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, verifier: F) -> Result<()>
    where
        F: FnOnce(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)
    }
}

/// Signed request-bound acknowledgement envelope for `settle`, `reclaim`, and `reclaim-abort`
/// (`af/controller-worker-ack@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerAckResponseV1 {
    pub schema: String,
    pub ok: bool,
    pub already_pruned: bool,
    pub request_digest: String,
    pub target: WorkerAckTarget,
    pub mutation_journal_seq: u64,
    pub incarnation: WorkerIncarnation,
    pub signature: String,
}

impl WorkerAckResponseV1 {
    pub fn validate(&self) -> Result<()> {
        require_schema(WORKER_ACK_RESPONSE_V1, &self.schema)?;
        require_digest("request_digest", &self.request_digest)?;
        self.target.validate()?;
        self.incarnation.validate()?;
        if self.mutation_journal_seq == 0 {
            return Err(ControllerContractError::InvalidMonotonicSequence);
        }
        if self.mutation_journal_seq > self.incarnation.journal_seq {
            return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                reason: "ack mutation_journal_seq exceeds enclosing incarnation journal_seq",
            });
        }
        match self.target {
            WorkerAckTarget::Reclaim {
                claim_generation, ..
            } => {
                if claim_generation != self.incarnation.worker_floor.cutover_generation {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "reclaim ack claim_generation must equal incarnation cutover_generation",
                    });
                }
            }
            WorkerAckTarget::Settle {
                claim_generation, ..
            }
            | WorkerAckTarget::ReclaimAbort {
                claim_generation, ..
            } => {
                if claim_generation > self.incarnation.worker_floor.cutover_generation {
                    return Err(ControllerContractError::ReceiptExceedsFenceContinuity {
                        reason: "ack target claim_generation exceeds incarnation cutover_generation",
                    });
                }
            }
        }
        if self.already_pruned {
            if !self.ok {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`already_pruned = true` requires `ok = true`",
                });
            }
            if !matches!(self.target, WorkerAckTarget::Settle { .. }) {
                return Err(ControllerContractError::InconsistentReceiptDisposition {
                    reason: "`already_pruned = true` is valid only for `settle` ACKs",
                });
            }
        }
        require_ed25519_signature(&self.signature)
    }

    pub fn canonical_signing_payload(&self) -> Result<Vec<u8>> {
        self.validate()?;
        #[derive(Serialize)]
        struct CanonicalAckPayload<'a> {
            schema: &'a str,
            ok: bool,
            already_pruned: bool,
            request_digest: &'a str,
            target: &'a WorkerAckTarget,
            mutation_journal_seq: u64,
            incarnation: &'a WorkerIncarnation,
        }
        Ok(canonical_signing_bytes(
            WORKER_ACK_RESPONSE_V1,
            &CanonicalAckPayload {
                schema: &self.schema,
                ok: self.ok,
                already_pruned: self.already_pruned,
                request_digest: &self.request_digest,
                target: &self.target,
                mutation_journal_seq: self.mutation_journal_seq,
                incarnation: &self.incarnation,
            },
        ))
    }

    pub fn canonical_payload_digest(&self) -> Result<String> {
        Ok(sha256_prefixed(&self.canonical_signing_payload()?))
    }

    pub fn verify_signature_with<F>(&self, verifier: F) -> Result<()>
    where
        F: FnOnce(&[u8], &str) -> std::result::Result<(), &'static str>,
    {
        let payload = self.canonical_signing_payload()?;
        verifier(&payload, &self.signature)
            .map_err(|_| ControllerContractError::InvalidEd25519Signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_digest(ch: char) -> String {
        format!("sha256:{}", ch.to_string().repeat(64))
    }

    fn sample_vk(ch: char) -> String {
        format!("ed25519:{}", ch.to_string().repeat(64))
    }

    fn sample_sig(ch: char) -> String {
        format!("ed25519:{}", ch.to_string().repeat(128))
    }

    fn sample_floor(fence_seq: u64) -> WorkerFloor {
        WorkerFloor {
            cutover_generation: 1,
            controller_epoch: 2,
            state_incarnation: "inc-a".into(),
            fence_seq,
        }
    }

    fn sample_incarnation(journal_seq: u64) -> WorkerIncarnation {
        WorkerIncarnation {
            journal_id: "j-1".into(),
            boot_id: "boot-1".into(),
            boot_seq: 1,
            daemon_seq: 1,
            worker_floor: sample_floor(1),
            journal_seq,
        }
    }

    fn sample_attempt(job_id: &str, attempt_no: u32, intent_id: &str) -> AttemptMetadataV1 {
        let spec_digest = canonical_spec_digest(&serde_json::json!({"kind": "task"}));
        let binding_digest = canonical_dispatch_binding_digest(&spec_digest, &BTreeMap::new());
        AttemptMetadataV1 {
            job_id: job_id.into(),
            submitter_owner: "owner-1".into(),
            idempotency_key: format!("key-{job_id}"),
            attempt_no,
            intent_id: intent_id.into(),
            spec_digest,
            grant_id: Some("grant-1".into()),
            reserved_tokens: 1_000,
            exclusive: false,
            claim_generation: 1,
            binding_digest,
        }
    }

    fn finalize_receipt(mut receipt: WorkerAttemptReceiptV1) -> WorkerAttemptReceiptV1 {
        receipt.receipt_digest = receipt.canonical_content_digest();
        receipt
    }

    #[test]
    fn worker_floor_ordering_rejects_downgrade_and_split_incarnation() {
        let base = sample_floor(3);
        let higher_seq = sample_floor(4);
        let higher_epoch = WorkerFloor {
            controller_epoch: 3,
            state_incarnation: "inc-b".into(),
            fence_seq: 1,
            ..base.clone()
        };
        let split = WorkerFloor {
            state_incarnation: "inc-b".into(),
            fence_seq: 99,
            ..base.clone()
        };
        assert_eq!(base.partial_fence_cmp(&base), Some(Ordering::Equal));
        assert_eq!(higher_seq.partial_fence_cmp(&base), Some(Ordering::Greater));
        assert_eq!(
            higher_epoch.partial_fence_cmp(&base),
            Some(Ordering::Greater)
        );
        assert_eq!(base.partial_fence_cmp(&higher_seq), Some(Ordering::Less));
        assert_eq!(split.partial_fence_cmp(&base), None);
        assert!(!split.is_at_least(&base));
    }

    #[test]
    fn canonical_spec_digest_is_key_order_independent() {
        let a: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":3}}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"a":{"x":3,"y":2},"b":1}"#).unwrap();
        assert_eq!(canonical_spec_digest(&a), canonical_spec_digest(&b));
        assert!(is_digest(&canonical_spec_digest(&a)));
    }

    #[test]
    fn job_validation_enforces_funding_counters_outcome_and_forbids_ant() {
        let job = ControllerJobV1 {
            schema: CONTROLLER_JOB_V1.into(),
            job_id: "job-1".into(),
            submitter_owner: "owner-1".into(),
            idempotency_key: "submit-1".into(),
            kind: JobKind::Task,
            spec_digest: sample_digest('a'),
            grant_id: Some("grant-1".into()),
            max_tokens: 10_000,
            plan_digest: None,
            base_commit: None,
            priority_class: PriorityClass::Normal,
            state: JobState::Succeeded,
            pinned_worker: None,
            required_labels: vec!["linux".into()],
            exclusive: false,
            retry_policy: RetryPolicy::SingleStart {},
            max_attempts: 2,
            max_starts: 1,
            attempt_count: 1,
            start_count: 1,
            current_period_attempts: 1,
            current_period_starts: 1,
            prelaunch_abort_count: 0,
            effective_max_attempt_no: 1,
            queued_after_attempt_no: 0,
            winning_succeeded_attempt_no: Some(1),
            outcome_verification: OutcomeVerification::Verified,
            terminal_outcome: Some(JobTerminalOutcome::Succeeded),
            created_at_ms: 100,
            updated_at_ms: 200,
        };
        job.validate().expect("valid succeeded job");

        let mut ant_job = job.clone();
        ant_job.idempotency_key = "ant:occ-1".into();
        assert!(matches!(
            ant_job.validate(),
            Err(ControllerContractError::ForbiddenAntPrefix {
                field: "idempotency_key"
            })
        ));

        let mut unverified_success = job.clone();
        unverified_success.outcome_verification = OutcomeVerification::Unverified;
        assert!(matches!(
            unverified_success.validate(),
            Err(ControllerContractError::SucceededJobMissingEvidence)
        ));

        let mut verified_ambiguous = job.clone();
        verified_ambiguous.state = JobState::ReconstructedTerminal;
        verified_ambiguous.winning_succeeded_attempt_no = None;
        verified_ambiguous.terminal_outcome = Some(JobTerminalOutcome::ExitedAmbiguous);
        verified_ambiguous.outcome_verification = OutcomeVerification::Verified;
        assert!(matches!(
            verified_ambiguous.validate(),
            Err(ControllerContractError::InconsistentJobOutcome { .. })
        ));

        let mut zero_period_success = job.clone();
        zero_period_success.prelaunch_abort_count = 1;
        zero_period_success.queued_after_attempt_no = 1;
        zero_period_success.effective_max_attempt_no = 2;
        zero_period_success.winning_succeeded_attempt_no = Some(2);
        zero_period_success.current_period_attempts = 0;
        zero_period_success.current_period_starts = 0;
        assert!(matches!(
            zero_period_success.validate(),
            Err(ControllerContractError::InvalidEffectiveMaxAttempt { .. })
        ));

        let mut zero_period_starts_success = job.clone();
        zero_period_starts_success.attempt_count = 2;
        zero_period_starts_success.queued_after_attempt_no = 1;
        zero_period_starts_success.current_period_attempts = 1;
        zero_period_starts_success.current_period_starts = 0;
        zero_period_starts_success.effective_max_attempt_no = 2;
        zero_period_starts_success.winning_succeeded_attempt_no = Some(2);
        assert!(matches!(
            zero_period_starts_success.validate(),
            Err(ControllerContractError::InvalidWinningAttempt { .. })
        ));

        let mut undercounted_period = job.clone();
        undercounted_period.attempt_count = 2;
        undercounted_period.current_period_attempts = 1;
        undercounted_period.effective_max_attempt_no = 2;
        undercounted_period.winning_succeeded_attempt_no = Some(2);
        assert!(matches!(
            undercounted_period.validate(),
            Err(ControllerContractError::InconsistentJobOutcome { .. })
        ));

        let mut bad_effective_max = job.clone();
        bad_effective_max.attempt_count = 2;
        bad_effective_max.prelaunch_abort_count = 2;
        bad_effective_max.queued_after_attempt_no = 2;
        bad_effective_max.current_period_attempts = 2;
        bad_effective_max.current_period_starts = 1;
        bad_effective_max.effective_max_attempt_no = 3;
        bad_effective_max.winning_succeeded_attempt_no = Some(3);
        assert!(matches!(
            bad_effective_max.validate(),
            Err(ControllerContractError::InvalidEffectiveMaxAttempt { .. })
        ));

        let mut bad_retry_starts = job.clone();
        bad_retry_starts.retry_policy = RetryPolicy::BoundedBackoff {
            max_retries: 0,
            base_delay_ms: 100,
            max_delay_ms: 1_000,
            jitter: false,
        };
        bad_retry_starts.max_attempts = 2;
        bad_retry_starts.max_starts = 2;
        bad_retry_starts.attempt_count = 2;
        bad_retry_starts.start_count = 2;
        bad_retry_starts.current_period_attempts = 2;
        bad_retry_starts.current_period_starts = 2;
        bad_retry_starts.effective_max_attempt_no = 2;
        bad_retry_starts.winning_succeeded_attempt_no = Some(2);
        assert!(matches!(
            bad_retry_starts.validate(),
            Err(ControllerContractError::InconsistentJobOutcome { .. })
        ));

        let mut zero_start_running = job.clone();
        zero_start_running.state = JobState::Running;
        zero_start_running.attempt_count = 0;
        zero_start_running.start_count = 0;
        zero_start_running.current_period_attempts = 0;
        zero_start_running.current_period_starts = 0;
        zero_start_running.effective_max_attempt_no = 0;
        zero_start_running.winning_succeeded_attempt_no = None;
        zero_start_running.terminal_outcome = None;
        assert!(matches!(
            zero_start_running.validate(),
            Err(ControllerContractError::InconsistentJobOutcome { .. })
        ));

        let mut diag_funded = job;
        diag_funded.kind = JobKind::Diagnostic;
        assert!(matches!(
            diag_funded.validate(),
            Err(ControllerContractError::DiagnosticJobMustBeUnfunded)
        ));
    }

    #[test]
    fn worker_and_grant_validation_enforce_isolation_and_cap_invariants() {
        let mut worker = ControllerWorkerV1 {
            schema: CONTROLLER_WORKER_V1.into(),
            worker_id: "w-1".into(),
            endpoint: "https://w-1.internal:9443".into(),
            verifying_key: sample_vk('a'),
            journal_id: Some("j-1".into()),
            labels: vec!["linux".into()],
            max_lanes: 2,
            state: WorkerState::Qualified,
            draining: false,
            excluded_reason: None,
            continuity_loss_isolation_pending: false,
            fence_seq: 1,
            fence_access: FenceAccess::Full,
            isolation_requires_fence: false,
            isolation_proof_fresh: false,
            active_lanes: 0,
            free_disk_bytes: 80 * 1024 * 1024 * 1024,
            mem_available_bytes: 16 * 1024 * 1024 * 1024,
        };
        worker.validate().expect("valid qualified worker");

        let mut unbound_qualified = worker.clone();
        unbound_qualified.journal_id = None;
        assert!(matches!(
            unbound_qualified.validate(),
            Err(ControllerContractError::FencedWorkerMissingJournalId)
        ));

        worker.state = WorkerState::Excluded;
        worker.excluded_reason = Some("maintenance".into());
        assert!(matches!(
            worker.validate(),
            Err(ControllerContractError::InvalidPolicy { .. })
        ));

        let grant = ControllerGrantV1 {
            schema: CONTROLLER_GRANT_V1.into(),
            grant_id: "g-1".into(),
            token_cap: 1000,
            spent_tokens: 700,
            reserved_tokens: 400,
            frozen: false,
        };
        assert!(matches!(
            grant.validate(),
            Err(ControllerContractError::UnfrozenGrantExceedsCap { .. })
        ));

        let mut frozen_grant = grant;
        frozen_grant.frozen = true;
        frozen_grant
            .validate()
            .expect("frozen grant may exceed cap after late overage");
    }

    #[test]
    fn intent_requires_provenance_with_terminal_receipt_and_rejects_unknown_fields() {
        let intent = ControllerIntentV1 {
            schema: CONTROLLER_INTENT_V1.into(),
            intent_id: "intent-1".into(),
            job_id: "job-1".into(),
            attempt_no: 1,
            queue_watermark: 0,
            worker_id: "w-1".into(),
            claim_generation: 1,
            controller_epoch: 2,
            state_incarnation: "inc-a".into(),
            fence_seq: 1,
            wire_sent: true,
            worker_journal_id: Some("j-1".into()),
            worker_boot_seq: Some(1),
            lease_id: Some("lease-1".into()),
            lease_expires_at_ms: Some(1_700_000_090_000),
            lease_issued_journal_seq: Some(4),
            lease_journal_seq: Some(5),
            effective_exclusive: false,
            spec_digest: sample_digest('a'),
            binding_digest: sample_digest('b'),
            launched: true,
            attempt_charged: true,
            charge_preserved_by_restore: false,
            not_started_reason: None,
            terminal_receipt_digest: Some(sample_digest('c')),
            receipt_checkpoint_provenance: Some(WorkerCheckpointProvenanceV1 {
                verifying_key: sample_vk('d'),
                incarnation: sample_incarnation(6),
                fenced_journal_seq: 3,
            }),
            cancel_requested: false,
            worker_settle_state: WorkerSettleState::Pending,
            state: IntentState::ReconciledDone,
        };
        intent.validate().expect("valid reconciled_done intent");

        let mut missing_prov = intent.clone();
        missing_prov.receipt_checkpoint_provenance = None;
        assert!(matches!(
            missing_prov.validate(),
            Err(ControllerContractError::InconsistentIntentState { .. })
        ));

        let mut predated_boot_prov = intent.clone();
        predated_boot_prov.worker_boot_seq = Some(2);
        assert!(matches!(
            predated_boot_prov.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        let mut acked_without_receipt = intent.clone();
        acked_without_receipt.state = IntentState::Failed;
        acked_without_receipt.worker_settle_state = WorkerSettleState::Acked;
        acked_without_receipt.terminal_receipt_digest = None;
        acked_without_receipt.receipt_checkpoint_provenance = None;
        assert!(matches!(
            acked_without_receipt.validate(),
            Err(ControllerContractError::InconsistentIntentState { .. })
        ));

        let mut spec_rej_without_receipt = intent.clone();
        spec_rej_without_receipt.state = IntentState::ReconciledRejected;
        spec_rej_without_receipt.launched = false;
        spec_rej_without_receipt.attempt_charged = true;
        spec_rej_without_receipt.not_started_reason = Some(WorkerNotStartedReason::SpecRejected {
            reason: "bad spec".into(),
        });
        spec_rej_without_receipt.terminal_receipt_digest = None;
        spec_rej_without_receipt.receipt_checkpoint_provenance = None;
        assert!(matches!(
            spec_rej_without_receipt.validate(),
            Err(ControllerContractError::InconsistentIntentState { .. })
        ));

        let mut spec_rej_valid = spec_rej_without_receipt;
        spec_rej_valid.terminal_receipt_digest = intent.terminal_receipt_digest.clone();
        spec_rej_valid.receipt_checkpoint_provenance = intent.receipt_checkpoint_provenance.clone();
        spec_rej_valid
            .validate()
            .expect("spec_rejected with lease and receipt provenance is valid");

        let mut contradictory_launched = intent;
        contradictory_launched.state = IntentState::Failed;
        contradictory_launched.launched = true;
        contradictory_launched.wire_sent = false;
        contradictory_launched.worker_journal_id = None;
        contradictory_launched.lease_id = None;
        contradictory_launched.worker_boot_seq = None;
        contradictory_launched.lease_expires_at_ms = None;
        contradictory_launched.lease_issued_journal_seq = None;
        contradictory_launched.lease_journal_seq = None;
        contradictory_launched.terminal_receipt_digest = None;
        contradictory_launched.receipt_checkpoint_provenance = None;
        contradictory_launched.worker_settle_state = WorkerSettleState::LocalOnly;
        assert!(matches!(
            contradictory_launched.validate(),
            Err(ControllerContractError::InconsistentIntentState { .. })
        ));

        let unknown_field_json = r#"{"schema":"af/controller-grant@1","grant_id":"g1","token_cap":10,"spent_tokens":0,"reserved_tokens":0,"frozen":false,"extra":1}"#;
        assert!(serde_json::from_str::<ControllerGrantV1>(unknown_field_json).is_err());
    }

    #[test]
    fn review_receipt_and_fence_snapshot_validate_digests_and_uniqueness() {
        let mut review = ControllerReviewReceiptV1 {
            schema: CONTROLLER_REVIEW_RECEIPT_V1.into(),
            receipt_digest: sample_digest('0'),
            base_commit: "abc1234".into(),
            head_commit: "def5678".into(),
            tree_digest: sample_digest('1'),
            policy_digest: sample_digest('2'),
            blocker_count: 1,
            findings: vec![ReviewFindingV1 {
                finding_id: "f-1".into(),
                severity: ReviewFindingSeverity::Blocker,
                scope_path: "crates/af-controller/src/lib.rs".into(),
                rule_category: "correctness".into(),
            }],
            changed_files: vec!["crates/af-controller/src/lib.rs".into()],
        };
        review.receipt_digest = review.canonical_content_digest();
        review.validate().expect("valid review receipt");

        let mut bad_review = review.clone();
        bad_review.blocker_count = 0;
        assert!(matches!(
            bad_review.validate(),
            Err(ControllerContractError::BlockerCountMismatch {
                declared: 0,
                actual: 1
            })
        ));

        let active_a = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Spawned,
            terminal_outcome: None,
            not_started_reason: None,
            attempt: sample_attempt("job-1", 1, "intent-1"),
            incarnation: sample_incarnation(5),
            lease_id: Some("lease-1".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: None,
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let terminal_b = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-2", 1, "intent-2"),
            incarnation: sample_incarnation(6),
            lease_id: Some("lease-2".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(420),
            review_receipt: Some(review),
            signature: sample_sig('b'),
        });

        let fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: Some(sample_floor(1)),
            incarnation: sample_incarnation(7),
            active_claims: vec![active_a.clone()],
            tombstones: vec![],
            terminal_receipts: vec![terminal_b],
            reclaims: vec![WorkerReclaimRecordV1 {
                schema: WORKER_RECLAIM_RECORD_V1.into(),
                reclaim_id: "rec-1".into(),
                claim_generation: 1,
                disposition: WorkerReclaimDisposition::Aborted,
                receipt_digest: Some(sample_digest('9')),
                settled: false,
            }],
            signature: sample_sig('c'),
        };
        fence.validate().expect("valid fence response");

        let mut dup_fence = fence;
        dup_fence.active_claims.push(active_a);
        assert!(matches!(
            dup_fence.validate(),
            Err(ControllerContractError::DuplicateAttemptInFenceSnapshot { .. })
        ));
    }

    #[test]
    fn control_request_digests_are_domain_separated_between_cancel_and_reconcile_abort() {
        let inc = sample_incarnation(5);
        let req = WorkerAttemptControlRequestV1 {
            timestamp_utc_ms: 1_700_000_000_000,
            request_nonce: "nonce-1".into(),
            acting_authority: inc.worker_floor.clone(),
            continuity_baseline: ContinuityBaseline::from_incarnation(&inc),
            expected_lease_id: Some("lease-1".into()),
            expected_lease_boot_seq: Some(1),
            metadata: sample_attempt("job-1", 1, "intent-1"),
        };
        let cancel_d = req.canonical_cancel_request_digest().unwrap();
        let abort_d = req.canonical_reconcile_abort_request_digest().unwrap();
        assert_ne!(cancel_d, abort_d);
    }

    #[test]
    fn default_policy_validates_and_rejects_short_retention() {
        let mut policy = ControllerPolicyV1::default_v1();
        policy.validate().expect("default policy valid");
        policy.retention_horizon_hours = 24;
        assert!(matches!(
            policy.validate(),
            Err(ControllerContractError::InvalidPolicy { .. })
        ));
    }

    #[test]
    fn ant_prefix_handles_non_ascii_and_blocks_settle_targets_and_boot_id_contradictions() {
        // Non-ASCII UTF-8 spanning byte 4 must not panic.
        forbid_ant_prefix("job_id", "abc\u{00e9}").expect("valid non-ascii id");
        assert!(matches!(
            forbid_ant_prefix("job_id", "ANT:sched-1"),
            Err(ControllerContractError::ForbiddenAntPrefix { field: "job_id" })
        ));

        let inc = sample_incarnation(5);
        let settle_req = WorkerSettleRequestV1 {
            timestamp_utc_ms: 1_700_000_000_000,
            request_nonce: "n1".into(),
            acting_authority: inc.worker_floor.clone(),
            continuity_baseline: ContinuityBaseline::from_incarnation(&inc),
            kind: WorkerSettleKind::Attempt,
            claim_generation: 1,
            id: "ant:intent-1".into(),
            outcome_digest: sample_digest('a'),
        };
        assert!(matches!(
            settle_req.validate(),
            Err(ControllerContractError::ForbiddenAntPrefix { field: "id" })
        ));

        let bad_target = WorkerAckTarget::Settle {
            kind: WorkerSettleKind::Attempt,
            claim_generation: 1,
            id: "ant:intent-1".into(),
            outcome_digest: sample_digest('a'),
        };
        assert!(matches!(
            bad_target.validate(),
            Err(ControllerContractError::ForbiddenAntPrefix { field: "target.id" })
        ));

        let mut bad_active_inc = sample_incarnation(5);
        bad_active_inc.boot_id = "boot-other".into();
        let bad_active = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Spawned,
            terminal_outcome: None,
            not_started_reason: None,
            attempt: sample_attempt("job-1", 1, "intent-1"),
            incarnation: bad_active_inc,
            lease_id: Some("lease-1".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: None,
            review_receipt: None,
            signature: sample_sig('a'),
        });

        let bad_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: sample_incarnation(6),
            active_claims: vec![bad_active.clone()],
            tombstones: vec![],
            terminal_receipts: vec![],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            bad_fence.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        let bad_rpc = WorkerAttemptRpcResponseV1 {
            schema: WORKER_ATTEMPT_RPC_RESPONSE_V1.into(),
            operation: WorkerAttemptRpcOp::Dispatch,
            request_digest: sample_digest('d'),
            incarnation: sample_incarnation(6),
            receipt: bad_active,
            signature: sample_sig('c'),
        };
        assert!(matches!(
            bad_rpc.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        // Reclaim contracts and ACK targets reject `ant:` consistently with settlement.
        let bad_reclaim_req = WorkerReclaimRequestV1 {
            timestamp_utc_ms: 1_700_000_000_000,
            request_nonce: "r1".into(),
            acting_authority: inc.worker_floor.clone(),
            continuity_baseline: ContinuityBaseline::from_incarnation(&inc),
            claim_generation: 1,
            reclaim_id: "ant:reclaim-1".into(),
        };
        assert!(matches!(
            bad_reclaim_req.validate(),
            Err(ControllerContractError::ForbiddenAntPrefix {
                field: "reclaim_id"
            })
        ));
        let bad_reclaim_record = WorkerReclaimRecordV1 {
            schema: WORKER_RECLAIM_RECORD_V1.into(),
            reclaim_id: "ant:reclaim-1".into(),
            claim_generation: 1,
            disposition: WorkerReclaimDisposition::Launching,
            receipt_digest: None,
            settled: false,
        };
        assert!(matches!(
            bad_reclaim_record.validate(),
            Err(ControllerContractError::ForbiddenAntPrefix {
                field: "reclaim_id"
            })
        ));
        assert!(matches!(
            WorkerAckTarget::Reclaim {
                claim_generation: 1,
                reclaim_id: "ant:reclaim-1".into(),
            }
            .validate(),
            Err(ControllerContractError::ForbiddenAntPrefix {
                field: "target.reclaim_id"
            })
        ));

        // Historical receipts inside one fence snapshot must have 1-to-1 boot_seq <-> boot_id.
        let mut hist_a_inc = sample_incarnation(2);
        hist_a_inc.boot_id = "boot-a".into();
        let mut hist_b_inc = sample_incarnation(3);
        hist_b_inc.boot_id = "boot-b".into();
        let term_a = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-a", 1, "intent-a"),
            incarnation: hist_a_inc,
            lease_id: Some("lease-a".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let term_b = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-b", 1, "intent-b"),
            incarnation: hist_b_inc,
            lease_id: Some("lease-b".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(20),
            review_receipt: None,
            signature: sample_sig('b'),
        });
        let mut enc_inc = sample_incarnation(10);
        enc_inc.boot_seq = 3;
        enc_inc.daemon_seq = 3;
        enc_inc.boot_id = "boot-3".into();
        let contradicting_hist_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: enc_inc,
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![term_a, term_b],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            contradicting_hist_fence.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        // Reusing one boot_id across two distinct historical boot_seq values is also rejected.
        let mut hist_reuse_a = sample_incarnation(2);
        hist_reuse_a.boot_id = "boot-shared".into();
        let mut hist_reuse_b = sample_incarnation(4);
        hist_reuse_b.boot_seq = 2;
        hist_reuse_b.daemon_seq = 2;
        hist_reuse_b.boot_id = "boot-shared".into();
        let reuse_a = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-ra", 1, "intent-ra"),
            incarnation: hist_reuse_a,
            lease_id: Some("lease-ra".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let reuse_b = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-rb", 1, "intent-rb"),
            incarnation: hist_reuse_b,
            lease_id: Some("lease-rb".into()),
            lease_boot_seq: Some(2),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(20),
            review_receipt: None,
            signature: sample_sig('b'),
        });
        let mut enc_reuse = sample_incarnation(10);
        enc_reuse.boot_seq = 3;
        enc_reuse.daemon_seq = 3;
        enc_reuse.boot_id = "boot-3".into();
        let reused_bid_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: enc_reuse,
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![reuse_a, reuse_b],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            reused_bid_fence.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        // Active claims cannot contain two concurrent attempts for the same job_id.
        let active_1 = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Spawned,
            terminal_outcome: None,
            not_started_reason: None,
            attempt: sample_attempt("job-dup", 1, "intent-dup-1"),
            incarnation: sample_incarnation(5),
            lease_id: Some("lease-dup-1".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: None,
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let active_2 = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Spawned,
            terminal_outcome: None,
            not_started_reason: None,
            attempt: sample_attempt("job-dup", 2, "intent-dup-2"),
            incarnation: sample_incarnation(6),
            lease_id: Some("lease-dup-2".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: None,
            review_receipt: None,
            signature: sample_sig('b'),
        });
        let dup_active_job_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: sample_incarnation(7),
            active_claims: vec![active_1, active_2],
            tombstones: vec![],
            terminal_receipts: vec![],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            dup_active_job_fence.validate(),
            Err(ControllerContractError::DuplicateAttemptInFenceSnapshot { .. })
        ));

        // Split-incarnation worker floors for the same (G, E) across historical receipts are rejected.
        let mut split_a_inc = sample_incarnation(2);
        split_a_inc.worker_floor.state_incarnation = "inc-split-a".into();
        let mut split_b_inc = sample_incarnation(3);
        split_b_inc.worker_floor.state_incarnation = "inc-split-b".into();
        let split_a = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-sa", 1, "intent-sa"),
            incarnation: split_a_inc,
            lease_id: Some("lease-sa".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let split_b = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-sb", 1, "intent-sb"),
            incarnation: split_b_inc,
            lease_id: Some("lease-sb".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('b'),
        });
        let mut enc_higher_epoch = sample_incarnation(10);
        enc_higher_epoch.worker_floor.controller_epoch = 3;
        enc_higher_epoch.worker_floor.state_incarnation = "inc-e3".into();
        let split_floor_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: enc_higher_epoch,
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![split_a, split_b],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            split_floor_fence.validate(),
            Err(ControllerContractError::FloorRegressed)
        ));

        // Enclosing incarnation at same journal_seq must agree with any nested receipt at that seq.
        let old_floor_receipt = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-same-seq", 1, "intent-same-seq"),
            incarnation: sample_incarnation(10),
            lease_id: Some("lease-same-seq".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let mut new_floor_enc = sample_incarnation(10);
        new_floor_enc.worker_floor.fence_seq = 2;
        let same_seq_mismatch = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: Some(sample_floor(1)),
            incarnation: new_floor_enc,
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![old_floor_receipt],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            same_seq_mismatch.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));

        // Regressing daemon_seq across increasing journal_seq is rejected.
        let mut high_daemon = sample_incarnation(4);
        high_daemon.daemon_seq = 2;
        let low_daemon = sample_incarnation(5);
        let reg_a = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-reg-a", 1, "intent-reg-a"),
            incarnation: high_daemon,
            lease_id: Some("lease-reg-a".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('a'),
        });
        let reg_b = finalize_receipt(WorkerAttemptReceiptV1 {
            schema: WORKER_ATTEMPT_RECEIPT_V1.into(),
            disposition: WorkerDisposition::Terminal,
            terminal_outcome: Some(WorkerTerminalOutcome::Succeeded {}),
            not_started_reason: None,
            attempt: sample_attempt("job-reg-b", 1, "intent-reg-b"),
            incarnation: low_daemon,
            lease_id: Some("lease-reg-b".into()),
            lease_boot_seq: Some(1),
            receipt_digest: sample_digest('0'),
            observed_tokens: Some(10),
            review_receipt: None,
            signature: sample_sig('b'),
        });
        let mut enc_reg = sample_incarnation(10);
        enc_reg.daemon_seq = 2;
        let regressed_fence = WorkerFenceResponseV1 {
            schema: WORKER_FENCE_RESPONSE_V1.into(),
            request_digest: sample_digest('f'),
            prev_worker_floor: None,
            incarnation: enc_reg,
            active_claims: vec![],
            tombstones: vec![],
            terminal_receipts: vec![reg_a, reg_b],
            reclaims: vec![],
            signature: sample_sig('c'),
        };
        assert!(matches!(
            regressed_fence.validate(),
            Err(ControllerContractError::ReceiptExceedsFenceContinuity { .. })
        ));
    }
}
