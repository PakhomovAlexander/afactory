//! Native execution for an authenticated direct Task package.

use super::*;
use af_contracts::task::gate_decision::GateChoice;
use af_contracts::task::pipeline::{ReceiptOutcomeV1, TaskOperatorV1};
use af_contracts::task::verification::{TASK_CHECK_RECEIPT_V2, TaskCheckReceiptV2};
use af_graph::task::CompiledOperator;
use af_runtime::task::{DirectTaskStage, EffectFence};

use crate::cluster::{direct_task, scenario::Attachment};
use af_contracts::task::cluster_placement::ClusterTaskPlacementV1;
use af_scenario::contract::TaskTarget;

pub(super) fn confirm_plan(
    cas: &Cas,
    store: &mut EventStore,
    state: &Path,
    id: &str,
    expected: &str,
    placement: ClusterTaskPlacementV1,
    parent: Option<&Attachment>,
) -> Result<direct_task::Status, String> {
    let plan: ExecutionPlan = artifact(cas, expected, EXECUTION_PLAN_V6)?;
    if plan.preparation.is_some() || plan.requires_developer_approval() {
        return Err("Cluster confirmation requires a captured static execution plan".into());
    }
    let graph = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
    gate_node(&graph)?;
    let owner = domain::task_owner(&state.join("events.sqlite"), id)?;
    let require_ready = |current: &TaskProjection| -> Result<(), String> {
        if current.plan_id.as_deref() != Some(expected)
            || current.revision_id != plan.task_revision_id
            || !matches!(current.phase, TaskPhaseV1::Ready {})
            || current.plan_decision(expected).is_some()
        {
            return Err("Cluster confirmation requires the current ready static Task plan".into());
        }
        Ok(())
    };
    let lease = recovery::take_lease_checked(
        cas,
        store,
        id,
        &format!("cluster-confirm-{}", writer_pid()),
        |_, current| require_ready(current),
    )?;
    let outcome = (|| {
        let current = store
            .task_projection(cas, id)
            .map_err(|e| e.to_string())?
            .ok_or("Unknown Task")?;
        require_ready(&current)?;
        let input = crate::cluster::direct_task::pack_input(cas, store, id, expected)?;
        crate::cluster::direct_task::confirm(
            &current,
            owner,
            &plan,
            placement,
            &graph,
            &input.path(),
            parent,
        )
    })();
    release(cas, store, &lease, outcome)
}

pub(crate) fn confirm_scenario_child(
    target: &TaskTarget,
    context: &str,
    parent: &Attachment,
) -> Result<direct_task::Status, String> {
    let (_, state) = state_path(&target.repo, Some(&target.state))?;
    require_store(&state)?;
    let cas =
        crate::providers::open_existing_task_cas(state.join("cas")).map_err(|e| e.to_string())?;
    let mut store = EventStore::open(state.join("events.sqlite")).map_err(|e| e.to_string())?;
    let task = store
        .task_projection(&cas, &target.task_id)
        .map_err(|e| e.to_string())?
        .ok_or("Missing pinned child Task")?;
    if task.revision_id != target.revision_id {
        return Err("Child Task revision differs from the Scenario pin".into());
    }
    let placement = crate::cluster::placement::recorded(&cas, &task.revision)?
        .ok_or("Child Task has no direct cluster placement")?;
    crate::cluster::placement::require_context(&placement, context)?;
    confirm_plan(
        &cas,
        &mut store,
        &state,
        &target.task_id,
        &target.plan_id,
        placement,
        Some(parent),
    )
}

pub(crate) fn gate_node(graph: &CompiledTask) -> Result<&str, String> {
    let mut gates = graph.nodes.iter().filter_map(|(name, node)| {
        if let CompiledOperator::Primitive {
            operator:
                TaskOperatorV1::Check {
                    checks,
                    remote_checks,
                },
            ..
        } = &node.operator
        {
            Some((name.as_str(), checks, remote_checks))
        } else {
            None
        }
    });
    let (gate, checks, remote) = gates
        .next()
        .ok_or("Direct cluster execution requires a local Gate")?;
    if checks.is_empty()
        || !remote.is_empty()
        || gates.next().is_some()
        || !graph.owned_children.is_empty()
        || !graph.experimental_slots.is_empty()
    {
        return Err(
            "Direct cluster execution requires a static Pipeline with one named local Gate".into(),
        );
    }
    Ok(gate)
}

