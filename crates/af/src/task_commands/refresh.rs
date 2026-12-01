//! Explicit source observation followed by one fenced revision/plan barrier. No Worker runs.
use super::*;
use af_contracts::task::source::*;
use af_pipeline_config::task::selection::SelectionDecision;
use std::sync::Mutex;

struct CapturedSource {
    requirements: ArtifactEnvelope,
    capture_id: String,
    capture: TaskSourceCaptureV1,
    file_id: String,
    file: TaskFile,
}

fn original(cas: &Cas, revision: &TaskRevisionV1) -> Result<CapturedSource, String> {
    let input = revision
        .inputs
        .get("requirements")
        .ok_or("Task has no issue requirements")?;
    if input.artifact_ids.len() != 1 || input.artifact_type != "af/Requirements@1" {
        return Err("Task has no single issue requirements artifact".into());
    }
    let requirements: ArtifactEnvelope = serde_json::from_value(
        cas.get_json(&input.artifact_ids[0])
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    validate_envelope(&requirements)?;
    let mut captures = Vec::new();
    let mut files = Vec::new();
    for id in &requirements.input_artifacts {
        if cas
            .get_json(id)
            .ok()
            .is_some_and(|v| v["type"] == TASK_SOURCE_CAPTURE_V1)
        {
            let capture: TaskSourceCaptureV1 = artifact(cas, id, TASK_SOURCE_CAPTURE_V1)?;
            capture.validate()?;
            captures.push((id.clone(), capture));
        } else {
            let bytes = cas
                .get_bounded(id, 16 * 1024 * 1024)
                .map_err(|e| e.to_string())?;
            let file: TaskFile = parse(Path::new("task.json"), &bytes)
                .or_else(|_| parse(Path::new("task.toml"), &bytes))?;
            if file.schema != "af.task-file/1" || file.issue.is_none() {
                return Err("Task has no captured issue directive".into());
            }
            files.push((id.clone(), file));
        }
    }
    if captures.len() != 1 || files.len() != 1 {
        return Err("Refresh requires one captured Task definition and issue source".into());
    }
    let (capture_id, capture) = captures.pop().unwrap();
    let (file_id, file) = files.pop().unwrap();
    Ok(CapturedSource {
        requirements,
        capture_id,
        capture,
        file_id,
        file,
    })
}

fn same_observation(a: &TaskSourceCaptureV1, b: &TaskSourceCaptureV1) -> bool {
    a.adapter == b.adapter
        && a.external_id == b.external_id
        && a.external_key == b.external_key
        // Jira's updated timestamp also changes for unselected fields. Selected values
        // and normalized text, not that timestamp, determine whether the plan is stale.
        && (a.adapter == TaskSourceAdapterV1::JiraCloud || a.source_revision == b.source_revision)
        && a.fields == b.fields
        && (a.adapter != TaskSourceAdapterV1::JiraCloud || a.locator == b.locator)
}

pub(crate) fn refresh(
    id: &str,
    source_file: Option<&Path>,
    source_bindings: Option<&Path>,
    inspect: &crate::cli::TaskInspectArgs,
) -> Result<i32, String> {
    let (repo, state) = state_path(&inspect.repo, inspect.state.as_deref())?;
    super::require_store(&state)?;
    let cas =
        crate::providers::open_existing_task_cas(state.join("cas")).map_err(|e| e.to_string())?;
    let mut store = EventStore::open(state.join("events.sqlite")).map_err(|e| e.to_string())?;
    let before = store
        .task_projection(&cas, id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| task_not_found(&state, id))?;
    let placement = crate::cluster::placement::recorded(&cas, &before.revision)?;
    if before.lease_until_unix_ms() > clock()? {
        return Err("Task has an active writer; refresh later".into());
    }
    if before.deliveries.last().is_some_and(|(_, delivery)| {
        delivery.status == af_contracts::task::delivery::TaskDeliveryStatusV1::Prepared
    }) {
        return Err("Resolve the pending local delivery before refreshing its Task".into());
    }
    let original = original(&cas, &before.revision)?;
    let authority: RunAuthority = serde_json::from_value(
        cas.get_json(&before.revision.authority.policy_id)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    // Check captured authority before any external read; model identity restoration is kept
    // under the renewable lease below because it can involve bounded adapter subprocesses.
    let base = restore_compiler(&cas, &before.revision.authority.policy_id, &authority)?;
    let requirements: NormalizedRequirementsV1 =
        serde_json::from_value(original.requirements.payload.clone()).map_err(|e| e.to_string())?;
    requirements.validate()?;
    let fresh = issue::capture_fresh(
        &cas,
        &repo,
        original.file.issue.as_ref().unwrap(),
        source_bindings,
        source_file,
        requirements.specification,
        &original.capture,
    )?;
    let capture: TaskSourceCaptureV1 = artifact(&cas, &fresh.capture_id, TASK_SOURCE_CAPTURE_V1)?;
    let current = store
        .task_projection(&cas, id)
        .map_err(|e| e.to_string())?
        .ok_or("Unknown Task")?;
    if current.revision_id != before.revision_id || current.lease_until_unix_ms() > clock()? {
        return Err(
            "Task changed or acquired a writer during source capture; refresh again".into(),
        );
    }
    // Whitespace and unselected response fields alone do not invalidate an exact plan.
    if same_observation(&original.capture, &capture) {
        return present_noting(&cas, &store, id, inspect.json, true);
    }
    let mut refs: Vec<_> = original
        .requirements
        .input_artifacts
        .into_iter()
        .filter(|r| r != &original.capture_id)
        .collect();
    refs.push(fresh.capture_id.clone());
    let requirements_id = cas
        .put_artifact(
            "af/Requirements@1",
            producer(),
            refs,
            None,
            serde_json::to_value(&fresh.requirements).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?
        .0;
    let mut revision = before.revision.clone();
    revision.revision = revision
        .revision
        .checked_add(1)
        .ok_or("Task revision overflow")?;
    revision.previous_revision_id = Some(before.revision_id.clone());
    revision.goal = format!("{}\n\n{}", original.file.goal, fresh.requirements.text);
    revision
        .inputs
        .get_mut("requirements")
        .unwrap()
        .artifact_ids = vec![requirements_id];
    revision.provenance.adapter_id = cas
        .put_json(&json!({"schema":TASK_FILE_ADAPTER_V1,
        "source_file_id":original.file_id,"source_capture_id":fresh.capture_id}))
        .map_err(|e| e.to_string())?;
    // Only the requirements artifact is replaced. Every other record the provenance carried that
    // no port carries — the `af/TaskInputBindings@1` record of a bound Task above all — survives
    // the new revision, and the Store's refresh validator derives the same list (ADR-0117).
    let provenance = af_store::store::task::revision_provenance_inputs(&cas, &revision);
    revision.provenance.input_artifact_ids = provenance;
    revision.validate()?;
    let lease = store
        .take_task_lease(&cas, id, &format!("cli-{}", std::process::id()), 15_000)
        .map_err(|e| e.to_string())?;
    let mut refused: Option<Refusal> = None;
    let outcome = {
        let locked = Mutex::new(&mut store);
        af_runtime::task::lease::with_heartbeat(&locked, &cas, &lease, || {
            let state = {
                let mut store = locked.lock().expect("Task Store");
                let state = store
                    .task_projection(&cas, id)
                    .map_err(|e| e.to_string())?
                    .ok_or("Unknown Task")?;
                if state.revision_id != before.revision_id {
                    return Err("Task revision changed before refresh acquired its lease".into());
                }
                store
                    .recover_task_attempts(&cas, &lease)
                    .map_err(|e| e.to_string())?;
                store
                    .task_projection(&cas, id)
                    .map_err(|e| e.to_string())?
                    .ok_or("Unknown Task")?
            };
            let compiler = planning::restore(&cas, &state, &authority)?;
            let capacity = state.execution.as_ref().map_or_else(
                || state.revision.limits.clone(),
                |e| e.budget.remaining_limits(),
            );
            let now = clock()?;
            let wall_ms = capacity.deadline_unix_ms.saturating_sub(now);
            let assessment = selection::assess(
                &cas,
                &authority,
                &compiler,
                revision,
                Some(&capacity),
                selection::PlanClock { now, wall_ms },
            )?;
            let (compiler, revision_id, plan_id, waiting) = match assessment {
                selection::SelectionAssessment::Prepared(
                    selection::PreparedSelection::Selected(selected),
                ) => {
                    if let Some(placement) = &placement {
                        crate::cluster::placement::validate_steps(placement, &selected.graph)?;
                    }
                    let plan_id = planning::persist_plan(&cas, &selected.plan)?;
                    (selected.compiler, selected.revision_id, Some(plan_id), None)
                }
                selection::SelectionAssessment::Prepared(
                    selection::PreparedSelection::Generation {
                        revision,
                        revision_id,
                    },
                ) => {
                    if placement.is_some() {
                        return Err(
                            "Cluster Tasks require a captured implementation Pipeline".into()
                        );
                    }
                    match planning::prepare_bootstrap(
                        &cas,
                        &authority,
                        base.clone(),
                        *revision,
                        revision_id.clone(),
                    ) {
                        Ok(selected) => {
                            let resources = selected.compiler.compiled_resources(
                                &selected.graph,
                                &capacity,
                                clock()?,
                            )?;
                            if resources.is_empty() {
                                let plan_id = planning::persist_plan(&cas, &selected.plan)?;
                                (selected.compiler, selected.revision_id, Some(plan_id), None)
                            } else {
                                eprintln!(
                                    "Refreshed source needs planning capacity: {}",
                                    resources.join("; ")
                                );
                                (
                                    selected.compiler,
                                    selected.revision_id,
                                    None,
                                    Some(TaskWaitingReasonV1::NeedsResources),
                                )
                            }
                        }
                        Err(reason) => {
                            eprintln!("Refreshed source needs planning prerequisites: {reason}");
                            (
                                base,
                                revision_id,
                                None,
                                Some(TaskWaitingReasonV1::NeedsHuman),
                            )
                        }
                    }
                }
                selection::SelectionAssessment::Refused {
                    revision,
                    revision_id,
                    decision,
                    view,
                    ..
                } => {
                    debug_assert_eq!(revision.task_id, id);
                    // Why the refreshed source has no plan, said once the refresh is recorded.
                    refused = Some(Refusal {
                        sentence: selection::refusal_summary(&decision, &view),
                        decision: serde_json::to_value(&decision)
                            .ok()
                            .and_then(|value| value["kind"].as_str().map(str::to_owned))
                            .unwrap_or_default(),
                    });
                    let reason = match decision {
                        SelectionDecision::Infeasible {} => TaskWaitingReasonV1::NeedsResources,
                        SelectionDecision::NeedsFacts { .. } => TaskWaitingReasonV1::NeedsInput,
                        _ => TaskWaitingReasonV1::NeedsHuman,
                    };
                    (compiler, revision_id, None, Some(reason))
                }
            };
            let developer = developer::host(&cas, &authority, None);
            let trusted = developer::DecisionAuthority {
                compiler: &compiler,
                developer: developer.as_ref(),
            };
            locked
                .lock()
                .expect("Task Store")
                .refresh_task_source(
                    &cas,
                    &lease,
                    &revision_id,
                    plan_id.as_deref(),
                    waiting,
                    &trusted,
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    };
    release(&cas, &mut store, &lease, outcome)?;
    match refused {
        Some(refusal) => present_refusal(&cas, &store, id, inspect.json, &refusal),
        None => present_noting(&cas, &store, id, inspect.json, true),
    }
}

/// A refreshed source no Pipeline can run now: the refusal's sentence and its selection
/// decision's kind.
struct Refusal {
    sentence: String,
    decision: String,
}

/// The refused refresh, recorded: its reason on stderr, then the Task as `present` shows it and
/// the state line. Under `--json`, when the Task now waits for a person (exit 4), the one
/// `af/error@2` document carrying that reason, its decision and the next command stands in for
/// the inspection.
fn present_refusal(
    cas: &Cas,
    store: &EventStore,
    id: &str,
    json: bool,
    refusal: &Refusal,
) -> Result<i32, String> {
    let sentence = preview::text(&format!(
        "the refreshed source of Task {id} cannot be planned now: {}",
        refusal.sentence
    ));
    if json {
        let Inspection { state, view, .. } = inspection(cas, store, id, true, None)?;
        let code = exit_code(&state, &view);
        if code != 0 {
            use crate::error_document::{Cause, Detail};
            let mut detail =
                Detail::new(Cause::RefreshRefused).with("decision", refusal.decision.clone());
            detail.next_action = view.state.next_action.clone();
            let document =
                crate::error_document::document("af task", &sentence, code, Some(&detail));
            println!("{document}");
            eprintln!("af task refresh: {sentence}");
            Presented::new(id, code, &view).note(code);
            return Ok(code);
        }
    }
    eprintln!("af task refresh: {sentence}");
    present_noting(cas, store, id, json, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_source_issue::{SourceControl, SourceError, TaskSource, jira::*};
    use std::{
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    struct Recorded(serde_json::Value);
    impl JiraTransport for Recorded {
        fn get_issue(
            &self,
            _: &JiraSelector,
            _: &SourceControl<'_>,
        ) -> Result<HttpResponse, SourceError> {
            Ok(HttpResponse {
                status: 200,
                body: serde_json::to_vec(&self.0).unwrap(),
            })
        }
    }

    #[test]
    fn jira_timestamp_only_refresh_preserves_the_selected_observation() {
        let root = tempfile::tempdir().unwrap();
        let cas = Cas::open(root.path()).unwrap();
        let cancelled = AtomicBool::new(false);
        let control = SourceControl {
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: &cancelled,
        };
        let selector = JiraSelector {
            site: "example.atlassian.net".into(),
            key: "AF-42".into(),
            acceptance_fields: vec!["customfield_1".into()],
        };
        let response = json!({"id":"10042","key":"AF-42","fields":{
            "summary":"Implement the captured requirement", "description":"Keep the source contract.",
            "updated":"2026-09-12T10:00:00Z", "customfield_1":"Preserve required checks.", "status":"open"}});
        let capture = |response| {
            let transport = Recorded(response);
            let data = JiraSource {
                selector: &selector,
                transport: &transport,
            }
            .read(&control)
            .unwrap();
            (data.capture(&cas).unwrap(), data.issue.requirements(None))
        };
        let (original, requirements) = capture(response.clone());
        let original_bytes = serde_json::to_vec(&original).unwrap();
        let mut timestamp_only = response.clone();
        timestamp_only["fields"]["updated"] = json!("2026-09-13T12:00:00Z");
        timestamp_only["fields"]["status"] = json!("in progress");
        let (fresh, unchanged_requirements) = capture(timestamp_only);
        assert_ne!(original.raw_source_id, fresh.raw_source_id);
        assert_ne!(original.source_revision, fresh.source_revision);
        assert_eq!(original.fields, fresh.fields);
        assert_eq!(requirements, unchanged_requirements);
        assert!(same_observation(&original, &fresh));
        for field in ["summary", "description", "customfield_1"] {
            let mut changed = response.clone();
            changed["fields"][field] = json!("A changed selected obligation.");
            let (changed, _) = capture(changed);
            assert_eq!(original.source_revision, changed.source_revision);
            assert!(!same_observation(&original, &changed));
        }
        for key in ["external_id", "external_key", "locator"] {
            let mut changed = serde_json::to_value(&fresh).unwrap();
            changed[key] = json!(format!("changed-{}", changed[key].as_str().unwrap()));
            assert!(!same_observation(
                &original,
                &serde_json::from_value(changed).unwrap()
            ));
        }
        let mut local_original = original.clone();
        local_original.adapter = TaskSourceAdapterV1::LocalIssue;
        let mut local_fresh = local_original.clone();
        local_fresh.source_revision = fresh.source_revision;
        assert!(!same_observation(&local_original, &local_fresh));
        assert!(!same_observation(&original, &local_original));
        assert_eq!(serde_json::to_vec(&original).unwrap(), original_bytes);
    }
}
