//! Committed-prefix IR/arg equivalence, pin compatibility, fence ownership,
//! structural checkpoint lineage, and unsettled-effect verification for live migration.

use std::collections::{BTreeMap, BTreeSet};

use afl_ir::{Ir, Opcode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::MigrationError;
use crate::publication::{self, GateEvidence};
use crate::reducer::{
    BODY_FAILURE_FRAME, MigrationBindings, SourceExecution, Step, VERIFY_GOAL, call_checkpoint,
    check_call_checkpoint, check_structural_checkpoint, completed_call_value,
    decision_request_trigger, is_step_hook_event, is_teardown_failure_frame, read_call_checkpoint,
    read_step_hook_filter,
};

use crate::storage::{CutoverState, EffectState, FrameKey, RunFenceStatus, Store};

/// Expected active fence when verifying inside a live cutover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedFence<'a> {
    pub migration_id: &'a str,
    pub fence_owner_id: &'a str,
    pub fence_epoch: u64,
}

/// Inputs to `verify_migration()`.
#[derive(Debug, Clone)]
pub struct VerificationInput<'a> {
    pub source_run_id: &'a str,
    pub old_pin_digest: &'a str,
    pub new_pin_digest: &'a str,
    pub old_ir: &'a Ir,
    pub old_pin_bytes: &'a [u8],
    /// Source execution policy authenticated by the embedding host against the source run.
    pub source_execution: Option<SourceExecution<'a>>,
    pub new_ir: &'a Ir,
    pub new_pin_bytes: &'a [u8],
    pub from_step: &'a str,
    pub active_fence: Option<ExpectedFence<'a>>,
}

impl VerificationInput<'_> {
    /// Verify an unfenced migration against a proposed target run ID without writing to the Store.
    pub fn verify_for_target(
        &self,
        store: &Store,
        target_run_id: &str,
    ) -> Result<VerificationReport, MigrationError> {
        Ok(verify_with_target(store, self, false, Some(target_run_id))?.report)
    }
}

/// An in-flight effect on the source run that is not yet in `Completed` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreconciledEffect {
    pub authority_instance_id: String,
    pub effect_id: String,
    pub idempotency_key: String,
    pub frame_key: String,
    pub op_id: String,
    pub state: String,
}

/// Verified migration compatibility report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub source_run_id: String,
    pub old_pin_digest: String,
    pub new_pin_digest: String,
    pub workflow_id: String,
    pub from_step: String,
    pub committed_prefix_steps: Vec<String>,
    pub prefix_checkpoints_to_copy: Vec<String>,
    pub inherited_paid_key_count: usize,
    pub source_was_terminal: bool,
}

/// Verifies all fail-closed invariants before a live migration cutover may commit:
/// 1. Pin and workflow/input schema compatibility.
/// 2. Fence ownership (active fence matches owner/epoch, or source is unfenced for dry-run).
/// 3. Zero un-reconciled in-flight effects (`reserved`, `absent`, `ambiguous`).
/// 4. Committed-prefix IR and argument equivalence strictly before `from_step`.
/// 5. Structural checkpoint lineage validity.
pub fn verify_migration(
    store: &Store,
    input: &VerificationInput<'_>,
) -> Result<VerificationReport, MigrationError> {
    Ok(verify(store, input, false)?.report)
}

/// Rebuilds the report for an already committed cutover under its permanent fence.
pub fn verify_committed_migration(
    store: &Store,
    input: &VerificationInput<'_>,
) -> Result<VerificationReport, MigrationError> {
    Ok(verify(store, input, true)?.report)
}

pub(super) struct VerifiedCutover {
    pub report: VerificationReport,
    pub checkpoints: Vec<(FrameKey, Vec<u8>)>,
    pub restored_checkpoints: Vec<(FrameKey, Vec<u8>)>,
    pub obligations: Vec<FrameKey>,
}

pub(super) fn verify(
    store: &Store,
    input: &VerificationInput<'_>,
    committed: bool,
) -> Result<VerifiedCutover, MigrationError> {
    verify_with_target(store, input, committed, None)
}

