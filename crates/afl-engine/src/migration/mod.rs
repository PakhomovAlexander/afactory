//! Stage 7C: Durable 4-State Live Migration Cutover & Paid-Key COW Index.
//!
//! State machine:
//! `CutoverPending (fence old_pin) -> Reconciling (resolve unsettled E_idem) -> Committed (new_pin) | AbortedUnfenced`

pub mod cow;
pub(crate) mod pin;
pub mod verify;

pub use cow::PaidKeyCowIndex;
pub use pin::LocalPin;
pub use verify::{
    ExpectedFence, UnreconciledEffect, VerificationInput, VerificationReport, infer_restart_step,
    verify_committed_migration, verify_migration,
};

use serde::{Deserialize, Serialize};

use crate::storage::{
    self, CommitMigrationParams, CutoverState, EffectRequest, EffectState, MigrationRecord,
    NewMigrationRow, RunHeader, Store,
};

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("source run `{0}` not found")]
    SourceRunNotFound(String),
    #[error("migration `{0}` not found")]
    MigrationNotFound(String),
    #[error("source run pin mismatch: expected `{expected}`, got `{actual}`")]
    PinMismatch { expected: String, actual: String },
    #[error("pin incompatible: {0}")]
    PinIncompatible(String),
    #[error("invalid target run admission: {0}")]
    InvalidTargetAdmission(String),
    #[error("workflow mismatch: old `{old_workflow}` != new `{new_workflow}`")]
    WorkflowMismatch {
        old_workflow: String,
        new_workflow: String,
    },
    #[error("step `{step}` not found in {which}")]
    StepNotFound { step: String, which: &'static str },
    #[error("committed prefix diverged at `{step}`: {detail}")]
    PrefixDivergence { step: String, detail: String },
    #[error("invalid checkpoint lineage: {0}")]
    InvalidCheckpointLineage(String),
    #[error("invalid effect replay evidence: {0}")]
    InvalidEffectReplay(String),
    #[error("completed effect at {0} is missing its migration prefix checkpoint")]
    MissingEffectCheckpoint(String),
    #[error("source run `{run_id}` is already fenced: {reason}")]
    SourceAlreadyFenced { run_id: String, reason: String },
    #[error(
        "fence ownership mismatch: expected ({expected_owner}, epoch {expected_epoch}), got ({actual_owner}, epoch {actual_epoch})"
    )]
    FenceMismatch {
        expected_owner: String,
        expected_epoch: u64,
        actual_owner: String,
        actual_epoch: u64,
    },
    #[error("invalid cutover transition from {} to {}", from.as_str(), to.as_str())]
    InvalidStateTransition {
        from: CutoverState,
        to: CutoverState,
    },
    #[error("{} unreconciled in-flight effect(s) block migration commit", .0.len())]
    UnreconciledEffects(Vec<UnreconciledEffect>),
    #[error(transparent)]
    Store(#[from] storage::Error),
}

pub type Result<T> = std::result::Result<T, MigrationError>;

/// Request to initiate a new live migration cutover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutoverRequest {
    pub migration_id: String,
    pub source_run_id: String,
    pub target_run_id: String,
    pub old_pin_digest: String,
    pub new_pin_digest: String,
    pub from_step: String,
    pub fence_owner_id: String,
}

/// Summary returned when a cutover reaches `Committed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutoverCommitResult {
    pub record: MigrationRecord,
    pub verification: VerificationReport,
    pub copied_checkpoints: usize,
}

/// Outcome of crash recovery for a migration record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Migration was in `CutoverPending`; fence ownership was taken over with an incremented epoch.
    /// Caller may advance to `Reconciling` or abort to `AbortedUnfenced`.
    ResumeCutoverPending(MigrationRecord),
    /// Migration was in `Reconciling`; fence ownership was taken over with an incremented epoch.
    /// Caller may finish reconciling effects and commit, or abort to `AbortedUnfenced`.
    ResumeReconciling(MigrationRecord),
    /// Migration already reached `Committed` before the crash; idempotent no-op.
    AlreadyCommitted(MigrationRecord),
    /// Migration already reached `AbortedUnfenced` before the crash; source run is unfenced.
    AlreadyAborted(MigrationRecord),
}

