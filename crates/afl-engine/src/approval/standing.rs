//! Standing Autonomy Grants (`StandingGrantAuth@1`), cross-release rolling-budget &
//! circuit-breaker ledger (`af/authority-ledger@1`), and monotonic live revocation floor
//! (`af/revocation-floor@1`) per `AFLIP-2026-12-30-standing-autonomy-grants` and `ADR-0145`.
//!
//! This module is strictly synchronous with zero async runtime dependencies and zero
//! `af-telemetry` edges. It persists cross-release `@1` authority state in its own
//! schema-frozen SQLite database rather than mutating per-release `afl/store@38`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use afl_ir::trust::CircuitBreakerPolicy;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::encoding::{canonical, digest, hash, nonce};
use super::{SignedDecision, VerifiedTrust};

pub const STANDING_GRANT_AUTH_SCHEMA: &str = "StandingGrantAuth@1";
pub const AUTHORITY_LEDGER_SCHEMA: &str = "af/authority-ledger@1";
pub const REVOCATION_FLOOR_SCHEMA: &str = "af/revocation-floor@1";

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AFA1");
const SCHEMA_VERSION: i32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const MERGE_OPS: [&str; 2] = ["@af/git@1.merge@1", "@af/github@2.merge_cas@2"];
const HUMAN_ONLY_OPS: [&str; 2] = [
    "@af/release@1.promote_bundle@1",
    "@af/release@1.promote_ring1_meta_pin@1",
];

pub type StandingResult<T> = std::result::Result<T, StandingError>;

#[derive(Debug, thiserror::Error)]
pub enum StandingError {
    #[error(
        "FatalBoundaryRejected: Ring-0 protected path(s) cannot be modified autonomously: {0:?}"
    )]
    FatalBoundaryRejected(BTreeSet<String>),
    #[error("E_STANDING_GRANT_ABSENT: workflow `{0}` has no matching standing_autonomy grant")]
    StandingGrantAbsent(String),
    #[error(
        "E_RING1_STANDING_AUTH_FORBIDDEN: Ring-1 meta-optimizer self-edits are blocked from StandingGrantAuth@1"
    )]
    Ring1StandingAuthForbidden,
    #[error("E_STANDING_SCOPE_DENIED: {0}")]
    ScopeDenied(&'static str),
    #[error("E_SIGNER_KEY_REVOKED: trust signer `{0}` is revoked in live af/revocation-floor@1")]
    SignerKeyRevoked(String),
    #[error(
        "E_TRUST_SERIAL_STALE: trust serial {serial} lags behind live floor minimum {min_serial}"
    )]
    TrustSerialStale { serial: i64, min_serial: i64 },
    #[error(
        "E_PRINCIPAL_EPOCH_REVOKED: principal `{principal}` epoch {epoch} <= revoked floor epoch {revoked_epoch}"
    )]
    PrincipalEpochRevoked {
        principal: String,
        epoch: i64,
        revoked_epoch: i64,
    },
    #[error("E_GRANT_EXPIRED: StandingGrantAuth@1 expired under dual-clock check")]
    GrantExpired,
    #[error("E_ROLLING_BUDGET_EXHAUSTED: rolling window ceiling exceeded ({0})")]
    RollingBudgetExhausted(&'static str),
    #[error("E_CIRCUIT_BREAKER_OPEN: trigger `{trigger_id}` paused until {paused_until_utc_ms}")]
    CircuitBreakerOpen {
        trigger_id: String,
        paused_until_utc_ms: i64,
    },
    #[error("E_REVOCATION_FLOOR_REGRESSION: {0}")]
    RevocationFloorRegression(&'static str),
    #[error("E_STANDING_AUTH_MISMATCH: {0}")]
    AuthMismatch(&'static str),
    #[error("E_STANDING_AUTH_REPLAYED: StandingGrantAuth@1 `{0}` was already redeemed")]
    AuthReplayed(String),
    #[error("invalid standing autonomy argument: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Approval(#[from] super::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Dual-clock deadline bound to both monotonic boot clock and UTC wall clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DualClockDeadline {
    pub boot_id: String,
    pub expires_boot_ms: u64,
    pub expires_utc_ms: i64,
}

/// Live host dual-clock reading supplied synchronously by the coordinator/broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualClockNow {
    pub boot_id: String,
    pub boot_ms: u64,
    pub utc_ms: i64,
}

impl DualClockDeadline {
    /// Fails closed if either the UTC clock or the monotonic boot clock expires, or
    /// if the host rebooted (`boot_id` mismatch).
    pub fn is_expired(&self, now: &DualClockNow) -> bool {
        now.utc_ms < 0
            || now.utc_ms >= self.expires_utc_ms
            || now.boot_id != self.boot_id
            || now.boot_ms >= self.expires_boot_ms
    }
}

/// Classification ring of the candidate mutation under the 3-ring safety tower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyRing {
    Ring0,
    Ring1,
    Ring2,
    ProductCode,
}

/// Host-issued, short-lived, exact-subject standing authorization token (`StandingGrantAuth@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingGrantAuth {
    pub schema: String,
    pub grant_digest: String,
    pub trust_serial: i64,
    pub live_revocation_floor_rev: i64,
    pub rolling_budget_reservation_id: String,
    pub dual_clock_expires_at: DualClockDeadline,
    pub exact_subject_digest: String,
    pub required_evidence_digest: String,
    pub workflow: String,
    pub repository: String,
    pub op_id: String,
    pub ring: AutonomyRing,
}

impl StandingGrantAuth {
    pub fn canonical_digest(&self) -> StandingResult<String> {
        Ok(hash(&canonical(self)?))
    }
}

/// Closed authorization union accepted by mutating publication, merge, and Ring-2 rollout sinks.
#[derive(Debug, Clone)]
pub enum AuthorizationProof {
    HumanReceipt(Box<SignedDecision>),
    StandingAuth(Box<StandingGrantAuth>),
}