fn verify_with_target(
    store: &Store,
    input: &VerificationInput<'_>,
    committed: bool,
    proposed_target: Option<&str>,
) -> Result<VerifiedCutover, MigrationError> {
    // 1. Source run existence and pin digest match.
    let source_run = store
        .run(input.source_run_id)?
        .ok_or_else(|| MigrationError::SourceRunNotFound(input.source_run_id.to_string()))?;
    if source_run.pin_digest != input.old_pin_digest {
        return Err(MigrationError::PinMismatch {
            expected: source_run.pin_digest,
            actual: input.old_pin_digest.to_string(),
        });
    }

    // 2. Fence ownership check.
    let target_run_id = if let Some(expected) = input.active_fence {
        let record = store
            .migration(expected.migration_id)?
            .ok_or_else(|| MigrationError::MigrationNotFound(expected.migration_id.to_string()))?;
        if record.source_run_id != input.source_run_id
            || record.old_pin_digest != input.old_pin_digest
            || record.new_pin_digest != input.new_pin_digest
            || record.from_step != input.from_step
        {
            return Err(MigrationError::PinIncompatible(
                "active migration record does not match verification parameters".into(),
            ));
        }
        if if committed {
            record.state != CutoverState::Committed
        } else {
            !record.state.is_active()
        } {
            return Err(MigrationError::InvalidStateTransition {
                from: record.state,
                to: CutoverState::Committed,
            });
        }
        if record.fence_owner_id != expected.fence_owner_id
            || record.fence_epoch != expected.fence_epoch
        {
            return Err(MigrationError::FenceMismatch {
                expected_owner: record.fence_owner_id,
                expected_epoch: record.fence_epoch,
                actual_owner: expected.fence_owner_id.to_string(),
                actual_epoch: expected.fence_epoch,
            });
        }
        Some(record.target_run_id)
    } else {
        if committed {
            return Err(MigrationError::PinIncompatible(
                "missing committed fence".into(),
            ));
        }
        match store.run_fence_status(input.source_run_id)? {
            RunFenceStatus::Unfenced => {}
            RunFenceStatus::CutoverActive {
                migration_id,
                state,
                ..
            } => {
                return Err(MigrationError::SourceAlreadyFenced {
                    run_id: input.source_run_id.to_string(),
                    reason: format!(
                        "active migration {migration_id} in state {}",
                        state.as_str()
                    ),
                });
            }
            RunFenceStatus::Migrated {
                migration_id,
                target_run_id,
                ..
            } => {
                return Err(MigrationError::SourceAlreadyFenced {
                    run_id: input.source_run_id.to_string(),
                    reason: format!("already migrated to {target_run_id} by {migration_id}"),
                });
            }
        }
        None
    };
    let target_run_id = target_run_id.as_deref().or(proposed_target);

    // 3. IR schema, workflow, and input compatibility.
    check_programs(input)?;
    if input.old_ir.workflow_id != input.new_ir.workflow_id {
        return Err(MigrationError::WorkflowMismatch {
            old_workflow: input.old_ir.workflow_id.clone(),
            new_workflow: input.new_ir.workflow_id.clone(),
        });
    }
    check_inputs_compatible(input)?;
    let source_admitted = input.source_execution.map(|source| source.binding);
    // A migrated run keeps the authenticated starter and requester.
    let target_run =
        target_run_id
            .zip(source_admitted)
            .map(|(id, source)| crate::approval::RunContext {
                run_id: id.into(),
                ..(*source.run).clone()
            });
    let target_admitted = if pin_policy_and_env_identical(input.old_pin_bytes, input.new_pin_bytes)
    {
        source_admitted.map(|mut binding| {
            binding.run = target_run.as_ref().unwrap_or(binding.run);
            binding
        })
    } else {
        None
    };
    let source = MigrationBindings {
        ir: input.old_ir,
        pin_bytes: input.old_pin_bytes,
        run_id: input.source_run_id,
        admitted: source_admitted,
    };
    let target = MigrationBindings {
        ir: input.new_ir,
        pin_bytes: input.new_pin_bytes,
        run_id: target_run_id.unwrap_or(input.source_run_id),
        admitted: target_admitted,
    };
    if target_run_id.is_some() {
        source
            .check_restart_inputs(&target)
            .map_err(MigrationError::PinIncompatible)?;
    }
    let source_cap = source.resolve_cost_cap().map_err(|e| {
        MigrationError::PinIncompatible(format!(
            "could not resolve source workflow cost limit: {e}"
        ))
    })?;
    let target_cap = target.resolve_cost_cap().map_err(|e| {
        MigrationError::PinIncompatible(format!(
            "could not resolve target workflow cost limit: {e}"
        ))
    })?;
    if let Some(source_cap) = source_cap
        && target_cap.is_none_or(|cap| cap > source_cap)
    {
        return Err(MigrationError::PinIncompatible(
            "target pin would widen the source workflow cost limit".into(),
        ));
    }
    if let Some(source_wall) = workflow_wall_cap(input.old_ir)
        && workflow_wall_cap(input.new_ir).is_none_or(|cap| cap > source_wall)
    {
        return Err(MigrationError::PinIncompatible(
            "target pin would widen the source workflow wall-time limit".into(),
        ));
    }
    if let Some(source_active) = workflow_active_wall_cap(input.old_ir)
        && workflow_active_wall_cap(input.new_ir).is_none_or(|cap| cap > source_active)
    {
        return Err(MigrationError::PinIncompatible(
            "target pin would widen the source workflow active wall-time limit".into(),
        ));
    }

    // Locate `from_step` in both IRs.
    let old_cut_idx = find_step_index(&input.old_ir.opcodes, input.from_step).ok_or_else(|| {
        MigrationError::StepNotFound {
            step: input.from_step.to_string(),
            which: "old_ir",
        }
    })?;
    let new_cut_idx = find_step_index(&input.new_ir.opcodes, input.from_step).ok_or_else(|| {
        MigrationError::StepNotFound {
            step: input.from_step.to_string(),
            which: "new_ir",
        }
    })?;

    // 4. Committed-prefix IR and argument equivalence.
    let old_prefix = &input.old_ir.opcodes[..old_cut_idx];
    let new_prefix = &input.new_ir.opcodes[..new_cut_idx];
    if old_prefix.len() != new_prefix.len() {
        return Err(MigrationError::PrefixDivergence {
            step: input.from_step.to_string(),
            detail: format!(
                "committed prefix length changed from {} to {} opcodes before `{}`",
                old_prefix.len(),
                new_prefix.len(),
                input.from_step
            ),
        });
    }
    let mut prefix_paths = BTreeSet::new();
    let mut committed_prefix_steps = Vec::new();
    for (old_op, new_op) in old_prefix.iter().zip(new_prefix.iter()) {
        if old_op.path != new_op.path
            || old_op.op != new_op.op
            || old_op.operands != new_op.operands
        {
            return Err(MigrationError::PrefixDivergence {
                step: old_op.path.clone(),
                detail: format!(
                    "opcode `{}` (`{}`) differs in committed prefix (new path=`{}`, op=`{}`)",
                    old_op.path, old_op.op, new_op.path, new_op.op
                ),
            });
        }
        if source.run_id != target.run_id
            && !matches!(old_op.op.as_str(), "limits" | "policy")
            && crate::reducer::reads_run_id(&old_op.operands)
        {
            return Err(MigrationError::PrefixDivergence {
                step: old_op.path.clone(),
                detail: "run.id differs under the target run".into(),
            });
        }
        prefix_paths.insert(old_op.path.clone());
        if old_op.is_step() {
            committed_prefix_steps.push(old_op.path.clone());
        }
    }

    // A copied container checkpoint can depend on its body beyond the cut.
    if source.run_id != target.run_id
        && let Some(op) = input.old_ir.opcodes[old_cut_idx..].iter().find(|op| {
            crate::reducer::reads_run_id(&op.operands)
                && old_prefix
                    .iter()
                    .any(|ancestor| is_descendant(&op.path, &ancestor.path))
        })
    {
        return Err(MigrationError::PrefixDivergence {
            step: op.path.clone(),
            detail: "run.id differs under the target run".into(),
        });
    }

    // Verify control edges within the committed prefix are preserved identically.
    let old_prefix_edges: BTreeSet<(&str, &str)> = input
        .old_ir
        .edges
        .iter()
        .filter(|e| prefix_paths.contains(&e.from) && prefix_paths.contains(&e.to))
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    let new_prefix_edges: BTreeSet<(&str, &str)> = input
        .new_ir
        .edges
        .iter()
        .filter(|e| prefix_paths.contains(&e.from) && prefix_paths.contains(&e.to))
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    if old_prefix_edges != new_prefix_edges {
        return Err(MigrationError::PrefixDivergence {
            step: input.from_step.to_string(),
            detail: "committed prefix control-flow edges differ between old and new IR".into(),
        });
    }

    // A cutover cannot carry a run's pending teardown failure into the target.
    if store
        .list_checkpoints(input.source_run_id)?
        .iter()
        .any(|(frame, _)| is_teardown_failure_frame(frame))
    {
        return Err(MigrationError::InvalidCheckpointLineage(
            "source has a recorded teardown failure".into(),
        ));
    }
    // 5. Zero un-reconciled in-flight effects on source_run_id.
    let effects = store.list_run_effects(input.source_run_id)?;
    let source_execution = input
        .source_execution
        .filter(SourceExecution::has_execution);
    let mut unreconciled = Vec::new();
    let mut dispatch_frames = BTreeSet::new();
    let mut merge_claim_frames = BTreeSet::new();
    let mut expected_checkpoints = BTreeMap::new();
    let mut ordinary_checkpoints = BTreeMap::new();
    let mut review_results = BTreeMap::new();
    let mut seen_completed = BTreeSet::new();
    let in_prefix = |frame: &FrameKey, op: &Opcode, trigger: Option<&Opcode>| {
        prefix_paths.contains(&op.path)
            && trigger.is_none_or(|step| {
                prefix_paths.contains(&step.path)
                    && !(post_step_hook(frame, step) && is_descendant(input.from_step, &step.path))
            })
    };
    for eff in &effects {
        match &eff.state {
            EffectState::Completed(result) => {
                let frame = &eff.request.frame;
                let publication = publication::owns_effect(input.old_pin_digest, &eff.request);
                let Some((opcode, trigger)) = resolve_frame(input.old_ir, frame) else {
                    if publication || has_hook_path(input.old_ir, frame) {
                        return Err(invalid_frame(frame, "no matching source call and trigger"));
                    }
                    return Err(MigrationError::InvalidCheckpointLineage(format!(
                        "completed effect frame `{}` does not map to any opcode in old IR",
                        eff.request.frame.as_str()
                    )));
                };
                if !seen_completed.insert(frame) {
                    return Err(invalid_frame(frame, "multiple completed effects"));
                }
                let operation = opcode.operands["operation"].as_str();
                let verification = opcode.op == "call" && operation == Some(VERIFY_GOAL);
                let git_mutation = opcode.op == "call"
                    && matches!(operation, Some(publication::OPEN | publication::MERGE));
                if publication {
                    let invalid = |detail: &dyn std::fmt::Display| invalid_frame(frame, detail);
                    if !in_prefix(frame, opcode, trigger)
                        || opcode.op != "call"
                        || opcode.operands["operation"] != eff.request.consumer.op_id
                    {
                        return Err(invalid(
                            &"completed effect is outside the matching call prefix",
                        ));
                    }
                    let source = source_execution.ok_or_else(|| {
                        invalid(&"missing attested source execution for publication replay")
                    })?;
                    source
                        .check_consumer(store, input.old_ir, &effects, &eff.request)
                        .map_err(|error| invalid(&error))?;
                    let value = publication::completed_replay(
                        store,
                        input.old_pin_digest,
                        &input.old_ir.workflow_id,
                        &eff.request,
                        result,
                    )
                    .map_err(|error| invalid(&error))?;
                    let checkpoint =
                        call_checkpoint(opcode, value).map_err(|error| invalid(&error))?;
                    expected_checkpoints.insert(frame.clone(), checkpoint);
                    dispatch_frames.insert(
                        publication::dispatch_frame(&eff.request.key)
                            .map_err(|error| invalid(&error))?,
                    );
                    if eff.request.consumer.op_id == publication::OPEN {
                        merge_claim_frames.insert(
                            publication::merge_claim_frame(&eff.request.key.effect_id)
                                .map_err(|error| invalid(&error))?,
                        );
                    }
                } else if trigger.is_some() || verification || git_mutation {
                    // A Git call with a different key must prove its ordinary
                    // adapter identity, even if its dispatch record is missing.
                    let run = crate::approval::recorded_run(store, input.source_run_id)
                        .map_err(|error| invalid_frame(frame, error))?;
                    let source = source_execution.ok_or_else(|| {
                        invalid_frame(frame, "missing attested source execution policy")
                    })?;
                    if run != *source.binding.run || run.workflow != input.old_ir.workflow_id {
                        return Err(invalid_frame(frame, "source workflow binding"));
                    }
                    if trigger.is_some() || verification || in_prefix(frame, opcode, trigger) {
                        source
                            .check_consumer(store, input.old_ir, &effects, &eff.request)
                            .map_err(|error| invalid_frame(frame, error))?;
                    }
                    let value = completed_call_value(
                        opcode,
                        &run,
                        source.binding.execution,
                        &eff.request,
                        result,
                    )
                    .map_err(|error| invalid_frame(frame, error))?;
                    if verification {
                        review_results.insert(
                            frame.clone(),
                            (value.clone(), in_prefix(frame, opcode, trigger)),
                        );
                    }
                    let checkpoint = call_checkpoint(opcode, value)
                        .map_err(|error| invalid_frame(frame, error))?;
                    let checkpoints = if trigger.is_some() || verification {
                        &mut expected_checkpoints
                    } else {
                        &mut ordinary_checkpoints
                    };
                    checkpoints.insert(frame.clone(), checkpoint);
                } else if opcode.op == "grant"
                    && eff.request.consumer.op_id == afl_ir::ISSUE_GRANT_OP
                    && eff.request.key.authority_instance_id == "afl-core"
                {
                    // Grant issuance records its own checkpoint and effect atomically.
                    continue;
                } else if in_prefix(frame, opcode, trigger) {
                    let source = source_execution.ok_or_else(|| {
                        invalid_frame(
                            frame,
                            "missing attested source execution for completed call",
                        )
                    })?;
                    source
                        .check_consumer(store, input.old_ir, &effects, &eff.request)
                        .map_err(|error| invalid_frame(frame, error))?;
                    let value = completed_call_value(
                        opcode,
                        source.binding.run,
                        source.binding.execution,
                        &eff.request,
                        result,
                    )
                    .map_err(|error| invalid_frame(frame, error))?;
                    ordinary_checkpoints.insert(
                        frame.clone(),
                        call_checkpoint(opcode, value)
                            .map_err(|error| invalid_frame(frame, error))?,
                    );
                }
            }
            EffectState::Reserved => unreconciled.push(UnreconciledEffect {
                authority_instance_id: eff.request.key.authority_instance_id.clone(),
                effect_id: eff.request.key.effect_id.clone(),
                idempotency_key: eff.request.idempotency_key.clone(),
                frame_key: eff.request.frame.as_str().to_string(),
                op_id: eff.request.consumer.op_id.clone(),
                state: "reserved".into(),
            }),
            EffectState::Absent => unreconciled.push(UnreconciledEffect {
                authority_instance_id: eff.request.key.authority_instance_id.clone(),
                effect_id: eff.request.key.effect_id.clone(),
                idempotency_key: eff.request.idempotency_key.clone(),
                frame_key: eff.request.frame.as_str().to_string(),
                op_id: eff.request.consumer.op_id.clone(),
                state: "absent".into(),
            }),
            EffectState::Ambiguous => unreconciled.push(UnreconciledEffect {
                authority_instance_id: eff.request.key.authority_instance_id.clone(),
                effect_id: eff.request.key.effect_id.clone(),
                idempotency_key: eff.request.idempotency_key.clone(),
                frame_key: eff.request.frame.as_str().to_string(),
                op_id: eff.request.consumer.op_id.clone(),
                state: "ambiguous".into(),
            }),
        }
    }

    if !unreconciled.is_empty() {
        return Err(MigrationError::UnreconciledEffects(unreconciled));
    }

    // 6. Structural checkpoint lineage verification.
    let checkpoints = store.list_checkpoints(input.source_run_id)?;
    let completed_frames = store.completed_effect_frames(input.source_run_id)?;
    let lineage = store.paid_key_lineage(input.source_run_id)?;
    // A later migration can inherit a verification checkpoint without a local
    // effect record. It must still carry the evidence attested by that checkpoint.
    for (frame, bytes) in &checkpoints {
        if let Some((opcode, trigger)) = resolve_frame(input.old_ir, frame)
            && opcode.op == "call"
            && let Some(operation) = opcode.operands["operation"].as_str()
        {
            let verification = operation == VERIFY_GOAL;
            let completed = completed_frames.binary_search(frame).is_ok();
            if (completed
                || verification
                || trigger.is_some() && !operation.starts_with("@std/memory@1."))
                && !seen_completed.contains(frame)
            {
                let parent = lineage.first().ok_or_else(|| {
                    invalid_frame(frame, "checkpoint has no completed source effect")
                })?;
                if store.checkpoint(&parent.parent_run_id, frame)?.as_ref() != Some(bytes) {
                    return Err(invalid_frame(
                        frame,
                        "checkpoint differs from its inherited source",
                    ));
                }
                let value =
                    read_call_checkpoint(bytes).map_err(|error| invalid_frame(frame, error))?;
                call_checkpoint(opcode, value).map_err(|error| invalid_frame(frame, error))?;
            }
            if verification
                && let std::collections::btree_map::Entry::Vacant(entry) =
                    review_results.entry(frame.clone())
            {
                let value =
                    read_call_checkpoint(bytes).map_err(|error| invalid_frame(frame, error))?;
                call_checkpoint(opcode, value.clone())
                    .map_err(|error| invalid_frame(frame, error))?;
                entry.insert((value, in_prefix(frame, opcode, trigger)));
            }
        }
    }
    let mut review_frames = BTreeMap::new();
    for (frame, (result, copy)) in review_results {
        let evidence =
            GateEvidence::review_frame(&frame).map_err(|error| invalid_frame(&frame, error))?;
        match result["accepted"].as_bool() {
            Some(true) => {
                let bytes = store
                    .checkpoint(input.source_run_id, &evidence)?
                    .ok_or_else(|| invalid_frame(&frame, "missing publication gate evidence"))?;
                let gate = GateEvidence::validate_checkpoint(&bytes)
                    .map_err(|error| invalid_frame(&frame, error))?;
                let digest = gate
                    .evidence_digest()
                    .map_err(|error| invalid_frame(&frame, error))?;
                if result["evidence_digest"] != digest {
                    return Err(invalid_frame(
                        &frame,
                        "publication evidence differs from the completed result",
                    ));
                }
                review_frames.insert(evidence, copy);
            }
            Some(false) if store.checkpoint(input.source_run_id, &evidence)?.is_none() => {}
            _ => {
                return Err(invalid_frame(
                    &frame,
                    "invalid publication gate result or evidence",
                ));
            }
        }
    }
    let mut source_was_terminal = false;
    let mut prefix_checkpoints = BTreeMap::new();
    let mut checkpoint_obligations = BTreeSet::new();
    for (frame, bytes) in checkpoints {
        if frame.as_str() == "fk1:$cli_terminal" {
            source_was_terminal = true;
            continue;
        }
        if frame.as_str() == BODY_FAILURE_FRAME {
            continue;
        }
        // Dispatch and claim evidence stays with the original publication owner.
        if dispatch_frames.contains(&frame)
            || merge_claim_frames.contains(&frame) && publication::valid_merge_claim(&bytes)
        {
            continue;
        }
        let expected = ordinary_checkpoints
            .remove(&frame)
            .or_else(|| expected_checkpoints.remove(&frame));
        if let Some(expected) = &expected {
            check_call_checkpoint(&bytes, expected)
                .map_err(|error| invalid_frame(&frame, error))?;
        }
        if let Some(copy) = review_frames.get(&frame) {
            if *copy {
                prefix_checkpoints.insert(frame, bytes);
            }
            continue;
        }
        let Some((opcode, trigger)) = resolve_frame(input.old_ir, &frame) else {
            if has_hook_path(input.old_ir, &frame)
                || frame.as_str().starts_with("fk1:review-publication/")
                || frame.as_str().starts_with("fk1:git-publication/")
                || frame.as_str().starts_with("fk1:git-merge-claim/")
            {
                return Err(invalid_frame(&frame, "unbound replay checkpoint"));
            }
            return Err(MigrationError::InvalidCheckpointLineage(format!(
                "checkpoint `{}` does not belong to source IR `{}`",
                frame.as_str(),
                input.old_ir.workflow_id
            )));
        };
        if in_prefix(&frame, opcode, trigger) {
            if trigger.is_some() && frame.as_str().ends_with("/$filter") {
                read_step_hook_filter(&bytes).map_err(|error| invalid_frame(&frame, error))?;
            } else if trigger.is_some() && frame.as_str().ends_with("/$error") {
                if bytes != b"true" {
                    return Err(invalid_frame(&frame, "step hook error checkpoint"));
                }
            } else if expected.is_none() {
                check_checkpoint_registrations(input, &frame, &bytes, &mut checkpoint_obligations)?;
            }
            prefix_checkpoints.insert(frame, bytes);
        }
    }

    // Run IDs change on cutover, so a call without its inherited checkpoint
    // could dispatch again under a different effect identity.
    for frame in &completed_frames {
        if !resolve_frame(input.old_ir, frame)
            .is_some_and(|(opcode, trigger)| in_prefix(frame, opcode, trigger))
        {
            let detail = "completed effect must be in the checkpointed migration prefix";
            if has_hook_path(input.old_ir, frame) {
                return Err(invalid_frame(frame, detail));
            }
            return Err(MigrationError::InvalidCheckpointLineage(format!(
                "{}: {detail}",
                frame.as_str()
            )));
        }
    }
    let mut restored_checkpoints = Vec::new();
    for frame in completed_frames {
        if prefix_checkpoints.contains_key(&frame) {
            continue;
        }
        if !committed && let Some(bytes) = expected_checkpoints.remove(&frame) {
            prefix_checkpoints.insert(frame.clone(), bytes.clone());
            restored_checkpoints.push((frame, bytes));
        } else {
            return Err(MigrationError::MissingEffectCheckpoint(
                frame.as_str().into(),
            ));
        }
    }

    // A copied obligation can replay registrations from its own checkpoint.
    let mut pending_obligations = std::mem::take(&mut checkpoint_obligations);
    while let Some(frame) = pending_obligations.pop_first() {
        if checkpoint_obligations.insert(frame.clone())
            && !prefix_checkpoints.contains_key(&frame)
            && let Some(bytes) = store.checkpoint(input.source_run_id, &frame)?
        {
            check_checkpoint_registrations(input, &frame, &bytes, &mut pending_obligations)?;
            prefix_checkpoints.insert(frame, bytes);
        }
    }

    let mut prefix_obligations = Vec::new();
    for frame in store.list_obligation_frames(input.source_run_id)? {
        if checkpoint_obligations.remove(&frame) {
            prefix_obligations.push(frame);
        } else if let Some((opcode, trigger)) = resolve_frame(input.old_ir, &frame)
            && in_prefix(&frame, opcode, trigger)
        {
            if !same_registration(input.old_ir, input.new_ir, &opcode.path, &opcode.op) {
                return Err(MigrationError::PrefixDivergence {
                    step: opcode.path.clone(),
                    detail: format!(
                        "obligation registered at frame `{}` is missing or changed in target IR",
                        frame.as_str()
                    ),
                });
            }
            prefix_obligations.push(frame);
        }
    }
    if let Some(frame) = checkpoint_obligations.first() {
        return Err(invalid_frame(
            frame,
            "checkpoint registers a missing obligation",
        ));
    }

    let inherited_paid_key_count = store.list_effective_paid_keys(input.source_run_id)?.len();

    let report = VerificationReport {
        source_run_id: input.source_run_id.to_string(),
        old_pin_digest: input.old_pin_digest.to_string(),
        new_pin_digest: input.new_pin_digest.to_string(),
        workflow_id: input.new_ir.workflow_id.clone(),
        from_step: input.from_step.to_string(),
        committed_prefix_steps,
        prefix_checkpoints_to_copy: prefix_checkpoints
            .keys()
            .map(|frame| frame.as_str().into())
            .collect(),
        inherited_paid_key_count,
        source_was_terminal,
    };
    Ok(VerifiedCutover {
        report,
        checkpoints: prefix_checkpoints.into_iter().collect(),
        restored_checkpoints,
        obligations: prefix_obligations,
    })
}

