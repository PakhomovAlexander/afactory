//! Synchronous declarative project scheduling, crash-safe occurrence admission,
//! and cross-adapter `BusinessMutationReservation@1` deduplication (AFLIP-2026-12-30-cron-schedules-and-dedup).
//!
//! Strictly synchronous (`rusqlite`, zero async runtime, zero `af-telemetry`) and
//! stored in a standalone cross-release SQLite database (`af/schedule-dedup-ledger@1`)
//! to preserve `afl/store@38` compatibility under ADR-0145.

pub mod config;
pub mod ledger;

pub use config::{
    CronSchedule, ProjectConfig, ScheduleConfigError, SchedulesConfig, TriggerCircuitBreaker,
    TriggerConfig, TriggerDefaults, TriggerRollingBudget, parse_duration_secs,
    validate_iana_timezone,
};
pub use ledger::{
    BusinessMutationClaim, BusinessMutationError, BusinessMutationKeyInput,
    BusinessMutationReservation, BusinessMutationState, CircuitBreakerState, CronAdmissionOutcome,
    CronOccurrenceRecord, CronOccurrenceState, CronSettlement, ScheduleDedupLedger,
    WebhookAdmissionOutcome, WebhookAdmissionRequest,
};