/// Monotonic live revocation floor snapshot (`af/revocation-floor@1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationFloorSnapshot {
    pub schema: String,
    pub floor_rev: i64,
    pub min_trust_serial: i64,
    pub revoked_signers: BTreeSet<String>,
    pub revoked_principal_epochs: BTreeMap<String, i64>,
    pub updated_at_ms: i64,
}

/// Monotonic update request to advance `af/revocation-floor@1`.
#[derive(Debug, Clone)]
pub struct RevocationFloorUpdate {
    pub expected_floor_rev: i64,
    pub min_trust_serial: i64,
    pub add_revoked_signers: BTreeSet<String>,
    pub raise_revoked_principal_epochs: BTreeMap<String, i64>,
    pub updated_at_ms: i64,
}

/// Inputs required to mint a host-issued exact-subject `StandingGrantAuth@1` token.
#[derive(Debug, Clone)]
pub struct MintStandingAuthRequest<'a> {
    pub project_id: &'a str,
    pub trigger_id: &'a str,
    pub workflow: &'a str,
    pub repository: &'a str,
    pub op_id: &'a str,
    pub ring: AutonomyRing,
    pub changed_paths: &'a [String],
    pub exact_subject_digest: &'a str,
    pub required_evidence_digest: &'a str,
    pub reserve_tokens: u64,
    pub reserve_cost_microusd: u64,
    pub requested_ttl_secs: u64,
    pub principal_epochs: &'a BTreeMap<String, i64>,
    pub now: &'a DualClockNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOutcome {
    Succeeded,
    Failed,
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerState {
    pub consecutive_failures: u32,
    pub consecutive_rollbacks: u32,
    pub paused_until_utc_ms: Option<i64>,
}

/// Cross-release SQLite ledger implementing `af/authority-ledger@1` and `af/revocation-floor@1`.
pub struct AuthorityLedger {
    conn: Connection,
}