/// Chooses a default restart step when `--step` is omitted (e.g. `af lang restart --pin <pin> --from <run-id>`).
/// Uses a divergent or unfinished boundary, preserving durable completed effects in the prefix.
pub fn infer_restart_step(
    store: &Store,
    source_run_id: &str,
    old_ir: &Ir,
    new_ir: &Ir,
) -> Result<String, MigrationError> {
    Ok(store.infer_restart_step(source_run_id, old_ir, new_ir)?)
}

pub(crate) fn infer_from_frames(
    old_ir: &Ir,
    new_ir: &Ir,
    checkpoints: &[FrameKey],
    completed: &[FrameKey],
) -> Option<String> {
    let checkpointed_steps: BTreeSet<String> = checkpoints
        .iter()
        .filter(|frame| !matches!(frame.as_str(), "fk1:$cli_terminal" | BODY_FAILURE_FRAME))
        .filter_map(|frame| resolve_frame(old_ir, frame).map(|(opcode, _)| opcode.path.clone()))
        .collect();
    let mut completed_steps = BTreeSet::new();
    let mut completed_bodies = BTreeSet::new();
    for frame in completed {
        if let Some((opcode, trigger)) = resolve_frame(old_ir, frame) {
            completed_steps.insert(opcode.path.as_str());
            if let Some(trigger) = trigger {
                completed_steps.insert(trigger.path.as_str());
                if post_step_hook(frame, trigger) {
                    completed_bodies.insert(trigger.path.as_str());
                }
            }
        }
    }
    let completed_prefix_len = old_ir
        .opcodes
        .iter()
        .rposition(|op| {
            completed_steps.contains(op.path.as_str())
                || op
                    .path
                    .match_indices('/')
                    .any(|(index, _)| completed_bodies.contains(&op.path[..index]))
        })
        .map_or(0, |index| index + 1);

    let divergence = old_ir
        .opcodes
        .iter()
        .zip(&new_ir.opcodes)
        .position(|(old, new)| {
            old.path != new.path || old.op != new.op || old.operands != new.operands
        });

    // Leave room to reconstruct checkpoints for calls already settled. A
    // divergence in that prefix must still be checked by the verifier.
    if completed_prefix_len > 0
        && let Some((_, boundary)) = old_ir
            .opcodes
            .iter()
            .enumerate()
            .skip(completed_prefix_len)
            .find(|(index, op)| {
                let outputs = op.path == "$outputs" && op.op == "outputs";
                (op.is_step() || op.op == "let" || outputs)
                    && (outputs
                        || !checkpointed_steps.contains(&op.path)
                        || divergence.is_some_and(|first| *index >= first))
                    && find_step_index(&new_ir.opcodes, &op.path).is_some()
            })
    {
        return Some(boundary.path.clone());
    }

    if let Some(op) = divergence.map(|index| &old_ir.opcodes[index])
        && op.is_step()
        && find_step_index(&new_ir.opcodes, &op.path).is_some()
    {
        return Some(op.path.clone());
    }
    old_ir
        .opcodes
        .iter()
        .skip(completed_prefix_len)
        .find(|op| op.is_step() && !checkpointed_steps.contains(&op.path))
        .or_else(|| old_ir.opcodes.iter().find(|op| op.is_step()))
        .or_else(|| new_ir.opcodes.iter().find(|op| op.is_step()))
        .map(|op| op.path.clone())
}