/// Step 1 (`-> CutoverPending`): durably records the cutover and fences `source_run_id`
/// with a monotonic `fence_epoch`.
pub fn begin_cutover(
    store: &mut Store,
    request: &CutoverRequest,
    input: &VerificationInput<'_>,
    target: &TargetRunAdmission<'_>,
    now_ms: i64,
) -> Result<MigrationRecord> {
    validate_cutover_admission(store, request, input, target, now_ms)?;
    Ok(store.begin_migration_cutover(&cutover_row(request, now_ms))?)
}

/// Infers and records the restart boundary in the same transaction as the source fence.
pub fn begin_inferred_cutover(
    store: &mut Store,
    request: &CutoverRequest,
    input: &VerificationInput<'_>,
    target: &TargetRunAdmission<'_>,
    now_ms: i64,
) -> Result<MigrationRecord> {
    validate_cutover_admission(store, request, input, target, now_ms)?;
    Ok(store.begin_inferred_migration_cutover(
        &cutover_row(request, now_ms),
        input.old_ir,
        input.new_ir,
    )?)
}

fn cutover_row(request: &CutoverRequest, now_ms: i64) -> NewMigrationRow {
    NewMigrationRow {
        migration_id: request.migration_id.clone(),
        source_run_id: request.source_run_id.clone(),
        target_run_id: request.target_run_id.clone(),
        old_pin_digest: request.old_pin_digest.clone(),
        new_pin_digest: request.new_pin_digest.clone(),
        from_step: request.from_step.clone(),
        fence_owner_id: request.fence_owner_id.clone(),
        now_ms,
    }
}

/// Step 2 (`CutoverPending -> Reconciling`): advances an active fenced cutover into
/// reconciliation mode under matching `(fence_owner_id, fence_epoch)`.
pub fn enter_reconciling(
    store: &mut Store,
    migration_id: &str,
    fence_owner_id: &str,
    fence_epoch: u64,
    now_ms: i64,
) -> Result<MigrationRecord> {
    Ok(
        store.transition_migration_reconciling(
            migration_id,
            fence_owner_id,
            fence_epoch,
            now_ms,
        )?,
    )
}

/// Records an external reconciliation observation for an unsettled effect on `source_run_id`
/// while the migration is actively in `Reconciling` under matching fence ownership.
pub fn reconcile_effect(
    store: &mut Store,
    migration_id: &str,
    fence_owner_id: &str,
    fence_epoch: u64,
    effect: &EffectRequest,
    state: &EffectState,
) -> Result<()> {
    if store
        .run(&effect.run_id)?
        .is_some_and(|run| crate::publication::owns_effect(&run.pin_digest, effect))
    {
        return Err(storage::Error::Conflict("publication owns reconciliation").into());
    }
    store.reconcile_migration_effect(
        migration_id,
        fence_owner_id,
        fence_epoch,
        effect,
        state,
        None,
    )
}

/// Target run header and optional requester challenge proof committed atomically
/// with the migration transition `Reconciling -> Committed`.
pub struct TargetRunAdmission<'a> {
    pub run_id: String,
    pub header: RunHeader,
    pub challenge: Option<(String, Vec<u8>)>,
    pub authority: Option<crate::approval::Admission<'a>>,
}

impl TargetRunAdmission<'_> {
    pub fn structural(run_id: &str, header: RunHeader) -> Self {
        Self {
            run_id: run_id.into(),
            header,
            challenge: None,
            authority: None,
        }
    }
}

