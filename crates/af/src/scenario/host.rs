//! Concrete AF Task and machine Store adapters for the Scenario domain.
use crate::task_commands::{OpenedTask, TaskReadError, open_task_at, task_state_path};
use af_scenario::Host;
use af_scenario::adapter::{Settlement, TaskCancellation};
use af_scenario::contract::*;
use af_scenario::host::{FencedTaskCancellation, TaskCancellationObservation, TemplatePlanError};
use af_scenario::performance::{ProofRequest, Scope};
use af_scenario::template::Template;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub(crate) struct AfHost;

fn task_binding(target: &TaskTarget, intent_id: &str) -> Result<String> {
    hash(&(
        intent_id,
        &target.task_id,
        &target.plan_id,
        &target.revision_id,
    ))
}

fn pinned_task(task: &af_store::store::task::TaskProjection, target: &TaskTarget) -> bool {
    task.revision_id == target.revision_id
        && task.plan_id.as_ref() == Some(&target.plan_id)
        && task.revision.limits.tokens <= target.max_tokens
}

fn task_cancellation(
    opened: &OpenedTask,
    target: &TaskTarget,
    binding: &str,
) -> std::result::Result<Option<TaskCancellation>, TaskReadError> {
    let current = &opened.task;
    let Some((request, historical)) = crate::task_commands::runs::scenario_cancelled_lease(
        &opened.state,
        &opened.store,
        &opened.cas,
        current,
        binding,
    )?
    else {
        return Ok(None);
    };
    let stopped = historical.as_ref().unwrap_or(current);
    if !pinned_task(stopped, target) {
        return Ok(None);
    }
    let recent: BTreeMap<_, _> = current
        .execution
        .iter()
        .flat_map(|e| e.attempt_accounting())
        .map(|a| (a.attempt_id.clone(), a))
        .collect();
    let mut charged = stopped
        .execution
        .as_ref()
        .map_or(0, |e| e.budget.committed_tokens());
    let mut unknown_usage = historical.is_none()
        && current.lease_held_at(af_scenario::runtime::now().map_err(TaskReadError::Refused)?);
    // Later accounting can resolve these Attempts by ID, even after a manual resume.
    for attempt in stopped
        .execution
        .iter()
        .flat_map(|e| e.attempt_accounting())
    {
        let latest = recent.get(&attempt.attempt_id).unwrap_or(&attempt);
        charged += latest.charged_tokens.saturating_sub(attempt.charged_tokens);
        unknown_usage |=
            latest.unknown_usage.is_some() || (latest.started && latest.settled_unix_ms.is_none());
    }
    Ok(Some(TaskCancellation {
        evidence: format!(
            "Operator cancelled Task {} (plan {}, revision {}, run {}, writer {}, epoch {})",
            target.task_id,
            target.plan_id,
            target.revision_id,
            request.run,
            request.writer,
            request.epoch
        ),
        charged_tokens: u64::try_from(charged)
            .map_err(|_| TaskReadError::Refused("Native charge overflow".into()))?,
        unknown_usage,
    }))
}

fn checked_task(
    target: &TaskTarget,
    state: PathBuf,
    binding: &str,
) -> std::result::Result<(OpenedTask, Option<TaskCancellation>), TaskReadError> {
    let opened = match open_task_at(&target.task_id, state.clone()) {
        Err(TaskReadError::Missing(why))
            if crate::task_commands::runs::scenario_has_recorded_writer(
                &state,
                &target.task_id,
                binding,
            )? =>
        {
            return Err(TaskReadError::Unavailable(format!(
                "{why}; the bound writer has a recorder but no readable Task log"
            )));
        }
        result => result?,
    };
    let stop = task_cancellation(&opened, target, binding)?;
    if stop.is_none() && !pinned_task(&opened.task, target) {
        return Err(TaskReadError::Refused(
            "Pinned Task revision, plan or budget changed".into(),
        ));
    }
    Ok((opened, stop))
}

