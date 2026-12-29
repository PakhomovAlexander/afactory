//! `af task report` (ADR-0142): what recorded Tasks cost and how they ran, as one Markdown block
//! for a pull request description or one `af/task-report@4` document.
//!
//! Read-only. It reads what `af task show` and `af task list` read — the Task's projection,
//! execution records, review rounds, attempt walls and the event times of its log — opens the
//! Store read-only, and never dispatches a Worker or contacts a Provider. A figure the Store does
//! not record is left out, never estimated.

use super::*;
use af_contracts::Severity;
use af_contracts::finding_set::{FindingSetEntryV1, FindingSetV1};
use af_contracts::task::execution::{TASK_OUTPUT_V1, TaskAttemptResultV1, TaskOutputV1};
use af_contracts::task::execution_summary::*;
use af_contracts::task::feedback::{TASK_RETRY_FEEDBACK_V1, TaskRetryFeedbackV1};
use af_contracts::task::pipeline::TaskOperatorV1;
use af_contracts::task::plan::WorkerExecutionV4;
use af_contracts::task::repair::{TASK_REPAIR_CONTEXT_V1, TaskRepairContextV1};
use af_contracts::task::review::{RepairAssessmentV1, ReviewHistoryV1, VerificationOutcomeV1};
use af_contracts::task::runtime::{
    TASK_RUNTIME_EVIDENCE_V1, TaskRuntimeEvidenceV1, TaskRuntimeSpanKindV1,
};
use af_contracts::task::usage::{DecimalU128, TaskUnknownUsageCauseV1};
use af_contracts::task::verification::{TASK_CHECK_RECEIPT_V2, TaskCheckReceiptV2};
use af_contracts::task::{REPAIR_ASSESSMENT_V1, REVIEW_HISTORY_V1};
use af_graph::task::{CompiledNode, CompiledOperator};
use af_store::store::task::execution::TaskAttemptAccounting;

/// The report over `task_ids`, in the order given, from the Store under `state`. An ID the
/// Store does not hold, or one named twice, is an error that names it.
pub(crate) fn read(state: &Path, task_ids: &[String]) -> Result<TaskReportV3, String> {
    read_inner(state, task_ids, false).map(|(report, _)| report)
}

type Unresolved = [Option<u64>; 3];

pub(crate) fn read_pr(
    state: &Path,
    task_ids: &[String],
) -> Result<(TaskReportV3, Unresolved), String> {
    read_inner(state, task_ids, true)
}

fn read_inner(
    state: &Path,
    task_ids: &[String],
    receipt: bool,
) -> Result<(TaskReportV3, Unresolved), String> {
    let mut seen = BTreeSet::new();
    for id in task_ids {
        if !seen.insert(id.as_str()) {
            return Err(format!("Task `{id}` is named twice"));
        }
    }
    let first = task_ids.first().ok_or("name at least one Task")?;
    if !store_present(state)? {
        return Err(task_not_found(state, first));
    }
    let cas =
        crate::providers::open_existing_task_cas(state.join("cas")).map_err(|e| e.to_string())?;
    let store =
        EventStore::open_read_only(state.join("events.sqlite")).map_err(|e| e.to_string())?;
    read_entries(
        &cas,
        &store,
        state,
        task_ids.iter().map(String::as_str),
        receipt,
    )
}

fn read_entries<'a>(
    cas: &Cas,
    store: &EventStore,
    state: &Path,
    task_ids: impl IntoIterator<Item = &'a str>,
    receipt: bool,
) -> Result<(TaskReportV3, Unresolved), String> {
    // Projection, result, timing, published evidence and Attempt walls all use
    // the same committed view, even when another connection appends to the log.
    store.with_read_transaction(|store| {
        let mut pipelines: Vec<TaskReportPipelineV1> = Vec::new();
        let mut tasks = Vec::new();
        let mut totals = [Some(0u64); 3];
        for id in task_ids {
            let (task, pipeline, counts) = entry(cas, store, state, id, receipt)?;
            if let Some(pipeline) = pipeline
                && !pipelines.contains(&pipeline)
            {
                pipelines.push(pipeline);
            }
            for (total, count) in totals.iter_mut().zip(counts) {
                *total = total.and_then(|value| count.and_then(|count| value.checked_add(count)));
            }
            tasks.push(task);
        }
        Ok((TaskReportV3::new(pipelines, tasks)?, totals))
    })
}

/// Count open findings from the entry's latest round and its recorded repair evidence.
fn unresolved(
    cas: &Cas,
    evidence: &ReportEvidence,
    rounds: &[TaskReviewRoundV1],
    review_ran: bool,
    candidate: Option<&str>,
) -> Result<Unresolved, String> {
    let Some(latest) = rounds.last() else {
        return Ok(if review_ran { [None; 3] } else { [Some(0); 3] });
    };
    let Some(id) = &latest.finding_set_id else {
        return Ok([None; 3]);
    };
    let Some(envelope) = cas.get_optional_artifact(id).map_err(|e| e.to_string())? else {
        return Ok([None; 3]);
    };
    let set: FindingSetV1 = serde_json::from_value(envelope.payload).map_err(|e| e.to_string())?;
    set.validate()?;
    let proofs = if candidate.is_some() && !set.findings.is_empty() {
        repair_proofs(cas, evidence, rounds)
    } else {
        Vec::new()
    };
    let mut counts = [0u64; 3];
    for finding in set.findings {
        if !matches!(
            finding.status.as_str(),
            "open" | "pending-verification" | "contested"
        ) || finding.scope == "out"
        {
            continue;
        }
        if let Some(snapshot) = candidate
            && repair_verified(&proofs, snapshot, &finding)
        {
            continue;
        }
        let index = match finding.effective_severity.unwrap_or(finding.severity) {
            Severity::Blocker => 0,
            Severity::Major => 1,
            Severity::Minor => 2,
        };
        counts[index] += 1;
    }
    Ok(counts.map(Some))
}

/// Warn when multiple Tasks add the same legacy number or dated ADR identity.
/// A Task without a candidate yet adds nothing. Warnings are bounded to 100 columns.
pub(crate) fn adr_collisions(repo: &Path, state: &Path, task_ids: &[String]) -> Vec<String> {
    let mut by_number: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for id in task_ids {
        let Ok(opened) = open_task(id, repo, Some(state)) else {
            continue;
        };
        for (number, path) in added_adrs(&opened).unwrap_or_default() {
            by_number
                .entry(number)
                .or_default()
                .push((id.clone(), path));
        }
    }
    render_adr_collisions(by_number)
}

fn render_adr_collisions(by_number: BTreeMap<String, Vec<(String, String)>>) -> Vec<String> {
    let mut lines = Vec::new();
    for (number, added) in by_number {
        let tasks: BTreeSet<&str> = added.iter().map(|(task, _)| task.as_str()).collect();
        if tasks.len() < 2 {
            continue;
        }
        let named: Vec<String> = added
            .iter()
            .map(|(task, path)| format!("{} ({})", task, preview::text(path)))
            .collect();
        let warning = format!(
            "warning: ADR {} is added by {} Tasks: {}",
            preview::text(&number),
            tasks.len(),
            named.join(", ")
        );
        let rows = crate::tui::panes::tasks::bounded(&warning, 100 - "af task report: ".len(), "");
        for (index, row) in rows.into_iter().enumerate() {
            lines.push(if index == 0 { row } else { format!("  {row}") });
        }
    }
    lines
}

/// ADR files the Task's candidate adds to its source, by identity.
fn added_adrs(opened: &OpenedTask) -> Result<Vec<(String, String)>, String> {
    let selected = candidate::select(opened, None)?;
    let Some(source_id) = selected.source_id.as_deref() else {
        return Ok(Vec::new());
    };
    let (_, source) = af_source_git::task::read_snapshot(&opened.cas, source_id)?;
    let (_, head) = af_source_git::task::read_snapshot(&opened.cas, &selected.snapshot_id)?;
    Ok(head
        .entries
        .iter()
        .filter(|entry| source.get(&entry.path).is_none())
        .filter_map(|entry| adr_number(&entry.path).map(|n| (n, entry.path.clone())))
        .collect())
}

/// Legacy ADRs use their number; dated ADRs use their complete basename without `.md`.
fn adr_number(path: &str) -> Option<String> {
    let name = path.strip_prefix("docs/adr/")?;
    let (number, rest) = name.split_at_checked(4)?;
    if !name.contains('/')
        && name.len() > 14
        && name.as_bytes().get(4) == Some(&b'-')
        && name.as_bytes().get(7) == Some(&b'-')
        && name.as_bytes().get(10) == Some(&b'-')
        && name.as_bytes()[..10]
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
        && name.ends_with(".md")
    {
        return Some(name[..name.len() - 3].to_owned());
    }
    (number.bytes().all(|b| b.is_ascii_digit())
        && rest.starts_with('-')
        && rest.len() > "-.md".len()
        && rest.ends_with(".md")
        && !rest.contains('/'))
    .then(|| number.to_owned())
}