fn workflow_wall_cap(ir: &Ir) -> Option<u64> {
    ir.opcodes
        .iter()
        .find(|op| op.path == "$limits" && op.op == "limits")
        .and_then(|op| op.operands["max_wall_ms"].as_u64())
}

fn workflow_active_wall_cap(ir: &Ir) -> Option<u64> {
    ir.opcodes
        .iter()
        .find(|op| op.path == "$limits" && op.op == "limits")
        .and_then(|op| op.operands["max_active_wall_ms"].as_u64())
}

pub(super) fn check_programs(input: &VerificationInput<'_>) -> Result<(), MigrationError> {
    super::pin::check_pin(input.old_pin_digest, input.old_pin_bytes, input.old_ir)?;
    super::pin::check_pin(input.new_pin_digest, input.new_pin_bytes, input.new_ir)
}

fn canonical_default(field: &Value) -> Option<&Value> {
    field.get("default").filter(|v| !v.is_null())
}

fn default_is_constant_literal(default: &Value) -> bool {
    let expr = default.get("expression").unwrap_or(default);
    expr.as_object()
        .is_some_and(|obj| obj.len() == 1 && obj.contains_key("literal"))
}

fn pin_policy_and_env_identical(old_bytes: &[u8], new_bytes: &[u8]) -> bool {
    if let (Ok(old), Ok(new)) = (
        serde_json::from_slice::<super::pin::LocalPin>(old_bytes),
        serde_json::from_slice::<super::pin::LocalPin>(new_bytes),
    ) {
        return old.policy_digest == new.policy_digest
            && old.environment_digest == new.environment_digest;
    }
    if let (Ok(old), Ok(new)) = (
        serde_json::from_slice::<Value>(old_bytes),
        serde_json::from_slice::<Value>(new_bytes),
    ) && old["schema"].as_str() == Some("afl/execution-pin@1")
        && new["schema"].as_str() == Some("afl/execution-pin@1")
    {
        let has_policy = old.get("policy").is_some_and(|v| !v.is_null())
            || old.get("policy_digest").is_some_and(|v| !v.is_null());
        let has_env = old.get("env").is_some_and(|v| !v.is_null())
            || old.get("environment_digest").is_some_and(|v| !v.is_null());
        return has_policy
            && has_env
            && old.get("policy") == new.get("policy")
            && old.get("policy_digest") == new.get("policy_digest")
            && old.get("env") == new.get("env")
            && old.get("environment_digest") == new.get("environment_digest");
    }
    // Fail closed for pin formats (such as publication::Pin) that do not
    // carry an authenticated policy identity.
    false
}