fn observe_task(
    result: std::result::Result<(OpenedTask, Option<TaskCancellation>), TaskReadError>,
) -> Result<TaskCancellationObservation> {
    match result {
        Ok((_, stop)) => Ok(TaskCancellationObservation::Observed(stop)),
        Err(TaskReadError::Missing(why)) => Ok(TaskCancellationObservation::Missing(why)),
        Err(TaskReadError::Unavailable(why)) => Ok(TaskCancellationObservation::Unavailable(why)),
        Err(TaskReadError::Refused(why)) => Err(why),
    }
}

fn unavailable_task(target: &TaskTarget, why: String) -> String {
    format!(
        "Task {} cancellation observation unavailable: {why}",
        target.task_id
    )
}

pub(crate) fn accepted_task_output(
    opened: &crate::task_commands::OpenedTask,
    receipt: &TaskReceipt,
    port: &str,
) -> Result<af_contracts::ArtifactEnvelope> {
    let (result, _) = opened.view()?;
    require(
        opened.task.revision_id == receipt.revision_id
            && opened.task.plan_id.as_ref() == Some(&receipt.plan_id)
            && matches!(&opened.task.phase, af_contracts::task::TaskPhaseV1::Finished { result_id }
            if result_id == &receipt.result_id)
            && result.as_ref() == Some(&receipt.result),
        "Projection is not the exact accepted native Task result",
    )?;
    Datum::Task(receipt.clone()).validate()?;
    let output = receipt
        .result
        .outputs
        .get(port)
        .ok_or("Projected output absent")?;
    require(
        output.artifact_type == af_contracts::ci_health::DIAGNOSIS_TYPE
            && output.cardinality == af_contracts::PortCardinality::One
            && output.artifact_ids.len() == 1
            && output.snapshot_id.is_none(),
        "Projection requires one admitted diagnosis",
    )?;
    let envelope = opened
        .cas
        .get_artifact(&output.artifact_ids[0])
        .map_err(|e| e.to_string())?;
    require(
        envelope.artifact_type == af_contracts::ci_health::DIAGNOSIS_TYPE
            && envelope.subject_snapshot_id.is_none(),
        "Diagnosis envelope type differs",
    )?;
    af_store::ci_health::validate_diagnosis(
        &opened.cas,
        &envelope.payload,
        &opened.task.revision.inputs,
    )?;
    Ok(envelope)
}

impl Host for AfHost {
    fn preflight_implementation_template(
        &self,
        template: &Template,
        expected: &BTreeMap<String, af_scenario::implementation::ModelBinding>,
    ) -> Result<()> {
        crate::task_commands::scenario_template::preflight_implementation(template, expected)
    }
    fn preflight_implementation_adapter(
        &self,
        adapter: &Adapter,
        scope: &af_scenario::implementation::Scope,
    ) -> af_scenario::implementation::PreflightResult {
        require(
            digest(&af_scenario::store::read(&adapter.executable, MAX_BYTES)?) == adapter.digest,
            "Startup adapter executable changed",
        )?;
        let scope_id = hash(scope)?;
        let bytes = serde_json::to_vec(&serde_json::json!({"schema":"af/implementation-startup-preflight@2", "scope_id":scope_id, "scope":scope})).map_err(|e| e.to_string())?;
        let mut command = std::process::Command::new(&adapter.executable);
        command.current_dir(
            adapter
                .executable
                .parent()
                .ok_or("Startup adapter location missing")?,
        );
        let result = af_process::run_supervised_captured_bounded(
            &mut command,
            Some(bytes),
            Duration::from_millis(adapter.max_wall_ms),
            af_process::ExitPolicy::KillDescendants,
            None,
            adapter.max_output_bytes as usize,
        );
        require(
            result.status.as_ref().is_ok_and(|status| status.success()),
            "Startup adapter failed without a typed prerequisite receipt",
        )?;
        let response: serde_json::Value = serde_json::from_slice(&result.stdout)
            .map_err(|_| "Invalid startup adapter receipt")?;
        if response.get("schema").and_then(|s| s.as_str())
            == Some("af/implementation-startup-failure@1")
        {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Failure {
                schema: String,
                scope_id: String,
                kind: String,
            }
            let failure: Failure =
                serde_json::from_value(response).map_err(|_| "Invalid startup failure receipt")?;
            require(
                failure.schema == "af/implementation-startup-failure@1"
                    && failure.scope_id == scope_id,
                "Startup failure scope differs",
            )?;
            use af_scenario::implementation::PreflightError;
            return Err(match failure.kind.as_str() {
                "transport" => {
                    PreflightError::Transport("read-only prerequisite unavailable".into())
                }
                "credentials" => {
                    PreflightError::Credentials("confirmed adapter credential refusal".into())
                }
                "refused" => PreflightError::Refused("Startup adapter prerequisite refused".into()),
                _ => return Err("Invalid startup failure kind".into()),
            });
        }
        require(
            response
                == serde_json::json!({"schema":"af/implementation-startup-ready@2", "scope_id":scope_id}),
            "Startup adapter scope differs",
        ).map_err(Into::into)
    }

