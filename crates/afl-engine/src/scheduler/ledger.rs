//! Standalone cross-release SQLite ledger (`af/schedule-dedup-ledger@1`) for:
//! 1. Crash-safe two-phase cron occurrence admission (`Admitting -> Admitted | Rejected | Completed`).
//! 2. Webhook redelivery deduplication and cooldown coalescing.
//! 3. Cross-adapter `BusinessMutationReservation@1` with an active partial unique index so
//!    `ReleasedVerifiedNoOp` archives history while releasing the exclusivity lock cleanly.
//! 4. Scoped `(project_id, trigger_id)` circuit-breaker state.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const SCHEDULE_DEDUP_LEDGER_SCHEMA: &str = "af/schedule-dedup-ledger@1";
pub const BUSINESS_MUTATION_RESERVATION_SCHEMA: &str = "BusinessMutationReservation@1";

const APPLICATION_ID: i32 = i32::from_be_bytes(*b"AFS1");
const SCHEMA_VERSION: i32 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const BIZ_MUTATION_DOMAIN_PREFIX: &[u8] = b"af:biz-mutation:v2\0";
const CRON_RUN_ID_DOMAIN_PREFIX: &[u8] = b"af:cron-run:v1\0";

#[derive(Debug, Error)]
pub enum BusinessMutationError {
    #[error(
        "E_BUSINESS_MUTATION_IN_FLIGHT_OR_UNCERTAIN: key `{key}` is held by active attempt `{holder_attempt_id}` in state `{holder_state}`"
    )]
    InFlightOrUncertain {
        key: String,
        holder_attempt_id: String,
        holder_state: String,
    },
    #[error(
        "E_DUPLICATE_BUSINESS_MUTATION_FORBIDDEN: key `{key}` already committed in attempt `{holder_attempt_id}`"
    )]
    DuplicateCommitted {
        key: String,
        holder_attempt_id: String,
    },
    #[error(
        "E_CONFLICTING_BUSINESS_MUTATION_FORBIDDEN: key `{key}` already committed with a different payload digest in attempt `{holder_attempt_id}`"
    )]
    ConflictingCommitted {
        key: String,
        holder_attempt_id: String,
    },
    #[error(
        "E_CIRCUIT_BREAKER_OPEN: trigger `{project_id}/{trigger_id}` paused until {paused_until_ms}"
    )]
    CircuitBreakerOpen {
        project_id: String,
        trigger_id: String,
        paused_until_ms: i64,
    },
    #[error("invalid reservation or schedule transition: {0}")]
    InvalidTransition(String),
    #[error("storage error: {0}")]
    Storage(String),
}

pub type LedgerResult<T> = Result<T, BusinessMutationError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CronOccurrenceState {
    Admitting,
    Admitted,
    Rejected,
    Completed,
}