/// Check admission before a caller fences the source, and again before commit.
fn validate_cutover_admission(
    store: &Store,
    request: &CutoverRequest,
    input: &VerificationInput<'_>,
    target: &TargetRunAdmission<'_>,
    now_ms: i64,
) -> Result<()> {
    if request.source_run_id != input.source_run_id
        || request.old_pin_digest != input.old_pin_digest
        || request.new_pin_digest != input.new_pin_digest
        || request.from_step != input.from_step
    {
        return Err(MigrationError::PinIncompatible(
            "cutover request differs from verification parameters".into(),
        ));
    }
    verify::check_programs(input)?;
    let source = store
        .run(input.source_run_id)?
        .ok_or_else(|| MigrationError::SourceRunNotFound(input.source_run_id.into()))?;
    if source.pin_digest != input.old_pin_digest {
        return Err(MigrationError::PinMismatch {
            expected: source.pin_digest,
            actual: input.old_pin_digest.into(),
        });
    }
    let invalid = |why: &str| MigrationError::InvalidTargetAdmission(why.into());
    if target.run_id != request.target_run_id || target.header.pin_digest != input.new_pin_digest {
        return Err(invalid("target run ID or pin"));
    }
    if store.run(&target.run_id)?.is_some() {
        return Err(invalid("target run already exists"));
    }
    match (&target.challenge, &target.authority) {
        (Some((nonce, proof)), Some(authority)) => {
            let source_run = crate::approval::recorded_run(store, input.source_run_id)
                .map_err(|error| invalid(&error.to_string()))?;
            let run = crate::approval::requester::check_migrated_admission(
                store,
                &target.header,
                nonce,
                proof,
                authority,
                now_ms,
            )
            .map_err(|error| invalid(&error.to_string()))?;
            if run.run_id != request.target_run_id
                || source_run.workflow != input.old_ir.workflow_id
                || run.workflow != source_run.workflow
                || run.workflow != input.new_ir.workflow_id
                || run.inputs_digest != source_run.inputs_digest
                || run.repository != source_run.repository
                || run.on_behalf_of != source_run.on_behalf_of
                || run.started_by != source_run.started_by
            {
                return Err(invalid(
                    "target run, workflow, inputs, repository, requester or starter",
                ));
            }
            pin::check_target_trust(input.new_pin_bytes, &run)?;
        }
        (None, None) => {
            crate::reducer::check_structural_cutover(&source, &target.header, input)
                .map_err(|error| invalid(&error.to_string()))?;
        }
        _ => return Err(invalid("incomplete requester proof")),
    }
    Ok(())
}

/// Step 3a (`Reconciling -> Committed`): runs `verify_migration()` and atomically commits
/// the target run header, committed-prefix checkpoints, paid-key COW lineage pointer,
/// and permanent source fence.
pub fn commit_cutover(
    store: &mut Store,
    migration_id: &str,
    fence_owner_id: &str,
    fence_epoch: u64,
    verification_input: &VerificationInput<'_>,
    target: TargetRunAdmission<'_>,
    now_ms: i64,
) -> Result<CutoverCommitResult> {
    let checked_input = VerificationInput {
        active_fence: Some(ExpectedFence {
            migration_id,
            fence_owner_id,
            fence_epoch,
        }),
        ..verification_input.clone()
    };
    let record = store
        .migration(migration_id)?
        .ok_or_else(|| MigrationError::MigrationNotFound(migration_id.into()))?;
    validate_cutover_admission(
        store,
        &CutoverRequest {
            migration_id: record.migration_id,
            source_run_id: record.source_run_id,
            target_run_id: record.target_run_id,
            old_pin_digest: record.old_pin_digest,
            new_pin_digest: record.new_pin_digest,
            from_step: record.from_step,
            fence_owner_id: record.fence_owner_id,
        },
        &checked_input,
        &target,
        now_ms,
    )?;
    let verified = verify::verify(store, &checked_input, false)?;
    let copied_checkpoints = verified.checkpoints.len();

    let record = store.commit_migration_cutover(&CommitMigrationParams {
        migration_id: migration_id.to_string(),
        fence_owner_id: fence_owner_id.to_string(),
        fence_epoch,
        target_header: target.header,
        target_challenge: target.challenge,
        prefix_checkpoints: verified.checkpoints,
        restored_checkpoints: verified.restored_checkpoints,
        prefix_obligations: verified.obligations,
        now_ms,
    })?;

    Ok(CutoverCommitResult {
        record,
        verification: verified.report,
        copied_checkpoints,
    })
}