    fn check_repair(
        &self,
        template: &Template,
        outcome: &af_scenario::task_outcome::TaskOutcome,
    ) -> Result<()> {
        crate::task_commands::scenario_template::check_repair(template, outcome)
    }
    fn run_task(
        &self,
        target: &TaskTarget,
        intent_id: &str,
        timeout_ms: u64,
        cancellation: &AtomicBool,
    ) -> Result<Settlement> {
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("scenario-before-task-admission")?;
        let binding = task_binding(target, intent_id)?;
        let checked = || {
            let (_, state) = task_state_path(&target.repo, Some(&target.state))?;
            checked_task(target, state, &binding)
        };
        let refused = |error| match error {
            TaskReadError::Unavailable(why) => {
                Ok(Settlement::Uncertain(unavailable_task(target, why)))
            }
            error => Err(error.into_diagnostic()),
        };
        let (task, stop) = match checked() {
            Ok(bound) => bound,
            Err(error) => return refused(error),
        };
        if let Some(stop) = stop {
            return Ok(Settlement::TaskCancelled(stop));
        }
        if !matches!(
            task.task.phase,
            af_contracts::task::TaskPhaseV1::Finished { .. }
        ) {
            drop(task);
            let mut command =
                std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            command
                .args([
                    "task",
                    "run",
                    &target.task_id,
                    "--confirm-plan",
                    &target.plan_id,
                    "--quiet",
                    "--json",
                    "--repo",
                ])
                .arg(&target.repo)
                .arg("--state")
                .arg(&target.state)
                .env(crate::task_commands::runs::SCENARIO_BINDING_ENV, &binding);
            let capture = af_process::run_supervised_captured_bounded(
                &mut command,
                None,
                Duration::from_millis(timeout_ms),
                af_process::ExitPolicy::KillDescendants,
                Some(cancellation),
                1_048_576,
            );
            // The Task Store, never exit status or stdout, supplies completion and acceptance.
            // A lost child is resumed under the same Task revision and its own recovery rules.
            let _ = capture;
        }
        let (task, stop) = match checked() {
            Ok(bound) => bound,
            Err(error) => return refused(error),
        };
        if let Some(stop) = stop {
            return Ok(Settlement::TaskCancelled(stop));
        }
        let (result, view) = task.view()?;
        let Some(result) = result else {
            return Ok(Settlement::Waiting(format!(
                "Task {} has no terminal result: {:?}, {:?}, {:?}",
                target.task_id, view.state.phase, view.state.outcome, view.state.cause
            )));
        };
        let charged_tokens = task.task.execution.as_ref().map_or(Ok(0), |e| {
            u64::try_from(e.budget.committed_tokens()).map_err(|_| "Task charge exceeds u64")
        })?;
        let unknown_usage = task.task.execution.as_ref().is_some_and(|e| {
            e.attempt_accounting()
                .iter()
                .any(|a| a.unknown_usage.is_some())
        });
        let af_contracts::task::TaskPhaseV1::Finished { result_id } = &task.task.phase else {
            return Err("Task result lacks durable completion".into());
        };
        let receipt = TaskReceipt {
            task_id: target.task_id.clone(),
            plan_id: target.plan_id.clone(),
            revision_id: target.revision_id.clone(),
            result_id: result_id.clone(),
            charged_tokens,
            result,
        };
        let outcome = crate::task_commands::scenario_template::terminal_outcome(
            &task,
            receipt,
            unknown_usage,
        )?;
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("scenario-before-task-settlement")?;
        Ok(Settlement::TaskTerminal(Box::new(outcome)))
    }