fn check_inputs_compatible(input: &VerificationInput<'_>) -> Result<(), MigrationError> {
    let old_inputs = &input.old_ir.inputs;
    let new_inputs = &input.new_ir.inputs;
    let old_map: BTreeMap<&str, &Value> = old_inputs
        .iter()
        .filter_map(|v| Some((v.get("name")?.as_str()?, v)))
        .collect();
    let new_map: BTreeMap<&str, &Value> = new_inputs
        .iter()
        .filter_map(|v| Some((v.get("name")?.as_str()?, v)))
        .collect();

    for (name, old_field) in &old_map {
        let Some(new_field) = new_map.get(name) else {
            return Err(MigrationError::PinIncompatible(format!(
                "input `{name}` was removed in target pin"
            )));
        };
        if old_field.get("type") != new_field.get("type")
            || old_field.get("range") != new_field.get("range")
            || old_field.get("within") != new_field.get("within")
            || canonical_default(old_field) != canonical_default(new_field)
        {
            return Err(MigrationError::PinIncompatible(format!(
                "input `{name}` type, constraint, or default changed in target pin"
            )));
        }
    }

    let structural_checked = crate::reducer::check_structural_inputs_equal(
        input.old_ir,
        input.old_pin_bytes,
        input.new_ir,
        input.new_pin_bytes,
    )
    .map_err(|_| {
        MigrationError::PinIncompatible(
            "existing input resolves to a different value under target pin".into(),
        )
    })?;

    if !structural_checked {
        for (name, old_field) in &old_map {
            if let Some(default) = canonical_default(old_field)
                && !default_is_constant_literal(default)
            {
                let explicitly_supplied = input.source_execution.as_ref().is_some_and(|src| {
                    src.binding
                        .inputs
                        .as_object()
                        .is_some_and(|obj| obj.contains_key(*name))
                });
                if !explicitly_supplied
                    && !pin_policy_and_env_identical(input.old_pin_bytes, input.new_pin_bytes)
                {
                    return Err(MigrationError::PinIncompatible(format!(
                        "input `{name}` has a dynamic default and target pin policy or environment changed"
                    )));
                }
            }
        }
    }

    for (name, new_field) in &new_map {
        if !old_map.contains_key(name) && new_field.get("default").is_none_or(Value::is_null) {
            return Err(MigrationError::PinIncompatible(format!(
                "new required input `{name}` without default added in target pin"
            )));
        }
    }
    Ok(())
}