/// One Task's entry, and the pipeline its current plan runs.
fn entry(
    cas: &Cas,
    store: &EventStore,
    state_dir: &Path,
    id: &str,
    receipt: bool,
) -> Result<(TaskReportEntryV3, Option<TaskReportPipelineV1>, Unresolved), String> {
    let not_found = || task_not_found(state_dir, id);
    let run_id = af_store::store::task::task_run_id(id).map_err(|_| not_found())?;
    // A collected Task keeps its retained summary and its event times; its records are gone.
    if let Some(collected) = store.collected_task(id).map_err(|e| e.to_string())? {
        let times = event_times(None, store, &run_id)?.ok_or_else(not_found)?;
        let summary = &collected.collected;
        let task = TaskReportEntryV3 {
            round: 0,
            task_id: summary.task_id.clone(),
            kind: summary.kind.clone(),
            pipeline: None,
            state: state::collected(&summary.outcome),
            detail: None,
            collected: true,
            review_rounds: None,
            findings: None,
            runs: times.runs,
            attempts: None,
            collected_unknown_usage: summary.unknown_usage_attempts,
            chargeable_tokens: DecimalU128::from(
                summary
                    .chargeable_tokens
                    .parse::<u128>()
                    .map_err(|e| e.to_string())?,
            ),
            wall_ms: times.wall_ms,
            active_ms: times.active_ms,
            nodes: None,
        };
        return Ok((task, None, [None; 3]));
    }
    let state = store
        .task_projection(cas, id)
        .map_err(|e| e.to_string())?
        .ok_or_else(not_found)?;
    let times = event_times(Some(cas), store, &run_id)?.ok_or_else(not_found)?;
    let result: Option<TaskResultV1> = match &state.phase {
        TaskPhaseV1::Finished { result_id } => Some(artifact(cas, result_id, TASK_RESULT_V1)?),
        _ => None,
    };
    // The same state `af task show` prints, from the same derivation.
    let cancelled = runs::cancelled_epoch(Some(state_dir), &state);
    let view = state::view(cas, &state, result.as_ref(), clock()?, cancelled)?;
    let mut plans = Plans::default();
    let (pipeline, planned_review) = match &state.plan_id {
        Some(plan_id) => {
            let (plan, graph) = plans.get(cas, plan_id)?;
            (Some(pipeline(cas, plan, graph)?), has_review(graph))
        }
        None => (None, false),
    };
    let evidence = report_evidence(cas, store, &run_id, receipt)?;
    let rounds = evidence
        .round_ids
        .iter()
        .map(|id| artifact(cas, id, TASK_REVIEW_ROUND_V1))
        .collect::<Result<Vec<_>, _>>()?;
    let (attempts, nodes, review) = match &state.execution {
        Some(execution) => {
            let walls = store
                .task_attempt_wall(&run_id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|wall| (wall.attempt_id, wall.elapsed_ms))
                .collect::<BTreeMap<_, _>>();
            let accounting = execution.attempt_accounting();
            let counted = attempts(cas, &mut plans, &accounting, &walls)?;
            let review = ReviewAttempts::of(&counted);
            let (summary, nodes) = tally_attempts(counted)?;
            let summary = TaskReportAttemptsV1 {
                total: execution.budget.begun_attempts(),
                ..summary
            };
            (summary, nodes, review)
        }
        // No execution began: `af task show` states zero Attempts, and so does the Store.
        None => (
            TaskReportAttemptsV1 {
                total: 0,
                failed: 0,
                failed_tokens: DecimalU128::default(),
                failures: Vec::new(),
                unknown_usage: 0,
                unknown_usage_causes: Vec::new(),
            },
            Vec::new(),
            ReviewAttempts::default(),
        ),
    };
    let findings = if planned_review || review.reviewers || !rounds.is_empty() {
        Some(findings(cas, &rounds, &review)?)
    } else {
        None
    };
    let counts = if receipt {
        let candidate = result
            .as_ref()
            .and_then(|result| result.outputs.get("snapshot"))
            .and_then(|port| port.snapshot_id.as_deref());
        unresolved(
            cas,
            &evidence,
            &rounds,
            findings
                .as_ref()
                .is_some_and(|findings| findings.review_ran),
            candidate,
        )?
    } else {
        [None; 3]
    };
    let task = TaskReportEntryV3 {
        round: 0,
        task_id: state.task_id.clone(),
        kind: state.revision.kind.clone(),
        pipeline: pipeline.as_ref().map(TaskReportPipelineV1::label),
        state: view.state.clone(),
        detail: report_detail(cas, &state, &view)?,
        collected: false,
        review_rounds: Some(rounds.len() as u64),
        findings,
        runs: times.runs,
        attempts: Some(attempts),
        collected_unknown_usage: 0,
        chargeable_tokens: DecimalU128::from(
            state
                .execution
                .as_ref()
                .map_or(0, |e| e.budget.committed_tokens()),
        ),
        wall_ms: times.wall_ms,
        active_ms: times.active_ms,
        nodes: Some(nodes),
    };
    Ok((task, pipeline, counts))
}

struct RepairProof {
    snapshot_id: String,
    finding_set: FindingSetV1,
    assessment: RepairAssessmentV1,
}

fn repair_proofs(
    cas: &Cas,
    evidence: &ReportEvidence,
    rounds: &[TaskReviewRoundV1],
) -> Vec<RepairProof> {
    use af_contracts::task::execution::{TASK_INVOCATION_V1, TaskInvocationV1};
    let mut proofs = Vec::new();
    for (id, invocation_id) in &evidence.repair_outputs {
        let Ok(invocation) = artifact::<TaskInvocationV1>(cas, invocation_id, TASK_INVOCATION_V1)
        else {
            continue;
        };
        let Some(binding) = invocation.inputs.get("repair") else {
            continue;
        };
        if binding.artifact_type != TASK_REPAIR_CONTEXT_V1 {
            continue;
        }
        let [context_id] = binding.artifact_ids.as_slice() else {
            continue;
        };
        let Ok(context) = artifact::<TaskRepairContextV1>(cas, context_id, TASK_REPAIR_CONTEXT_V1)
        else {
            continue;
        };
        if context.validate().is_err() {
            continue;
        }
        let Ok(history) = artifact::<ReviewHistoryV1>(
            cas,
            &context.continuation.prior_history_id,
            REVIEW_HISTORY_V1,
        ) else {
            continue;
        };
        if history.validate().is_err() {
            continue;
        }
        let ReviewHistoryV1::Recorded {
            subject_id: history_subject_id,
            finding_set_id,
            demand_set_id,
            round_report_id,
            ..
        } = history
        else {
            continue;
        };
        if history_subject_id != context.continuation.previous_subject_id {
            continue;
        }
        let Some((_, round)) = evidence.round_ids.iter().zip(rounds).find(|(id, round)| {
            *id == &round_report_id
                && round.snapshot_id == context.previous_snapshot_id
                && round.subject_id == context.continuation.previous_subject_id
                && round.finding_set_id.as_ref() == Some(&finding_set_id)
                && round.demand_set_id.as_ref() == Some(&demand_set_id)
        }) else {
            continue;
        };
        let Ok(finding_set) =
            artifact::<FindingSetV1>(cas, &finding_set_id, af_contracts::contract::FINDING_SET_V1)
        else {
            continue;
        };
        if round.validate().is_err()
            || finding_set.validate().is_err()
            || finding_set.subject_id != round.subject_id
            || finding_set.round != round.round
        {
            continue;
        }
        if let Some(proof) = repair_assessment_proof(
            cas,
            id,
            &context.continuation_id,
            &context.continuation,
            finding_set,
        ) {
            proofs.push(proof);
        }
    }
    proofs
}

fn repair_assessment_proof(
    cas: &Cas,
    assessment_id: &str,
    continuation_id: &str,
    continuation: &af_contracts::task::review::VerificationContinuationV1,
    finding_set: FindingSetV1,
) -> Option<RepairProof> {
    let envelope = cas.get_optional_artifact(assessment_id).ok().flatten()?;
    if envelope.artifact_type != REPAIR_ASSESSMENT_V1 {
        return None;
    }
    let snapshot_id = envelope.subject_snapshot_id?;
    let assessment: RepairAssessmentV1 = serde_json::from_value(envelope.payload).ok()?;
    assessment
        .validate_continuation(continuation_id, continuation)
        .ok()?;
    if snapshot_id != assessment.current_snapshot_id {
        return None;
    }
    Some(RepairProof {
        snapshot_id,
        finding_set,
        assessment,
    })
}

fn repair_verified(proofs: &[RepairProof], snapshot: &str, finding: &FindingSetEntryV1) -> bool {
    proofs.iter().rev().find_map(|proof| {
        let claim = proof.assessment.claims.get(&finding.finding_id)?;
        // The closed Round can carry an older occurrence. A proof for that
        // occurrence cannot settle a Finding seen again in a later Round.
        (proof.snapshot_id == snapshot
            && proof.finding_set.round >= finding.last_seen_round
            && proof.finding_set.findings.iter().any(|prior| {
                prior.finding_id == finding.finding_id
                    && prior.last_seen_round == finding.last_seen_round
            }))
        .then_some(claim.outcome)
    }) == Some(VerificationOutcomeV1::Positive)
}

/// The detail a report row prints beside the state: the state's own summary, then, for a
/// continued Task, the Task and round it continues (ADR-0212), or the Task whose partial tree it
/// continues (ADR-0257), so a chain of continuations reads as one in the report.
fn report_detail(
    cas: &Cas,
    state: &TaskProjection,
    view: &state::TaskView,
) -> Result<Option<String>, String> {
    let summary =
        state::report_summary(view, &state.revision.kind).map(|detail| preview::text(&detail));
    let reviewed = super::continuation::recorded(cas, &state.revision)?.map(|(_, record)| {
        format!(
            "continues {} round {}",
            preview::text(&record.continues.task_id),
            record.continues.round
        )
    });
    // A partial tree an Attempt wall left (ADR-0257).
    let partial =
        super::continuation::recorded_partial(cas, &state.revision)?.map(|(_, end, _)| {
            format!(
                "continues {} from its partial tree",
                preview::text(&end.task_id)
            )
        });
    let lineage = reviewed.or(partial);
    Ok(match (summary, lineage) {
        (Some(summary), Some(lineage)) => Some(format!("{summary}; {lineage}")),
        (summary, lineage) => summary.or(lineage),
    })
}