    fn check_run_dispatch(&self, state: &Path, run: &af_scenario::state::Run) -> Result<()> {
        super::backlog::check_dispatch(state, run)
    }

    fn run_backlog_action(
        &self,
        run: &af_scenario::state::Run,
        dispatch: &af_scenario::state::Dispatch,
        grant: &Grant,
        cancellation: &AtomicBool,
    ) -> Result<Option<String>> {
        crate::task_commands::scenario_portable::run_backlog_action(
            run,
            dispatch,
            grant,
            cancellation,
        )
    }

    fn run_report_collection(
        &self,
        run: &af_scenario::state::Run,
        dispatch: &af_scenario::state::Dispatch,
        grant: &Grant,
        cancellation: &AtomicBool,
    ) -> Result<Option<String>> {
        crate::report::run_action(run, dispatch, grant, cancellation)
    }

    fn run_ci_diagnosis(
        &self,
        target: &TaskTarget,
        intent_id: &str,
        timeout_ms: u64,
        cancellation: &AtomicBool,
    ) -> Result<Settlement> {
        use af_scenario::ci_diagnosis::{Provenance, Record, Refusal, SCHEMA, unknown};
        // Native Task admission, recovery, cancellation and accounting are unchanged. Only a
        // durable answered/refused diagnosis is converted into a reporting observation.
        let settlement = self.run_task(target, intent_id, timeout_ms, cancellation)?;
        let (charged_tokens, unknown_usage, accepted) = match &settlement {
            Settlement::TaskTerminal(outcome) => {
                outcome.validate()?;
                (
                    outcome.receipt.charged_tokens,
                    outcome.unknown_usage,
                    outcome.accepted(),
                )
            }
            Settlement::TaskDone {
                outputs,
                unknown_usage,
            } => {
                let Some(Datum::Task(receipt)) = outputs.get("result") else {
                    return Err("Native diagnosis lacks Task receipt".into());
                };
                (receipt.charged_tokens, *unknown_usage, true)
            }
            Settlement::TaskFailed {
                charged_tokens,
                unknown_usage,
                ..
            } => (*charged_tokens, *unknown_usage, false),
            _ => return Ok(settlement),
        };
        let opened =
            crate::task_commands::open_task(&target.task_id, &target.repo, Some(&target.state))?;
        require(
            opened.task.revision_id == target.revision_id
                && opened.task.plan_id.as_deref() == Some(&target.plan_id),
            "Native diagnosis Task identity changed",
        )?;
        let (snapshot_id, snapshot, selection) =
            af_store::ci_health::validate_selection(&opened.cas, &opened.task.revision.inputs)?;
        let af_contracts::task::TaskPhaseV1::Finished { result_id } = &opened.task.phase else {
            return Err("Native diagnosis lacks durable Task completion".into());
        };
        let (result, _) = opened.view()?;
        let receipt = TaskReceipt {
            task_id: target.task_id.clone(),
            plan_id: target.plan_id.clone(),
            revision_id: target.revision_id.clone(),
            result_id: result_id.clone(),
            charged_tokens,
            result: result.ok_or("Native diagnosis result disappeared")?,
        };
        let (diagnosis, provenance) = if accepted {
            let artifact = self.task_output(target, &receipt, "diagnosis")?;
            let diagnosis = af_store::ci_health::validate_diagnosis(
                &opened.cas,
                &artifact.payload,
                &opened.task.revision.inputs,
            )?;
            let output = af_scenario::task_output::Record {
                schema: "af/scenario-task-output-field@1".into(),
                task_id: receipt.task_id.clone(),
                plan_id: receipt.plan_id.clone(),
                revision_id: receipt.revision_id.clone(),
                result_id: receipt.result_id.clone(),
                port: "diagnosis".into(),
                artifact_id: artifact.artifact_id.clone(),
                artifact,
            };
            (
                diagnosis,
                Provenance::Accepted {
                    output: Box::new(output),
                },
            )
        } else {
            let mut refusals = Vec::new();
            if let Some(execution) = &opened.task.execution {
                for attempt in execution.attempt_accounting() {
                    let node = execution
                        .graph
                        .nodes
                        .get(&attempt.reservation.node)
                        .ok_or("Native refusal Attempt has no compiled node")?;
                    let diagnosis_node = matches!(
                        &node.operator,
                        af_graph::task::CompiledOperator::Primitive {
                            operator: af_contracts::task::pipeline::TaskOperatorV1::Worker { .. }
                                | af_contracts::task::pipeline::TaskOperatorV1::StructuredAccept { .. },
                            ..
                        }
                    ) && node
                        .contract
                        .outputs
                        .values()
                        .any(|p| p.artifact_type == af_contracts::ci_health::DIAGNOSIS_TYPE);
                    if !diagnosis_node {
                        continue;
                    }
                    if let Some(af_contracts::task::execution::TaskAttemptResultV1::Failed {
                        diagnostic_id,
                        ..
                    }) = attempt.result
                    {
                        let diagnostic = opened
                            .cas
                            .get_json(&diagnostic_id)
                            .map_err(|e| e.to_string())?;
                        // Wall, environment and cancellation failures keep their original lifecycle.
                        if diagnostic.get("cause").is_some() {
                            return Ok(settlement);
                        }
                        require(
                            diagnostic.get("schema").and_then(|v| v.as_str())
                                == Some("af.task-diagnostic/1"),
                            "Invalid native refusal diagnostic",
                        )?;
                        let error = diagnostic
                            .get("error")
                            .and_then(|v| v.as_str())
                            .ok_or("Native refusal diagnostic omitted its error")?;
                        refusals.push(Refusal {
                            attempt_id: attempt.attempt_id,
                            diagnostic_id,
                            error_prefix: error.chars().take(2048).collect(),
                        });
                    }
                }
            }
            if refusals.is_empty() {
                return Ok(settlement);
            }
            (
                unknown(&snapshot_id, &selection),
                Provenance::DeterministicRefusal { refusals },
            )
        };
        diagnosis.validate_against(&snapshot_id, &snapshot)?;
        let record = Record {
            schema: SCHEMA.into(),
            receipt,
            snapshot_id,
            selection,
            diagnosis,
            provenance,
        };
        record.target(target)?;
        let observation = record.observation(&snapshot.repository)?;
        Ok(Settlement::CiDiagnosisDone {
            outputs: BTreeMap::from([("result".into(), Datum::Observation(observation))]),
            charged_tokens,
            unknown_usage,
        })
    }