fn find_step_index(opcodes: &[Opcode], step_path: &str) -> Option<usize> {
    opcodes.iter().position(|op| op.path == step_path)
}

fn check_checkpoint_registrations(
    input: &VerificationInput<'_>,
    frame: &FrameKey,
    bytes: &[u8],
    obligations: &mut BTreeSet<FrameKey>,
) -> Result<(), MigrationError> {
    for (path, expected_op, obligation_frame) in
        check_structural_checkpoint(bytes).map_err(|error| invalid_frame(frame, error))?
    {
        if !same_registration(input.old_ir, input.new_ir, &path, expected_op) {
            return Err(MigrationError::PrefixDivergence {
                step: path,
                detail: format!(
                    "{expected_op} registered by checkpoint `{}` is missing or changed in target IR",
                    frame.as_str()
                ),
            });
        }
        if let Some(obligation_frame) = obligation_frame {
            // Plain frame resolution normalizes epochs without checking bounds.
            let raw = obligation_frame.as_str().strip_prefix("fk1:");
            let valid =
                resolve_frame(input.old_ir, &obligation_frame).is_some_and(|(opcode, trigger)| {
                    opcode.path == path
                        && (trigger.is_some()
                            || raw.is_some_and(|raw| epoch_frame_path(input.old_ir, raw).is_some()))
                });
            if !valid {
                return Err(invalid_frame(
                    &obligation_frame,
                    "checkpoint obligation frame does not match its source registration",
                ));
            }
            obligations.insert(obligation_frame);
        }
    }
    Ok(())
}