pub(crate) struct Identity<'a> {
    pub task: &'a str,
    pub owner: &'a str,
    pub plan: &'a str,
    pub revision: &'a str,
}

pub(crate) struct Handoff {
    pub snapshot: String,
    pub receipt: Option<(String, bool)>,
}

impl Identity<'_> {
    pub fn checked(&self, cas: &Cas, store: &EventStore) -> Result<TaskProjection, String> {
        let projection = store
            .task_projection(cas, self.task)
            .map_err(|error| error.to_string())?
            .ok_or("The package omitted the confirmed Task")?;
        if projection.plan_id.as_deref() != Some(self.plan)
            || projection.revision_id != self.revision
            || domain::task_owner(
                &store.database_path().ok_or("Missing Task package Store")?,
                self.task,
            )? != self.owner
        {
            return Err("The package differs from the confirmed Task, plan or owner".into());
        }
        Ok(projection)
    }
}

fn gate_snapshot(projection: &TaskProjection, gate: &str) -> Result<String, String> {
    projection
        .execution
        .as_ref()
        .and_then(|execution| execution.invocations.get(gate))
        .and_then(|(_, invocation)| invocation.inputs.get("source"))
        .and_then(|source| source.snapshot_id.clone())
        .ok_or_else(|| "The native Task did not reach its Gate with a sealed source".to_owned())
}

pub(crate) fn read_candidate(
    cas: &Cas,
    store: &EventStore,
    identity: &Identity<'_>,
) -> Result<String, String> {
    let projection = identity.checked(cas, store)?;
    if !projection.admitted {
        return Err("The candidate did not admit the confirmed plan".into());
    }
    let plan: ExecutionPlan = artifact(cas, identity.plan, EXECUTION_PLAN_V6)?;
    let graph: CompiledTask = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
    gate_snapshot(&projection, gate_node(&graph)?)
}

enum DirectDomain {
    Code(Box<CodeTaskDomain>),
    Review(Box<ReviewTaskDomain>),
}

impl DirectDomain {
    fn as_domain(&self) -> &dyn TaskDomain {
        match self {
            Self::Code(domain) => domain.as_ref(),
            Self::Review(domain) => domain.as_ref(),
        }
    }

    fn result_from_execution(
        &self,
        cas: &Cas,
        projection: &TaskProjection,
        outcome: TaskExecutionV1,
    ) -> Result<TaskResultV1, String> {
        match self {
            Self::Code(domain) => domain.result_from_execution(cas, projection, outcome),
            Self::Review(domain) => domain.result_from_execution(cas, projection, outcome),
        }
    }
}

fn direct_profile(
    compiler: &TaskPlanCompiler,
    authority: &RunAuthority,
    revision: &TaskRevisionV1,
) -> Result<TaskKindProfile, String> {
    let verification = revision
        .acceptance
        .values()
        .any(|a| a.evidence_type == af_contracts::task::verification::REVIEWED_IMPLEMENTATION_V1)
        .then_some(FileVerification::Review)
        .or_else(|| {
            revision
                .acceptance
                .values()
                .any(|a| {
                    a.evidence_type
                        == af_contracts::task::verification::REPAIR_ALLOWED_IMPLEMENTATION_V1
                })
                .then_some(FileVerification::ReviewOrTargetedFixes)
        });
    let profile = selected_profile(compiler, authority, &revision.kind, verification)?;
    if !matches!(
        profile,
        TaskKindProfile::Implementation
            | TaskKindProfile::ReviewedImplementation
            | TaskKindProfile::RepairAllowedImplementation
    ) {
        return Err("Direct execution requires the native implementation profile".into());
    }
    Ok(profile)
}