/// Every review round the Task recorded, in the order it published them: each
/// `af/TaskReviewRound@1` an execution record published, read from the Task log rather than from
/// the current execution outputs, so a round published before `af task refresh` or a review
/// handoff cleared those outputs still counts. A round published twice counts once.
pub(super) fn recorded_rounds(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
) -> Result<Vec<TaskReviewRoundV1>, String> {
    report_evidence(cas, store, run_id, false)?
        .round_ids
        .iter()
        .map(|id| artifact(cas, id, TASK_REVIEW_ROUND_V1))
        .collect()
}

#[derive(Default)]
struct ReportEvidence {
    round_ids: Vec<String>,
    repair_outputs: Vec<(String, String)>,
}

fn report_evidence(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
    receipt: bool,
) -> Result<ReportEvidence, String> {
    let mut evidence = ReportEvidence::default();
    let mut seen_rounds = BTreeSet::new();
    published(cas, store, run_id, |_, output| {
        for port in output.outputs.values() {
            for id in &port.artifact_ids {
                match port.artifact_type.as_str() {
                    TASK_REVIEW_ROUND_V1 if seen_rounds.insert(id.clone()) => {
                        evidence.round_ids.push(id.clone());
                    }
                    REPAIR_ASSESSMENT_V1 if receipt => {
                        evidence
                            .repair_outputs
                            .push((id.clone(), output.invocation_id.clone()));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    })?;
    Ok(evidence)
}

/// The ID of every artifact of `artifact_type` an execution record of the Task published, in
/// log order and each once: a continuation reads a round's findings and the evaluator's verdict
/// this way (ADR-0212).
pub(super) fn recorded_outputs(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
    artifact_type: &str,
) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    published(cas, store, run_id, |_, output| {
        for id in output
            .outputs
            .values()
            .filter(|port| port.artifact_type == artifact_type)
            .flat_map(|port| port.artifact_ids.iter())
        {
            if seen.insert(id.clone()) {
                ids.push(id.clone());
            }
        }
        Ok(())
    })?;
    Ok(ids)
}

/// The evaluator's verdict each recorded review round was followed by, by the round's place in
/// [`recorded_rounds`]: the node and the ID of the last `af/TaskEvaluation@1` an execution
/// record published after that round and before the next one, `None` for a round no verdict
/// followed. Read from the Task log in order, as the rounds are, so neither a later round on the
/// same Snapshot nor the outputs `af task refresh` cleared lends a round another round's verdict:
/// `af task findings --round N` and a continuation from round N both read it (ADR-0212).
pub(super) fn round_evaluations(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
) -> Result<Vec<Option<(String, String)>>, String> {
    use af_contracts::task::execution::{TASK_INVOCATION_V1, TaskInvocationV1};
    use af_contracts::task::verification::TASK_EVALUATION_V1;
    let (mut rounds, mut verdicts) = (BTreeSet::new(), BTreeSet::new());
    let mut followed: Vec<Option<(String, String)>> = Vec::new();
    published(cas, store, run_id, |_, output| {
        for port in output.outputs.values() {
            if port.artifact_type == TASK_REVIEW_ROUND_V1 {
                for id in &port.artifact_ids {
                    if rounds.insert(id.clone()) {
                        followed.push(None);
                    }
                }
            }
        }
        for port in output.outputs.values() {
            if port.artifact_type != TASK_EVALUATION_V1 {
                continue;
            }
            for id in &port.artifact_ids {
                if !verdicts.insert(id.clone()) {
                    continue;
                }
                // A verdict before the first round follows none.
                if let Some(last) = followed.last_mut() {
                    let invocation: TaskInvocationV1 =
                        artifact(cas, &output.invocation_id, TASK_INVOCATION_V1)?;
                    *last = Some((invocation.node, id.clone()));
                }
            }
        }
        Ok(())
    })?;
    Ok(followed)
}

/// The first `af/TaskOutput@1` an execution record of the Task published, in log order, with an
/// `af/SourceTree@1` port that holds `snapshot_id`: the record's ID and the port's name, the
/// durable output a continuation of a round on that Snapshot references (ADR-0212). `None` when
/// no published output holds it.
pub(super) fn output_holding(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
    snapshot_id: &str,
) -> Result<Option<(String, String)>, String> {
    let mut found = None;
    published(cas, store, run_id, |output_id, output| {
        if found.is_some() {
            return Ok(());
        }
        found = output
            .outputs
            .iter()
            .find(|(_, port)| {
                port.artifact_type == SOURCE_TREE_V1
                    && port.snapshot_id.as_deref() == Some(snapshot_id)
            })
            .map(|(name, _)| (output_id.to_owned(), name.clone()));
        Ok(())
    })?;
    Ok(found)
}

/// Every `af/TaskOutput@1` an execution record of the Task published, handed to `visit` with its
/// ID in log order.
fn published(
    cas: &Cas,
    store: &EventStore,
    run_id: &str,
    mut visit: impl FnMut(&str, &TaskOutputV1) -> Result<(), String>,
) -> Result<(), String> {
    use af_contracts::task::event::TaskChangeV1 as Change;
    use af_contracts::task::execution::TaskExecutionRecordV1 as Record;
    for event in store.replay(run_id).map_err(|e| e.to_string())? {
        if af_store::store::task::is_beside_transitions(&event) {
            continue;
        }
        let transition =
            af_store::store::task::read_task_transition(&event).map_err(|e| e.to_string())?;
        let Change::ExecutionRecorded { record_id } = &transition.change else {
            continue;
        };
        let record = af_store::store::task::execution::read_execution_record(cas, record_id)
            .map_err(|e| e.to_string())?
            .record;
        let (Record::Published { output_id, .. }
        | Record::OwnedChildPublished { output_id, .. }
        | Record::OwnedChildrenCompleted { output_id, .. }) = &record
        else {
            continue;
        };
        let output: TaskOutputV1 = artifact(cas, output_id, TASK_OUTPUT_V1)?;
        visit(output_id, &output)?;
    }
    Ok(())
}

/// What the Task's reviewer Attempts and checks say about its review.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ReviewAttempts {
    /// A reviewer Attempt began.
    reviewers: bool,
    /// Reviewer nodes with at least one failed Attempt.
    failed_reviewers: u64,
    /// A check result the Task recorded failed.
    check_failed: bool,
}

impl ReviewAttempts {
    fn of(counted: &[CountedAttempt]) -> Self {
        let failed: BTreeSet<&str> = counted
            .iter()
            .filter(|a| a.reviewer && a.failure.is_some())
            .map(|a| a.node.as_str())
            .collect();
        Self {
            reviewers: counted.iter().any(|a| a.reviewer),
            failed_reviewers: failed.len() as u64,
            check_failed: counted.iter().any(|a| {
                a.checks
                    .iter()
                    .any(|c| c.status == TaskReportCheckStatusV1::Failed)
            }),
        }
    }
}

/// The Task's findings: every finding its recorded rounds' reduce steps wrote, counted once.
/// Each complete round names the `FindingSet@1` its reduce step wrote; that set also carries
/// earlier rounds' findings, so a round contributes only the entries it saw itself
/// (`last_seen_round` is the set's round), and a finding seen in several rounds of the Task is
/// counted once, at the severity its last round recorded.
///
/// The counts are unknown when the review ran but a recorded round has no complete
/// `FindingSet@1` (its gather was incomplete, say a required reviewer's result is missing), or
/// it recorded no round yet: what that round would have found is not in the Store, so it never
/// reads as no findings.
fn findings(
    cas: &Cas,
    rounds: &[TaskReviewRoundV1],
    review: &ReviewAttempts,
) -> Result<TaskReportFindingsV1, String> {
    let mut seen: BTreeMap<String, Severity> = BTreeMap::new();
    let mut complete = true;
    for round in rounds {
        let Some(id) = &round.finding_set_id else {
            complete = false;
            continue;
        };
        let set: FindingSetV1 = artifact(cas, id, af_contracts::contract::FINDING_SET_V1)?;
        set.validate()?;
        for finding in set.findings {
            if finding.last_seen_round == set.round {
                seen.insert(finding.finding_id, finding.severity);
            }
        }
    }
    // A round that admitted a reviewer's result ran, complete or not.
    let review_ran = review.reviewers
        || rounds
            .iter()
            .any(|r| r.finding_set_id.is_some() || !r.selected_results.is_empty());
    // Before the review runs every count is zero; once it ran, only complete rounds count.
    let known = !review_ran || complete && !rounds.is_empty();
    let count = |severity| known.then(|| seen.values().filter(|s| **s == severity).count() as u64);
    Ok(TaskReportFindingsV1 {
        blocker: count(Severity::Blocker),
        major: count(Severity::Major),
        minor: count(Severity::Minor),
        review_ran,
        gate_failed: !review_ran && review.check_failed,
        failed_reviewers: review.failed_reviewers,
    })
}

/// Whether a compiled graph reviews: it reduces reviewer results or runs a Review frontend.
fn has_review(graph: &CompiledTask) -> bool {
    graph.nodes.values().any(|node| {
        matches!(
            node.operator,
            CompiledOperator::Primitive {
                operator: TaskOperatorV1::ReviewReduce {},
                ..
            }
        )
    })
}

/// A node's Worker slot: the slot a Worker, Verify, FixVerify, reviewer or scatter node runs.
fn slot_of(node: &CompiledNode) -> Option<&str> {
    match &node.operator {
        CompiledOperator::Primitive {
            operator:
                TaskOperatorV1::Worker { slot }
                | TaskOperatorV1::Verify { slot }
                | TaskOperatorV1::FixVerify { slot },
            ..
        } => Some(slot),
        _ => None,
    }
}

/// The Worker `plan` binds `slot` to, named by Provider kind, model and effort only: never the
/// binding's label or principal, and a model value that is not a model identity is `unknown`.
fn bound_worker(plan: &ExecutionPlan, slot: &str) -> Option<TaskReportWorkerV1> {
    plan.bindings
        .get(slot)
        .map(|binding| match &binding.execution {
            WorkerExecutionV4::Command {} => TaskReportWorkerV1::Command {},
            WorkerExecutionV4::Model {
                provider_kind,
                model,
                effort,
                ..
            } => TaskReportWorkerV1::Model {
                provider_kind: provider_kind.clone(),
                model: report_model(model),
                effort: effort.clone(),
            },
        })
}

fn slot_role(graph: &CompiledTask, slot: &str) -> String {
    graph
        .slots
        .get(slot)
        .map_or_else(|| "worker".to_owned(), |slot| slot.role.clone())
}

/// The pipeline a plan runs, as its pipeline line states it: the root pipeline's name and
/// version, and every node that runs a Worker or checks (the gate), in dependency order. A
/// node's stage is its depth in the compiled graph, every node it reads or is conditioned on
/// coming before it; nodes of one stage, role, Worker and check list form one step. Kernel
/// bookkeeping nodes (seal, bind, reduce, accept, select) and Provider admission are left out.
fn pipeline(
    cas: &Cas,
    plan: &ExecutionPlan,
    graph: &CompiledTask,
) -> Result<TaskReportPipelineV1, String> {
    let root = graph
        .calls
        .get("root")
        .ok_or("Task has no captured root Pipeline")?;
    let (name, version) = preview::package_name_version(cas, plan, &root.pipeline)?;
    let mut depth: BTreeMap<&str, u64> = BTreeMap::new();
    for id in &graph.order {
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        let level = node
            .inputs
            .values()
            .map(|address| address.node.as_str())
            .chain(node.conditions.iter().map(|c| c.source.node.as_str()))
            .filter_map(|source| source_depth(graph, &depth, source, 0))
            .max()
            .map_or(0, |level| level + 1);
        depth.insert(id, level);
    }
    let mut found = Vec::new();
    for (index, id) in graph.order.iter().enumerate() {
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        let (role, worker, checks) = match &node.operator {
            CompiledOperator::Primitive {
                operator:
                    TaskOperatorV1::Check {
                        checks,
                        remote_checks,
                    },
                ..
            } => (
                TASK_REPORT_GATE_ROLE.to_owned(),
                None,
                checks
                    .union(remote_checks)
                    .map(|name| preview::text(name))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            ),
            _ => match slot_of(node) {
                Some(slot) => (slot_role(graph, slot), bound_worker(plan, slot), Vec::new()),
                None => continue,
            },
        };
        found.push((depth[id.as_str()], index, role, id.clone(), worker, checks));
    }
    found.sort_by_key(|(level, index, ..)| (*level, *index));
    let mut steps: Vec<TaskReportStepV1> = Vec::new();
    let (mut stage, mut last) = (0u64, None);
    for (level, _, role, node, worker, checks) in found {
        if last != Some(level) {
            stage += 1;
            last = Some(level);
        }
        match steps.iter_mut().find(|step| {
            step.stage == stage
                && step.role == role
                && step.worker == worker
                && step.checks == checks
        }) {
            Some(step) => step.nodes.push(node),
            None => steps.push(TaskReportStepV1 {
                stage,
                role,
                nodes: vec![node],
                worker,
                checks,
            }),
        }
    }
    Ok(TaskReportPipelineV1 {
        name,
        version,
        steps,
    })
}

/// The depth of what `source` produces: a node's own depth, or for a call's address the
/// deepest node its outputs come from. `None` for an address the graph does not resolve.
fn source_depth(
    graph: &CompiledTask,
    depth: &BTreeMap<&str, u64>,
    source: &str,
    nesting: usize,
) -> Option<u64> {
    if let Some(level) = depth.get(source) {
        return Some(*level);
    }
    // Calls nest no deeper than the compiled graph; the bound only guards a malformed one.
    if nesting > graph.calls.len() {
        return None;
    }
    graph.calls.get(source).and_then(|call| {
        call.outputs
            .values()
            .filter_map(|address| source_depth(graph, depth, &address.node, nesting + 1))
            .max()
    })
}

/// What the Task log's event times say: how many runs executed work, and for how long.
#[derive(Debug, PartialEq, Eq)]
struct EventTimes {
    runs: u64,
    wall_ms: u64,
    active_ms: u64,
}

/// What one Task event says about the run its writer lease belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    /// The command executed new work: an Attempt started, or `af task run --retry-gate`
    /// reopened a failed gate to start one.
    Work,
    /// The command refreshed the Task's source (`af task refresh`): never a run.
    Refresh,
    /// Anything else: a lease, a decision, a delivery, planning, settling or publishing an
    /// Attempt's result, finishing the Task, or recovering an earlier writer's pending Attempts.
    Other,
}

/// What one execution record says about its lease: only a started Attempt is new work. A
/// command that resumes a Task whose Attempts have all settled only publishes the selected
/// results and finishes it, which is not a run. `None` is a record a collected Task no longer
/// holds: each of its recorded executions counts as work, since which one started an Attempt is
/// gone with it.
fn record_mark(record: Option<&af_contracts::task::execution::TaskExecutionRecordV1>) -> Mark {
    use af_contracts::task::execution::TaskExecutionRecordV1 as Record;
    match record {
        Some(Record::Started { .. }) | None => Mark::Work,
        Some(_) => Mark::Other,
    }
}

/// `None` when the log holds no Task event. Every command that writes a Task holds its own
/// writer lease, and each lease has its own epoch. The tombstone is the collector's, not the
/// Task's, and counts toward neither wall nor active time. `records` is the CAS that still holds
/// the Task's execution records; a collected Task has none.
fn event_times(
    records: Option<&Cas>,
    store: &EventStore,
    run_id: &str,
) -> Result<Option<EventTimes>, String> {
    use af_contracts::task::event::TaskChangeV1 as Change;
    let mut events = Vec::new();
    for event in store.replay(run_id).map_err(|e| e.to_string())? {
        // A lease's execution marker is an event of its epoch like any other.
        if af_store::store::task::is_execution_started(&event) {
            let marker =
                af_store::store::task::read_execution_started(&event).map_err(|e| e.to_string())?;
            events.push((marker.epoch, marker.now_unix_ms, Mark::Other));
            continue;
        }
        // A gate retry reopened the finished Task to start a check Attempt on the same
        // candidate (ADR-0205): `af task run --retry-gate` is a run, as `af task run` is.
        if af_store::store::task::gate_retry::is_gate_retried(&event) {
            let retry = af_store::store::task::gate_retry::read_gate_retried(&event)
                .map_err(|e| e.to_string())?;
            events.push((retry.epoch, retry.now_unix_ms, Mark::Work));
            continue;
        }
        if af_store::store::task::is_provider_event(&event) {
            let value =
                af_store::store::task::read_provider_event(&event).map_err(|e| e.to_string())?;
            events.push((value.epoch, value.now_unix_ms, Mark::Other));
            continue;
        }
        let transition =
            af_store::store::task::read_task_transition(&event).map_err(|e| e.to_string())?;
        let mark = match &transition.change {
            Change::TaskCollected { .. } => continue,
            Change::SourceRefreshed { .. } => Mark::Refresh,
            Change::ExecutionRecorded { record_id } => match records {
                Some(cas) => record_mark(Some(
                    &af_store::store::task::execution::read_execution_record(cas, record_id)
                        .map_err(|e| e.to_string())?
                        .record,
                )),
                None => record_mark(None),
            },
            _ => Mark::Other,
        };
        events.push((transition.epoch, transition.now_unix_ms, mark));
    }
    Ok(tally_runs(&events))
}

/// The runs among `(epoch, time, mark)` events in log order. A run is an epoch in which an
/// Attempt started, or a failed gate was retried, and that did not refresh the source, so an
/// `af task run` (or `af task start --execute`, or `af task run --retry-gate`) that began work
/// counts, and an `af task refresh` that only recovered pending Attempts, a resume that only
/// published settled results, or the lease a Storage Budget sweep took to record itself, does
/// not; its span runs from the epoch's first event to its last. Wall time runs from the first
/// event to the last.
fn tally_runs(events: &[(u64, u64, Mark)]) -> Option<EventTimes> {
    let first = events.iter().map(|(_, time, _)| *time).min()?;
    let last = events.iter().map(|(_, time, _)| *time).max()?;
    // Epoch -> (first event, last event, executed work, refreshed), in log order.
    let mut epochs: Vec<(u64, u64, u64, bool, bool)> = Vec::new();
    for &(epoch, time, mark) in events {
        let index = match epochs.iter().position(|(e, ..)| *e == epoch) {
            Some(index) => index,
            None => {
                epochs.push((epoch, time, time, false, false));
                epochs.len() - 1
            }
        };
        let (_, start, end, work, refresh) = &mut epochs[index];
        *start = (*start).min(time);
        *end = (*end).max(time);
        *work |= mark == Mark::Work;
        *refresh |= mark == Mark::Refresh;
    }
    let runs = epochs
        .iter()
        .filter(|(_, _, _, work, refresh)| *work && !*refresh);
    Some(EventTimes {
        runs: runs.clone().count() as u64,
        wall_ms: last - first,
        active_ms: runs.map(|(_, start, end, ..)| end - start).sum(),
    })
}

/// Each recorded plan and its compiled graph, read once.
#[derive(Default)]
struct Plans(BTreeMap<String, (ExecutionPlan, CompiledTask)>);

impl Plans {
    fn get(&mut self, cas: &Cas, id: &str) -> Result<(&ExecutionPlan, &CompiledTask), String> {
        if !self.0.contains_key(id) {
            let plan: ExecutionPlan = artifact(cas, id, EXECUTION_PLAN_V6)?;
            let graph: CompiledTask = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
            self.0.insert(id.to_owned(), (plan, graph));
        }
        let (plan, graph) = &self.0[id];
        Ok((plan, graph))
    }
}

/// The Task's started Attempts, from the common ledger, in start order. Each Attempt's role and
/// Worker come from the plan that Attempt ran under, not from the node's first Attempt.
fn attempts(
    cas: &Cas,
    plans: &mut Plans,
    accounting: &[TaskAttemptAccounting],
    walls: &BTreeMap<String, u64>,
) -> Result<Vec<CountedAttempt>, String> {
    let mut started: Vec<&TaskAttemptAccounting> =
        accounting.iter().filter(|a| a.started).collect();
    started.sort_by_key(|a| (a.started_unix_ms, a.attempt_id.clone()));
    let mut counted = Vec::new();
    for attempt in started {
        let node = attempt.reservation.node.clone();
        let (role, worker, reviewer) = role_and_worker(cas, plans, &attempt.plan_id, &node)?;
        counted.push(CountedAttempt {
            node,
            role,
            worker,
            reviewer,
            failure: failure_class(cas, attempt)?,
            tokens: attempt.charged_tokens,
            unknown_usage: attempt.unknown_usage,
            elapsed_ms: walls.get(&attempt.attempt_id).copied().or_else(|| {
                attempt
                    .started_unix_ms
                    .zip(attempt.settled_unix_ms)
                    .and_then(|(start, end)| end.checked_sub(start))
            }),
            checks: checks(cas, attempt)?,
        });
    }
    Ok(counted)
}

/// One started Attempt, as the report counts it.
#[derive(Debug, Clone)]
struct CountedAttempt {
    node: String,
    role: String,
    worker: Option<TaskReportWorkerV1>,
    /// The node is a reviewer: its result feeds a review reduce step, or it is a Review
    /// frontend's reviewer.
    reviewer: bool,
    failure: Option<TaskReportFailureClassV1>,
    tokens: u128,
    /// Why its usage is unknown, when no usage was reported (ADR-0143).
    unknown_usage: Option<TaskUnknownUsageCauseV1>,
    elapsed_ms: Option<u64>,
    checks: Vec<TaskReportCheckV1>,
}

/// The failure figures and the per-node rows of `counted`, in start order. A row is one node
/// under one role and Worker: a node whose Attempts ran under plans that bound it to different
/// Workers gets one row per Worker, so each Worker carries only its own Attempts' tokens. The
/// figures' `total` is filled by the caller from the budget, as `af task show` counts it.
fn tally_attempts(
    counted: Vec<CountedAttempt>,
) -> Result<(TaskReportAttemptsV1, Vec<TaskReportNodeV1>), String> {
    let mut failures: BTreeMap<TaskReportFailureClassV1, (u64, u128)> = BTreeMap::new();
    let mut unknown: BTreeMap<TaskUnknownUsageCauseV1, u64> = BTreeMap::new();
    let mut nodes: Vec<TaskReportNodeV1> = Vec::new();
    for attempt in counted {
        if let Some(cause) = attempt.unknown_usage {
            *unknown.entry(cause).or_default() += 1;
        }
        if let Some(class) = attempt.failure {
            let entry = failures.entry(class).or_default();
            entry.0 += 1;
            entry.1 = entry
                .1
                .checked_add(attempt.tokens)
                .ok_or("Task report total overflow")?;
        }
        let index = match nodes.iter().position(|row| {
            row.node == attempt.node && row.role == attempt.role && row.worker == attempt.worker
        }) {
            Some(index) => index,
            None => {
                nodes.push(TaskReportNodeV1 {
                    node: attempt.node.clone(),
                    role: attempt.role.clone(),
                    worker: attempt.worker.clone(),
                    attempts: 0,
                    failed_attempts: 0,
                    tokens: DecimalU128::default(),
                    elapsed_ms: Some(0),
                    checks: Vec::new(),
                    unknown_usage: 0,
                });
                nodes.len() - 1
            }
        };
        let row = &mut nodes[index];
        row.attempts += 1;
        row.failed_attempts += u64::from(attempt.failure.is_some());
        row.unknown_usage += u64::from(attempt.unknown_usage.is_some());
        row.tokens = DecimalU128::from(
            row.tokens
                .get()
                .checked_add(attempt.tokens)
                .ok_or("Task report total overflow")?,
        );
        // Known only while every Attempt of the row recorded its elapsed time.
        row.elapsed_ms = row
            .elapsed_ms
            .zip(attempt.elapsed_ms)
            .and_then(|(sum, elapsed)| sum.checked_add(elapsed));
        row.checks.extend(attempt.checks);
    }
    let failed = failures.values().map(|(count, _)| count).sum();
    let failed_tokens = failures.values().map(|(_, tokens)| tokens).sum::<u128>();
    Ok((
        TaskReportAttemptsV1 {
            unknown_usage: unknown.values().sum(),
            unknown_usage_causes: unknown
                .into_iter()
                .map(|(cause, attempts)| TaskReportUnknownUsageV1 { cause, attempts })
                .collect(),
            total: 0,
            failed,
            failed_tokens: DecimalU128::from(failed_tokens),
            failures: failures
                .into_iter()
                .map(|(class, (attempts, tokens))| TaskReportFailureV1 {
                    class,
                    attempts,
                    tokens: DecimalU128::from(tokens),
                })
                .collect(),
        },
        nodes,
    ))
}

/// Why a settled Attempt failed: `attempt_wall` when its wall ended it (ADR-0257), whatever
/// retry feedback its Worker's failure produced (a timed-out model reads as a Provider failure
/// to the re-ask); otherwise by its typed retry feedback. `None` when it did not fail or has not
/// settled.
fn failure_class(
    cas: &Cas,
    attempt: &TaskAttemptAccounting,
) -> Result<Option<TaskReportFailureClassV1>, String> {
    if matches!(attempt.result, Some(TaskAttemptResultV1::Failed { .. }))
        && super::state::wall_end(cas, attempt).is_some()
    {
        return Ok(Some(TaskReportFailureClassV1::AttemptWall));
    }
    Ok(match &attempt.result {
        Some(TaskAttemptResultV1::Failed {
            feedback_id: Some(id),
            ..
        }) => {
            let feedback: TaskRetryFeedbackV1 = artifact(cas, id, TASK_RETRY_FEEDBACK_V1)?;
            Some(feedback.code.into())
        }
        Some(TaskAttemptResultV1::Failed {
            feedback_id: None, ..
        }) => Some(TaskReportFailureClassV1::Unclassified),
        Some(TaskAttemptResultV1::Abandoned { .. }) => Some(TaskReportFailureClassV1::Abandoned),
        Some(TaskAttemptResultV1::Succeeded { .. }) | None => None,
    })
}

/// The check results an Attempt published, each with the span its runtime evidence recorded.
fn checks(cas: &Cas, attempt: &TaskAttemptAccounting) -> Result<Vec<TaskReportCheckV1>, String> {
    let Some(TaskAttemptResultV1::Succeeded { output_id }) = &attempt.result else {
        return Ok(Vec::new());
    };
    let output: TaskOutputV1 = artifact(cas, output_id, TASK_OUTPUT_V1)?;
    let receipts = output
        .outputs
        .values()
        .filter(|port| port.artifact_type == TASK_CHECK_RECEIPT_V2)
        .flat_map(|port| port.artifact_ids.iter());
    let mut spans = BTreeMap::new();
    for id in &attempt.raw_artifact_ids {
        // Raw captures share this list and may not be CAS envelopes, as in `af task show`.
        let Ok(raw) = cas.get_artifact(id) else {
            continue;
        };
        if raw.artifact_type != TASK_RUNTIME_EVIDENCE_V1 {
            continue;
        }
        let evidence: TaskRuntimeEvidenceV1 =
            serde_json::from_value(raw.payload).map_err(|e| e.to_string())?;
        evidence.validate()?;
        for span in evidence.spans {
            if span.kind == TaskRuntimeSpanKindV1::Check {
                spans.insert(span.label, span.elapsed_ms);
            }
        }
    }
    let mut checks = Vec::new();
    for id in receipts {
        let receipt: TaskCheckReceiptV2 = artifact(cas, id, TASK_CHECK_RECEIPT_V2)?;
        for (name, result_id) in &receipt.checks {
            let result = cas.get_json(result_id).map_err(|e| e.to_string())?;
            let status = match result["status"].as_str() {
                Some("passed") => TaskReportCheckStatusV1::Passed,
                Some("failed") => TaskReportCheckStatusV1::Failed,
                Some("not_run") => TaskReportCheckStatusV1::NotRun,
                _ => return Err(format!("check `{name}` has no recorded status")),
            };
            checks.push(TaskReportCheckV1 {
                name: name.clone(),
                status,
                elapsed_ms: spans.get(name).copied(),
            });
        }
    }
    Ok(checks)
}

/// A node's role, the Worker its slot is bound to in the Attempt's own plan, and whether it is a
/// reviewer: a Review frontend's reviewer or scatter node, or a Worker node whose result a
/// review reduce step reads.
fn role_and_worker(
    cas: &Cas,
    plans: &mut Plans,
    plan_id: &str,
    node: &str,
) -> Result<(String, Option<TaskReportWorkerV1>, bool), String> {
    let (plan, graph) = plans.get(cas, plan_id)?;
    // An owned child runs its owner's template operator.
    let operator = graph.nodes.get(node).map(|n| &n.operator).or_else(|| {
        graph
            .owned_children
            .iter()
            .find(|(owner, _)| {
                node.strip_prefix(owner.as_str())
                    .is_some_and(|tail| tail.starts_with('.'))
            })
            .map(|(_, template)| &template.operator)
    });
    let reduced = graph.nodes.values().any(|n| {
        matches!(
            n.operator,
            CompiledOperator::Primitive {
                operator: TaskOperatorV1::ReviewReduce {},
                ..
            }
        ) && n.inputs.values().any(|address| address.node == node)
    });
    Ok(match operator {
        None => ("unknown".into(), None, false),
        Some(CompiledOperator::Primitive { operator, .. }) => match operator {
            TaskOperatorV1::Worker { slot }
            | TaskOperatorV1::Verify { slot }
            | TaskOperatorV1::FixVerify { slot } => {
                (slot_role(graph, slot), bound_worker(plan, slot), reduced)
            }
            other => (
                serde_json::to_value(other).map_err(|e| e.to_string())?["op"]
                    .as_str()
                    .unwrap_or("kernel")
                    .to_owned(),
                None,
                false,
            ),
        },
        // All listed slots share one captured Provider capability.
        Some(CompiledOperator::ProviderAdmission { bindings }) => (
            "provider_admission".into(),
            bindings
                .iter()
                .next()
                .and_then(|slot| bound_worker(plan, slot)),
            false,
        ),
        Some(CompiledOperator::RootInputs) => ("root_inputs".into(), None, false),
        Some(CompiledOperator::Select) => ("select".into(), None, false),
    })
}

/// The recorded model when it looks like a model identity; otherwise `unknown`, since the
/// value may be a path or an account.
fn report_model(model: &str) -> String {
    if is_model_identity(model) {
        model.to_owned()
    } else {
        TASK_REPORT_UNKNOWN_MODEL.to_owned()
    }
}

/// The Markdown block: the markers, a heading, one line per pipeline (and one
/// `**unknown pipeline**: not retained` line for Tasks that name none), the round table with its
/// totals row, and each round's node breakdown in a collapsed `<details>` element. Every
/// recorded value is sanitized display text, so recorded data can neither break the table nor
/// carry markup.
pub(crate) fn markdown(report: &TaskReportV3) -> String {
    markdown_inner(report, None)
}

/// The pull request form leads with an evidence-only receipt, before the pipeline and rounds.
pub(crate) fn markdown_pr_body(report: &TaskReportV3, unresolved: [Option<u64>; 3]) -> String {
    markdown_inner(report, Some(unresolved))
}

fn markdown_inner(report: &TaskReportV3, receipt: Option<[Option<u64>; 3]>) -> String {
    let mut out = String::new();
    let mut line = |text: &str| {
        out.push_str(text);
        out.push('\n');
    };
    line(TASK_REPORT_BEGIN);
    line("### af task report");
    line("");
    if let Some(findings) = receipt {
        let mut passed = 0u64;
        let mut failed = 0u64;
        let mut skipped = 0u64;
        let mut checks_known = true;
        for task in &report.tasks {
            match &task.nodes {
                Some(nodes) => {
                    for check in nodes.iter().flat_map(|node| &node.checks) {
                        match check.status {
                            TaskReportCheckStatusV1::Passed => passed += 1,
                            TaskReportCheckStatusV1::Failed => failed += 1,
                            TaskReportCheckStatusV1::NotRun => skipped += 1,
                        }
                    }
                }
                None => checks_known = false,
            }
        }
        let count =
            |value: Option<u64>| value.map_or_else(|| UNKNOWN.to_owned(), |n| n.to_string());
        line("#### Receipt");
        line(&format!(
            "Outcome: {}",
            report
                .tasks
                .iter()
                .map(|task| task.state.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        line(&format!(
            "Checks: {} passed, {} failed, {} skipped",
            if checks_known {
                passed.to_string()
            } else {
                UNKNOWN.into()
            },
            if checks_known {
                failed.to_string()
            } else {
                UNKNOWN.into()
            },
            if checks_known {
                skipped.to_string()
            } else {
                UNKNOWN.into()
            }
        ));
        line(&format!(
            "Unresolved findings: {} blocker, {} major, {} minor",
            count(findings[0]),
            count(findings[1]),
            count(findings[2])
        ));
        line(&format!(
            "Tokens: {}",
            tokens_cell(
                report.totals.chargeable_tokens.get(),
                report.totals.unknown_usage
            )
        ));
        line(&format!(
            "Active time: {}",
            duration(report.totals.active_ms)
        ));
        line("");
    }
    for pipeline in &report.pipelines {
        line(&pipeline_line(pipeline));
        line("");
    }
    // A Task whose plan was collected, or that never reached planning, names no pipeline: one
    // line says so, so the block still leads with a pipeline line.
    if report.tasks.iter().any(|task| task.pipeline.is_none()) {
        line(TASK_REPORT_UNKNOWN_PIPELINE);
        line("");
    }
    line(&raw_row(TASK_REPORT_COLUMNS.iter().map(|c| c.to_string())));
    line("| ---: | --- | --- | --- | ---: | ---: |");
    for task in &report.tasks {
        let mut outcome = match &task.detail {
            Some(detail) => format!("{}: {detail}", task.state.label()),
            None => task.state.label(),
        };
        // An Attempt wall's edits are continued by a new Task: the report says how, as `af task
        // show` does (ADR-0257).
        if task.state.cause == Some(af_contracts::task::state::TaskCauseV1::AttemptWall)
            && let Some(next) = &task.state.next_action
        {
            outcome.push_str(&format!("; next: {next}"));
        }
        line(&raw_row([
            task.round.to_string(),
            cell(&task.task_id),
            cell(&outcome),
            findings_cell(task),
            tokens_cell(task.chargeable_tokens.get(), task.unknown_usage()),
            duration(task.active_ms),
        ]));
    }
    let totals = &report.totals;
    line(&raw_row([
        String::new(),
        format!(
            "{TASK_REPORT_TOTAL} {}",
            match totals.attempts {
                Some(1) => format!("1 Attempt{}", failed_suffix(totals.failed_attempts)),
                Some(n) => format!("{n} Attempts{}", failed_suffix(totals.failed_attempts)),
                None => format!("{UNKNOWN} Attempts"),
            }
        ),
        String::new(),
        String::new(),
        tokens_cell(totals.chargeable_tokens.get(), totals.unknown_usage),
        duration(totals.active_ms),
    ]));
    for task in &report.tasks {
        line("");
        line("<details>");
        line(&format!(
            "<summary>Round {} · {}</summary>",
            task.round,
            cell(&details_summary(task))
        ));
        line("");
        match &task.nodes {
            None => line("The Task was collected: its Attempts are no longer recorded."),
            Some(nodes) if nodes.is_empty() => line("No Attempt began."),
            Some(nodes) => {
                line("| Node | Role | Worker | Attempts | Tokens | Elapsed | Checks |");
                line("| --- | --- | --- | ---: | ---: | ---: | --- |");
                for node in nodes {
                    let checks = node
                        .checks
                        .iter()
                        .map(|check| {
                            format!(
                                "{} {} {}",
                                check.name,
                                check.status.as_str(),
                                check.elapsed_ms.map_or_else(|| UNKNOWN.into(), duration)
                            )
                        })
                        .collect::<Vec<_>>();
                    line(&row([
                        node.node.clone(),
                        node.role.clone(),
                        worker_label(node.worker.as_ref()),
                        attempts_cell(Some(node.attempts), Some(node.failed_attempts)),
                        tokens_cell(node.tokens.get(), node.unknown_usage),
                        node.elapsed_ms.map_or_else(|| UNKNOWN.into(), duration),
                        if checks.is_empty() {
                            "-".into()
                        } else {
                            checks.join(", ")
                        },
                    ]));
                }
            }
        }
        line("");
        line("</details>");
    }
    line(TASK_REPORT_END);
    out
}

const UNKNOWN: &str = "unknown";

/// `**name@version**: ` and the pipeline's steps, stages joined by ` → ` and the steps of one
/// stage by ` + `. A step reads as its role and, in parentheses, its Worker or a gate's checks,
/// led by its node names when it has several nodes or shares its stage:
/// `review (bugs, correctness: codex gpt-6-sol/high)`.
fn pipeline_line(pipeline: &TaskReportPipelineV1) -> String {
    let mut stages: Vec<Vec<&TaskReportStepV1>> = Vec::new();
    for step in &pipeline.steps {
        match stages.last_mut() {
            Some(stage) if stage[0].stage == step.stage => stage.push(step),
            _ => stages.push(vec![step]),
        }
    }
    let steps = stages
        .iter()
        .map(|stage| {
            stage
                .iter()
                .map(|step| {
                    let detail = if step.checks.is_empty() {
                        worker_label(step.worker.as_ref())
                    } else {
                        step.checks.join(", ")
                    };
                    let names = step
                        .nodes
                        .iter()
                        .map(|node| node.rsplit('.').next().unwrap_or(node))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if step.nodes.len() > 1 || stage.len() > 1 {
                        format!("{} ({}: {})", cell(&step.role), cell(&names), cell(&detail))
                    } else {
                        format!("{} ({})", cell(&step.role), cell(&detail))
                    }
                })
                .collect::<Vec<_>>()
                .join(" + ")
        })
        .collect::<Vec<_>>();
    format!(
        "**{}**: {}",
        cell(&pipeline.label()),
        if steps.is_empty() {
            "no Worker or check step".to_owned()
        } else {
            steps.join(" → ")
        }
    )
}

/// The Findings cell: counts by severity (`6 major, 1 minor`), `none` when the review ran and
/// its complete rounds found nothing, `unknown` when it ran but a round has no complete finding
/// set, `gate failed` when a check failed and the review did not run, `not run` when it has not
/// run, `—` for a Task without a review and `unknown` for a collected one; then
/// `; N reviewer(s) failed` when a reviewer's Attempt failed.
fn findings_cell(task: &TaskReportEntryV3) -> String {
    let Some(findings) = &task.findings else {
        return if task.collected { UNKNOWN } else { "—" }.into();
    };
    let counts = [
        (findings.blocker, "blocker"),
        (findings.major, "major"),
        (findings.minor, "minor"),
    ]
    .into_iter()
    .map(|(n, severity)| n.map(|n| (n, severity)))
    .collect::<Option<Vec<_>>>();
    let mut text = if findings.gate_failed {
        "gate failed".to_owned()
    } else if !findings.review_ran {
        "not run".to_owned()
    } else {
        match counts {
            None => UNKNOWN.to_owned(),
            Some(counts) => {
                let counts = counts
                    .into_iter()
                    .filter(|(n, _)| *n > 0)
                    .map(|(n, severity)| format!("{n} {severity}"))
                    .collect::<Vec<_>>();
                if counts.is_empty() {
                    "none".to_owned()
                } else {
                    counts.join(", ")
                }
            }
        }
    };
    if findings.failed_reviewers > 0 {
        text.push_str(&format!(
            "; {} {} failed",
            findings.failed_reviewers,
            plural(findings.failed_reviewers, "reviewer", "reviewers")
        ));
    }
    text
}

/// The round's `<summary>` after `Round N · `: its Task, runs, wall time and failed Attempts.
fn details_summary(task: &TaskReportEntryV3) -> String {
    let mut summary = format!(
        "{}: {} {}, {} wall",
        task.task_id,
        task.runs,
        plural(task.runs, "run", "runs"),
        duration(task.wall_ms)
    );
    if let Some(attempts) = &task.attempts {
        if attempts.failed == 0 {
            summary.push_str(", no failed Attempt");
        } else {
            let classes = attempts
                .failures
                .iter()
                .map(|f| format!("{} {}", f.attempts, f.class.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            summary.push_str(&format!(
                ", {} failed {} ({classes}; {} tokens)",
                attempts.failed,
                plural(attempts.failed, "Attempt", "Attempts"),
                thousands(attempts.failed_tokens.get())
            ));
        }
        // Name why usage is unknown, so `(+N unknown)` is never read as a free Attempt.
        if attempts.unknown_usage > 0 {
            let causes = attempts
                .unknown_usage_causes
                .iter()
                .map(|u| {
                    if u.attempts == attempts.unknown_usage {
                        u.cause.label().to_owned()
                    } else {
                        format!("{} {}", u.attempts, u.cause.label())
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            summary.push_str(&format!(
                ", {} {} usage unknown ({causes})",
                attempts.unknown_usage,
                plural(attempts.unknown_usage, "Attempt's", "Attempts'")
            ));
        }
    } else if task.collected_unknown_usage > 0 {
        // A collected Task kept the count but not the causes.
        summary.push_str(&format!(
            ", {} {} usage unknown",
            task.collected_unknown_usage,
            plural(task.collected_unknown_usage, "Attempt's", "Attempts'")
        ));
    }
    summary
}

fn worker_label(worker: Option<&TaskReportWorkerV1>) -> String {
    match worker {
        None => "-".into(),
        Some(TaskReportWorkerV1::Command {}) => "command".into(),
        Some(TaskReportWorkerV1::Model {
            provider_kind,
            model,
            effort,
        }) => format!("{provider_kind} {model}/{effort}"),
    }
}

fn plural(n: u64, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

fn failed_suffix(failed: Option<u64>) -> String {
    match failed {
        Some(0) => String::new(),
        Some(n) => format!(" ({n} failed)"),
        None => format!(" ({UNKNOWN} failed)"),
    }
}

fn attempts_cell(total: Option<u64>, failed: Option<u64>) -> String {
    match total {
        Some(total) => format!("{total}{}", failed_suffix(failed)),
        None => UNKNOWN.into(),
    }
}

/// A duration as a person reads it: `850ms`, `3.2s`, `4m 05s`, `1h 02m`. Truncated, never
/// rounded up.
fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{}.{}s", ms / 1_000, ms % 1_000 / 100),
        60_000..3_600_000 => format!("{}m {:02}s", ms / 60_000, ms % 60_000 / 1_000),
        _ => format!("{}h {:02}m", ms / 3_600_000, ms % 3_600_000 / 60_000),
    }
}

/// A Tokens cell: the charged total, then `(+N unknown)` when N Attempts reported no usage and
/// were charged zero (ADR-0143), so the total never reads as their spend.
fn tokens_cell(charged: u128, unknown: u64) -> String {
    if unknown == 0 {
        thousands(charged)
    } else {
        format!("{} (+{unknown} unknown)", thousands(charged))
    }
}

/// A token count as a person reads it, with thousands separators: `205,295`. The JSON
/// document keeps the exact decimal text.
fn thousands(n: u128) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// One cell of recorded data: ASCII without controls, and nothing that ends a cell or opens
/// markup. A backslash and a pipe are written as character references, so neither a `|` nor a
/// backslash before one can end the cell, in a table or in the `<summary>` line.
fn cell(value: &str) -> String {
    preview::text(value)
        .replace('\\', "&#92;")
        .replace('|', "&#124;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A table row of recorded values, each sanitized.
fn row(cells: impl IntoIterator<Item = String>) -> String {
    raw_row(cells.into_iter().map(|c| cell(&c)))
}

/// A table row of cells the caller already made safe: sanitized recorded values beside the
/// renderer's own text, such as the `—` of a Task without a review.
fn raw_row(cells: impl IntoIterator<Item = String>) -> String {
    format!("| {} |", cells.into_iter().collect::<Vec<_>>().join(" | "))
}

#[test]
fn receipt_requires_assessment_for_the_same_context_subject_round_and_snapshot() {
    use af_contracts::task::execution::{TASK_INVOCATION_V1, TaskInvocationV1};
    use af_contracts::task::pipeline::ReceiptOutcomeV1;
    use af_contracts::task::repair::TaskRepairClaimV1;
    use af_contracts::task::review::{
        ClaimVerificationV1, RepairScopeV1, ReviewConclusionV1, VerificationContinuationV1,
    };
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let cas = crate::providers::open_task_cas(dir.path().join("cas")).unwrap();
    let task_revision_id = cas.put_json(&json!("task revision")).unwrap();
    let plan_id = cas.put_json(&json!("plan")).unwrap();
    let previous_subject_id = cas.put_json(&json!("previous subject")).unwrap();
    let current_subject_id = cas.put_json(&json!("current subject")).unwrap();
    let candidate = cas.put_json(&json!("candidate snapshot")).unwrap();
    let policy_id = cas.put_json(&json!("policy")).unwrap();
    let check_receipt_id = cas.put_json(&json!("check receipt")).unwrap();
    let continuation_id = cas.put_json(&json!("continuation")).unwrap();
    let view_pos = cas.put_json(&json!("view pos")).unwrap();
    let view_neg = cas.put_json(&json!("view neg")).unwrap();
    let view_inc = cas.put_json(&json!("view inc")).unwrap();
    let attestation_id = cas.put_json(&json!("attestation")).unwrap();
    let receipt_id = cas.put_json(&json!("verification receipt")).unwrap();
    let other = cas.put_json(&json!("unrelated identity")).unwrap();
    let producer = af_contracts::Producer::KernelOperation {
        run_id: af_store::store::task::task_run_id("repair-cli").unwrap(),
        node_id: None,
        operation_id: "receipt-regression".into(),
    };
    let put = |kind, payload| {
        cas.put_artifact(kind, producer.clone(), vec![], None, payload)
            .unwrap()
            .0
    };
    let invocation = TaskInvocationV1 {
        plan_id: plan_id.clone(),
        node: "root.nodes.reduce".into(),
        inputs: BTreeMap::new(),
    };
    let first_set = FindingSetV1 {
        subject_id: previous_subject_id.clone(),
        round: 1,
        prior_finding_set_id: other.clone(),
        reducer_version: af_contracts::finding_set::FINDING_REDUCER_VERSION_V2.into(),
        identity_policy: "fixture".into(),
        selected_report_ids: vec![],
        relation_ids: vec![],
        resolution_ids: vec![],
        findings: ["fixed", "negative", "inconclusive"]
            .into_iter()
            .map(|id| FindingSetEntryV1 {
                finding_id: id.into(),
                status: "open".into(),
                severity: Severity::Major,
                effective_severity: None,
                scope: "in".into(),
                file: Some("src.rs".into()),
                line: Some(1),
                location_unrecorded: false,
                title: "Original claim".into(),
                body: "The claim was reported in Round 1".into(),
                fix: None,
                confidence: None,
                source: "bugs".into(),
                last_seen_round: 1,
                report_ids: vec![],
            })
            .collect(),
    };
    let first_set_id = put(af_contracts::contract::FINDING_SET_V1, json!(first_set));
    let finding_set = FindingSetV1 {
        round: 2,
        prior_finding_set_id: first_set_id.clone(),
        ..first_set
    };
    let finding_set_id = put(af_contracts::contract::FINDING_SET_V1, json!(finding_set));
    let round = TaskReviewRoundV1 {
        invocation: invocation.clone(),
        policy_id: policy_id.clone(),
        subject_id: previous_subject_id.clone(),
        snapshot_id: other.clone(),
        round: 2,
        outcome: ReceiptOutcomeV1::Failed,
        conclusion: ReviewConclusionV1::ChangesRequested,
        selected_results: BTreeMap::from([("bugs".into(), other.clone())]),
        missing_reviewers: BTreeSet::new(),
        finding_set_id: Some(finding_set_id.clone()),
        demand_set_id: Some(other.clone()),
    };
    let round_report_id = put(TASK_REVIEW_ROUND_V1, json!(round));
    let prior_history_id = put(
        REVIEW_HISTORY_V1,
        json!(ReviewHistoryV1::Recorded {
            lineage_id: other.clone(),
            subject_id: previous_subject_id.clone(),
            finding_set_id,
            demand_set_id: other.clone(),
            round_report_id: round_report_id.clone(),
        }),
    );
    let continuation = VerificationContinuationV1 {
        task_revision_id,
        plan_id,
        prior_history_id,
        previous_subject_id,
        current_subject_id: current_subject_id.clone(),
        current_snapshot_id: candidate.clone(),
        policy_id,
        claims: BTreeMap::from([
            ("fixed".into(), view_pos.clone()),
            ("negative".into(), view_neg.clone()),
            ("inconclusive".into(), view_inc.clone()),
        ]),
    };
    let assessment = RepairAssessmentV1 {
        continuation_id: continuation_id.clone(),
        current_subject_id,
        current_snapshot_id: candidate.clone(),
        check_receipt_id,
        scope: RepairScopeV1::TargetedFixes,
        claims: BTreeMap::from([
            (
                "fixed".into(),
                ClaimVerificationV1 {
                    expected_view_id: view_pos,
                    attestation_id: attestation_id.clone(),
                    receipt_id: receipt_id.clone(),
                    outcome: VerificationOutcomeV1::Positive,
                },
            ),
            (
                "negative".into(),
                ClaimVerificationV1 {
                    expected_view_id: view_neg,
                    attestation_id: attestation_id.clone(),
                    receipt_id: receipt_id.clone(),
                    outcome: VerificationOutcomeV1::Negative,
                },
            ),
            (
                "inconclusive".into(),
                ClaimVerificationV1 {
                    expected_view_id: view_inc,
                    attestation_id,
                    receipt_id,
                    outcome: VerificationOutcomeV1::Inconclusive,
                },
            ),
        ]),
    };
    let publish = |assessment: &RepairAssessmentV1, subject_snapshot: Option<&str>| {
        cas.put_artifact(
            REPAIR_ASSESSMENT_V1,
            producer.clone(),
            Vec::new(),
            subject_snapshot.map(str::to_owned),
            serde_json::to_value(assessment).unwrap(),
        )
        .unwrap()
        .0
    };
    let proof_for = |assessment: &RepairAssessmentV1, subject_snapshot: Option<&str>| {
        repair_assessment_proof(
            &cas,
            &publish(assessment, subject_snapshot),
            &continuation_id,
            &continuation,
            finding_set.clone(),
        )
    };
    let proofs = vec![proof_for(&assessment, Some(&candidate)).unwrap()];
    let [fixed, negative, inconclusive] = finding_set.findings.as_slice() else {
        unreachable!()
    };
    assert!(repair_verified(&proofs, &candidate, fixed));
    assert!(!repair_verified(&proofs, &candidate, negative));
    assert!(!repair_verified(&proofs, &candidate, inconclusive));
    assert!(!repair_verified(&proofs, &other, fixed));
    let mut rediscovered = fixed.clone();
    rediscovered.last_seen_round = 3;
    assert!(!repair_verified(&proofs, &candidate, &rediscovered));

    let context = TaskRepairContextV1 {
        invocation: invocation.clone(),
        continuation_id: continuation_id.clone(),
        continuation: continuation.clone(),
        subject: af_contracts::SubjectV1::diff(&candidate, &other, &other),
        previous_snapshot_id: round.snapshot_id.clone(),
        claims: continuation
            .claims
            .iter()
            .map(|(id, view)| {
                (
                    id.clone(),
                    TaskRepairClaimV1 {
                        original_view_id: other.clone(),
                        current_view_id: view.clone(),
                        file: "src.rs".into(),
                        line: Some(1),
                        title: "Original claim".into(),
                        body: "Original claim body".into(),
                        remedy: "Repair the claim".into(),
                        attestation_id: other.clone(),
                        attestation: af_contracts::ChangeAttestationV1 {
                            finding_id: id.clone(),
                            expected_finding_view_id: view.clone(),
                            subject_id: continuation.current_subject_id.clone(),
                            change_set_id: Some(other.clone()),
                            changed_regions: vec![af_contracts::ChangedRegionV1 {
                                path: "src.rs".into(),
                                start_line: None,
                                end_line: None,
                            }],
                            actor: "af/attest-fixes".into(),
                            reason: "Sealed repair diff".into(),
                            evidence_ids: vec![other.clone()],
                        },
                    },
                )
            })
            .collect(),
    };
    context.validate().unwrap();
    let context_id = put(TASK_REPAIR_CONTEXT_V1, json!(context));
    let invocation_id = put(
        TASK_INVOCATION_V1,
        json!(TaskInvocationV1 {
            inputs: BTreeMap::from([(
                "repair".into(),
                ArtifactInputV1 {
                    artifact_type: TASK_REPAIR_CONTEXT_V1.into(),
                    cardinality: af_contracts::PortCardinality::One,
                    artifact_ids: vec![context_id],
                    snapshot_id: Some(candidate.clone()),
                },
            )]),
            ..invocation
        }),
    );
    let first_round = TaskReviewRoundV1 {
        round: 1,
        finding_set_id: Some(first_set_id),
        ..round.clone()
    };
    let mut evidence = ReportEvidence {
        round_ids: vec![
            put(TASK_REVIEW_ROUND_V1, json!(first_round)),
            round_report_id,
        ],
        repair_outputs: vec![(publish(&assessment, Some(&candidate)), invocation_id)],
    };
    let rounds = [first_round, round];
    assert_eq!(
        unresolved(&cas, &evidence, &rounds, true, Some(&candidate)).unwrap(),
        [Some(0), Some(2), Some(0)]
    );
    // The assessment must use the exact published Round, even on the same Subject.
    evidence.round_ids[1] = other.clone();
    assert_eq!(
        unresolved(&cas, &evidence, &rounds, true, Some(&candidate)).unwrap(),
        [Some(0), Some(3), Some(0)]
    );

    let mut proof = proof_for(&assessment, Some(&candidate)).unwrap();
    proof.finding_set.findings.retain(|entry| entry != fixed);
    assert!(!repair_verified(&[proof], &candidate, fixed));

    // Stale envelope snapshot or mismatched continuation/subject must be rejected.
    assert!(proof_for(&assessment, Some(&other)).is_none());
    assert!(proof_for(&assessment, None).is_none());

    let mut wrong_continuation = assessment.clone();
    wrong_continuation.continuation_id = other.clone();
    assert!(proof_for(&wrong_continuation, Some(&candidate)).is_none());

    let mut wrong_subject = assessment.clone();
    wrong_subject.current_subject_id = other.clone();
    assert!(proof_for(&wrong_subject, Some(&candidate)).is_none());

    // A TaskFixReceipt alone (without RepairAssessmentV1) does not produce a proof.
    let (fix_receipt_id, _) = cas
        .put_artifact(
            af_contracts::task::repair::TASK_FIX_RECEIPT_V1,
            producer,
            Vec::new(),
            Some(candidate),
            json!({}),
        )
        .unwrap();
    assert!(
        repair_assessment_proof(
            &cas,
            &fix_receipt_id,
            &continuation_id,
            &continuation,
            finding_set,
        )
        .is_none()
    );
}

#[cfg(test)]
mod tests;