fn same_registration(old_ir: &Ir, new_ir: &Ir, path: &str, expected_op: &str) -> bool {
    let contains = |op: &&Opcode| op.path == path || is_descendant(&op.path, path);
    let old = old_ir.opcodes.iter().filter(contains);
    let new = new_ir.opcodes.iter().filter(contains);
    old_ir.opcodes.iter().any(|op| {
        op.path == path
            && op.op == expected_op
            && (expected_op != "hook" || op.operands["event"] == "on_drain")
    }) && old
        .map(|op| (&op.path, &op.op, &op.operands))
        .eq(new.map(|op| (&op.path, &op.op, &op.operands)))
}

/// Resolves the body and, for a registered hook, its triggering step.
/// A drain trigger is synthetic, so the hook registration stands in for it.
/// Callers retain the original frame for checkpoint and effect identity.
pub(crate) fn resolve_frame<'a>(
    ir: &'a Ir,
    frame: &FrameKey,
) -> Option<(&'a Opcode, Option<&'a Opcode>)> {
    let raw = frame.as_str().strip_prefix("fk1:")?;
    let lookup = |path| ir.opcodes.iter().position(|op| op.path == path);
    let Some((trigger, body)) = raw.split_once("/$hook/") else {
        let path = canonical_path(raw);
        if in_hook(ir, &path) {
            return None;
        }
        return Some((&ir.opcodes[lookup(path)?], None));
    };
    if trigger == "$drain" {
        let body_path = epoch_frame_path(ir, body)?;
        let opcode = ir.opcodes.iter().find(|op| op.path == body_path)?;
        let mut hooks = ir
            .opcodes
            .iter()
            .filter(|op| op.op == "hook" && is_descendant(&body_path, &op.path));
        let hook = hooks.next()?;
        return (hooks.next().is_none()
            && hook.operands["workflow"] == ir.workflow_id
            && hook.operands["event"] == "on_drain"
            && (hook.operands["target"].is_null() || hook.operands["target"] == ir.workflow_id))
            .then_some((opcode, Some(hook)));
    }
    let (trigger, phase) = trigger
        .rsplit_once("/$")
        .filter(|(_, event)| is_step_hook_event(event))
        .map_or((trigger, None), |(path, event)| (path, Some(event)));
    let checkpoint = body
        .rsplit_once('/')
        .filter(|(_, suffix)| phase.is_some() && matches!(*suffix, "$filter" | "$error"));
    let body = checkpoint.map_or(body, |(path, _)| path);
    let body_path = canonical_path(body);
    let opcode = ir.opcodes.iter().find(|op| op.path == body_path)?;

    let mut hooks = ir.opcodes.iter().enumerate().filter(|(_, op)| {
        op.op == "hook"
            && (is_descendant(&body_path, &op.path)
                || (checkpoint.is_some() || phase.is_none()) && op.path == body_path)
    });
    let (hook_index, hook) = hooks.next()?;
    let event = hook.operands["event"].as_str()?;
    // Only a decision hook keeps a checkpoint of its own registrations.
    if checkpoint.is_none() && opcode.path == hook.path && event != "on_decision_requested" {
        return None;
    }
    epoch_frame_path(ir, body)?;
    let trigger_index = lookup(epoch_frame_path(ir, trigger)?)?;
    let step = &ir.opcodes[trigger_index];
    let valid_trigger = match (phase, event) {
        (Some(phase), event) if phase == event => Step::from(step).is_step(),
        (None, "on_decision_requested") => decision_request_trigger(&step.op, &step.operands),
        (None, "on_exhaust") => step.op == "revise",
        _ => false,
    };
    let scope = hook.path.rsplit_once('/').map(|(scope, _)| scope);
    let forward_exhaust =
        event == "on_exhaust" && scope == step.path.rsplit_once('/').map(|(scope, _)| scope);
    if let Some((_, suffix)) = checkpoint
        && (opcode.path != hook.path
            || match suffix {
                "$filter" => hook.operands["filter"].is_null(),
                _ => event != "on_error",
            })
    {
        return None;
    }
    if hooks.next().is_some()
        || !valid_trigger
        || hook_index >= trigger_index && !forward_exhaust
        || hook.operands["workflow"] != ir.workflow_id
        || in_hook(ir, &step.path)
    {
        return None;
    }
    let step_id = step.path.rsplit('/').next()?;
    if !hook.operands["target"].is_null() && hook.operands["target"] != step_id {
        return None;
    }
    if let Some(scope) = scope {
        if !is_descendant(&step.path, scope) {
            return None;
        }
        // Captured state and the trigger must share the registration scope's iteration.
        let depth = scope.split('/').count();
        if !trigger
            .split('/')
            .take(depth)
            .eq(body.split('/').take(depth))
        {
            return None;
        }
    }
    Some((opcode, Some(step)))
}

fn post_step_hook(frame: &FrameKey, step: &Opcode) -> bool {
    frame
        .as_str()
        .split_once("/$hook/")
        .is_some_and(|(trigger, _)| match trigger.rsplit_once("/$") {
            Some((_, event)) if is_step_hook_event(event) => event != "on_step_start",
            _ => step.op == "revise",
        })
}