impl AuthorityLedger {
    /// Open or initialize the private cross-release authority ledger (`0600` file permissions).
    pub fn open_or_create(path: &Path) -> StandingResult<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        if path.exists() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;",
        )?;

        let app_id: i32 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        let user_ver: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if app_id == 0 && user_ver == 0 {
            conn.execute_batch(&format!(
                "PRAGMA application_id = {APPLICATION_ID};
                 PRAGMA user_version = {SCHEMA_VERSION};
                 CREATE TABLE revocation_floor (
                     singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                     floor_rev INTEGER NOT NULL CHECK (floor_rev >= 0),
                     min_trust_serial INTEGER NOT NULL CHECK (min_trust_serial >= 0),
                     revoked_signers_json TEXT NOT NULL,
                     revoked_principal_epochs_json TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 ) STRICT, WITHOUT ROWID;
                 INSERT INTO revocation_floor (
                     singleton, floor_rev, min_trust_serial,
                     revoked_signers_json, revoked_principal_epochs_json, updated_at_ms
                 ) VALUES (1, 0, 1, '[]', '{{}}', 0);
                 CREATE TABLE rolling_budget_reservations (
                     reservation_id TEXT PRIMARY KEY CHECK (length(reservation_id) > 0),
                     project_id TEXT NOT NULL CHECK (length(project_id) > 0),
                     workflow_id TEXT NOT NULL CHECK (length(workflow_id) > 0),
                     reserved_at_utc_ms INTEGER NOT NULL CHECK (reserved_at_utc_ms >= 0),
                     reserved_tokens INTEGER NOT NULL CHECK (reserved_tokens >= 0),
                     reserved_cost_microusd INTEGER NOT NULL CHECK (reserved_cost_microusd >= 0),
                     settled_tokens INTEGER CHECK (settled_tokens IS NULL OR settled_tokens >= 0),
                     settled_cost_microusd INTEGER CHECK (settled_cost_microusd IS NULL OR settled_cost_microusd >= 0),
                     status TEXT NOT NULL CHECK (status IN ('reserved', 'settled', 'released'))
                 ) STRICT, WITHOUT ROWID;
                 CREATE INDEX rolling_budget_window_idx
                     ON rolling_budget_reservations (project_id, workflow_id, reserved_at_utc_ms);
                 CREATE TABLE circuit_breakers (
                     project_id TEXT NOT NULL CHECK (length(project_id) > 0),
                     trigger_id TEXT NOT NULL CHECK (length(trigger_id) > 0),
                     consecutive_failures INTEGER NOT NULL CHECK (consecutive_failures >= 0),
                     consecutive_rollbacks INTEGER NOT NULL CHECK (consecutive_rollbacks >= 0),
                     paused_until_utc_ms INTEGER,
                     PRIMARY KEY (project_id, trigger_id)
                 ) STRICT, WITHOUT ROWID;
                 CREATE TABLE standing_auth_journal (
                     auth_digest TEXT PRIMARY KEY CHECK (length(auth_digest) > 0),
                     reservation_id TEXT NOT NULL REFERENCES rolling_budget_reservations(reservation_id),
                     grant_digest TEXT NOT NULL CHECK (length(grant_digest) > 0),
                     trust_serial INTEGER NOT NULL CHECK (trust_serial > 0),
                     floor_rev INTEGER NOT NULL CHECK (floor_rev >= 0),
                     workflow TEXT NOT NULL CHECK (length(workflow) > 0),
                     repository TEXT NOT NULL CHECK (length(repository) > 0),
                     op_id TEXT NOT NULL CHECK (length(op_id) > 0),
                     exact_subject_digest TEXT NOT NULL CHECK (length(exact_subject_digest) > 0),
                     required_evidence_digest TEXT NOT NULL CHECK (length(required_evidence_digest) > 0),
                     issued_at_utc_ms INTEGER NOT NULL,
                     redeemed_at_utc_ms INTEGER
                 ) STRICT, WITHOUT ROWID;"
            ))?;
        } else if app_id != APPLICATION_ID || user_ver != SCHEMA_VERSION {
            return Err(StandingError::Invalid(
                "unrecognized af/authority-ledger@1 database header",
            ));
        }
        Ok(Self { conn })
    }

    pub fn revocation_floor(&self) -> StandingResult<RevocationFloorSnapshot> {
        read_revocation_floor(&self.conn)
    }

    /// Monotonically advance `af/revocation-floor@1` under a CAS on `expected_floor_rev`.
    pub fn advance_revocation_floor(
        &mut self,
        update: RevocationFloorUpdate,
    ) -> StandingResult<RevocationFloorSnapshot> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_revocation_floor(&tx)?;
        if update.expected_floor_rev != current.floor_rev {
            return Err(StandingError::RevocationFloorRegression(
                "expected_floor_rev CAS mismatch",
            ));
        }
        if update.min_trust_serial < current.min_trust_serial {
            return Err(StandingError::RevocationFloorRegression(
                "min_trust_serial cannot decrease",
            ));
        }
        let mut revoked_signers = current.revoked_signers;
        revoked_signers.extend(update.add_revoked_signers);

        let mut revoked_principal_epochs = current.revoked_principal_epochs;
        for (principal, epoch) in update.raise_revoked_principal_epochs {
            if let Some(&existing) = revoked_principal_epochs.get(&principal)
                && epoch < existing
            {
                return Err(StandingError::RevocationFloorRegression(
                    "principal revocation epoch cannot decrease",
                ));
            }
            revoked_principal_epochs.insert(principal, epoch);
        }

        let next_rev = current.floor_rev + 1;
        tx.execute(
            "UPDATE revocation_floor
             SET floor_rev = ?1,
                 min_trust_serial = ?2,
                 revoked_signers_json = ?3,
                 revoked_principal_epochs_json = ?4,
                 updated_at_ms = ?5
             WHERE singleton = 1",
            params![
                next_rev,
                update.min_trust_serial,
                serde_json::to_string(&revoked_signers)?,
                serde_json::to_string(&revoked_principal_epochs)?,
                update.updated_at_ms,
            ],
        )?;
        let snapshot = RevocationFloorSnapshot {
            schema: REVOCATION_FLOOR_SCHEMA.to_owned(),
            floor_rev: next_rev,
            min_trust_serial: update.min_trust_serial,
            revoked_signers,
            revoked_principal_epochs,
            updated_at_ms: update.updated_at_ms,
        };
        tx.commit()?;
        Ok(snapshot)
    }

    /// Check that a verified trust document and active principal epochs satisfy the live
    /// `af/revocation-floor@1` head and have not expired.
    pub fn verify_live_trust(
        &self,
        trust: &VerifiedTrust,
        principal_epochs: &BTreeMap<String, i64>,
        now_utc_ms: i64,
    ) -> StandingResult<RevocationFloorSnapshot> {
        let floor = read_revocation_floor(&self.conn)?;
        check_trust_against_floor(&floor, trust, principal_epochs, now_utc_ms)?;
        Ok(floor)
    }

    /// Atomically evaluate Ring-0/Ring-1 boundaries, live revocation floor, circuit breakers,
    /// and rolling budget ceilings, then mint and journal a short-lived exact-subject
    /// `StandingGrantAuth@1` token.
    pub fn mint_standing_auth(
        &mut self,
        trust: &VerifiedTrust,
        req: &MintStandingAuthRequest<'_>,
    ) -> StandingResult<StandingGrantAuth> {
        if req.project_id.is_empty()
            || req.trigger_id.is_empty()
            || req.workflow.is_empty()
            || req.repository.is_empty()
            || req.op_id.is_empty()
            || req.now.boot_id.is_empty()
            || req.requested_ttl_secs == 0
        {
            return Err(StandingError::Invalid(
                "empty standing auth field or zero TTL",
            ));
        }
        digest(req.exact_subject_digest)?;
        digest(req.required_evidence_digest)?;

        // 1. Fail-closed Ring-0 boundary check BEFORE spending any budget.
        if req.ring == AutonomyRing::Ring0 {
            return Err(StandingError::FatalBoundaryRejected(
                req.changed_paths.iter().cloned().collect(),
            ));
        }
        let ring0_hits = trust.touches_ring0_paths(req.workflow, req.changed_paths)?;
        if !ring0_hits.is_empty() {
            return Err(StandingError::FatalBoundaryRejected(ring0_hits));
        }

        // 2. Require an explicit Standing Autonomy Grant for this workflow (afl-trust/2).
        let Some(grant) = trust.standing_autonomy(req.workflow) else {
            return Err(StandingError::StandingGrantAbsent(req.workflow.to_owned()));
        };

        // 3. Enforce Ring-1 self-edit restriction and human-only operations.
        if req.ring == AutonomyRing::Ring1 && !grant.allow_ring1_self_edit {
            return Err(StandingError::Ring1StandingAuthForbidden);
        }
        if HUMAN_ONLY_OPS.contains(&req.op_id) {
            return Err(StandingError::ScopeDenied(
                "signed binary release and Ring-1 meta-pin sinks require HumanReceipt",
            ));
        }
        if !grant.repositories.contains(req.repository) {
            return Err(StandingError::ScopeDenied(
                "repository outside standing_autonomy grant scope",
            ));
        }
        if !grant.allowed_ops.contains(req.op_id) {
            return Err(StandingError::ScopeDenied(
                "operation outside standing_autonomy grant allowed_ops",
            ));
        }
        if MERGE_OPS.contains(&req.op_id) && !grant.allow_auto_merge {
            return Err(StandingError::ScopeDenied(
                "auto-merge disabled by standing_autonomy grant",
            ));
        }

        let grant_digest = trust
            .standing_grant_digest(req.workflow)?
            .ok_or_else(|| StandingError::StandingGrantAbsent(req.workflow.to_owned()))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 4. Verify live revocation floor and trust expiry inside the transaction.
        let floor = read_revocation_floor(&tx)?;
        check_trust_against_floor(&floor, trust, req.principal_epochs, req.now.utc_ms)?;

        // 5. Enforce circuit-breaker pause for (project_id, trigger_id).
        if let Some(paused_until) = tx
            .query_row(
                "SELECT paused_until_utc_ms FROM circuit_breakers
                 WHERE project_id = ?1 AND trigger_id = ?2",
                params![req.project_id, req.trigger_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
            && req.now.utc_ms < paused_until
        {
            return Err(StandingError::CircuitBreakerOpen {
                trigger_id: req.trigger_id.to_owned(),
                paused_until_utc_ms: paused_until,
            });
        }

        // 6. Enforce rolling-window budget ceilings (runs, tokens, cost).
        let window_ms = i64::try_from(grant.rolling_budget.window_secs)
            .ok()
            .and_then(|secs| secs.checked_mul(1000))
            .ok_or(StandingError::Invalid("rolling budget window overflow"))?;
        let window_start_utc_ms = req.now.utc_ms.saturating_sub(window_ms);
        let (used_runs, used_tokens, used_cost): (i64, i64, i64) = tx.query_row(
            "SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN status = 'settled' THEN settled_tokens ELSE reserved_tokens END), 0),
                 COALESCE(SUM(CASE WHEN status = 'settled' THEN settled_cost_microusd ELSE reserved_cost_microusd END), 0)
             FROM rolling_budget_reservations
             WHERE project_id = ?1
               AND workflow_id = ?2
               AND status IN ('reserved', 'settled')
               AND reserved_at_utc_ms >= ?3",
            params![req.project_id, req.workflow, window_start_utc_ms],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        let used_runs = u64::try_from(used_runs).unwrap_or(u64::MAX);
        let used_tokens = u64::try_from(used_tokens).unwrap_or(u64::MAX);
        let used_cost = u64::try_from(used_cost).unwrap_or(u64::MAX);

        if used_runs.saturating_add(1) > grant.rolling_budget.max_runs {
            return Err(StandingError::RollingBudgetExhausted("max_runs"));
        }
        if used_tokens.saturating_add(req.reserve_tokens) > grant.rolling_budget.max_tokens {
            return Err(StandingError::RollingBudgetExhausted("max_tokens"));
        }
        if used_cost.saturating_add(req.reserve_cost_microusd)
            > grant.rolling_budget.max_cost_microusd
        {
            return Err(StandingError::RollingBudgetExhausted("max_cost_microusd"));
        }

        let reservation_id = format!("sgr:{}", nonce()?);
        let reserve_tokens_i64 = i64::try_from(req.reserve_tokens)
            .map_err(|_| StandingError::Invalid("reserve_tokens overflow"))?;
        let reserve_cost_i64 = i64::try_from(req.reserve_cost_microusd)
            .map_err(|_| StandingError::Invalid("reserve_cost_microusd overflow"))?;

        tx.execute(
            "INSERT INTO rolling_budget_reservations (
                 reservation_id, project_id, workflow_id, reserved_at_utc_ms,
                 reserved_tokens, reserved_cost_microusd, status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'reserved')",
            params![
                reservation_id,
                req.project_id,
                req.workflow,
                req.now.utc_ms,
                reserve_tokens_i64,
                reserve_cost_i64,
            ],
        )?;

        // 7. Clamp dual-clock expiry to min(requested_ttl, grant.max_token_ttl_secs, trust.expires_at).
        let ttl_secs = req.requested_ttl_secs.min(grant.max_token_ttl_secs);
        let ttl_ms = ttl_secs.saturating_mul(1000);
        let ttl_ms_i64 =
            i64::try_from(ttl_ms).map_err(|_| StandingError::Invalid("TTL overflow"))?;
        let uncapped_utc = req.now.utc_ms.saturating_add(ttl_ms_i64);
        let expires_utc_ms = uncapped_utc.min(trust.expires_at_ms());
        let effective_utc_span_ms =
            u64::try_from(expires_utc_ms.saturating_sub(req.now.utc_ms)).unwrap_or(0);
        let expires_boot_ms = req.now.boot_ms.saturating_add(effective_utc_span_ms);

        let auth = StandingGrantAuth {
            schema: STANDING_GRANT_AUTH_SCHEMA.to_owned(),
            grant_digest: grant_digest.clone(),
            trust_serial: trust.serial(),
            live_revocation_floor_rev: floor.floor_rev,
            rolling_budget_reservation_id: reservation_id.clone(),
            dual_clock_expires_at: DualClockDeadline {
                boot_id: req.now.boot_id.clone(),
                expires_boot_ms,
                expires_utc_ms,
            },
            exact_subject_digest: req.exact_subject_digest.to_owned(),
            required_evidence_digest: req.required_evidence_digest.to_owned(),
            workflow: req.workflow.to_owned(),
            repository: req.repository.to_owned(),
            op_id: req.op_id.to_owned(),
            ring: req.ring,
        };
        let auth_digest = auth.canonical_digest()?;

        tx.execute(
            "INSERT INTO standing_auth_journal (
                 auth_digest, reservation_id, grant_digest, trust_serial, floor_rev,
                 workflow, repository, op_id, exact_subject_digest, required_evidence_digest,
                 issued_at_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                auth_digest,
                reservation_id,
                grant_digest,
                trust.serial(),
                floor.floor_rev,
                req.workflow,
                req.repository,
                req.op_id,
                req.exact_subject_digest,
                req.required_evidence_digest,
                req.now.utc_ms,
            ],
        )?;

        tx.commit()?;
        Ok(auth)
    }

    /// Re-verify live revocation, dual-clock expiry, Ring-0/1 boundaries, exact subject/evidence
    /// digests, and single-use redemption at the consuming broker/connector sink.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_and_redeem_standing_auth(
        &mut self,
        auth: &StandingGrantAuth,
        trust: &VerifiedTrust,
        expected_subject_digest: &str,
        expected_evidence_digest: &str,
        changed_paths: &[String],
        principal_epochs: &BTreeMap<String, i64>,
        now: &DualClockNow,
    ) -> StandingResult<()> {
        if auth.schema != STANDING_GRANT_AUTH_SCHEMA {
            return Err(StandingError::AuthMismatch(
                "unexpected StandingGrantAuth schema",
            ));
        }
        if auth.dual_clock_expires_at.is_expired(now) {
            return Err(StandingError::GrantExpired);
        }
        if auth.ring == AutonomyRing::Ring0 {
            return Err(StandingError::FatalBoundaryRejected(
                changed_paths.iter().cloned().collect(),
            ));
        }
        let ring0_hits = trust.touches_ring0_paths(&auth.workflow, changed_paths)?;
        if !ring0_hits.is_empty() {
            return Err(StandingError::FatalBoundaryRejected(ring0_hits));
        }
        let Some(grant) = trust.standing_autonomy(&auth.workflow) else {
            return Err(StandingError::StandingGrantAbsent(auth.workflow.clone()));
        };
        if auth.ring == AutonomyRing::Ring1 && !grant.allow_ring1_self_edit {
            return Err(StandingError::Ring1StandingAuthForbidden);
        }
        if auth.exact_subject_digest != expected_subject_digest {
            return Err(StandingError::AuthMismatch("exact_subject_digest mismatch"));
        }
        if auth.required_evidence_digest != expected_evidence_digest {
            return Err(StandingError::AuthMismatch(
                "required_evidence_digest mismatch",
            ));
        }
        let expected_grant_digest = trust
            .standing_grant_digest(&auth.workflow)?
            .ok_or_else(|| StandingError::StandingGrantAbsent(auth.workflow.clone()))?;
        if auth.grant_digest != expected_grant_digest || auth.trust_serial != trust.serial() {
            return Err(StandingError::AuthMismatch(
                "grant_digest or trust_serial mismatch",
            ));
        }

        let auth_digest = auth.canonical_digest()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let floor = read_revocation_floor(&tx)?;
        check_trust_against_floor(&floor, trust, principal_epochs, now.utc_ms)?;

        let redeemed: Option<Option<i64>> = tx
            .query_row(
                "SELECT redeemed_at_utc_ms FROM standing_auth_journal WHERE auth_digest = ?1",
                params![auth_digest],
                |row| row.get(0),
            )
            .optional()?;
        match redeemed {
            None => {
                return Err(StandingError::AuthMismatch(
                    "StandingGrantAuth@1 not found in host authority journal",
                ));
            }
            Some(Some(_)) => return Err(StandingError::AuthReplayed(auth_digest)),
            Some(None) => {}
        }
        tx.execute(
            "UPDATE standing_auth_journal SET redeemed_at_utc_ms = ?1 WHERE auth_digest = ?2",
            params![now.utc_ms, auth_digest],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Settle a rolling-budget reservation with actual observed tokens and cost.
    pub fn settle_rolling_budget(
        &mut self,
        reservation_id: &str,
        actual_tokens: u64,
        actual_cost_microusd: u64,
    ) -> StandingResult<()> {
        let tokens = i64::try_from(actual_tokens)
            .map_err(|_| StandingError::Invalid("actual_tokens overflow"))?;
        let cost = i64::try_from(actual_cost_microusd)
            .map_err(|_| StandingError::Invalid("actual_cost_microusd overflow"))?;
        let updated = self.conn.execute(
            "UPDATE rolling_budget_reservations
             SET settled_tokens = ?1, settled_cost_microusd = ?2, status = 'settled'
             WHERE reservation_id = ?3 AND status = 'reserved'",
            params![tokens, cost, reservation_id],
        )?;
        if updated != 1 {
            return Err(StandingError::Invalid(
                "rolling budget reservation missing or already settled",
            ));
        }
        Ok(())
    }

    /// Release an unused rolling-budget reservation (verified no-op before dispatch).
    pub fn release_rolling_budget(&mut self, reservation_id: &str) -> StandingResult<()> {
        let updated = self.conn.execute(
            "UPDATE rolling_budget_reservations
             SET status = 'released'
             WHERE reservation_id = ?1 AND status = 'reserved'",
            params![reservation_id],
        )?;
        if updated != 1 {
            return Err(StandingError::Invalid(
                "rolling budget reservation missing or not releasable",
            ));
        }
        Ok(())
    }

    /// Record a trigger run outcome and evaluate consecutive-failure / consecutive-rollback
    /// circuit-breaker thresholds.
    pub fn record_trigger_outcome(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        policy: &CircuitBreakerPolicy,
        outcome: TriggerOutcome,
        now_utc_ms: i64,
    ) -> StandingResult<CircuitBreakerState> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT consecutive_failures, consecutive_rollbacks, paused_until_utc_ms
                 FROM circuit_breakers WHERE project_id = ?1 AND trigger_id = ?2",
                params![project_id, trigger_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)? as u32,
                        row.get::<_, i64>(1)? as u32,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or((0, 0, None));

        let pause_ms = i64::try_from(policy.pause_secs)
            .ok()
            .and_then(|s| s.checked_mul(1000))
            .ok_or(StandingError::Invalid(
                "circuit breaker pause_secs overflow",
            ))?;

        let (failures, rollbacks, paused_until) = match outcome {
            TriggerOutcome::Succeeded => (0, 0, None),
            TriggerOutcome::Failed => {
                let next_f = current.0.saturating_add(1);
                let pause = if next_f >= policy.consecutive_failures {
                    Some(now_utc_ms.saturating_add(pause_ms))
                } else {
                    current.2
                };
                (next_f, current.1, pause)
            }
            TriggerOutcome::RolledBack => {
                let next_r = current.1.saturating_add(1);
                let pause =
                    if policy.consecutive_rollbacks > 0 && next_r >= policy.consecutive_rollbacks {
                        Some(now_utc_ms.saturating_add(pause_ms))
                    } else {
                        current.2
                    };
                (current.0, next_r, pause)
            }
        };

        tx.execute(
            "INSERT INTO circuit_breakers (
                 project_id, trigger_id, consecutive_failures, consecutive_rollbacks, paused_until_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(project_id, trigger_id) DO UPDATE SET
                 consecutive_failures = excluded.consecutive_failures,
                 consecutive_rollbacks = excluded.consecutive_rollbacks,
                 paused_until_utc_ms = excluded.paused_until_utc_ms",
            params![
                project_id,
                trigger_id,
                i64::from(failures),
                i64::from(rollbacks),
                paused_until,
            ],
        )?;
        tx.commit()?;
        Ok(CircuitBreakerState {
            consecutive_failures: failures,
            consecutive_rollbacks: rollbacks,
            paused_until_utc_ms: paused_until,
        })
    }
}