fn direct_domain(
    cas: &Cas,
    authority: &RunAuthority,
    profile: TaskKindProfile,
    graph: CompiledTask,
    state: &Path,
    repo: &Path,
) -> Result<DirectDomain, String> {
    if profile == TaskKindProfile::Implementation && authority.review_policy_id.is_none() {
        Ok(DirectDomain::Code(Box::new(
            domain::code_domain(cas, authority.code_policy_id()?, graph, state, repo)?
                .with_cache_source_resolver(crate::caches::resolve_kind),
        )))
    } else {
        let remote = domain::remote_checks(state, &graph)?;
        Ok(DirectDomain::Review(Box::new(
            ReviewTaskDomain::captured(
                cas,
                authority
                    .review_policy_id
                    .as_deref()
                    .ok_or("Review Task lost its captured policy")?,
                graph,
            )?
            .with_rust_toolchain_mapping(domain::rust_toolchain_mapping(repo)?)
            .with_task_build_cache_root(domain::build_cache_root()?)
            .with_remote_checks(remote)
            .with_review_task(false)
            .with_cache_source_resolver(crate::caches::resolve_kind),
        )))
    }
}

pub(crate) fn execute_stage(
    cas: &Cas,
    store: &mut EventStore,
    state: &Path,
    repo: &Path,
    identity: &Identity<'_>,
    expected_snapshot: Option<&str>,
    fence: EffectFence<'_>,
) -> Result<Handoff, String> {
    let projection = identity.checked(cas, store)?;
    let plan: ExecutionPlan = artifact(cas, identity.plan, EXECUTION_PLAN_V6)?;
    let graph: CompiledTask = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
    let gate = gate_node(&graph)?.to_owned();
    if let Some(snapshot) = expected_snapshot {
        if !projection.admitted || gate_snapshot(&projection, &gate)? != snapshot {
            return Err("The Gate input differs from the published candidate".into());
        }
    } else if projection.admitted {
        return Err("The compute package already admitted execution".into());
    }
    let authority: RunAuthority = serde_json::from_value(
        cas.get_json(&projection.revision.authority.policy_id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if authority.cluster_inputs.contains_key(identity.task) {
        return Err("Direct execution requires the native code implementation domain".into());
    }

    let mut compiler = planning::restore(cas, &projection, &authority)?;
    let building = expected_snapshot.is_some();
    let adapters = if building {
        // Recompile from the captured, non-secret settings. A builder never probes or
        // instantiates a model adapter. The only newly dispatchable native node is the Gate.
        bind_captured_settings(&mut compiler, &plan, &graph)?;
        BTreeMap::new()
    } else {
        bind_models(
            cas,
            &mut compiler,
            &authority,
            &projection.revision_id,
            &graph.calls["root"].pipeline,
        )?
    };
    let profile = direct_profile(&compiler, &authority, &projection.revision)?;
    let inner = direct_domain(cas, &authority, profile, graph.clone(), state, repo)?;
    let models = if building {
        BTreeMap::new()
    } else {
        model_bindings(&plan, &graph, &adapters)?
    };
    let model_domain = ProviderTaskDomain {
        graph: &graph,
        models: &models,
        inner: inner.as_domain(),
    };
    let env = domain::environment(cas, &authority, profile)?;
    let host = if building {
        CapturedTaskHost::capture_gate(
            cas,
            &compiler,
            &projection.revision,
            &plan,
            graph.clone(),
            env.as_ref(),
            inner.as_domain(),
        )?
    } else {
        CapturedTaskHost::capture_with_models(
            cas,
            &compiler,
            &projection.revision,
            &plan,
            graph.clone(),
            env.as_ref(),
            &model_domain,
            &models,
        )?
    };
    let host = host.with_activity(state, identity.task);
    let developer = developer::host(cas, &authority, None);
    let trusted = CapturedTaskAuthority::new(&compiler, &host, developer.as_ref());
    let stage = if building {
        DirectTaskStage::GateOnly(&gate)
    } else {
        DirectTaskStage::ComputeBefore(&gate)
    };
    let lease = recovery::take_cluster_lease_checked(
        cas,
        store,
        identity.task,
        &format!("cluster-{}", writer_pid()),
        |_, projection| {
            if projection.plan_id.as_deref() != Some(identity.plan) {
                return Err("The direct Task plan changed".into());
            }
            Ok(())
        },
    )?;
    let ran = (|| {
        if building {
            admit_checks(cas, &authority, inner.as_domain(), &projection.revision)?;
        } else {
            store
                .admit_task_plan(cas, &lease, &trusted)
                .map_err(|error| error.to_string())?;
        }
        let cancellation = std::sync::atomic::AtomicBool::new(false);
        let runtime = TaskRuntime::new(store, cas, lease.clone(), &trusted, &host)?
            .with_lease_timing(recovery::timing())
            .with_cancellation(&cancellation)
            .with_direct_stage(stage)
            .with_effect_fence(fence);
        crate::interrupt::note_task(lease.task_id());
        crate::interrupt::forwarding(&cancellation, || runtime.execute())?;
        crate::interrupt::check()?;
        if let Some(refusal) = runtime.execution_refusal() {
            return Err(refusal);
        }
        let current = runtime.projection()?;
        let snapshot = gate_snapshot(&current, &gate)?;
        let receipt = if building {
            let checks = CodeTaskDomain::captured(cas, authority.code_policy_id()?, graph.clone())?;
            Some(gate_receipt(
                cas,
                &current,
                &gate,
                &snapshot,
                identity.plan,
                &checks,
            )?)
        } else {
            None
        };
        drop(runtime);
        if building {
            store
                .wait_task(
                    cas,
                    &lease,
                    af_contracts::task::TaskWaitingReasonV1::NeedsHuman,
                )
                .map_err(|error| error.to_string())?;
        }
        Ok(Handoff { snapshot, receipt })
    })();
    release(cas, store, &lease, ran)
}

fn gate_receipt(
    cas: &Cas,
    projection: &TaskProjection,
    gate: &str,
    snapshot: &str,
    plan: &str,
    domain: &CodeTaskDomain,
) -> Result<(String, bool), String> {
    let output = projection
        .execution
        .as_ref()
        .and_then(|execution| execution.outputs.get(gate))
        .and_then(|(_, output)| output.outputs.get("result"))
        .ok_or("The native Gate emitted no selected result")?;
    let [id] = output.artifact_ids.as_slice() else {
        return Err("The native Gate must emit one exact receipt".into());
    };
    let check: TaskCheckReceiptV2 = artifact(cas, id, TASK_CHECK_RECEIPT_V2)?;
    let authority: RunAuthority = serde_json::from_value(
        cas.get_json(&projection.revision.authority.policy_id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if check.plan_id != plan
        || check.snapshot_id != snapshot
        || check.policy_id != authority.code_policy_id()?
    {
        return Err("Gate receipt differs from the bound plan, policy or candidate".into());
    }
    let passed = domain.check_receipt_outcome(cas, &check)? == ReceiptOutcomeV1::Passed;
    Ok((id.clone(), passed))
}

pub(crate) fn read_gate(
    cas: &Cas,
    store: &EventStore,
    identity: &Identity<'_>,
    snapshot: &str,
) -> Result<(String, bool), String> {
    let projection = identity.checked(cas, store)?;
    let plan: ExecutionPlan = artifact(cas, identity.plan, EXECUTION_PLAN_V6)?;
    let graph: CompiledTask = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
    let gate = gate_node(&graph)?.to_owned();
    let authority: RunAuthority = serde_json::from_value(
        cas.get_json(&projection.revision.authority.policy_id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let domain = CodeTaskDomain::captured(cas, authority.code_policy_id()?, graph)?;
    gate_receipt(cas, &projection, &gate, snapshot, identity.plan, &domain)
}

fn bind_captured_settings(
    compiler: &mut TaskPlanCompiler,
    plan: &ExecutionPlan,
    graph: &CompiledTask,
) -> Result<(), String> {
    for (slot, binding) in &plan.bindings {
        compiler.bind_worker(
            &graph.slots[slot].worker,
            AdmittedWorkerSettings {
                execution: binding.execution.clone(),
                invocation_policy_id: binding.invocation_policy_id.clone(),
            },
        )?;
    }
    Ok(())
}

/// Apply the authorized Decision before any remaining native operators can run.
pub(crate) fn finish_task(
    cas: &Cas,
    store: &mut EventStore,
    state: &Path,
    repo: &Path,
    identity: &Identity<'_>,
    (receipt, choice): (&str, GateChoice),
    direct: (DirectTaskStage<'_>, EffectFence<'_>),
) -> Result<(), String> {
    let projection = identity.checked(cas, store)?;
    if !matches!(
        projection.phase,
        TaskPhaseV1::Waiting {
            reason: af_contracts::task::TaskWaitingReasonV1::NeedsHuman
        }
    ) {
        return Err("The Gate package did not stop at the native Decision wait".into());
    }
    let plan: ExecutionPlan = artifact(cas, identity.plan, EXECUTION_PLAN_V6)?;
    let graph: CompiledTask = artifact(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
    let authority: RunAuthority = serde_json::from_value(
        cas.get_json(&projection.revision.authority.policy_id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let mut compiler = planning::restore(cas, &projection, &authority)?;
    let adapters = if choice == GateChoice::Accept {
        bind_models(
            cas,
            &mut compiler,
            &authority,
            &projection.revision_id,
            &graph.calls["root"].pipeline,
        )?
    } else {
        bind_captured_settings(&mut compiler, &plan, &graph)?;
        BTreeMap::new()
    };
    let models = if choice == GateChoice::Accept {
        model_bindings(&plan, &graph, &adapters)?
    } else {
        BTreeMap::new()
    };
    let profile = direct_profile(&compiler, &authority, &projection.revision)?;
    let inner = direct_domain(cas, &authority, profile, graph.clone(), state, repo)?;
    let model_domain = ProviderTaskDomain {
        graph: &graph,
        models: &models,
        inner: inner.as_domain(),
    };
    let env = domain::environment(cas, &authority, profile)?;
    let host = if choice == GateChoice::Accept {
        CapturedTaskHost::capture_with_models(
            cas,
            &compiler,
            &projection.revision,
            &plan,
            graph.clone(),
            env.as_ref(),
            &model_domain,
            &models,
        )?
    } else {
        CapturedTaskHost::capture_gate(
            cas,
            &compiler,
            &projection.revision,
            &plan,
            graph.clone(),
            env.as_ref(),
            inner.as_domain(),
        )?
    }
    .with_activity(state, identity.task);
    let developer = developer::host(cas, &authority, None);
    let trusted = CapturedTaskAuthority::new(&compiler, &host, developer.as_ref());
    let lease = recovery::take_cluster_lease_checked(
        cas,
        store,
        identity.task,
        &format!("cluster-{}", writer_pid()),
        |_, current| {
            if current.phase != projection.phase || current.plan_id != projection.plan_id {
                return Err("The native Decision wait changed".into());
            }
            Ok(())
        },
    )?;
    let ran = (|| {
        store
            .record_direct_gate_decision(cas, &lease, identity.task, receipt, choice, &trusted)
            .map_err(|error| error.to_string())?;
        if choice == GateChoice::Reject {
            let rejected = identity.checked(cas, store)?;
            return record_rejection(cas, store, &lease, &trusted, &inner, &rejected);
        }
        execute_with_stage(
            cas,
            store,
            &lease,
            &trusted,
            &host,
            &model_domain,
            authority.placement.as_ref(),
            Some(direct),
        )
    })();
    release(cas, store, &lease, ran)
}

fn record_rejection(
    cas: &Cas,
    store: &mut EventStore,
    lease: &TaskLease,
    authority: &CapturedTaskAuthority<'_>,
    domain: &DirectDomain,
    projection: &TaskProjection,
) -> Result<(), String> {
    use af_contracts::task::run_report::{
        TaskNodeOutcomeV1, TaskNodeReportV1, TaskRunReportV1, TaskSuppressionV1,
    };
    let execution = projection
        .execution
        .as_ref()
        .ok_or("Missing rejected Task execution")?;
    let report = TaskRunReportV1 {
        task_revision_id: projection.revision_id.clone(),
        plan_id: projection
            .plan_id
            .clone()
            .ok_or("Missing rejected Task plan")?,
        through_sequence: projection.next_sequence,
        nodes: execution
            .graph
            .order
            .iter()
            .map(|node| TaskNodeReportV1 {
                node: node.clone(),
                outcome: execution.outputs.get(node).map_or(
                    TaskNodeOutcomeV1::Suppressed {
                        reason: TaskSuppressionV1::BranchNotSelected,
                    },
                    |(id, _)| TaskNodeOutcomeV1::Completed {
                        output_id: id.clone(),
                    },
                ),
            })
            .collect(),
    };
    af_runtime::task::publish_run_report(cas, store, lease, report)?;
    let outcome = if execution.budget.breached() {
        TaskExecutionV1::Exhausted
    } else {
        TaskExecutionV1::Incomplete
    };
    let mut result = domain.result_from_execution(cas, projection, outcome)?;
    result.acceptance = TaskAcceptanceV1::Unsatisfied;
    result.domain_conclusion = "gate_rejected".into();
    let id = capture_native_result(cas, result)?;
    store
        .finish_task(cas, lease, &id, authority)
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) fn read_completion(
    cas: &Cas,
    store: &EventStore,
    identity: &Identity<'_>,
    choice: GateChoice,
    receipt: &str,
) -> Result<(String, String, bool), String> {
    let projection = identity.checked(cas, store)?;
    if !projection.gate_decision.as_ref().is_some_and(|decision| {
        decision.decision_id == identity.task
            && decision.receipt_id == receipt
            && decision.choice == choice
    }) {
        return Err("The completion omits the exact native Gate Decision".into());
    }
    let TaskPhaseV1::Finished { result_id } = projection.phase else {
        return Err("The native Task has no final acceptance".into());
    };
    let report = projection
        .run_reports
        .last()
        .ok_or("The native Task has no run report")?;
    let result: TaskResultV1 = artifact(cas, &result_id, TASK_RESULT_V1)?;
    Ok((
        result_id,
        report.clone(),
        result.acceptance == af_contracts::task::TaskAcceptanceV1::Satisfied,
    ))
}

pub(crate) struct ScenarioCompletion {
    pub outcome: af_scenario::task_outcome::TaskOutcome,
    pub outputs: BTreeMap<String, af_contracts::ArtifactEnvelope>,
}

pub(crate) fn scenario_outcome(
    state: PathBuf,
    cas: Cas,
    store: EventStore,
    identity: &Identity<'_>,
    completion: (&str, &str, bool),
    choice: GateChoice,
    receipt: &str,
) -> Result<ScenarioCompletion, String> {
    let (result_id, report_id, accepted) =
        read_completion(&cas, &store, identity, choice, receipt)?;
    if (result_id.as_str(), report_id.as_str(), accepted) != completion {
        return Err("Direct completion metadata differs from the native Task journal".into());
    }
    let task = identity.checked(&cas, &store)?;
    let result = artifact(&cas, &result_id, TASK_RESULT_V1)?;
    let execution = task
        .execution
        .as_ref()
        .ok_or("Missing native execution accounting")?;
    let charged_tokens =
        u64::try_from(execution.budget.committed_tokens()).map_err(|_| "Native charge overflow")?;
    let unknown_usage = execution
        .attempt_accounting()
        .iter()
        .any(|a| a.unknown_usage.is_some());
    let opened = OpenedTask {
        state,
        cas,
        store,
        task,
        view_artifacts: std::cell::RefCell::new(BTreeSet::new()),
        view_runs: std::cell::RefCell::new(BTreeMap::new()),
    };
    let outcome = scenario_template::terminal_outcome(
        &opened,
        af_scenario::contract::TaskReceipt {
            task_id: identity.task.into(),
            plan_id: identity.plan.into(),
            revision_id: identity.revision.into(),
            result_id,
            charged_tokens,
            result,
        },
        unknown_usage,
    )?;
    let mut outputs = BTreeMap::new();
    if outcome.accepted() {
        for (port, output) in &outcome.receipt.result.outputs {
            if output.artifact_type == af_contracts::ci_health::DIAGNOSIS_TYPE {
                outputs.insert(
                    port.clone(),
                    crate::scenario::host::accepted_task_output(&opened, &outcome.receipt, port)?,
                );
            }
        }
    }
    Ok(ScenarioCompletion { outcome, outputs })
}