    fn task_output(
        &self,
        target: &TaskTarget,
        receipt: &TaskReceipt,
        port: &str,
    ) -> Result<af_contracts::ArtifactEnvelope> {
        let opened =
            crate::task_commands::open_task(&target.task_id, &target.repo, Some(&target.state))?;
        accepted_task_output(&opened, receipt, port)
    }

    fn active_task_run(&self, target: &TaskTarget) -> Option<u64> {
        let opened =
            crate::task_commands::open_task(&target.task_id, &target.repo, Some(&target.state))
                .ok()?;
        if opened.task.plan_id.as_deref() != Some(&target.plan_id)
            || opened.task.revision_id != target.revision_id
            || opened.task.lease_until_unix_ms() <= af_scenario::runtime::now().ok()?
        {
            return None;
        }
        crate::task_commands::runs::records(&opened.state, &target.task_id)
            .into_iter()
            .rev()
            .find(|r| r.writer == opened.task.lease_writer())
            .map(|r| r.run)
    }
    fn task_charge(&self, target: &TaskTarget) -> Result<Option<(u64, bool)>> {
        let Ok(opened) =
            crate::task_commands::open_task(&target.task_id, &target.repo, Some(&target.state))
        else {
            return Ok(None);
        };
        if opened.task.revision_id != target.revision_id
            || opened.task.plan_id.as_ref() != Some(&target.plan_id)
        {
            return Ok(None);
        }
        if opened.view().is_ok_and(|(result, _)| result.is_some()) {
            let actual = opened.task.execution.as_ref().map_or(Ok(0), |e| {
                u64::try_from(e.budget.committed_tokens()).map_err(|_| "Native charge overflow")
            })?;
            let unknown = opened.task.execution.as_ref().is_some_and(|e| {
                e.attempt_accounting()
                    .iter()
                    .any(|a| a.unknown_usage.is_some())
            });
            return Ok(Some((actual, unknown)));
        }
        Ok(None)
    }
    fn task_cancellation(
        &self,
        target: &TaskTarget,
        intent_id: &str,
    ) -> Result<TaskCancellationObservation> {
        let binding = task_binding(target, intent_id)?;
        let observation = observe_task(
            task_state_path(&target.repo, Some(&target.state))
                .and_then(|(_, state)| checked_task(target, state, &binding)),
        )?;
        #[cfg(debug_assertions)]
        if matches!(&observation, TaskCancellationObservation::Observed(_)) {
            crate::task_commands::runs::observation_barrier(
                "scenario-after-task-cancellation-read",
            )?;
        }
        Ok(observation)
    }
    fn task_cancellation_for_settlement(
        &self,
        target: &TaskTarget,
        intent_id: &str,
    ) -> Result<FencedTaskCancellation> {
        let unavailable = |why| {
            Ok((
                TaskCancellationObservation::Unavailable(unavailable_task(target, why)),
                None,
            ))
        };
        let (_, state) = match task_state_path(&target.repo, Some(&target.state)) {
            Ok(paths) => paths,
            Err(TaskReadError::Unavailable(why)) => return unavailable(why),
            Err(error) => return Err(error.into_diagnostic()),
        };
        let hold = match crate::storage::hold_running(&state) {
            Ok(hold) => hold,
            Err(why) => return unavailable(why),
        };
        let guard = match crate::task_commands::runs::lock_cancellation(&state) {
            Ok(guard) => guard,
            Err(why) => return unavailable(why),
        };
        let binding = task_binding(target, intent_id)?;
        let observation = observe_task(checked_task(target, state, &binding))?;
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("scenario-task-cancellation-fenced")?;
        let observation = match observation {
            TaskCancellationObservation::Unavailable(why) => {
                TaskCancellationObservation::Unavailable(unavailable_task(target, why))
            }
            observed => observed,
        };
        Ok((observation, Some(Box::new((guard, hold)))))
    }
    fn cancel_task_run(&self, target: &TaskTarget, expected: u64) -> Result<()> {
        crate::task_commands::runs::cancel_recorded_run(
            &target.task_id,
            &target.repo,
            &target.state,
            expected,
        )
        .map(|_| ())
    }
    fn validate_template(
        &self,
        document: &serde_json::Value,
        bindings: Option<&serde_json::Value>,
        maximum: u64,
    ) -> Result<()> {
        crate::task_commands::scenario_template::validate_document(document, bindings, maximum)
    }
    fn check_predecessor(
        &self,
        template: &Template,
        receipt: &TaskReceipt,
        input: &str,
        port: &str,
        artifact_type: &str,
    ) -> Result<()> {
        crate::task_commands::scenario_template::check_predecessor(
            template,
            receipt,
            input,
            port,
            artifact_type,
        )
    }
    fn check_experiment_source(
        &self,
        template: &Template,
        source: &TaskReceipt,
        port: &str,
        revision: &str,
    ) -> Result<()> {
        crate::task_commands::scenario_template::check_experiment_source(
            template, source, port, revision,
        )
    }
    fn plan_template(
        &self,
        template: &Template,
        document: serde_json::Value,
        started_unix_ms: u64,
        performance: bool,
        predecessors: &BTreeMap<String, (TaskReceipt, String)>,
    ) -> std::result::Result<TaskTarget, TemplatePlanError> {
        crate::task_commands::scenario_template::plan(
            template,
            document,
            started_unix_ms,
            performance,
            predecessors,
        )
    }
    fn validate_implementation_proof(
        &self,
        request: &af_scenario::adapter::Request,
        run: &af_scenario::state::Run,
        scope: &af_scenario::implementation::Scope,
    ) -> Result<()> {
        crate::task_commands::candidate::implementation::proof(request, run, scope).map(|_| ())
    }
    fn validate_performance_proof(&self, request: &ProofRequest, scope: &Scope) -> Result<()> {
        crate::task_commands::candidate::performance::proof(request, &scope.repo, &scope.task_state)
            .map(|_| ())
    }
    fn default_store_path(&self) -> Result<PathBuf> {
        Ok(crate::xdg_state_root()?.join("af/scenarios"))
    }
    fn resolve_path(&self, path: &Path) -> Result<PathBuf> {
        crate::resolve_filesystem_path(path)
    }
    fn prepare_store(&self, path: &Path) -> Result<()> {
        crate::storage::owned::prepare(path, true)
    }
    fn private_dir(&self, path: &Path) -> Result<()> {
        crate::storage::owned::private_dir(path)
    }
    fn register_store(&self, path: &Path) {
        crate::storage::registry::record(path, crate::storage::registry::StoreKind::Task);
    }
    fn hold_store(&self, path: &Path) -> Result<Box<dyn Send>> {
        crate::storage::hold_running(path).map(|guard| Box::new(guard) as Box<dyn Send>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_template_host_keeps_the_task_file_parser_and_binding_refusals() {
        let document = json!({"schema":"af.task-file/1","task_id":"placeholder","kind":"implement","goal":"Complete the supplied optimization goal","pipeline":{"name":"fixture/implementation","fallback":"refuse"},"strategy":"small","verification":"evaluation","limits":{"tokens":20,"max_attempts":1,"wall_ms":60000,"verification":{"tokens":5,"attempts":1,"wall_ms":10000}}});
        AfHost.validate_template(&document, None, 20).unwrap();
        // Preserve the native half of the moved fixture tests at the application boundary.
        for bytes in [
            include_str!("../../../../fixtures/scenarios/fresh-task-loop.json"),
            include_str!("../../../../fixtures/scenarios/performance-candidate.json"),
            include_str!("../../../../fixtures/scenarios/performance-no-worthwhile.json"),
        ] {
            let bundle: Bundle = serde_json::from_str(bytes).unwrap();
            bundle.validate(&AfHost).unwrap();
        }

        let mut invalid = document.clone();
        invalid["unknown_native_field"] = true.into();
        assert!(
            AfHost
                .validate_template(&invalid, None, 20)
                .unwrap_err()
                .contains("unknown_native_field")
        );
        assert!(
            AfHost
                .validate_template(&document, None, 21)
                .unwrap_err()
                .contains("exact token limit")
        );
        let bindings =
            json!({"schema":"af.task-bindings/0","packages":{},"slots":{},"providers":{}});
        assert!(
            AfHost
                .validate_template(&document, Some(&bindings), 20)
                .unwrap_err()
                .contains("af.task-bindings/1")
        );
    }
}