fn read_revocation_floor(conn: &Connection) -> StandingResult<RevocationFloorSnapshot> {
    let (floor_rev, min_trust_serial, signers_json, epochs_json, updated_at_ms): (
        i64,
        i64,
        String,
        String,
        i64,
    ) = conn.query_row(
        "SELECT floor_rev, min_trust_serial, revoked_signers_json,
                revoked_principal_epochs_json, updated_at_ms
         FROM revocation_floor WHERE singleton = 1",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    Ok(RevocationFloorSnapshot {
        schema: REVOCATION_FLOOR_SCHEMA.to_owned(),
        floor_rev,
        min_trust_serial,
        revoked_signers: serde_json::from_str(&signers_json)?,
        revoked_principal_epochs: serde_json::from_str(&epochs_json)?,
        updated_at_ms,
    })
}

fn check_trust_against_floor(
    floor: &RevocationFloorSnapshot,
    trust: &VerifiedTrust,
    principal_epochs: &BTreeMap<String, i64>,
    now_utc_ms: i64,
) -> StandingResult<()> {
    if now_utc_ms < 0 || now_utc_ms >= trust.expires_at_ms() {
        return Err(StandingError::GrantExpired);
    }
    if trust.serial() < floor.min_trust_serial {
        return Err(StandingError::TrustSerialStale {
            serial: trust.serial(),
            min_serial: floor.min_trust_serial,
        });
    }
    for signer in trust.verified_signers() {
        if floor.revoked_signers.contains(signer) {
            return Err(StandingError::SignerKeyRevoked(signer.clone()));
        }
    }
    for (principal, &epoch) in principal_epochs {
        if let Some(&revoked_epoch) = floor.revoked_principal_epochs.get(principal)
            && epoch <= revoked_epoch
        {
            return Err(StandingError::PrincipalEpochRevoked {
                principal: principal.clone(),
                epoch,
                revoked_epoch,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::{KeyQuorum, TrustAnchor};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey};
    use tempfile::TempDir;

    fn ed25519_key(seed: u8) -> (SigningKey, String) {
        let sk = SigningKey::from_bytes(&[seed; 32]);
        let pk_hex = af_contracts::hex::encode(sk.verifying_key().as_bytes());
        (sk, format!("ed25519:{pk_hex}"))
    }

    fn sign_ed25519(sk: &SigningKey, bytes: &[u8]) -> String {
        let sig = sk.sign(bytes);
        format!("ed25519:{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }

    fn build_trust_v2(
        serial: i64,
        include_standing: bool,
        allow_ring1: bool,
    ) -> (String, TrustAnchor) {
        let (root_sk, root_pk) = ed25519_key(1);
        let (admin_sk, admin_pk) = ed25519_key(2);
        let (_owner_sk, owner_pk) = ed25519_key(3);

        let anchor = TrustAnchor {
            minimum_serial: 1,
            roots: KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("root-1".to_owned(), root_pk)]),
            },
            policy_admins: KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("admin-1".to_owned(), admin_pk)]),
            },
        };

        let standing_block = if include_standing {
            format!(
                r#"
[standing_autonomy.flaky_test_autofixer]
repositories = ["PakhomovAlexander/afactory"]
allowed_ops = ["@af/github@2.merge_cas@2", "@af/git@1.open_pr@1"]
ring0_protected_paths = [".af/trust.toml", ".github/workflows/**"]
allow_auto_merge = true
allow_ring1_self_edit = {allow_ring1}
max_token_ttl_secs = 300

[standing_autonomy.flaky_test_autofixer.rolling_budget]
window_secs = 86400
max_runs = 2
max_tokens = 200000
max_cost_microusd = 10000000

[standing_autonomy.flaky_test_autofixer.circuit_breaker]
consecutive_failures = 2
consecutive_rollbacks = 2
pause_secs = 3600
notify_owner = true
"#
            )
        } else {
            String::new()
        };

        let unsigned = format!(
            r#"schema = "afl-trust/2"
serial = {serial}
expires_at = "2028-01-01T00:00:00Z"

[principals."principal:owner"]
pubkey = "{owner_pk}"

[owners]
maintainers = ["principal:owner"]
ci_owners = ["principal:owner"]

[workflows.flaky_test_autofixer]
repositories = ["PakhomovAlexander/afactory"]
allowed_ops = ["@af/github@2.merge_cas@2", "@af/git@1.open_pr@1", "@af/release@1.promote_bundle@1"]
allow_self_approval = false
quorum_group = "maintainers"
minimum_quorum = 1
required_groups = []
protected_group = "ci_owners"
protected_paths = [".af/trust.toml"]

[packages."@af/*"]
allowed_ops = ["merge_cas", "open_pr", "promote_bundle"]
allowed_effect_classes = ["reconcilable_mutation", "read_only"]
{standing_block}"#
        );

        let signing_bytes = VerifiedTrust::signing_bytes(&unsigned).expect("signing bytes");
        let root_sig = sign_ed25519(&root_sk, &signing_bytes);
        let admin_sig = sign_ed25519(&admin_sk, &signing_bytes);
        let signed = format!(
            r#"{unsigned}

[[root_signatures]]
signer = "root-1"
signature = "{root_sig}"

[[policy_admin_signatures]]
signer = "admin-1"
signature = "{admin_sig}"
"#
        );
        (signed, anchor)
    }

    fn now_clock(utc_ms: i64, boot_ms: u64) -> DualClockNow {
        DualClockNow {
            boot_id: "boot-01".to_owned(),
            boot_ms,
            utc_ms,
        }
    }

    const SUBJECT_DIGEST: &str =
        "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const EVIDENCE_DIGEST: &str =
        "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const BASE_UTC_MS: i64 = 1_798_880_000_000;

    #[test]
    fn standing_grant_passing_flow_and_single_use_redemption() {
        let dir = TempDir::new().unwrap();
        let mut ledger =
            AuthorityLedger::open_or_create(&dir.path().join("authority.sqlite")).unwrap();
        let (doc, anchor) = build_trust_v2(5, true, false);
        let trust = VerifiedTrust::verify(&doc, &anchor, BASE_UTC_MS).unwrap();
        assert_eq!(trust.schema(), "afl-trust/2");

        // Also verify afl-ir accepts the exact same afl-trust/2 document.
        let ir_anchor = afl_ir::trust::TrustAnchor {
            minimum_serial: anchor.minimum_serial,
            roots: afl_ir::trust::KeyQuorum {
                threshold: anchor.roots.threshold,
                keys: anchor.roots.keys.clone(),
            },
            policy_admins: afl_ir::trust::KeyQuorum {
                threshold: anchor.policy_admins.threshold,
                keys: anchor.policy_admins.keys.clone(),
            },
        };
        let ir_trust =
            afl_ir::trust::VerifiedTrust::verify(&doc, &ir_anchor, &BTreeSet::new(), BASE_UTC_MS)
                .unwrap();
        assert_eq!(ir_trust.schema(), "afl-trust/2");
        assert!(ir_trust.standing_autonomy("flaky_test_autofixer").is_some());

        let now = now_clock(BASE_UTC_MS, 10_000);
        let paths = vec!["crates/afl-engine/tests/flaky_case.rs".to_owned()];
        let epochs = BTreeMap::new();
        let req = MintStandingAuthRequest {
            project_id: "PakhomovAlexander/afactory",
            trigger_id: "flaky-test-autofixer",
            workflow: "flaky_test_autofixer",
            repository: "PakhomovAlexander/afactory",
            op_id: "@af/github@2.merge_cas@2",
            ring: AutonomyRing::ProductCode,
            changed_paths: &paths,
            exact_subject_digest: SUBJECT_DIGEST,
            required_evidence_digest: EVIDENCE_DIGEST,
            reserve_tokens: 50_000,
            reserve_cost_microusd: 1_000_000,
            requested_ttl_secs: 120,
            principal_epochs: &epochs,
            now: &now,
        };
        let auth = ledger.mint_standing_auth(&trust, &req).unwrap();
        assert_eq!(auth.schema, STANDING_GRANT_AUTH_SCHEMA);
        assert_eq!(auth.trust_serial, 5);
        assert_eq!(
            auth.dual_clock_expires_at.expires_utc_ms,
            BASE_UTC_MS + 120_000
        );

        let redeem_now = now_clock(BASE_UTC_MS + 30_000, 40_000);
        ledger
            .verify_and_redeem_standing_auth(
                &auth,
                &trust,
                SUBJECT_DIGEST,
                EVIDENCE_DIGEST,
                &paths,
                &epochs,
                &redeem_now,
            )
            .unwrap();

        // Replay must fail closed.
        let replay = ledger.verify_and_redeem_standing_auth(
            &auth,
            &trust,
            SUBJECT_DIGEST,
            EVIDENCE_DIGEST,
            &paths,
            &epochs,
            &redeem_now,
        );
        assert!(matches!(replay, Err(StandingError::AuthReplayed(_))));
    }

    #[test]
    fn ring0_tamper_fails_closed_with_zero_budget_spent() {
        let dir = TempDir::new().unwrap();
        let mut ledger =
            AuthorityLedger::open_or_create(&dir.path().join("authority.sqlite")).unwrap();
        let (doc, anchor) = build_trust_v2(5, true, false);
        let trust = VerifiedTrust::verify(&doc, &anchor, BASE_UTC_MS).unwrap();
        let now = now_clock(BASE_UTC_MS, 10_000);
        let paths = vec![".github/workflows/ci.yml".to_owned()];
        let epochs = BTreeMap::new();
        let req = MintStandingAuthRequest {
            project_id: "PakhomovAlexander/afactory",
            trigger_id: "flaky-test-autofixer",
            workflow: "flaky_test_autofixer",
            repository: "PakhomovAlexander/afactory",
            op_id: "@af/github@2.merge_cas@2",
            ring: AutonomyRing::ProductCode,
            changed_paths: &paths,
            exact_subject_digest: SUBJECT_DIGEST,
            required_evidence_digest: EVIDENCE_DIGEST,
            reserve_tokens: 50_000,
            reserve_cost_microusd: 1_000_000,
            requested_ttl_secs: 120,
            principal_epochs: &epochs,
            now: &now,
        };
        let err = ledger.mint_standing_auth(&trust, &req).unwrap_err();
        assert!(matches!(err, StandingError::FatalBoundaryRejected(_)));
    }

    #[test]
    fn revocation_stale_serial_expiry_absent_grant_budget_breaker_and_ring1_all_fail_closed() {
        let dir = TempDir::new().unwrap();
        let mut ledger =
            AuthorityLedger::open_or_create(&dir.path().join("authority.sqlite")).unwrap();
        let now = now_clock(BASE_UTC_MS, 10_000);
        let paths = vec!["crates/af/src/lib.rs".to_owned()];
        let epochs = BTreeMap::from([("principal:owner".to_owned(), 2)]);

        // Absent grant -> E_STANDING_GRANT_ABSENT.
        let (doc_no_grant, anchor_no_grant) = build_trust_v2(5, false, false);
        let trust_no_grant =
            VerifiedTrust::verify(&doc_no_grant, &anchor_no_grant, BASE_UTC_MS).unwrap();
        let base_req = MintStandingAuthRequest {
            project_id: "PakhomovAlexander/afactory",
            trigger_id: "flaky-test-autofixer",
            workflow: "flaky_test_autofixer",
            repository: "PakhomovAlexander/afactory",
            op_id: "@af/github@2.merge_cas@2",
            ring: AutonomyRing::ProductCode,
            changed_paths: &paths,
            exact_subject_digest: SUBJECT_DIGEST,
            required_evidence_digest: EVIDENCE_DIGEST,
            reserve_tokens: 50_000,
            reserve_cost_microusd: 1_000_000,
            requested_ttl_secs: 120,
            principal_epochs: &epochs,
            now: &now,
        };
        assert!(matches!(
            ledger.mint_standing_auth(&trust_no_grant, &base_req),
            Err(StandingError::StandingGrantAbsent(_))
        ));

        let (doc, anchor) = build_trust_v2(5, true, false);
        let trust = VerifiedTrust::verify(&doc, &anchor, BASE_UTC_MS).unwrap();

        // Ring-1 self-edit blocked while policy TBD -> E_RING1_STANDING_AUTH_FORBIDDEN.
        let mut ring1_req = base_req.clone();
        ring1_req.ring = AutonomyRing::Ring1;
        assert!(matches!(
            ledger.mint_standing_auth(&trust, &ring1_req),
            Err(StandingError::Ring1StandingAuthForbidden)
        ));

        // Mint 2 runs (hits max_runs = 2), 3rd fails with E_ROLLING_BUDGET_EXHAUSTED.
        let auth1 = ledger.mint_standing_auth(&trust, &base_req).unwrap();
        let _auth2 = ledger.mint_standing_auth(&trust, &base_req).unwrap();
        assert!(matches!(
            ledger.mint_standing_auth(&trust, &base_req),
            Err(StandingError::RollingBudgetExhausted("max_runs"))
        ));

        // Dual-clock boot expiry & reboot both fail with E_GRANT_EXPIRED.
        let boot_expired = now_clock(BASE_UTC_MS + 10_000, 10_000 + 120_000);
        assert!(matches!(
            ledger.verify_and_redeem_standing_auth(
                &auth1,
                &trust,
                SUBJECT_DIGEST,
                EVIDENCE_DIGEST,
                &paths,
                &epochs,
                &boot_expired,
            ),
            Err(StandingError::GrantExpired)
        ));
        let rebooted = DualClockNow {
            boot_id: "boot-02".to_owned(),
            boot_ms: 5_000,
            utc_ms: BASE_UTC_MS + 10_000,
        };
        assert!(matches!(
            ledger.verify_and_redeem_standing_auth(
                &auth1,
                &trust,
                SUBJECT_DIGEST,
                EVIDENCE_DIGEST,
                &paths,
                &epochs,
                &rebooted,
            ),
            Err(StandingError::GrantExpired)
        ));

        // Advance revocation floor: stale trust_serial -> E_TRUST_SERIAL_STALE.
        let f1 = ledger
            .advance_revocation_floor(RevocationFloorUpdate {
                expected_floor_rev: 0,
                min_trust_serial: 6,
                add_revoked_signers: BTreeSet::new(),
                raise_revoked_principal_epochs: BTreeMap::new(),
                updated_at_ms: BASE_UTC_MS + 1_000,
            })
            .unwrap();
        assert_eq!(f1.floor_rev, 1);
        assert!(matches!(
            ledger.verify_and_redeem_standing_auth(
                &auth1,
                &trust,
                SUBJECT_DIGEST,
                EVIDENCE_DIGEST,
                &paths,
                &epochs,
                &now,
            ),
            Err(StandingError::TrustSerialStale {
                serial: 5,
                min_serial: 6
            })
        ));

        // Regressing revocation floor fails closed -> E_REVOCATION_FLOOR_REGRESSION.
        assert!(matches!(
            ledger.advance_revocation_floor(RevocationFloorUpdate {
                expected_floor_rev: 1,
                min_trust_serial: 5,
                add_revoked_signers: BTreeSet::new(),
                raise_revoked_principal_epochs: BTreeMap::new(),
                updated_at_ms: BASE_UTC_MS + 2_000,
            }),
            Err(StandingError::RevocationFloorRegression(_))
        ));

        // Revoking active trust signer -> E_SIGNER_KEY_REVOKED.
        let (doc6, anchor6) = build_trust_v2(6, true, false);
        let trust6 = VerifiedTrust::verify(&doc6, &anchor6, BASE_UTC_MS).unwrap();
        ledger
            .advance_revocation_floor(RevocationFloorUpdate {
                expected_floor_rev: 1,
                min_trust_serial: 6,
                add_revoked_signers: BTreeSet::from(["root-1".to_owned()]),
                raise_revoked_principal_epochs: BTreeMap::new(),
                updated_at_ms: BASE_UTC_MS + 3_000,
            })
            .unwrap();
        assert!(matches!(
            ledger.verify_live_trust(&trust6, &epochs, BASE_UTC_MS + 4_000),
            Err(StandingError::SignerKeyRevoked(s)) if s == "root-1"
        ));

        // Circuit breaker opens after 2 consecutive failures.
        let cb = trust6
            .standing_autonomy("flaky_test_autofixer")
            .unwrap()
            .circuit_breaker
            .clone();
        let st1 = ledger
            .record_trigger_outcome(
                "PakhomovAlexander/afactory",
                "flaky-test-autofixer",
                &cb,
                TriggerOutcome::Failed,
                BASE_UTC_MS,
            )
            .unwrap();
        assert!(st1.paused_until_utc_ms.is_none());
        let st2 = ledger
            .record_trigger_outcome(
                "PakhomovAlexander/afactory",
                "flaky-test-autofixer",
                &cb,
                TriggerOutcome::Failed,
                BASE_UTC_MS + 5_000,
            )
            .unwrap();
        assert_eq!(
            st2.paused_until_utc_ms,
            Some(BASE_UTC_MS + 5_000 + 3_600_000)
        );
    }

    #[test]
    fn afl_trust_v1_rejects_standing_autonomy_fields() {
        let (doc_v2, anchor) = build_trust_v2(5, true, false);
        let doc_v1_with_standing = doc_v2.replacen("afl-trust/2", "afl-trust/1", 1);
        assert!(VerifiedTrust::verify(&doc_v1_with_standing, &anchor, BASE_UTC_MS).is_err());
    }
}