impl CronOccurrenceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitting => "Admitting",
            Self::Admitted => "Admitted",
            Self::Rejected => "Rejected",
            Self::Completed => "Completed",
        }
    }

    fn parse(raw: &str) -> LedgerResult<Self> {
        match raw {
            "Admitting" => Ok(Self::Admitting),
            "Admitted" => Ok(Self::Admitted),
            "Rejected" => Ok(Self::Rejected),
            "Completed" => Ok(Self::Completed),
            other => Err(BusinessMutationError::Storage(format!(
                "unknown cron_occurrence state `{other}`"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CronSettlement {
    Succeeded,
    Failed { reason: String },
    SettledTimedOutNoEffect { reason: String },
    Rejected { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronOccurrenceRecord {
    pub project_id: String,
    pub trigger_id: String,
    pub scheduled_occurrence_utc: i64,
    pub state: CronOccurrenceState,
    pub run_id: String,
    pub binding_preimage_digest: String,
    pub captured_binding_digest: Option<String>,
    pub settlement: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronAdmissionOutcome {
    /// Fresh occurrence persisted durably in `Admitting`. Caller must now publish
    /// `CapturedDispatchBinding@1` + single-use start obligation, then call
    /// `complete_cron_admission`.
    AdmittingNew {
        run_id: String,
        binding_preimage_digest: String,
    },
    /// Crash recovery / redelivery of an interrupted `Admitting` row. Caller MUST
    /// deterministically finish publishing using the persisted `(run_id, binding_preimage_digest)`.
    RecoverAdmitting {
        run_id: String,
        binding_preimage_digest: String,
    },
    /// Idempotent redelivery of an already admitted or settled occurrence.
    AlreadyAdmitted {
        run_id: String,
        state: CronOccurrenceState,
        captured_binding_digest: Option<String>,
    },
    /// Occurrence was previously rejected; redelivery does not spawn a run.
    AlreadyRejected { run_id: String, reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebhookAdmissionRequest<'a> {
    pub project_id: &'a str,
    pub trigger_id: &'a str,
    pub delivery_id: &'a str,
    pub event_type: &'a str,
    pub subject_digest: &'a str,
    pub cooldown_secs: u64,
    pub now_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookAdmissionOutcome {
    Admitted,
    DuplicateDelivery,
    CoalescedInCooldown { cooldown_until_ms: i64 },
}

/// Host-derived canonical identity for `BusinessMutationReservation@1`.
///
/// Explicitly excludes trigger occurrence timestamps, webhook delivery IDs,
/// `intent_or_trigger_digest`, invocation UUIDs, and native Effect IDs so that
/// overlapping cron ticks and webhooks targeting the same underlying business
/// target derive the identical `business_mutation_key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusinessMutationKeyInput {
    pub mutation_domain: String,
    pub canonical_action_kind: String,
    pub canonical_resource_id: String,
    pub project_id: String,
    pub canonical_subject_id: String,
    pub canonical_obligation_slot: String,
}

impl BusinessMutationKeyInput {
    pub fn business_obligation_key(&self) -> LedgerResult<String> {
        validate_non_empty("project_id", &self.project_id)?;
        validate_non_empty("canonical_subject_id", &self.canonical_subject_id)?;
        validate_non_empty("canonical_obligation_slot", &self.canonical_obligation_slot)?;
        let payload = serde_json::json!({
            "canonical_obligation_slot": self.canonical_obligation_slot,
            "canonical_subject_id": self.canonical_subject_id,
            "project_id": self.project_id,
        });
        Ok(sha256_prefixed(&canonical_json_bytes(&payload)))
    }

    pub fn business_mutation_key(&self) -> LedgerResult<String> {
        validate_non_empty("mutation_domain", &self.mutation_domain)?;
        validate_non_empty("canonical_action_kind", &self.canonical_action_kind)?;
        validate_non_empty("canonical_resource_id", &self.canonical_resource_id)?;
        let obligation_key = self.business_obligation_key()?;
        // Keys emitted in exact lexicographical (JCS) order.
        let payload = serde_json::json!({
            "business_obligation_key": obligation_key,
            "canonical_action_kind": self.canonical_action_kind,
            "canonical_resource_id": self.canonical_resource_id,
            "mutation_domain": self.mutation_domain,
        });
        let mut hasher = Sha256::new();
        hasher.update(BIZ_MUTATION_DOMAIN_PREFIX);
        hasher.update(canonical_json_bytes(&payload));
        Ok(format!(
            "sha256:{}",
            af_contracts::hex::encode(&hasher.finalize())
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusinessMutationState {
    PendingInFlight,
    UncertainNeedsReconcile,
    CommittedFinal,
    ReleasedVerifiedNoOp,
}

impl BusinessMutationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingInFlight => "PendingInFlight",
            Self::UncertainNeedsReconcile => "UncertainNeedsReconcile",
            Self::CommittedFinal => "CommittedFinal",
            Self::ReleasedVerifiedNoOp => "ReleasedVerifiedNoOp",
        }
    }

    fn parse(raw: &str) -> LedgerResult<Self> {
        match raw {
            "PendingInFlight" => Ok(Self::PendingInFlight),
            "UncertainNeedsReconcile" => Ok(Self::UncertainNeedsReconcile),
            "CommittedFinal" => Ok(Self::CommittedFinal),
            "ReleasedVerifiedNoOp" => Ok(Self::ReleasedVerifiedNoOp),
            other => Err(BusinessMutationError::Storage(format!(
                "unknown reservation state `{other}`"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusinessMutationClaim {
    pub reservation_attempt_id: String,
    pub key_input: BusinessMutationKeyInput,
    pub payload_equivalence_digest: String,
    pub adapter_kind: String,
    pub lineage_id: String,
    pub invocation_id: String,
    pub lease_epoch: i64,
    pub trigger_provenance_json: String,
    pub prior_reservation_attempt_digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusinessMutationReservation {
    pub reservation_attempt_id: String,
    pub business_mutation_key: String,
    pub business_obligation_key: String,
    pub payload_equivalence_digest: String,
    pub state: BusinessMutationState,
    pub adapter_kind: String,
    pub lineage_id: String,
    pub invocation_id: String,
    pub lease_epoch: i64,
    pub trigger_provenance_json: String,
    pub prior_reservation_attempt_digest: Option<String>,
    pub settlement_evidence_digest: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerState {
    pub project_id: String,
    pub trigger_id: String,
    pub consecutive_failures: u32,
    pub consecutive_rollbacks: u32,
    pub paused_until_ms: Option<i64>,
    pub last_reason: Option<String>,
}

pub struct ScheduleDedupLedger {
    conn: Connection,
}

impl ScheduleDedupLedger {
    pub fn open(path: &Path) -> LedgerResult<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Self::init(conn)
    }

    pub fn open_in_memory() -> LedgerResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> LedgerResult<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        let app_id: i32 = conn
            .query_row("PRAGMA application_id", [], |r| r.get(0))
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        let user_ver: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        if app_id == 0 && user_ver == 0 {
            conn.execute_batch(&format!(
                "PRAGMA application_id = {APPLICATION_ID};
                 PRAGMA user_version = {SCHEMA_VERSION};
                 CREATE TABLE cron_occurrences (
                     project_id TEXT NOT NULL,
                     trigger_id TEXT NOT NULL,
                     scheduled_occurrence_utc INTEGER NOT NULL,
                     state TEXT NOT NULL CHECK (state IN ('Admitting', 'Admitted', 'Rejected', 'Completed')),
                     run_id TEXT NOT NULL,
                     binding_preimage_digest TEXT NOT NULL,
                     captured_binding_digest TEXT,
                     settlement TEXT,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (project_id, trigger_id, scheduled_occurrence_utc)
                 ) STRICT;

                 CREATE TABLE webhook_deliveries (
                     project_id TEXT NOT NULL,
                     trigger_id TEXT NOT NULL,
                     delivery_id TEXT NOT NULL,
                     event_type TEXT NOT NULL,
                     subject_digest TEXT NOT NULL,
                     admitted_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (project_id, trigger_id, delivery_id)
                 ) STRICT;

                 CREATE TABLE webhook_cooldowns (
                     project_id TEXT NOT NULL,
                     trigger_id TEXT NOT NULL,
                     event_type TEXT NOT NULL,
                     subject_digest TEXT NOT NULL,
                     cooldown_until_ms INTEGER NOT NULL,
                     PRIMARY KEY (project_id, trigger_id, event_type, subject_digest)
                 ) STRICT;

                 CREATE TABLE business_mutation_reservations (
                     reservation_attempt_id TEXT PRIMARY KEY,
                     business_mutation_key TEXT NOT NULL,
                     business_obligation_key TEXT NOT NULL,
                     payload_equivalence_digest TEXT NOT NULL,
                     state TEXT NOT NULL CHECK (state IN (
                         'PendingInFlight',
                         'UncertainNeedsReconcile',
                         'CommittedFinal',
                         'ReleasedVerifiedNoOp'
                     )),
                     adapter_kind TEXT NOT NULL,
                     lineage_id TEXT NOT NULL,
                     invocation_id TEXT NOT NULL,
                     lease_epoch INTEGER NOT NULL,
                     trigger_provenance_json TEXT NOT NULL,
                     prior_reservation_attempt_digest TEXT,
                     settlement_evidence_digest TEXT,
                     created_at_ms INTEGER NOT NULL,
                     updated_at_ms INTEGER NOT NULL
                 ) STRICT;

                 CREATE UNIQUE INDEX idx_active_business_mutation
                     ON business_mutation_reservations (business_mutation_key)
                     WHERE state IN ('PendingInFlight', 'UncertainNeedsReconcile', 'CommittedFinal');

                 CREATE TABLE trigger_circuit_breakers (
                     project_id TEXT NOT NULL,
                     trigger_id TEXT NOT NULL,
                     consecutive_failures INTEGER NOT NULL,
                     consecutive_rollbacks INTEGER NOT NULL,
                     paused_until_ms INTEGER,
                     last_reason TEXT,
                     updated_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (project_id, trigger_id)
                 ) STRICT;"
            ))
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        } else if app_id != APPLICATION_ID || user_ver != SCHEMA_VERSION {
            return Err(BusinessMutationError::Storage(format!(
                "incompatible schedule-dedup ledger header: application_id={app_id}, user_version={user_ver}"
            )));
        }

        Ok(Self { conn })
    }

    /// Two-phase crash-safe cron occurrence admission:
    /// Durably persists `Admitting(run_id, binding_preimage_digest)` BEFORE dispatch begins.
    pub fn begin_cron_admission(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        scheduled_occurrence_utc: i64,
        binding_preimage: &serde_json::Value,
        now_ms: i64,
    ) -> LedgerResult<CronAdmissionOutcome> {
        validate_non_empty("project_id", project_id)?;
        validate_non_empty("trigger_id", trigger_id)?;
        self.check_trigger_circuit_breaker(project_id, trigger_id, now_ms)?;

        let binding_preimage_digest = sha256_prefixed(&canonical_json_bytes(binding_preimage));
        let run_id = deterministic_cron_run_id(project_id, trigger_id, scheduled_occurrence_utc);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        type ExistingOccurrenceRow = (String, String, String, Option<String>, Option<String>);
        let existing: Option<ExistingOccurrenceRow> = tx
            .query_row(
                "SELECT state, run_id, binding_preimage_digest, captured_binding_digest, settlement
                 FROM cron_occurrences
                 WHERE project_id = ?1 AND trigger_id = ?2 AND scheduled_occurrence_utc = ?3",
                params![project_id, trigger_id, scheduled_occurrence_utc],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        if let Some((state_str, existing_run_id, existing_preimage_digest, captured, settlement)) =
            existing
        {
            let state = CronOccurrenceState::parse(&state_str)?;
            tx.commit()
                .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
            return Ok(match state {
                CronOccurrenceState::Admitting => CronAdmissionOutcome::RecoverAdmitting {
                    run_id: existing_run_id,
                    binding_preimage_digest: existing_preimage_digest,
                },
                CronOccurrenceState::Admitted | CronOccurrenceState::Completed => {
                    CronAdmissionOutcome::AlreadyAdmitted {
                        run_id: existing_run_id,
                        state,
                        captured_binding_digest: captured,
                    }
                }
                CronOccurrenceState::Rejected => CronAdmissionOutcome::AlreadyRejected {
                    run_id: existing_run_id,
                    reason: settlement.unwrap_or_else(|| "rejected".to_string()),
                },
            });
        }

        tx.execute(
            "INSERT INTO cron_occurrences (
                project_id, trigger_id, scheduled_occurrence_utc, state,
                run_id, binding_preimage_digest, captured_binding_digest, settlement,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, 'Admitting', ?4, ?5, NULL, NULL, ?6, ?6)",
            params![
                project_id,
                trigger_id,
                scheduled_occurrence_utc,
                run_id,
                binding_preimage_digest,
                now_ms
            ],
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        Ok(CronAdmissionOutcome::AdmittingNew {
            run_id,
            binding_preimage_digest,
        })
    }

    /// CAS-transition an occurrence from `Admitting(run_id)` to `Admitted(run_id, captured_binding_digest)`.
    pub fn complete_cron_admission(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        scheduled_occurrence_utc: i64,
        run_id: &str,
        captured_binding_digest: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        validate_non_empty("captured_binding_digest", captured_binding_digest)?;
        let changed = self
            .conn
            .execute(
                "UPDATE cron_occurrences
                 SET state = 'Admitted', captured_binding_digest = ?5, updated_at_ms = ?6
                 WHERE project_id = ?1 AND trigger_id = ?2 AND scheduled_occurrence_utc = ?3
                   AND run_id = ?4 AND state = 'Admitting'",
                params![
                    project_id,
                    trigger_id,
                    scheduled_occurrence_utc,
                    run_id,
                    captured_binding_digest,
                    now_ms
                ],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if changed != 1 {
            return Err(BusinessMutationError::InvalidTransition(format!(
                "occurrence ({project_id}, {trigger_id}, {scheduled_occurrence_utc}) is not Admitting for run `{run_id}`"
            )));
        }
        Ok(())
    }

    /// Settle an admitted or admitting cron occurrence (e.g., `SettledTimedOutNoEffect`
    /// when a run times out before claiming any `BusinessMutationReservation@1`).
    pub fn settle_cron_occurrence(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        scheduled_occurrence_utc: i64,
        run_id: &str,
        settlement: CronSettlement,
        now_ms: i64,
    ) -> LedgerResult<()> {
        let (target_state, label) = match settlement {
            CronSettlement::Succeeded => ("Completed", "Succeeded".to_string()),
            CronSettlement::Failed { reason } => ("Completed", format!("Failed:{reason}")),
            CronSettlement::SettledTimedOutNoEffect { reason } => {
                ("Completed", format!("SettledTimedOutNoEffect:{reason}"))
            }
            CronSettlement::Rejected { reason } => ("Rejected", format!("Rejected:{reason}")),
        };
        let changed = self
            .conn
            .execute(
                "UPDATE cron_occurrences
                 SET state = ?5, settlement = ?6, updated_at_ms = ?7
                 WHERE project_id = ?1 AND trigger_id = ?2 AND scheduled_occurrence_utc = ?3
                   AND run_id = ?4 AND state IN ('Admitting', 'Admitted')",
                params![
                    project_id,
                    trigger_id,
                    scheduled_occurrence_utc,
                    run_id,
                    target_state,
                    label,
                    now_ms
                ],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if changed != 1 {
            return Err(BusinessMutationError::InvalidTransition(format!(
                "occurrence ({project_id}, {trigger_id}, {scheduled_occurrence_utc}) cannot settle from current state for run `{run_id}`"
            )));
        }
        Ok(())
    }

    pub fn get_cron_occurrence(
        &self,
        project_id: &str,
        trigger_id: &str,
        scheduled_occurrence_utc: i64,
    ) -> LedgerResult<Option<CronOccurrenceRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT state, run_id, binding_preimage_digest, captured_binding_digest, settlement, updated_at_ms
                 FROM cron_occurrences
                 WHERE project_id = ?1 AND trigger_id = ?2 AND scheduled_occurrence_utc = ?3",
                params![project_id, trigger_id, scheduled_occurrence_utc],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        match row {
            Some((state, run_id, preimage, captured, settlement, updated_at_ms)) => {
                Ok(Some(CronOccurrenceRecord {
                    project_id: project_id.to_string(),
                    trigger_id: trigger_id.to_string(),
                    scheduled_occurrence_utc,
                    state: CronOccurrenceState::parse(&state)?,
                    run_id,
                    binding_preimage_digest: preimage,
                    captured_binding_digest: captured,
                    settlement,
                    updated_at_ms,
                }))
            }
            None => Ok(None),
        }
    }

    /// Webhook redelivery deduplication `(project_id, trigger_id, delivery_id)` paired
    /// with cooldown coalescing `(project_id, trigger_id, event_type, subject_digest)`.
    pub fn admit_webhook(
        &mut self,
        req: &WebhookAdmissionRequest<'_>,
    ) -> LedgerResult<WebhookAdmissionOutcome> {
        let WebhookAdmissionRequest {
            project_id,
            trigger_id,
            delivery_id,
            event_type,
            subject_digest,
            cooldown_secs,
            now_ms,
        } = *req;
        validate_non_empty("project_id", project_id)?;
        validate_non_empty("trigger_id", trigger_id)?;
        validate_non_empty("delivery_id", delivery_id)?;
        validate_non_empty("event_type", event_type)?;
        validate_non_empty("subject_digest", subject_digest)?;
        self.check_trigger_circuit_breaker(project_id, trigger_id, now_ms)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        let dup: Option<i64> = tx
            .query_row(
                "SELECT admitted_at_ms FROM webhook_deliveries
                 WHERE project_id = ?1 AND trigger_id = ?2 AND delivery_id = ?3",
                params![project_id, trigger_id, delivery_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if dup.is_some() {
            tx.commit()
                .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
            return Ok(WebhookAdmissionOutcome::DuplicateDelivery);
        }

        let cooldown_until: Option<i64> = tx
            .query_row(
                "SELECT cooldown_until_ms FROM webhook_cooldowns
                 WHERE project_id = ?1 AND trigger_id = ?2 AND event_type = ?3 AND subject_digest = ?4",
                params![project_id, trigger_id, event_type, subject_digest],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if let Some(until) = cooldown_until
            && now_ms < until
        {
            tx.commit()
                .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
            return Ok(WebhookAdmissionOutcome::CoalescedInCooldown {
                cooldown_until_ms: until,
            });
        }

        tx.execute(
            "INSERT INTO webhook_deliveries (
                project_id, trigger_id, delivery_id, event_type, subject_digest, admitted_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                project_id,
                trigger_id,
                delivery_id,
                event_type,
                subject_digest,
                now_ms
            ],
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        let next_cooldown = now_ms
            .saturating_add(i64::try_from(cooldown_secs.saturating_mul(1000)).unwrap_or(i64::MAX));
        tx.execute(
            "INSERT INTO webhook_cooldowns (
                project_id, trigger_id, event_type, subject_digest, cooldown_until_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(project_id, trigger_id, event_type, subject_digest)
             DO UPDATE SET cooldown_until_ms = excluded.cooldown_until_ms",
            params![
                project_id,
                trigger_id,
                event_type,
                subject_digest,
                next_cooldown
            ],
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        Ok(WebhookAdmissionOutcome::Admitted)
    }

    /// Atomically claim `BusinessMutationReservation@1(PendingInFlight)` across all adapters
    /// (connector, broker, hosted dispatch). Collisions against `PendingInFlight`,
    /// `UncertainNeedsReconcile`, or `CommittedFinal` fail closed with exact spec codes.
    pub fn claim_business_mutation(
        &mut self,
        claim: &BusinessMutationClaim,
        now_ms: i64,
    ) -> LedgerResult<BusinessMutationReservation> {
        validate_non_empty("reservation_attempt_id", &claim.reservation_attempt_id)?;
        validate_non_empty(
            "payload_equivalence_digest",
            &claim.payload_equivalence_digest,
        )?;
        validate_non_empty("adapter_kind", &claim.adapter_kind)?;
        validate_non_empty("lineage_id", &claim.lineage_id)?;
        validate_non_empty("invocation_id", &claim.invocation_id)?;

        let business_obligation_key = claim.key_input.business_obligation_key()?;
        let business_mutation_key = claim.key_input.business_mutation_key()?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        let active: Option<(String, String, String)> = tx
            .query_row(
                "SELECT reservation_attempt_id, state, payload_equivalence_digest
                 FROM business_mutation_reservations
                 WHERE business_mutation_key = ?1
                   AND state IN ('PendingInFlight', 'UncertainNeedsReconcile', 'CommittedFinal')",
                params![business_mutation_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        if let Some((holder_attempt_id, holder_state, holder_payload_digest)) = active {
            return match holder_state.as_str() {
                "PendingInFlight" | "UncertainNeedsReconcile" => {
                    Err(BusinessMutationError::InFlightOrUncertain {
                        key: business_mutation_key,
                        holder_attempt_id,
                        holder_state,
                    })
                }
                "CommittedFinal" => {
                    if holder_payload_digest == claim.payload_equivalence_digest {
                        Err(BusinessMutationError::DuplicateCommitted {
                            key: business_mutation_key,
                            holder_attempt_id,
                        })
                    } else {
                        Err(BusinessMutationError::ConflictingCommitted {
                            key: business_mutation_key,
                            holder_attempt_id,
                        })
                    }
                }
                other => Err(BusinessMutationError::Storage(format!(
                    "unexpected active reservation state `{other}`"
                ))),
            };
        }

        tx.execute(
            "INSERT INTO business_mutation_reservations (
                reservation_attempt_id, business_mutation_key, business_obligation_key,
                payload_equivalence_digest, state, adapter_kind, lineage_id, invocation_id,
                lease_epoch, trigger_provenance_json, prior_reservation_attempt_digest,
                settlement_evidence_digest, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 'PendingInFlight', ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?11)",
            params![
                claim.reservation_attempt_id,
                business_mutation_key,
                business_obligation_key,
                claim.payload_equivalence_digest,
                claim.adapter_kind,
                claim.lineage_id,
                claim.invocation_id,
                claim.lease_epoch,
                claim.trigger_provenance_json,
                claim.prior_reservation_attempt_digest,
                now_ms
            ],
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        Ok(BusinessMutationReservation {
            reservation_attempt_id: claim.reservation_attempt_id.clone(),
            business_mutation_key,
            business_obligation_key,
            payload_equivalence_digest: claim.payload_equivalence_digest.clone(),
            state: BusinessMutationState::PendingInFlight,
            adapter_kind: claim.adapter_kind.clone(),
            lineage_id: claim.lineage_id.clone(),
            invocation_id: claim.invocation_id.clone(),
            lease_epoch: claim.lease_epoch,
            trigger_provenance_json: claim.trigger_provenance_json.clone(),
            prior_reservation_attempt_digest: claim.prior_reservation_attempt_digest.clone(),
            settlement_evidence_digest: None,
            updated_at_ms: now_ms,
        })
    }

    /// Transition `PendingInFlight -> UncertainNeedsReconcile` on timeout or ambiguous reply.
    /// Keeps the active exclusivity lock held until authenticated inspection resolves it.
    pub fn mark_business_mutation_uncertain(
        &mut self,
        reservation_attempt_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        validate_non_empty("reason", reason)?;
        let changed = self
            .conn
            .execute(
                "UPDATE business_mutation_reservations
                 SET state = 'UncertainNeedsReconcile',
                     settlement_evidence_digest = ?2,
                     updated_at_ms = ?3
                 WHERE reservation_attempt_id = ?1 AND state = 'PendingInFlight'",
                params![
                    reservation_attempt_id,
                    format!("uncertain:{reason}"),
                    now_ms
                ],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if changed != 1 {
            return Err(BusinessMutationError::InvalidTransition(format!(
                "reservation `{reservation_attempt_id}` is not PendingInFlight"
            )));
        }
        Ok(())
    }

    /// Permanently seal `PendingInFlight | UncertainNeedsReconcile -> CommittedFinal`.
    pub fn commit_business_mutation_final(
        &mut self,
        reservation_attempt_id: &str,
        evidence_digest: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        validate_non_empty("evidence_digest", evidence_digest)?;
        let changed = self
            .conn
            .execute(
                "UPDATE business_mutation_reservations
                 SET state = 'CommittedFinal',
                     settlement_evidence_digest = ?2,
                     updated_at_ms = ?3
                 WHERE reservation_attempt_id = ?1
                   AND state IN ('PendingInFlight', 'UncertainNeedsReconcile')",
                params![reservation_attempt_id, evidence_digest, now_ms],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if changed != 1 {
            return Err(BusinessMutationError::InvalidTransition(format!(
                "reservation `{reservation_attempt_id}` cannot transition to CommittedFinal"
            )));
        }
        Ok(())
    }

    /// Settle `PendingInFlight | UncertainNeedsReconcile -> ReleasedVerifiedNoOp` using
    /// authenticated external inspection evidence. Preserves the row as immutable history
    /// while freeing the active partial unique index so a replacement claim may proceed.
    pub fn release_business_mutation_verified_noop(
        &mut self,
        reservation_attempt_id: &str,
        inspection_evidence_digest: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        validate_non_empty("inspection_evidence_digest", inspection_evidence_digest)?;
        let changed = self
            .conn
            .execute(
                "UPDATE business_mutation_reservations
                 SET state = 'ReleasedVerifiedNoOp',
                     settlement_evidence_digest = ?2,
                     updated_at_ms = ?3
                 WHERE reservation_attempt_id = ?1
                   AND state IN ('PendingInFlight', 'UncertainNeedsReconcile')",
                params![reservation_attempt_id, inspection_evidence_digest, now_ms],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if changed != 1 {
            return Err(BusinessMutationError::InvalidTransition(format!(
                "reservation `{reservation_attempt_id}` cannot release to ReleasedVerifiedNoOp"
            )));
        }
        Ok(())
    }

    pub fn get_business_mutation_attempt(
        &self,
        reservation_attempt_id: &str,
    ) -> LedgerResult<Option<BusinessMutationReservation>> {
        let row = self
            .conn
            .query_row(
                "SELECT reservation_attempt_id, business_mutation_key, business_obligation_key,
                        payload_equivalence_digest, state, adapter_kind, lineage_id, invocation_id,
                        lease_epoch, trigger_provenance_json, prior_reservation_attempt_digest,
                        settlement_evidence_digest, updated_at_ms
                 FROM business_mutation_reservations
                 WHERE reservation_attempt_id = ?1",
                params![reservation_attempt_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, i64>(12)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        match row {
            Some((
                reservation_attempt_id,
                business_mutation_key,
                business_obligation_key,
                payload_equivalence_digest,
                state_str,
                adapter_kind,
                lineage_id,
                invocation_id,
                lease_epoch,
                trigger_provenance_json,
                prior_reservation_attempt_digest,
                settlement_evidence_digest,
                updated_at_ms,
            )) => Ok(Some(BusinessMutationReservation {
                reservation_attempt_id,
                business_mutation_key,
                business_obligation_key,
                payload_equivalence_digest,
                state: BusinessMutationState::parse(&state_str)?,
                adapter_kind,
                lineage_id,
                invocation_id,
                lease_epoch,
                trigger_provenance_json,
                prior_reservation_attempt_digest,
                settlement_evidence_digest,
                updated_at_ms,
            })),
            None => Ok(None),
        }
    }

    pub fn count_active_business_mutations(&self, project_id: &str) -> LedgerResult<u64> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM business_mutation_reservations
                 WHERE state IN ('PendingInFlight', 'UncertainNeedsReconcile')
                   AND trigger_provenance_json LIKE ?1",
                params![format!("%\"project_id\":\"{project_id}\"%")],
                |r| r.get(0),
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    pub fn check_trigger_circuit_breaker(
        &self,
        project_id: &str,
        trigger_id: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        let paused: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT paused_until_ms FROM trigger_circuit_breakers
                 WHERE project_id = ?1 AND trigger_id = ?2",
                params![project_id, trigger_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        if let Some(Some(until)) = paused
            && now_ms < until
        {
            return Err(BusinessMutationError::CircuitBreakerOpen {
                project_id: project_id.to_string(),
                trigger_id: trigger_id.to_string(),
                paused_until_ms: until,
            });
        }
        Ok(())
    }

    pub fn record_trigger_failure(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        failure_threshold: u32,
        pause_secs: u64,
        reason: &str,
        now_ms: i64,
    ) -> LedgerResult<CircuitBreakerState> {
        self.record_trigger_incident(
            project_id,
            trigger_id,
            false,
            failure_threshold,
            0,
            pause_secs,
            reason,
            now_ms,
        )
    }

    pub fn record_trigger_rollback(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        rollback_threshold: u32,
        pause_secs: u64,
        reason: &str,
        now_ms: i64,
    ) -> LedgerResult<CircuitBreakerState> {
        self.record_trigger_incident(
            project_id,
            trigger_id,
            true,
            0,
            rollback_threshold,
            pause_secs,
            reason,
            now_ms,
        )
    }

    pub fn record_trigger_success(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        now_ms: i64,
    ) -> LedgerResult<()> {
        self.conn
            .execute(
                "INSERT INTO trigger_circuit_breakers (
                    project_id, trigger_id, consecutive_failures, consecutive_rollbacks,
                    paused_until_ms, last_reason, updated_at_ms
                 ) VALUES (?1, ?2, 0, 0, NULL, NULL, ?3)
                 ON CONFLICT(project_id, trigger_id)
                 DO UPDATE SET consecutive_failures = 0, consecutive_rollbacks = 0,
                               paused_until_ms = NULL, last_reason = NULL, updated_at_ms = excluded.updated_at_ms",
                params![project_id, trigger_id, now_ms],
            )
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_trigger_incident(
        &mut self,
        project_id: &str,
        trigger_id: &str,
        is_rollback: bool,
        failure_threshold: u32,
        rollback_threshold: u32,
        pause_secs: u64,
        reason: &str,
        now_ms: i64,
    ) -> LedgerResult<CircuitBreakerState> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        let (mut failures, mut rollbacks, mut paused_until): (u32, u32, Option<i64>) = tx
            .query_row(
                "SELECT consecutive_failures, consecutive_rollbacks, paused_until_ms
                 FROM trigger_circuit_breakers
                 WHERE project_id = ?1 AND trigger_id = ?2",
                params![project_id, trigger_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?
            .unwrap_or((0, 0, None));

        if is_rollback {
            rollbacks = rollbacks.saturating_add(1);
            if rollback_threshold > 0 && rollbacks >= rollback_threshold {
                paused_until = Some(now_ms.saturating_add(
                    i64::try_from(pause_secs.saturating_mul(1000)).unwrap_or(i64::MAX),
                ));
            }
        } else {
            failures = failures.saturating_add(1);
            if failure_threshold > 0 && failures >= failure_threshold {
                paused_until = Some(now_ms.saturating_add(
                    i64::try_from(pause_secs.saturating_mul(1000)).unwrap_or(i64::MAX),
                ));
            }
        }

        tx.execute(
            "INSERT INTO trigger_circuit_breakers (
                project_id, trigger_id, consecutive_failures, consecutive_rollbacks,
                paused_until_ms, last_reason, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(project_id, trigger_id)
             DO UPDATE SET consecutive_failures = excluded.consecutive_failures,
                           consecutive_rollbacks = excluded.consecutive_rollbacks,
                           paused_until_ms = excluded.paused_until_ms,
                           last_reason = excluded.last_reason,
                           updated_at_ms = excluded.updated_at_ms",
            params![
                project_id,
                trigger_id,
                failures,
                rollbacks,
                paused_until,
                reason,
                now_ms
            ],
        )
        .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| BusinessMutationError::Storage(e.to_string()))?;

        Ok(CircuitBreakerState {
            project_id: project_id.to_string(),
            trigger_id: trigger_id.to_string(),
            consecutive_failures: failures,
            consecutive_rollbacks: rollbacks,
            paused_until_ms: paused_until,
            last_reason: Some(reason.to_string()),
        })
    }
}

fn deterministic_cron_run_id(
    project_id: &str,
    trigger_id: &str,
    scheduled_occurrence_utc: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CRON_RUN_ID_DOMAIN_PREFIX);
    hasher.update(project_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(trigger_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(scheduled_occurrence_utc.to_be_bytes());
    let hex = af_contracts::hex::encode(&hasher.finalize());
    format!("run-cron-{}", &hex[..24])
}

fn canonical_json_bytes(value: &serde_json::Value) -> Vec<u8> {
    // serde_json::Map defaults to BTreeMap when preserve_order is disabled (workspace default),
    // giving deterministic lexicographical key order for canonical ASCII keys.
    serde_json::to_vec(value).expect("serde_json::Value serializes")
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

fn validate_non_empty(field: &str, value: &str) -> LedgerResult<()> {
    if value.trim().is_empty() {
        return Err(BusinessMutationError::InvalidTransition(format!(
            "{field} must be non-empty"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key(project: &str, subject: &str) -> BusinessMutationKeyInput {
        BusinessMutationKeyInput {
            mutation_domain: "github".into(),
            canonical_action_kind: "open_pr_with_report".into(),
            canonical_resource_id: format!("{project}:main"),
            project_id: project.into(),
            canonical_subject_id: subject.into(),
            canonical_obligation_slot: "green_ci_fix_pr".into(),
        }
    }

    #[test]
    fn cron_and_webhook_race_derive_identical_business_mutation_key_and_deduplicate() {
        let mut ledger = ScheduleDedupLedger::open_in_memory().unwrap();
        let now = 1_800_000_000_000_i64;

        // Cron tick admits cleanly; redelivering same tick deduplicates; next tick on unchanged HEAD still runs.
        let preimage = serde_json::json!({"head_sha": "abc123", "trigger": "green-ci"});
        let first = ledger
            .begin_cron_admission("org/repo", "green-ci", 1_800_000_000, &preimage, now)
            .unwrap();
        let (run_id, preimage_digest) = match first {
            CronAdmissionOutcome::AdmittingNew {
                run_id,
                binding_preimage_digest,
            } => (run_id, binding_preimage_digest),
            other => panic!("expected AdmittingNew, got {other:?}"),
        };

        // Simulated crash before complete_cron_admission -> recovery yields identical run_id & digest!
        let recovered = ledger
            .begin_cron_admission("org/repo", "green-ci", 1_800_000_000, &preimage, now + 500)
            .unwrap();
        assert_eq!(
            recovered,
            CronAdmissionOutcome::RecoverAdmitting {
                run_id: run_id.clone(),
                binding_preimage_digest: preimage_digest.clone(),
            }
        );

        ledger
            .complete_cron_admission(
                "org/repo",
                "green-ci",
                1_800_000_000,
                &run_id,
                "sha256:captured-binding-1",
                now + 1000,
            )
            .unwrap();

        // Redelivering admitted tick is idempotent.
        let redelivery = ledger
            .begin_cron_admission("org/repo", "green-ci", 1_800_000_000, &preimage, now + 2000)
            .unwrap();
        assert!(matches!(
            redelivery,
            CronAdmissionOutcome::AlreadyAdmitted {
                state: CronOccurrenceState::Admitted,
                ..
            }
        ));

        // Next scheduled tick (+20 min) still admits even on unchanged HEAD!
        let next_tick = ledger
            .begin_cron_admission("org/repo", "green-ci", 1_800_001_200, &preimage, now + 3000)
            .unwrap();
        assert!(matches!(
            next_tick,
            CronAdmissionOutcome::AdmittingNew { .. }
        ));

        // Meanwhile a CI failure webhook also fires for the same failing main commit `abc123`.
        assert_eq!(
            ledger
                .admit_webhook(&WebhookAdmissionRequest {
                    project_id: "org/repo",
                    trigger_id: "green-ci",
                    delivery_id: "delivery-1",
                    event_type: "check_suite.completed:failure",
                    subject_digest: "sha256:abc123",
                    cooldown_secs: 600,
                    now_ms: now + 3500,
                })
                .unwrap(),
            WebhookAdmissionOutcome::Admitted
        );

        // Cron run claims BusinessMutationReservation@1 for failing commit abc123.
        let cron_claim = BusinessMutationClaim {
            reservation_attempt_id: "att-cron-1".into(),
            key_input: sample_key("org/repo", "commit:abc123"),
            payload_equivalence_digest: "sha256:patch-1".into(),
            adapter_kind: "connector".into(),
            lineage_id: "lin-cron-1".into(),
            invocation_id: "inv-cron-1".into(),
            lease_epoch: 1,
            trigger_provenance_json: r#"{"kind":"cron","occurrence":1800000000}"#.into(),
            prior_reservation_attempt_digest: None,
        };
        let res = ledger
            .claim_business_mutation(&cron_claim, now + 4000)
            .unwrap();

        // Racing webhook run derives the IDENTICAL business_mutation_key despite different trigger provenance
        // and adapter_kind ("broker") -> fails closed with E_BUSINESS_MUTATION_IN_FLIGHT_OR_UNCERTAIN!
        let webhook_claim = BusinessMutationClaim {
            reservation_attempt_id: "att-webhook-1".into(),
            key_input: sample_key("org/repo", "commit:abc123"),
            payload_equivalence_digest: "sha256:patch-1".into(),
            adapter_kind: "broker".into(),
            lineage_id: "lin-webhook-1".into(),
            invocation_id: "inv-webhook-1".into(),
            lease_epoch: 1,
            trigger_provenance_json: r#"{"kind":"webhook","delivery_id":"delivery-1"}"#.into(),
            prior_reservation_attempt_digest: None,
        };
        let err = ledger
            .claim_business_mutation(&webhook_claim, now + 4100)
            .unwrap_err();
        assert!(matches!(
            err,
            BusinessMutationError::InFlightOrUncertain { ref key, ref holder_attempt_id, .. }
                if key == &res.business_mutation_key && holder_attempt_id == "att-cron-1"
        ));
    }

    #[test]
    fn multi_tenant_projects_sharing_trigger_id_admit_independently() {
        let mut ledger = ScheduleDedupLedger::open_in_memory().unwrap();
        let now = 1_800_000_000_000_i64;
        let pre = serde_json::json!({"head": "111"});

        let a = ledger
            .begin_cron_admission("org/repo-a", "green-ci", 1_800_000_000, &pre, now)
            .unwrap();
        let b = ledger
            .begin_cron_admission("org/repo-b", "green-ci", 1_800_000_000, &pre, now)
            .unwrap();
        assert!(matches!(a, CronAdmissionOutcome::AdmittingNew { .. }));
        assert!(matches!(b, CronAdmissionOutcome::AdmittingNew { .. }));
        assert_ne!(a, b);

        // Circuit breaker on org/repo-a pauses ONLY org/repo-a, never org/repo-b.
        ledger
            .record_trigger_failure("org/repo-a", "green-ci", 1, 3600, "ci down", now + 10)
            .unwrap();
        assert!(matches!(
            ledger.begin_cron_admission("org/repo-a", "green-ci", 1_800_001_200, &pre, now + 20),
            Err(BusinessMutationError::CircuitBreakerOpen { .. })
        ));
        assert!(matches!(
            ledger
                .begin_cron_admission("org/repo-b", "green-ci", 1_800_001_200, &pre, now + 20)
                .unwrap(),
            CronAdmissionOutcome::AdmittingNew { .. }
        ));
    }

    #[test]
    fn pre_write_timeout_leaves_zero_reservations_and_post_claim_noop_releases_lock() {
        let mut ledger = ScheduleDedupLedger::open_in_memory().unwrap();
        let now = 1_800_000_000_000_i64;
        let pre = serde_json::json!({"head": "222"});

        // Refusal / boundary case 1: pre-write timeout settles cleanly with zero reservations.
        let CronAdmissionOutcome::AdmittingNew { run_id, .. } = ledger
            .begin_cron_admission("org/repo", "bugfix", 1_800_000_000, &pre, now)
            .unwrap()
        else {
            panic!("expected AdmittingNew");
        };
        ledger
            .complete_cron_admission(
                "org/repo",
                "bugfix",
                1_800_000_000,
                &run_id,
                "sha256:b1",
                now + 1,
            )
            .unwrap();
        ledger
            .settle_cron_occurrence(
                "org/repo",
                "bugfix",
                1_800_000_000,
                &run_id,
                CronSettlement::SettledTimedOutNoEffect {
                    reason: "max_wall exceeded before claim".into(),
                },
                now + 2,
            )
            .unwrap();
        assert_eq!(
            ledger.count_active_business_mutations("org/repo").unwrap(),
            0
        );

        // Refusal / boundary case 2: post-claim timeout transitions to UncertainNeedsReconcile
        // and blocks replacements until ReleasedVerifiedNoOp frees the active partial unique index!
        let claim1 = BusinessMutationClaim {
            reservation_attempt_id: "att-1".into(),
            key_input: sample_key("org/repo", "issue:42"),
            payload_equivalence_digest: "sha256:p1".into(),
            adapter_kind: "connector".into(),
            lineage_id: "lin-1".into(),
            invocation_id: "inv-1".into(),
            lease_epoch: 1,
            trigger_provenance_json: r#"{"project_id":"org/repo"}"#.into(),
            prior_reservation_attempt_digest: None,
        };
        ledger.claim_business_mutation(&claim1, now + 10).unwrap();
        ledger
            .mark_business_mutation_uncertain("att-1", "ambiguous github reply", now + 20)
            .unwrap();

        let claim2 = BusinessMutationClaim {
            reservation_attempt_id: "att-2".into(),
            key_input: sample_key("org/repo", "issue:42"),
            payload_equivalence_digest: "sha256:p1".into(),
            adapter_kind: "connector".into(),
            lineage_id: "lin-2".into(),
            invocation_id: "inv-2".into(),
            lease_epoch: 2,
            trigger_provenance_json: r#"{"project_id":"org/repo"}"#.into(),
            prior_reservation_attempt_digest: Some("sha256:att-1".into()),
        };
        assert!(matches!(
            ledger.claim_business_mutation(&claim2, now + 30),
            Err(BusinessMutationError::InFlightOrUncertain { .. })
        ));

        // Authenticated external inspection proves no PR was created -> ReleasedVerifiedNoOp!
        ledger
            .release_business_mutation_verified_noop("att-1", "sha256:gh-inspect-noop-1", now + 40)
            .unwrap();
        let archived = ledger
            .get_business_mutation_attempt("att-1")
            .unwrap()
            .unwrap();
        assert_eq!(archived.state, BusinessMutationState::ReleasedVerifiedNoOp);

        // Replacement claim now succeeds cleanly!
        let r2 = ledger.claim_business_mutation(&claim2, now + 50).unwrap();
        assert_eq!(r2.state, BusinessMutationState::PendingInFlight);
        ledger
            .commit_business_mutation_final("att-2", "sha256:pr-999-receipt", now + 60)
            .unwrap();

        // After CommittedFinal, identical replay gets DuplicateCommitted and differing payload gets ConflictingCommitted.
        let dup = BusinessMutationClaim {
            reservation_attempt_id: "att-3".into(),
            ..claim2.clone()
        };
        assert!(matches!(
            ledger.claim_business_mutation(&dup, now + 70),
            Err(BusinessMutationError::DuplicateCommitted { .. })
        ));
        let conflict = BusinessMutationClaim {
            reservation_attempt_id: "att-4".into(),
            payload_equivalence_digest: "sha256:different-patch".into(),
            ..claim2
        };
        assert!(matches!(
            ledger.claim_business_mutation(&conflict, now + 80),
            Err(BusinessMutationError::ConflictingCommitted { .. })
        ));
    }
}