/// Step 3b (`CutoverPending | Reconciling -> AbortedUnfenced`): aborts an incomplete cutover
/// and releases the fence on `source_run_id` so it can safely resume or escalate.
pub fn abort_cutover(
    store: &mut Store,
    migration_id: &str,
    fence_owner_id: &str,
    fence_epoch: u64,
    reason: &str,
    now_ms: i64,
) -> Result<MigrationRecord> {
    Ok(store.abort_migration_cutover(migration_id, fence_owner_id, fence_epoch, reason, now_ms)?)
}

/// Abort under the current reconciliation fence if all unsettled reservations
/// are provably unlaunched. The original run retains the reservations.
pub fn abort_unlaunched_cutover(
    store: &mut Store,
    migration: &MigrationRecord,
    now_ms: i64,
) -> Result<Option<MigrationRecord>> {
    store.abort_migration_with_unlaunched_effects(
        &migration.migration_id,
        &migration.fence_owner_id,
        migration.fence_epoch,
        now_ms,
    )
}

/// Deterministic crash recovery at every boundary of the 4-state cutover machine.
///
/// - If `CutoverPending` or `Reconciling`: atomically bumps `fence_epoch` and assigns
///   `new_fence_owner_id`, invalidating any stale pre-crash worker so split-brain is impossible.
/// - If `Committed` or `AbortedUnfenced`: returns the terminal record idempotently.
pub fn recover_migration(
    store: &mut Store,
    migration_id: &str,
    new_fence_owner_id: &str,
    now_ms: i64,
) -> Result<RecoveryAction> {
    let record = store.takeover_migration_fence(migration_id, new_fence_owner_id, now_ms)?;
    Ok(match record.state {
        CutoverState::CutoverPending => RecoveryAction::ResumeCutoverPending(record),
        CutoverState::Reconciling => RecoveryAction::ResumeReconciling(record),
        CutoverState::Committed => RecoveryAction::AlreadyCommitted(record),
        CutoverState::AbortedUnfenced => RecoveryAction::AlreadyAborted(record),
    })
}

/// Executes the full 4-state live migration cutover end-to-end when no external
/// asynchronous effect reconciliation is required.
///
/// A potentially launched unresolved outcome retains its fence even if verification
/// fails. Invalid effect replay evidence also retains the source fence.
pub fn execute_cutover(
    store: &mut Store,
    request: &CutoverRequest,
    verification_input: &VerificationInput<'_>,
    target: TargetRunAdmission<'_>,
    now_ms: i64,
) -> Result<CutoverCommitResult> {
    let pending = begin_cutover(store, request, verification_input, &target, now_ms)?;
    let reconciling = enter_reconciling(
        store,
        &pending.migration_id,
        &pending.fence_owner_id,
        pending.fence_epoch,
        now_ms,
    )?;
    match commit_cutover(
        store,
        &reconciling.migration_id,
        &reconciling.fence_owner_id,
        reconciling.fence_epoch,
        verification_input,
        target,
        now_ms,
    ) {
        Ok(result) => Ok(result),
        Err(err @ MigrationError::UnreconciledEffects(_)) => {
            abort_unlaunched_cutover(store, &reconciling, now_ms)?;
            Err(err)
        }
        Err(err @ MigrationError::InvalidEffectReplay(_)) => Err(err),
        Err(err) => {
            let _ = abort_cutover(
                store,
                &reconciling.migration_id,
                &reconciling.fence_owner_id,
                reconciling.fence_epoch,
                &err.to_string(),
                now_ms,
            );
            Err(err)
        }
    }
}