// Runtime frames use the reducer's actual epoch spelling. An epoch belongs
// to an enclosing loop, never to an arbitrary segment or a leaf step.
fn epoch_frame_path(ir: &Ir, raw: &str) -> Option<String> {
    let mut path = String::new();
    let mut segments = raw.split('/').peekable();
    while let Some(segment) = segments.next() {
        let (component, epoch) = match segment.split_once('@') {
            Some((name, epoch)) => {
                let index = epoch.parse::<u64>().ok()?;
                if index.to_string() != epoch {
                    return None;
                }
                (name, Some(index))
            }
            None => (segment, None),
        };
        if component.is_empty() || component == "$hook" || component.contains('#') {
            return None;
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(component);
        let owner = ir.opcodes.iter().find(|op| {
            op.path == path && matches!(op.op.as_str(), "revise" | "for_each" | "for" | "monitor")
        });
        match (owner.filter(|_| segments.peek().is_some()), epoch) {
            (None, None) => {}
            (Some(owner), Some(index)) => {
                let bound = if owner.op == "monitor" {
                    "max_events_upper"
                } else {
                    "upper_bound"
                };
                if owner.operands[bound]
                    .as_u64()
                    .is_none_or(|max| index >= max)
                {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(path)
}

fn has_hook_path(ir: &Ir, frame: &FrameKey) -> bool {
    let raw = frame
        .as_str()
        .strip_prefix("fk1:")
        .expect("validated FrameKey");
    raw.contains("/$hook/") || in_hook(ir, &canonical_path(raw))
}

fn in_hook(ir: &Ir, path: &str) -> bool {
    ir.opcodes
        .iter()
        .any(|op| op.op == "hook" && is_descendant(path, &op.path))
}

fn is_descendant(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|tail| tail.starts_with('/'))
}

fn invalid_frame(frame: &FrameKey, detail: impl std::fmt::Display) -> MigrationError {
    MigrationError::InvalidEffectReplay(format!("{}: {detail}", frame.as_str()))
}

fn canonical_path(raw: &str) -> String {
    raw.split('/')
        .map(|segment| {
            let without_at = segment.split('@').next().unwrap_or(segment);
            without_at.split('#').next().unwrap_or(without_at)
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inferred_restart_includes_the_decision_that_triggered_a_completed_hook() {
        let ir: Ir = serde_json::from_value(json!({
            "schema": "afl/ir@5", "afl_version": 1, "workflow_id": "issue",
            "inputs": [], "outputs": [], "edges": [], "ir_digest": "", "opt_mode": "none",
            "opcodes": [
                {"path": "notify_owner", "op": "hook", "operands": {
                    "event": "on_decision_requested", "target": "approve_pr", "workflow": "issue"
                }},
                {"path": "notify_owner/alert", "op": "call", "operands": {}},
                {"path": "pr_pub", "op": "branch", "operands": {}},
                {"path": "pr_pub/$arm0/approve_protected_pr", "op": "decide", "operands": {}},
                {"path": "pr_pub/$arm1/approve_pr", "op": "decide", "operands": {}},
                {"path": "pr_pub/$arm1/open", "op": "call", "operands": {}},
                {"path": "$outputs", "op": "outputs", "operands": []}
            ]
        }))
        .unwrap();
        let hook = FrameKey::new("fk1:pr_pub/$arm1/approve_pr/$hook/notify_owner/alert").unwrap();
        let (body, decision) = resolve_frame(&ir, &hook).unwrap();
        assert_eq!(body.path, "notify_owner/alert");
        assert_eq!(decision.unwrap().path, "pr_pub/$arm1/approve_pr");
        assert_eq!(
            infer_from_frames(&ir, &ir, &[], &[hook]).as_deref(),
            Some("pr_pub/$arm1/open")
        );
        let wrong = FrameKey::new("fk1:pr_pub/$arm0/approve_protected_pr/$hook/notify_owner/alert")
            .unwrap();
        assert!(resolve_frame(&ir, &wrong).is_none());
    }

    fn frame_ir(opcodes: Value) -> Ir {
        serde_json::from_value(json!({
            "schema": "afl/ir@5", "afl_version": 1, "workflow_id": "issue",
            "inputs": [], "outputs": [], "edges": [], "ir_digest": "", "opt_mode": "none",
            "opcodes": opcodes
        }))
        .unwrap()
    }

    #[test]
    fn decision_hook_registration_frame_requires_its_decision() {
        let ir = frame_ir(json!([
            {"path": "notice", "op": "hook", "operands": {
                "event": "on_decision_requested", "target": "request", "workflow": "issue"
            }},
            {"path": "request", "op": "decide", "operands": {}},
            {"path": "other", "op": "decide", "operands": {}}
        ]));
        let frame = FrameKey::new("fk1:request/$hook/notice").unwrap();
        let (hook, decision) = resolve_frame(&ir, &frame).unwrap();
        assert_eq!(hook.path, "notice");
        assert_eq!(decision.unwrap().path, "request");
        for path in ["fk1:other/$hook/notice", "fk1:$drain/$hook/notice"] {
            assert!(resolve_frame(&ir, &FrameKey::new(path).unwrap()).is_none());
        }
    }

    #[test]
    fn drain_frames_validate_for_and_monitor_epoch_bounds() {
        let for_ir = frame_ir(json!([
            {"path": "container", "op": "for", "operands": {"upper_bound": 2}},
            {"path": "container/body/notice", "op": "hook", "operands": {
                "event": "on_drain", "workflow": "issue"
            }},
            {"path": "container/body/notice/ping", "op": "call", "operands": {}}
        ]));
        let monitor_ir = afl_ir::compile(
            "monitor.afl",
            r#"afl 1
import "@af/git@1" as git
import "@af/github@2" as github

workflow watch_pr {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    issue_number: Int
  }
  limits { max_active_wall: 10m, max_wall: 20m }
  monitor issue_watch {
    watch: github.fetch_issue@2(repo: in.repo, issue_number: in.issue_number, timeout: 1m)
    mode: on_diff
    every: 10s
    max_polls: 3
    max_events: 2
    on_exhaust: escalate("exhausted")
    on_event(ev) {
      hook notice on_drain() for watch_pr {
        let ping = ev.title
      }
    }
  }
  outputs { done: true }
}
"#,
        )
        .unwrap()
        .ir;
        for (ir, container, path) in [
            (&for_ir, "container", "body/notice/ping"),
            (&monitor_ir, "issue_watch", "on_event/notice/ping"),
        ] {
            for (epoch, valid) in [("@1", true), ("@2", false), ("", false)] {
                let frame =
                    FrameKey::new(format!("fk1:$drain/$hook/{container}{epoch}/{path}")).unwrap();
                assert_eq!(
                    resolve_frame(ir, &frame).is_some(),
                    valid,
                    "{container}{epoch}"
                );
            }
        }
    }

    #[test]
    fn decision_hook_frames_accept_only_unanimous_grants() {
        let mut ir = frame_ir(json!([
            {"path": "notice", "op": "hook", "operands": {
                "event": "on_decision_requested", "target": "request", "workflow": "issue"
            }},
            {"path": "notice/ping", "op": "call", "operands": {}},
            {"path": "request", "op": "grant", "operands": {"authority": {"kind": "all_of", "group": "owners"}}}
        ]));
        let frame = FrameKey::new("fk1:request/$hook/notice/ping").unwrap();
        assert_eq!(
            resolve_frame(&ir, &frame).unwrap().1.unwrap().path,
            "request"
        );
        ir.opcodes[2].operands["authority"] = json!({"group": "owners"});
        assert!(resolve_frame(&ir, &frame).is_none());
    }

    #[test]
    fn drain_frames_require_an_unspecified_or_matching_target() {
        let mut ir = frame_ir(json!([
            {"path": "notice", "op": "hook", "operands": {
                "event": "on_drain", "workflow": "issue"
            }},
            {"path": "notice/ping", "op": "call", "operands": {}}
        ]));
        let frame = FrameKey::new("fk1:$drain/$hook/notice/ping").unwrap();
        for (target, valid) in [
            (Value::Null, true),
            (json!("issue"), true),
            (json!("other"), false),
        ] {
            ir.opcodes[0].operands["target"] = target;
            assert_eq!(resolve_frame(&ir, &frame).is_some(), valid);
        }
    }
}
