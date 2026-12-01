//! Pure compilation of reusable Task Pipelines. Registry entries come from captured trusted
//! packages; declarations in a Pipeline cannot invent an operator's interface or authority.

use std::collections::{BTreeMap, BTreeSet};

use af_attempt::task_budget::{NodeAllowance, OwnedNodeAllowance, TaskBudget};
use af_contracts::task::diff_subject::{DIFF_SUBJECT_PORT, DIFF_SUBJECT_V1};
use af_contracts::task::pipeline::{
    PipelineContractV1, PipelineDefinition, PipelinePortV1, PortAffinityV1, ReceiptOutcomeV1,
    TaskOperatorV1, ValueRefV1, WorkerSlotV1,
};
use af_contracts::task::{ArtifactInputV1, TaskRevisionV1};
use serde::{Deserialize, Serialize};

use crate::{Node, NodeKind, Pipeline, Planned, Port, PortContract, SnapshotAffinity};

/// The installed name of a check's remote form: `operator/check/remote/<name>`, present only
/// for a check the captured code policy declares with a `remote` table (ADR-0140).
pub const REMOTE_CHECK_SIGNATURE_PREFIX: &str = "operator/check/remote/";

/// Metadata authenticated by the package resolver. The key is the Worker package name, or
/// the installed operator name. Evidence is keyed by output and exact verifier policy ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorSignature {
    pub contract: PipelineContractV1,
    pub effects: BTreeSet<String>,
    pub evidence: BTreeMap<String, BTreeSet<String>>,
    /// Public output envelopes retain these exact input receipts. Runtime admission verifies
    /// that provenance; a Pipeline's covers declaration cannot create a retention guarantee.
    #[serde(default)]
    pub retains: BTreeMap<String, BTreeSet<String>>,
    pub roles: BTreeSet<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub worker_input_type: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub worker_output_type: Option<String>,
    /// The sole typed receipt port available to `when`. Ordinary artifacts cannot branch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub outcome_port: Option<String>,
    /// Inputs a Pipeline may leave unbound: the advisory reviewers of the captured review
    /// policy. A review reduce must still bind every other input, so a missing runtime result
    /// stays typed incomplete evidence; an advisory reviewer no node binds is simply not part of
    /// that Pipeline's review.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unbound_allowed: BTreeSet<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub attempt: Option<OperatorAttemptCost>,
}

/// A native Integration selects exact named results of its closed Round, including shard
/// results. Its candidates remain typed ports, never an opaque list or a rewritten DAG.
pub fn review_integration_signature(
    base: &OperatorSignature,
    targets: &BTreeSet<String>,
) -> Result<OperatorSignature, String> {
    let candidate = base
        .contract
        .inputs
        .values()
        .find(|p| p.artifact_type == "af/CandidateTree@1")
        .ok_or("Integration lacks its installed candidate contract")?
        .clone();
    let proposal = base
        .contract
        .inputs
        .values()
        .find(|p| p.artifact_type == af_contracts::task::native_review::TASK_REVIEW_PROPOSAL_V1)
        .ok_or("Integration lacks its installed declaration contract")?
        .clone();
    let mut signature = base.clone();
    signature
        .contract
        .inputs
        .retain(|name, _| matches!(name.as_str(), "source" | "review"));
    for target in targets {
        signature
            .contract
            .inputs
            .insert(format!("candidate_{target}"), candidate.clone());
        signature
            .contract
            .inputs
            .insert(format!("proposal_{target}"), proposal.clone());
    }
    signature.retains = BTreeMap::from([(
        "result".into(),
        signature.contract.inputs.keys().cloned().collect(),
    )]);
    signature.contract.validate()?;
    Ok(signature)
}

/// Opt-in implementation evaluation retains one current executable-review receipt.
/// Ordinary Worker contracts are unchanged.
fn validate_executable_review(signature: &OperatorSignature) -> Result<(), String> {
    use af_contracts::task::verification::{
        IMPLEMENTATION_EVALUATION_INPUT_V1, IMPLEMENTATION_TEST_EVIDENCE_V1,
    };
    let current = |p: &PipelinePortV1| {
        p.cardinality == af_contracts::PortCardinality::One
            && !p.optional
            && p.affinity
                == (PortAffinityV1::SameAs {
                    input: "source".into(),
                })
    };
    for (name, p) in &signature.contract.outputs {
        if p.artifact_type != IMPLEMENTATION_TEST_EVIDENCE_V1 {
            continue;
        }
        if signature.effects.contains("write-source")
            || !signature.effects.contains("execute-checks")
            || !current(p)
            || !signature
                .retains
                .get(name)
                .is_some_and(|inputs| inputs.contains("source") && inputs.contains("checks"))
        {
            return Err("Executable-review evidence requires immutable source, execute-checks and retained current source/checks".into());
        }
    }
    if signature.worker_input_type.as_deref() == Some(IMPLEMENTATION_EVALUATION_INPUT_V1)
        && !signature
            .contract
            .inputs
            .get("testing")
            .is_some_and(|p| p.artifact_type == IMPLEMENTATION_TEST_EVIDENCE_V1 && current(p))
    {
        return Err("ImplementationEvaluationInput requires one current testing port".into());
    }
    for (name, p) in &signature.contract.inputs {
        if p.artifact_type != IMPLEMENTATION_TEST_EVIDENCE_V1 {
            continue;
        }
        if !current(p)
            || signature.contract.outputs.iter().any(|(output, p)| {
                p.artifact_type == af_contracts::task::verification::TASK_EVALUATION_V1
                    && !signature
                        .retains
                        .get(output)
                        .is_some_and(|inputs| inputs.contains(name))
            })
        {
            return Err(
                "Executable-review evaluation requires current testing retained by evaluation"
                    .into(),
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorAttemptCost {
    pub tokens: u64,
    pub wall_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    pub node: String,
    pub port: String,
}

impl Address {
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.node, self.port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompiledOperator {
    RootInputs,
    Select,
    /// Installed host bootstrap, never a Pipeline-supplied operation. All listed slots use
    /// the same captured Provider capability and share this admission Attempt.
    ProviderAdmission {
        bindings: BTreeSet<String>,
    },
    Primitive {
        operator: TaskOperatorV1,
        signature: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledNode {
    pub operator: CompiledOperator,
    pub contract: PipelineContractV1,
    pub inputs: BTreeMap<String, Address>,
    pub conditions: Vec<CompiledCondition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledCondition {
    pub source: Address,
    pub outcome: ReceiptOutcomeV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledCall {
    pub pipeline: String,
    pub inputs: BTreeMap<String, Address>,
    pub outputs: BTreeMap<String, Address>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub coverage: BTreeMap<String, Address>,
    pub max_attempts: u32,
    pub max_parallel: u32,
}

/// Installed, captured authority for bounded data expansion. The owner coordinates without
/// an Attempt; registered children inherit this one operator, contract and allowance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedChildTemplateV1 {
    pub operator: CompiledOperator,
    pub contract: PipelineContractV1,
    pub allowance: NodeAllowance,
    pub max_children: u32,
    pub source_input: String,
    pub item_input: String,
    /// Child port to the exact already admitted parent port.
    pub inherited_inputs: BTreeMap<String, String>,
}

/// Captured preparation authority for a generated experimental closure.  Unlike an owned-child
/// template this does not supply an operator or allowance: those bytes arrive in a separately
/// approved child plan and are checked against the immutable slot before registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentalSlotTemplateV1 {
    pub slot_id: String,
    pub max_concurrency: u32,
}

/// One executable child in an approved experimental closure.  The invocation contains the
/// complete typed inputs; the compiled definition contains the exact Worker/operator binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentPlannedChildV1 {
    pub definition: CompiledNode,
    pub invocation: af_contracts::task::execution::TaskInvocationV1,
    pub allowance: NodeAllowance,
}

pub const EXPERIMENT_EXECUTION_PLAN_V3: &str = "af/ExperimentExecutionPlan@3";

/// Runtime form of the complete child closure.  It is deliberately separate from CompiledTask:
/// registering it never mutates the captured outer graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentExecutionPlanV3 {
    pub schema: String,
    pub parent_node: String,
    pub children: BTreeMap<String, ExperimentPlannedChildV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledTask {
    pub schema: String,
    pub nodes: BTreeMap<String, CompiledNode>,
    pub order: Vec<String>,
    pub inputs: BTreeMap<String, ArtifactInputV1>,
    pub outputs: BTreeMap<String, Address>,
    pub coverage: BTreeMap<String, Address>,
    pub calls: BTreeMap<String, CompiledCall>,
    pub slots: BTreeMap<String, WorkerSlotV1>,
    /// Every default whose contract constrained a replacement, including mapped child slots.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub replaced_workers: BTreeMap<String, BTreeSet<String>>,
    pub max_parallel: u32,
    pub allowances: BTreeMap<String, NodeAllowance>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owned_children: BTreeMap<String, OwnedChildTemplateV1>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experimental_slots: BTreeMap<String, ExperimentalSlotTemplateV1>,
    /// Aggregate caps for exact nodes or bounded child groups, charged by the common ledger.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub token_scopes: BTreeMap<String, af_attempt::task_budget::TaskTokenScope>,
}

/// The wall a fitted plan keeps beyond what its mandatory Attempts and verification reserve
/// need: the clock starts at admission, and the first reservation, which must still find the
/// whole reserve ahead of it, comes a moment after.
pub const FIT_WALL_START_MS: u64 = 5_000;
/// The one current compiled graph format, independent of optional capabilities.
pub use af_contracts::schema_versions::COMPILED_TASK_SCHEMA_V7;

fn provider_admission_port() -> PipelinePortV1 {
    PipelinePortV1 {
        artifact_type: af_contracts::task::provider::TASK_PROVIDER_ADMISSION_V6.into(),
        cardinality: af_contracts::PortCardinality::One,
        optional: false,
        affinity: PortAffinityV1::Unbound {},
        root_default: None,
        brief: None,
        covers: BTreeSet::new(),
    }
}

pub use af_contracts::schema_versions::COMPILED_TASK_V5;
pub use af_contracts::schema_versions::TASK_ENGINE_SCHEMA_V5;

pub fn compiled_task_producer() -> af_contracts::Producer {
    af_contracts::Producer::KernelOperation {
        run_id: "task-catalog-v1".into(),
        node_id: None,
        operation_id: "capture-package@1".into(),
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskEngineV5 {
    pub schema: String,
    pub binary_digest: String,
    pub version: String,
    pub graph: String,
}

impl TaskEngineV5 {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != TASK_ENGINE_SCHEMA_V5
            || self.graph != COMPILED_TASK_SCHEMA_V7
            || !af_contracts::is_digest(&self.binary_digest)
            || self.version != env!("CARGO_PKG_VERSION")
        {
            return Err("Invalid Task engine or retired compiled graph version".into());
        }
        Ok(())
    }
}

impl CompiledTask {
    /// Refuse retired graph formats before replay or execution (ADR-0145).
    pub fn validate_schema(&self) -> Result<(), String> {
        if self.schema != COMPILED_TASK_SCHEMA_V7 {
            return Err(format!(
                "Compiled Task graph is labelled {:?} but its shape is {}",
                self.schema, COMPILED_TASK_SCHEMA_V7
            ));
        }
        for node in self.nodes.values() {
            if matches!(node.operator, CompiledOperator::ProviderAdmission { .. })
                && (!node.contract.inputs.is_empty()
                    || !node.inputs.is_empty()
                    || !node.conditions.is_empty()
                    || node.contract.outputs.len() != 1
                    || node.contract.outputs.get("result") != Some(&provider_admission_port()))
            {
                return Err(
                    "ProviderAdmission requires one current, single, unbound result".into(),
                );
            }
        }
        self.native_integration_successors()?;
        Ok(())
    }

    /// Every native promotion has an explicit full successor route into acceptance.
    /// Actual publication is checked again against the admitted outputs at finish/replay.
    pub fn native_integration_successors(
        &self,
    ) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
        let is = |node: &CompiledNode, predicate: fn(&TaskOperatorV1) -> bool| matches!(&node.operator, CompiledOperator::Primitive { operator, .. } if predicate(operator));
        let commits: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, n)| is(n, |op| matches!(op, TaskOperatorV1::ReviewCommit {})))
            .collect();
        if commits.is_empty() {
            return Ok(BTreeMap::new());
        }
        // Follow only verdict-bearing evidence and canonical Round history. A Select's
        // condition, checks, source and unrelated dependencies grant no acceptance authority.
        let mut reachable = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut pending: Vec<_> = self.coverage.values().cloned().collect();
        // Verification may expose Review acceptance through its public Snapshot while goal
        // evidence occupies coverage (the same composition used by runtime assessment).
        if let Some(snapshot) = self.outputs.get("snapshot") {
            pending.push(snapshot.clone());
        }
        while let Some(address) = pending.pop() {
            if !seen.insert(address.clone()) {
                continue;
            }
            for origin in self.evidence_origins(&address)? {
                let node = &self.nodes[&origin.node];
                if is(node, |op| matches!(op, TaskOperatorV1::ReviewAccept {})) {
                    pending.extend(node.inputs.get("review").cloned());
                } else if is(node, |op| {
                    matches!(
                        op,
                        TaskOperatorV1::ReviewReduce {} | TaskOperatorV1::ReviewReduceShards { .. }
                    )
                }) && matches!(origin.port.as_str(), "result" | "history")
                {
                    reachable.insert(origin.node);
                    pending.extend(node.inputs.get("history").cloned());
                }
            }
        }
        let mut routes = BTreeMap::new();
        for (name, commit) in commits {
            let mut successors = BTreeSet::new();
            for (binder_name, binder) in &self.nodes {
                if !is(binder, |op| {
                    matches!(op, TaskOperatorV1::ReviewBindIntegrated {})
                }) || binder.inputs.get("integration")
                    != Some(&Address {
                        node: name.clone(),
                        port: "result".into(),
                    })
                    || binder.inputs.get("history")
                        != Some(&Address {
                            node: name.clone(),
                            port: "history".into(),
                        })
                    || binder.inputs.get("source") != commit.inputs.get("source")
                {
                    continue;
                }
                for (reducer_name, reducer) in &self.nodes {
                    if is(reducer, |op| {
                        matches!(
                            op,
                            TaskOperatorV1::ReviewReduce {}
                                | TaskOperatorV1::ReviewReduceShards { .. }
                        )
                    }) && reducer.inputs.get("subject")
                        == Some(&Address {
                            node: binder_name.clone(),
                            port: "subject".into(),
                        })
                        && reducer.inputs.get("source") == binder.inputs.get("source")
                        && reducer.inputs.get("history") == binder.inputs.get("history")
                        && reachable.contains(reducer_name)
                    {
                        successors.insert(reducer_name.clone());
                    }
                }
            }
            if successors.is_empty() {
                return Err(format!(
                    "Native Integration {name} requires a full successor Round over its exact committed source and history in acceptance"
                ));
            }
            // Canonical history alone cannot authorize going back to an earlier source.
            // Refuse only routes whose ancestry is statically certain; Select alternatives
            // and opaque external sources are checked against actual captured Snapshots later.
            let mut ancestors = BTreeSet::new();
            let mut source = commit.inputs.get("source").cloned();
            let mut seen_sources = BTreeSet::new();
            while let Some(address) = source {
                if !seen_sources.insert(address.clone()) {
                    break;
                }
                let node = self
                    .nodes
                    .get(&address.node)
                    .ok_or("Unknown native Integration source producer")?;
                source = if is(node, |op| {
                    matches!(op, TaskOperatorV1::ReviewIntegrationSource {})
                }) {
                    node.inputs.get("source").cloned()
                } else if is(node, |op| matches!(op, TaskOperatorV1::Seal {})) {
                    node.inputs
                        .get("candidate")
                        .and_then(|candidate| self.nodes.get(&candidate.node))
                        .and_then(|author| author.inputs.get("source"))
                        .cloned()
                } else {
                    None
                };
                ancestors.extend(source.iter().cloned());
            }
            for reducer_name in &reachable {
                if successors.contains(reducer_name) {
                    continue;
                }
                let reducer = &self.nodes[reducer_name];
                let Some(source) = reducer.inputs.get("source") else {
                    continue;
                };
                if !self
                    .evidence_origins(source)?
                    .iter()
                    .all(|a| ancestors.contains(a))
                {
                    continue;
                }
                let mut history = reducer
                    .inputs
                    .get("history")
                    .cloned()
                    .into_iter()
                    .collect::<Vec<_>>();
                let mut seen_history = BTreeSet::new();
                let mut certain = !history.is_empty();
                while let Some(address) = history.pop() {
                    if !seen_history.insert(address.clone()) {
                        continue;
                    }
                    for origin in self.evidence_origins(&address)? {
                        if successors.contains(&origin.node) && origin.port == "history" {
                            continue;
                        }
                        let prior = &self.nodes[&origin.node];
                        if origin.port != "history"
                            || !is(prior, |op| {
                                matches!(
                                    op,
                                    TaskOperatorV1::ReviewReduce {}
                                        | TaskOperatorV1::ReviewReduceShards { .. }
                                )
                            })
                        {
                            certain = false;
                            break;
                        }
                        if let Some(address) = prior.inputs.get("history") {
                            history.push(address.clone());
                        } else {
                            certain = false;
                            break;
                        }
                    }
                    if !certain {
                        break;
                    }
                }
                if certain {
                    return Err(format!(
                        "Native Integration {name} has a later successor Round that returns to a pre-commit source"
                    ));
                }
            }
            routes.insert(name.clone(), successors);
        }
        Ok(routes)
    }

    /// The recovery allowance of every paid node whose slot declares one (ADR-0209); every
    /// other node has the default of one.
    pub fn recovery_allowances(&self) -> BTreeMap<String, u32> {
        self.allowances
            .keys()
            .filter_map(|name| {
                let CompiledOperator::Primitive { operator, .. } = &self.nodes.get(name)?.operator
                else {
                    return None;
                };
                let slot = match operator {
                    TaskOperatorV1::Worker { slot }
                    | TaskOperatorV1::Verify { slot }
                    | TaskOperatorV1::FixVerify { slot } => slot,
                    _ => return None,
                };
                Some((name.clone(), self.slots.get(slot)?.recovery_attempts?))
            })
            .collect()
    }

    /// Every compiled check node that lists remote checks, with the checks it lists, child
    /// pipelines included. Empty for a graph whose checks all run on this machine.
    pub fn remote_checks(&self) -> BTreeMap<String, BTreeSet<String>> {
        self.nodes
            .iter()
            .filter_map(|(name, node)| match &node.operator {
                CompiledOperator::Primitive {
                    operator: TaskOperatorV1::Check { remote_checks, .. },
                    ..
                } if !remote_checks.is_empty() => Some((name.clone(), remote_checks.clone())),
                _ => None,
            })
            .collect()
    }

    /// Every node that consumes `node`'s outputs, directly or through others, by an input or
    /// a condition: what runs again after `node` does. `node` itself is not in it.
    pub fn downstream_of(&self, node: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut pending = vec![node.to_owned()];
        while let Some(current) = pending.pop() {
            for (id, candidate) in &self.nodes {
                if found.contains(id) || id == node {
                    continue;
                }
                let consumes = candidate
                    .inputs
                    .values()
                    .map(|address| &address.node)
                    .chain(candidate.conditions.iter().map(|c| &c.source.node))
                    .any(|producer| *producer == current);
                if consumes {
                    found.insert(id.clone());
                    pending.push(id.clone());
                }
            }
        }
        found
    }

    pub fn require_provider_admission(
        &mut self,
        bindings: &BTreeMap<String, af_contracts::task::plan::EffectiveWorkerBindingV4>,
        cost: &OperatorAttemptCost,
        limits: &af_contracts::task::TaskLimitsV1,
    ) -> Result<(), String> {
        self.install_provider_admission(bindings, cost)?;
        self.budget(limits.clone())?;
        Ok(())
    }

    /// Structural admission expansion, without conflating capacity refusal with an invalid DAG.
    /// Model bindings that share one exact execution and invocation policy share one
    /// `root.providers.admit{index}` node, in the order of that grouping key.
    pub fn install_provider_admission(
        &mut self,
        bindings: &BTreeMap<String, af_contracts::task::plan::EffectiveWorkerBindingV4>,
        cost: &OperatorAttemptCost,
    ) -> Result<(), String> {
        use af_contracts::task::plan::WorkerExecutionV4;
        if cost.tokens == 0 || cost.wall_ms == 0 {
            return Err("Provider admission requires a bounded paid reservation".into());
        }
        if self
            .nodes
            .values()
            .any(|node| matches!(node.operator, CompiledOperator::ProviderAdmission { .. }))
        {
            return Err("Provider admission can be compiled only once".into());
        }
        let mut capabilities: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (slot, binding) in bindings {
            if matches!(binding.execution, WorkerExecutionV4::Model { .. }) {
                let key =
                    serde_json::to_string(&(&binding.execution, &binding.invocation_policy_id))
                        .map_err(|e| e.to_string())?;
                capabilities.entry(key).or_default().insert(slot.clone());
            }
        }
        for (index, slots) in capabilities.into_values().enumerate() {
            let name = format!("root.providers.admit{index}");
            if self.nodes.contains_key(&name) || self.nodes.len() >= 64 {
                return Err("Provider admission exceeds the installed graph bound".into());
            }
            let mut protected = false;
            for (id, node) in &mut self.nodes {
                let slot = match &node.operator {
                    CompiledOperator::Primitive {
                        operator:
                            TaskOperatorV1::Worker { slot }
                            | TaskOperatorV1::Verify { slot }
                            | TaskOperatorV1::FixVerify { slot }
                            | TaskOperatorV1::ReviewScatter { slot, .. },
                        ..
                    } => Some(slot),
                    _ => None,
                };
                if slot.is_some_and(|slot| slots.contains(slot)) {
                    node.conditions.push(CompiledCondition {
                        source: Address {
                            node: name.clone(),
                            port: "result".into(),
                        },
                        outcome: ReceiptOutcomeV1::Passed,
                    });
                    protected |= self
                        .allowances
                        .get(id)
                        .is_some_and(|a| a.verification_attempts > 0);
                }
            }
            self.nodes.insert(
                name.clone(),
                CompiledNode {
                    operator: CompiledOperator::ProviderAdmission { bindings: slots },
                    contract: PipelineContractV1 {
                        inputs: BTreeMap::new(),
                        outputs: BTreeMap::from([("result".into(), provider_admission_port())]),
                    },
                    inputs: BTreeMap::new(),
                    conditions: vec![],
                },
            );
            self.allowances.insert(
                name.clone(),
                NodeAllowance {
                    tokens_per_attempt: cost.tokens,
                    wall_ms_per_attempt: cost.wall_ms,
                    max_attempts: 1,
                    verification_attempts: u32::from(protected),
                },
            );
            self.order.insert(index, name);
        }
        self.order = self.scheduler_plan()?.order;
        Ok(())
    }

    /// Select transports original receipts without rewriting their producers. The Store
    /// separately checks that the actual selected value is the admitted coverage value.
    pub fn evidence_origins(&self, address: &Address) -> Result<BTreeSet<Address>, String> {
        let mut pending = vec![address.clone()];
        let mut seen = BTreeSet::new();
        let mut leaves = BTreeSet::new();
        while let Some(address) = pending.pop() {
            if !seen.insert(address.clone()) {
                continue;
            }
            let node = self
                .nodes
                .get(&address.node)
                .ok_or("Unknown evidence producer")?;
            if matches!(node.operator, CompiledOperator::Select) {
                for arm in ["passed", "failed", "inconclusive"] {
                    pending.push(
                        node.inputs
                            .get(arm)
                            .ok_or("Missing evidence branch")?
                            .clone(),
                    );
                }
            } else {
                leaves.insert(address);
            }
        }
        Ok(leaves)
    }

    pub fn budget(&self, limits: af_contracts::task::TaskLimitsV1) -> Result<TaskBudget, String> {
        self.validate_experimental_slots()?;
        let templates = self.owned_template_allowances()?;
        // Before dispatch, protect the declared verifier reserve and one Attempt for every
        // unconditional non-verifier. Provider admission guards cannot hide mandatory work.
        let mut minimum_tokens = limits.verification.tokens;
        let mut minimum_attempts = u64::from(limits.verification.attempts);
        let mut scope_minimum: BTreeMap<String, u64> = self
            .token_scopes
            .keys()
            .map(|name| (name.clone(), 0))
            .collect();
        let mut root_attempts = self
            .allowances
            .values()
            .map(|a| u64::from(a.verification_attempts))
            .sum::<u64>();
        // An unconditional owner protects one initial child, never a phantom parent or the
        // maximum fanout. Each real child competes for the common reservation when admitted.
        for (name, allowance) in self.allowances.iter().chain(
            self.owned_children
                .iter()
                .map(|(name, template)| (name, &template.allowance)),
        ) {
            let node = self
                .nodes
                .get(name)
                .ok_or("Allowance has no compiled node")?;
            let protected = allowance
                .tokens_per_attempt
                .checked_mul(u64::from(allowance.verification_attempts))
                .ok_or("Task scope verifier token overflow")?;
            for (scope, minimum) in &mut scope_minimum {
                if self.token_scopes[scope].contains(name) {
                    *minimum = minimum
                        .checked_add(protected)
                        .ok_or("Task scope token total overflow")?;
                }
            }
            if allowance.verification_attempts == 0
                && node.conditions.iter().all(|condition| {
                    self.nodes
                        .get(&condition.source.node)
                        .is_some_and(|source| {
                            matches!(source.operator, CompiledOperator::ProviderAdmission { .. })
                        })
                })
            {
                minimum_tokens = minimum_tokens
                    .checked_add(allowance.tokens_per_attempt)
                    .ok_or("Task resource total overflow")?;
                minimum_attempts += 1;
                root_attempts += 1;
                for (scope, minimum) in &mut scope_minimum {
                    if self.token_scopes[scope].contains(name) {
                        *minimum = minimum
                            .checked_add(allowance.tokens_per_attempt)
                            .ok_or("Task scope token total overflow")?;
                    }
                }
            }
        }
        for (scope, minimum) in scope_minimum {
            if minimum > self.token_scopes[&scope].tokens {
                return Err(format!(
                    "Task token scope {scope} cannot retain verification and mandatory work: it \
                     needs {minimum} tokens and the Pipeline gives it {}",
                    self.token_scopes[&scope].tokens
                ));
            }
        }
        if minimum_tokens > limits.tokens || minimum_attempts > u64::from(limits.max_attempts) {
            // Every term of the rule, so the refusal says what would pass (issue #250): the
            // reserve each verification slot protects, the mandatory work beside it, what the
            // Task supplied and the exact deficit. Declared allowances only; nothing is estimated.
            let reserves = self
                .verification_reserves()?
                .iter()
                .map(|slot| {
                    format!(
                        "{} {} x {} tokens",
                        slot.node, slot.attempts, slot.tokens_per_attempt
                    )
                })
                .collect::<Vec<_>>();
            return Err(format!(
                "Task cannot retain verification reserves and mandatory work within its token and \
                 Attempt allowance: it needs tokens >= {minimum_tokens} (verification reserve {} \
                 + {} for one Attempt of each mandatory Worker) and max_attempts >= \
                 {minimum_attempts} ({} + {}); the Task supplies tokens {}, max_attempts {}, a \
                 deficit of {} tokens and {} Attempts; reserves per verification slot: [{}]",
                limits.verification.tokens,
                minimum_tokens - limits.verification.tokens,
                limits.verification.attempts,
                minimum_attempts - u64::from(limits.verification.attempts),
                limits.tokens,
                limits.max_attempts,
                minimum_tokens.saturating_sub(limits.tokens),
                minimum_attempts.saturating_sub(u64::from(limits.max_attempts)),
                reserves.join("; ")
            ));
        }
        if let Some(call) = self
            .calls
            .get("root")
            .filter(|call| root_attempts > u64::from(call.max_attempts))
        {
            return Err(format!(
                "Root Pipeline cannot retain verification and mandatory Provider admission within \
                 its Attempt bound: it needs {root_attempts} Attempts and the Pipeline's \
                 max_attempts is {}",
                call.max_attempts
            ));
        }
        TaskBudget::new(limits, self.execution_allowances()?)?
            .with_call_limits(
                self.calls
                    .iter()
                    .map(|(scope, call)| (scope.clone(), call.max_attempts))
                    .collect(),
            )?
            .with_owned_templates(templates)?
            .with_token_scopes(self.token_scopes.clone())?
            .with_recovery_allowances(&self.recovery_allowances())
    }

    /// The reserve each verification slot protects: its verifier Attempts and what each may
    /// use, as `TaskBudget` sums them.
    pub fn verification_reserves(
        &self,
    ) -> Result<Vec<af_contracts::task::limits_fit::TaskVerificationSlotReserveV1>, String> {
        Ok(self
            .execution_allowances()?
            .into_iter()
            .filter(|(_, allowance)| allowance.verification_attempts > 0)
            .map(|(node, allowance)| {
                af_contracts::task::limits_fit::TaskVerificationSlotReserveV1 {
                    node,
                    attempts: allowance.verification_attempts,
                    tokens_per_attempt: allowance.tokens_per_attempt,
                    wall_ms_per_attempt: allowance.wall_ms_per_attempt,
                }
            })
            .collect())
    }

    /// The longest dependency path of mandatory non-verifier wall time: independent Workers may
    /// overlap, and verification keeps its separately protected aggregate allocation.
    pub fn mandatory_path_wall_ms(&self) -> Result<u64, String> {
        Ok(self
            .mandatory_path()?
            .iter()
            .map(|(_, wall)| *wall)
            .sum::<u64>())
    }

    /// The nodes of [`Self::mandatory_path_wall_ms`]'s longest path that hold mandatory
    /// Attempts, in path order, each with the wall of its one Attempt on that path: what a
    /// deadline refusal lists so its numbers add up.
    pub fn mandatory_path(&self) -> Result<Vec<(String, u64)>, String> {
        // Each node's longest path wall, its own Attempt's wall and the predecessor on it.
        let mut path_wall: BTreeMap<String, (u64, u64, Option<String>)> = BTreeMap::new();
        for name in &self.order {
            let node = &self.nodes[name];
            let prior = node
                .inputs
                .values()
                .map(|address| &address.node)
                .chain(
                    node.conditions
                        .iter()
                        .map(|condition| &condition.source.node),
                )
                .filter_map(|source| path_wall.get(source).map(|(wall, ..)| (*wall, source)))
                .max_by_key(|(wall, _)| *wall);
            let own = self
                .allowances
                .get(name)
                .filter(|a| a.verification_attempts == 0)
                .filter(|_| {
                    node.conditions.iter().all(|condition| {
                        matches!(
                            self.nodes[&condition.source.node].operator,
                            CompiledOperator::ProviderAdmission { .. }
                        )
                    })
                })
                .map_or(0, |a| a.wall_ms_per_attempt);
            let (before, previous) = prior.map_or((0, None), |(wall, source)| (wall, Some(source)));
            path_wall.insert(
                name.clone(),
                (
                    before.checked_add(own).ok_or("Task wall path overflow")?,
                    own,
                    previous.cloned(),
                ),
            );
        }
        // The first node in graph order among those with the longest wall, then back along it.
        let mut last = None;
        for name in &self.order {
            let wall = path_wall[name].0;
            if last.as_ref().is_none_or(|(longest, _)| wall > *longest) {
                last = Some((wall, name.clone()));
            }
        }
        let mut path = Vec::new();
        let mut next = last.map(|(_, name)| name);
        while let Some(name) = next {
            let (_, own, previous) = &path_wall[&name];
            if *own > 0 {
                path.push((name.clone(), *own));
            }
            next = previous.clone();
        }
        path.reverse();
        Ok(path)
    }

    /// The smallest limits at least `limits` (and `wall_ms`, the wall the Task has when it runs)
    /// that this graph's budget and deadline rules accept: the same terms [`Self::budget`],
    /// `TaskBudget::new` and the deadline check use, raised only as far as they need, and a
    /// raised wall [`FIT_WALL_START_MS`] more, since the first reservation comes after the clock
    /// started. A rule no Task limit can satisfy is named in `unfixable`.
    pub fn limits_fit(
        &self,
        limits: &af_contracts::task::TaskLimitsV1,
        wall_ms: u64,
    ) -> Result<af_contracts::task::limits_fit::TaskLimitsFitV1, String> {
        use af_contracts::task::VerificationReserveV1;
        use af_contracts::task::limits_fit::*;
        let add = |a: u64, b: u64| a.checked_add(b).ok_or("Task resource total overflow");
        let reserves = self.verification_reserves()?;
        let mut reserve = VerificationReserveV1 {
            tokens: 0,
            attempts: 0,
            wall_ms: 0,
        };
        for slot in &reserves {
            let count = u64::from(slot.attempts);
            reserve.tokens = add(
                reserve.tokens,
                slot.tokens_per_attempt
                    .checked_mul(count)
                    .ok_or("Task verifier token reservation overflow")?,
            )?;
            reserve.wall_ms = add(
                reserve.wall_ms,
                slot.wall_ms_per_attempt
                    .checked_mul(count)
                    .ok_or("Task verifier wall reservation overflow")?,
            )?;
            reserve.attempts = reserve
                .attempts
                .checked_add(slot.attempts)
                .ok_or("Task verifier Attempt reservation overflow")?;
        }
        let verification = VerificationReserveV1 {
            tokens: reserve.tokens.max(limits.verification.tokens),
            attempts: reserve.attempts.max(limits.verification.attempts),
            wall_ms: reserve.wall_ms.max(limits.verification.wall_ms),
        };
        let mut mandatory = TaskMandatoryWorkV1 {
            tokens: 0,
            attempts: 0,
            wall_ms: self.mandatory_path_wall_ms()?,
        };
        let mut largest = 0u64;
        for (name, allowance) in self.allowances.iter().chain(
            self.owned_children
                .iter()
                .map(|(name, template)| (name, &template.allowance)),
        ) {
            largest = largest.max(allowance.tokens_per_attempt);
            let node = self
                .nodes
                .get(name)
                .ok_or("Allowance has no compiled node")?;
            if allowance.verification_attempts == 0
                && node.conditions.iter().all(|condition| {
                    self.nodes
                        .get(&condition.source.node)
                        .is_some_and(|source| {
                            matches!(source.operator, CompiledOperator::ProviderAdmission { .. })
                        })
                })
            {
                mandatory.tokens = add(mandatory.tokens, allowance.tokens_per_attempt)?;
                mandatory.attempts += 1;
            }
        }
        let tokens = add(verification.tokens, mandatory.tokens)?
            .max(largest)
            .max(limits.tokens);
        let attempts = u64::from(verification.attempts) + mandatory.attempts;
        let max_attempts = u32::try_from(attempts)
            .map_err(|_| "Task Attempt total overflow")?
            .max(limits.max_attempts);
        let needed = add(mandatory.wall_ms, verification.wall_ms)?;
        let wall = if needed > wall_ms {
            add(needed, FIT_WALL_START_MS)?
        } else {
            wall_ms
        };
        let mut unfixable = Vec::new();
        let required_limits = af_contracts::task::TaskLimitsV1 {
            tokens,
            max_attempts,
            deadline_unix_ms: limits.deadline_unix_ms.max(1),
            verification: verification.clone(),
        };
        if let Err(reason) = self.budget(required_limits) {
            unfixable.push(reason);
        }
        let fit = TaskLimitsFitV1 {
            supplied: TaskFitLimitsV1 {
                tokens: limits.tokens,
                max_attempts: limits.max_attempts,
                wall_ms,
                verification: limits.verification.clone(),
            },
            required: TaskFitLimitsV1 {
                tokens,
                max_attempts,
                wall_ms: wall,
                verification,
            },
            reserves,
            mandatory,
            unfixable,
        };
        fit.validate()?;
        Ok(fit)
    }

    pub fn validate_experimental_slots(&self) -> Result<(), String> {
        for (owner, slot) in &self.experimental_slots {
            if !self.nodes.contains_key(owner)
                || self.allowances.contains_key(owner)
                || self.owned_children.contains_key(owner)
                || !af_contracts::is_digest(&slot.slot_id)
                || slot.max_concurrency == 0
                || slot.max_concurrency > self.max_parallel.max(1)
            {
                return Err("Experimental slot needs a static zero-Attempt owner, exact slot identity and bounded concurrency".into());
            }
        }
        Ok(())
    }

    pub fn owned_template_allowances(
        &self,
    ) -> Result<BTreeMap<String, OwnedNodeAllowance>, String> {
        self.owned_children.iter().map(|(owner, template)| {
            let parent = self.nodes.get(owner).ok_or("Owned template has no static owner")?;
            let kernel_diff = template.contract.inputs.get(DIFF_SUBJECT_PORT);
            if let Some(port) = kernel_diff {
                if !matches!(template.operator, CompiledOperator::Primitive { operator: TaskOperatorV1::Verify { .. }, .. })
                    || !matches!(parent.operator, CompiledOperator::Primitive { operator: TaskOperatorV1::ReviewScatter { .. }, .. })
                    || port.artifact_type != DIFF_SUBJECT_V1 || !port.optional
                    || port.cardinality != af_contracts::PortCardinality::One
                    || port.affinity != (PortAffinityV1::SameAs { input: "source".into() })
                    || template.inherited_inputs.contains_key(DIFF_SUBJECT_PORT)
                    || parent.contract.inputs.contains_key(DIFF_SUBJECT_PORT)
                { return Err("Owned Diff Subject must be a kernel-supplied child Verify input".into()); }
            }
            if self.allowances.contains_key(owner) || template.max_children == 0
                || template.allowance.verification_attempts != 0
                || !parent.contract.inputs.contains_key(&template.source_input)
                || !template.contract.inputs.contains_key(&template.item_input)
                || template.inherited_inputs.contains_key(&template.item_input)
                || template.contract.inputs.len() != template.inherited_inputs.len() + 1 + usize::from(kernel_diff.is_some())
                || template.inherited_inputs.iter().any(|(child, parent_port)| {
                    template.contract.inputs.get(child) != parent.contract.inputs.get(parent_port)
                        || !parent.contract.inputs.contains_key(parent_port)
                })
            {
                return Err("Owned template must inherit an exact bounded contract without a parent Attempt".into());
            }
            Ok((owner.clone(), OwnedNodeAllowance { allowance: template.allowance.clone(), max_children: template.max_children }))
        }).collect()
    }

    pub fn run(&self, dispatch: &(dyn crate::Dispatch + Sync)) -> Result<crate::RunReport, String> {
        let plan = self.scheduler_plan()?;
        let limits = self
            .calls
            .iter()
            .map(|(scope, call)| (scope.clone(), call.max_parallel as usize))
            .collect();
        // Every Provider admission is decided before any other node starts, so a gate or an
        // implementer never runs for a Task whose reviewer or evaluator will be refused.
        let admissions = self
            .nodes
            .iter()
            .filter(|(_, node)| matches!(node.operator, CompiledOperator::ProviderAdmission { .. }))
            .map(|(id, _)| id.clone())
            .collect();
        Ok(crate::Scheduler::new(&plan, self.max_parallel as usize)
            .with_scope_limits(limits)?
            .with_first(admissions)?
            .run(dispatch))
    }

    /// Receipt interpretation belongs to the trusted domain adapter. The graph receives only
    /// its typed outcome; diagnostics and missing execution never become a negative receipt.
    pub fn node_selected(
        &self,
        node: &str,
        inputs: &crate::ArtifactMap,
        read_outcome: impl Fn(&str) -> Result<ReceiptOutcomeV1, String>,
    ) -> Result<bool, String> {
        let mut unavailable = None;
        for (index, condition) in self
            .nodes
            .get(node)
            .ok_or("Unknown Task node")?
            .conditions
            .iter()
            .enumerate()
        {
            let ids = inputs
                .get(&condition_input(index))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            match ids {
                [id] if read_outcome(id)? != condition.outcome => return Ok(false),
                [_] => (),
                [] => unavailable = unavailable.or(Some(&condition.source.node)),
                _ => return Err("Branch condition has more than one receipt".into()),
            }
        }
        match unavailable {
            // Named after the branch whose receipt is missing: that node's own failure is the
            // cause, and a reader finds it first.
            Some(source) => Err(format!(
                "Required branch receipt was not produced: {source} did not publish one"
            )),
            None => Ok(true),
        }
    }

    pub fn select_output(
        &self,
        node: &str,
        inputs: &crate::ArtifactMap,
        read_outcome: impl Fn(&str) -> Result<ReceiptOutcomeV1, String>,
    ) -> Result<crate::ArtifactMap, String> {
        if !matches!(
            self.nodes.get(node).map(|n| &n.operator),
            Some(CompiledOperator::Select)
        ) {
            return Err("Node is not a typed Select".into());
        }
        let [receipt] = inputs.get("condition").map(Vec::as_slice).unwrap_or(&[]) else {
            return Err("Select requires exactly one admitted receipt".into());
        };
        let arm = outcome_name(read_outcome(receipt)?);
        let values = inputs.get(arm).ok_or("Select arm is absent")?;
        if values.is_empty() {
            return Err(format!(
                "Selected {arm} branch did not produce its required value"
            ));
        }
        Ok(BTreeMap::from([("output".into(), values.clone())]))
    }

    /// The existing graph planner remains the authority for DAG topology. Task lineage and
    /// named evidence were proven separately; a same-Subject affinity cannot represent
    /// S0 -> S1.
    pub fn scheduler_plan(&self) -> Result<Planned, String> {
        let mut pipeline = Pipeline::default();
        for (id, node) in &self.nodes {
            if node
                .contract
                .inputs
                .keys()
                .any(|name| name.starts_with("af_condition_"))
            {
                return Err("Task input uses a reserved scheduler guard name".into());
            }
            let ports = |ports: &BTreeMap<String, PipelinePortV1>| -> Vec<PortContract> {
                ports
                    .iter()
                    .map(|(name, p)| PortContract {
                        name: name.clone(),
                        artifact_type: p.artifact_type.clone(),
                        cardinality: p.cardinality,
                        optional: p.optional,
                        snapshot_affinity: SnapshotAffinity::Any,
                    })
                    .collect()
            };
            let mut input_ports = ports(&node.contract.inputs);
            for (index, condition) in node.conditions.iter().enumerate() {
                let source =
                    &self.nodes[&condition.source.node].contract.outputs[&condition.source.port];
                input_ports.push(PortContract {
                    name: condition_input(index),
                    artifact_type: source.artifact_type.clone(),
                    cardinality: source.cardinality,
                    optional: true,
                    snapshot_affinity: SnapshotAffinity::Any,
                });
                pipeline = pipeline.edge(
                    Port::new(&condition.source.node, &condition.source.port),
                    Port::new(id, condition_input(index)),
                );
            }
            pipeline = pipeline.node(
                Node::new(id, NodeKind::Task)
                    .accepting_contracts(input_ports)
                    .emitting_contracts(ports(&node.contract.outputs)),
            );
            for (name, source) in &node.inputs {
                pipeline =
                    pipeline.edge(Port::new(&source.node, &source.port), Port::new(id, name));
            }
        }
        pipeline.plan().map_err(|e| e.to_string())
    }
}

pub struct CompileContext<'a> {
    pub pipelines: &'a BTreeMap<String, PipelineDefinition>,
    pub signatures: &'a BTreeMap<String, OperatorSignature>,
    /// Explicit captured local settings keyed by physical qualified slot, never model input.
    pub slot_workers: BTreeMap<String, String>,
    /// Trusted Task-kind policy: each obligation identifies the public final output whose
    /// Snapshot its evidence must judge. Pipeline authors cannot redirect this obligation.
    pub acceptance_outputs: BTreeMap<String, String>,
    /// Maximum physical expanded nodes, including root inputs and Select nodes.
    pub max_nodes: usize,
    pub max_depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Lineage {
    Root(String),
    Derived(Address, Box<Lineage>),
    Choice(Address, Box<[Lineage; 3]>),
}

impl Lineage {
    fn derived_from(&self, source: &Self) -> bool {
        match self {
            Self::Root(_) => false,
            Self::Derived(_, parent) => parent.as_ref() == source || parent.derived_from(source),
            Self::Choice(_, arms) => arms.iter().all(|arm| arm.derived_from(source)),
        }
    }
}

struct Compiler<'a> {
    context: &'a CompileContext<'a>,
    task: &'a TaskRevisionV1,
    graph: CompiledTask,
    stack: Vec<String>,
    /// Lineage and evidence associated with physical output ports, never caller claims.
    lineage: BTreeMap<Address, Lineage>,
    evidence: BTreeMap<Address, BTreeSet<String>>,
    availability: BTreeMap<Address, Vec<CompiledCondition>>,
    outcomes: BTreeSet<Address>,
    retained: BTreeMap<Address, BTreeSet<Address>>,
    resource_refusals: Vec<String>,
}

/// Refuse a contract that declares a port of a type this release neither writes nor reads, by
/// its name: the check receipt before ADR-0255. A package that still declares it is captured and
/// pinned by its bytes, and refused here, when a plan or a catalog test compiles it.
fn refuse_retired_ports(contract: &PipelineContractV1) -> Result<(), String> {
    for port in contract.inputs.values().chain(contract.outputs.values()) {
        af_contracts::task::verification::refuse_retired_receipt(&port.artifact_type)?;
    }
    Ok(())
}

pub fn compile_task(
    task: &TaskRevisionV1,
    root: &str,
    context: &CompileContext<'_>,
) -> Result<CompiledTask, String> {
    let (graph, refusals) = compile_task_structure(task, root, context)?;
    if !refusals.is_empty() {
        return Err(refusals.join("; "));
    }
    graph.budget(task.limits.clone())?;
    Ok(graph)
}

/// Token-free selection separates structural validity from resource feasibility. This does
/// not admit execution: the Store always revalidates through the full compiler above.
pub fn compile_task_structure(
    task: &TaskRevisionV1,
    root: &str,
    context: &CompileContext<'_>,
) -> Result<(CompiledTask, Vec<String>), String> {
    compile_structure_mode(task, root, context, false)
}

/// Only the installed bootstrap compiler may use this mode. It proves a proposal's public
/// port and structure without pretending that preparing a plan fulfills business acceptance.
/// The common Store separately requires a fixed preparation plan and deferred verification.
pub fn compile_task_preparation(
    task: &TaskRevisionV1,
    root: &str,
    context: &CompileContext<'_>,
) -> Result<(CompiledTask, Vec<String>), String> {
    compile_structure_mode(task, root, context, true)
}

fn compile_structure_mode(
    task: &TaskRevisionV1,
    root: &str,
    context: &CompileContext<'_>,
    preparation: bool,
) -> Result<(CompiledTask, Vec<String>), String> {
    task.validate()?;
    if context.max_nodes == 0
        || context.max_nodes > 64
        || context.max_depth == 0
        || context.max_depth > 4
    {
        return Err("Compilation requires bounded node and depth limits".into());
    }
    let definition = context
        .pipelines
        .get(root)
        .ok_or("Root Pipeline is not installed")?;
    definition.validate()?;
    refuse_retired_ports(&definition.contract)?;
    if !definition.accepts.kinds.contains(&task.kind)
        || definition
            .accepts
            .required_facts
            .iter()
            .any(|(k, v)| task.facts.get(k) != Some(v))
    {
        return Err("Task kind or known facts do not fit the root Pipeline".into());
    }
    let mut compiler = Compiler {
        context,
        task,
        stack: Vec::new(),
        lineage: BTreeMap::new(),
        evidence: BTreeMap::new(),
        availability: BTreeMap::new(),
        outcomes: BTreeSet::new(),
        retained: BTreeMap::new(),
        resource_refusals: Vec::new(),
        graph: CompiledTask {
            schema: COMPILED_TASK_SCHEMA_V7.into(),
            nodes: BTreeMap::new(),
            order: Vec::new(),
            inputs: task.inputs.clone(),
            outputs: BTreeMap::new(),
            coverage: BTreeMap::new(),
            calls: BTreeMap::new(),
            slots: BTreeMap::new(),
            replaced_workers: BTreeMap::new(),
            max_parallel: definition.max_parallel,
            allowances: BTreeMap::new(),
            owned_children: BTreeMap::new(),
            experimental_slots: BTreeMap::new(),
            token_scopes: BTreeMap::new(),
        },
    };
    let mut root_inputs = BTreeMap::new();
    for (name, port) in &definition.contract.inputs {
        let Some(input) = task.inputs.get(name) else {
            if port.optional {
                continue;
            }
            return Err(format!(
                "Missing normalized root input {name}; apply an admitted constructor before compilation"
            ));
        };
        input.validate()?;
        if input.artifact_type != port.artifact_type || input.cardinality != port.cardinality {
            return Err(format!(
                "Root input {name} has an incompatible type or cardinality"
            ));
        }
        let address = Address {
            node: "root.inputs".into(),
            port: name.clone(),
        };
        compiler.lineage.insert(
            address.clone(),
            Lineage::Root(
                input
                    .snapshot_id
                    .clone()
                    .unwrap_or_else(|| address.qualified()),
            ),
        );
        root_inputs.insert(name.clone(), address);
    }
    if task
        .inputs
        .keys()
        .any(|name| !definition.contract.inputs.contains_key(name))
    {
        return Err("Task has inputs absent from the root Pipeline contract".into());
    }
    let mut boundary_outputs = definition.contract.inputs.clone();
    for port in boundary_outputs.values_mut() {
        port.root_default = None;
        port.brief = None;
    }
    compiler.require_node_capacity()?;
    compiler.graph.nodes.insert(
        "root.inputs".into(),
        CompiledNode {
            operator: CompiledOperator::RootInputs,
            contract: PipelineContractV1 {
                inputs: BTreeMap::new(),
                outputs: boundary_outputs,
            },
            inputs: BTreeMap::new(),
            conditions: Vec::new(),
        },
    );
    let (outputs, coverage) = compiler.expand(root, "root", &root_inputs, &BTreeMap::new(), &[])?;
    if context
        .slot_workers
        .keys()
        .any(|slot| !compiler.graph.slots.contains_key(slot))
    {
        return Err("Local Worker binding names an unknown physical slot".into());
    }
    if preparation {
        if !coverage.is_empty() || outputs.len() != 1 {
            return Err(
                "Planning bootstrap must expose only its proposal and no business coverage".into(),
            );
        }
        let address = outputs
            .get("proposal")
            .ok_or("Planning bootstrap has no proposal output")?;
        let port = compiler.port(address)?;
        if port.optional
            || !compiler.available(address, &[])
            || port.cardinality != af_contracts::PortCardinality::One
            || port.artifact_type != af_contracts::task::planning::PIPELINE_PROPOSAL_V1
        {
            return Err("Planning bootstrap requires one guaranteed typed proposal".into());
        }
        if compiler
            .graph
            .allowances
            .values()
            .any(|a| a.verification_attempts != 0)
        {
            return Err("Planner cannot consume business verifier credit".into());
        }
    } else {
        for (name, required) in &task.required_outputs {
            let address = outputs
                .get(name)
                .ok_or_else(|| format!("Pipeline lacks required output {name}"))?;
            let produced = compiler.port(address)?;
            if produced.optional
                || !compiler.available(address, &[])
                || produced.artifact_type != required.artifact_type
                || produced.cardinality != required.cardinality
            {
                return Err(format!(
                    "Pipeline output {name} cannot satisfy the Task contract"
                ));
            }
        }
        for (name, obligation) in &task.acceptance {
            let address = coverage
                .get(name)
                .ok_or_else(|| format!("Pipeline lacks acceptance coverage {name}"))?;
            let produced = compiler.port(address)?;
            if produced.optional
                || !compiler.available(address, &[])
                || produced.artifact_type != obligation.evidence_type
                || !compiler
                    .evidence
                    .get(address)
                    .is_some_and(|ids| ids.contains(&obligation.verifier_policy))
            {
                return Err(format!("Coverage {name} lacks a trusted evidence producer"));
            }
            let target_name = context
                .acceptance_outputs
                .get(name)
                .ok_or_else(|| format!("Task-kind policy has no final output for {name}"))?;
            let target = outputs.get(target_name).ok_or_else(|| {
                format!("Task-kind acceptance target {target_name} is unavailable")
            })?;
            if !task.required_outputs.contains_key(target_name)
                || compiler.lineage.get(address) != compiler.lineage.get(target)
            {
                return Err(format!(
                    "Coverage {name} does not judge the required final output {target_name}"
                ));
            }
        }
    }
    compiler.graph.outputs = outputs;
    compiler.graph.coverage = coverage;
    compiler.graph.order = compiler.graph.scheduler_plan()?.order;
    require_acceptance_evaluator(&compiler.graph, root)?;
    compiler.graph.native_integration_successors()?;
    Ok((compiler.graph, compiler.resource_refusals))
}

/// Refuse a Task whose acceptance items no evaluator would be handed (ADR-0255): a bound
/// `af/TaskAcceptance@1` root input must reach a `verify` Worker node as that node's own
/// input. Declaring the root port alone delivers the items to nobody, so a pass could not
/// have judged them.
fn require_acceptance_evaluator(graph: &CompiledTask, root: &str) -> Result<(), String> {
    use af_contracts::task::acceptance::TASK_ACCEPTANCE_V1;
    for (name, input) in &graph.inputs {
        if input.artifact_type != TASK_ACCEPTANCE_V1 {
            continue;
        }
        let delivered = graph.nodes.values().any(|node| {
            matches!(
                node.operator,
                CompiledOperator::Primitive {
                    operator: TaskOperatorV1::Verify { .. },
                    ..
                }
            ) && node
                .inputs
                .values()
                .any(|address| address.node == "root.inputs" && &address.port == name)
        });
        if !delivered {
            return Err(format!(
                "acceptance: Pipeline {root} declares the `{name}` input but hands it to no \
                 `verify` evaluator node, so no evaluator could judge the items by their IDs; \
                 bind `{name}` as an input of the Pipeline's `verify` node, or drop `acceptance` \
                 from the Task file and state it in the goal"
            ));
        }
    }
    Ok(())
}

type Boundary = (BTreeMap<String, Address>, BTreeMap<String, Address>);

impl Compiler<'_> {
    fn require_node_capacity(&self) -> Result<(), String> {
        if self.graph.nodes.len() >= self.context.max_nodes {
            return Err("Expanded Task exceeds the node limit".into());
        }
        Ok(())
    }

    fn select(
        &mut self,
        qualified: &str,
        bound: &BTreeMap<String, Address>,
        conditions: &[CompiledCondition],
    ) -> Result<BTreeMap<String, Address>, String> {
        if !bound
            .keys()
            .map(String::as_str)
            .eq(["condition", "failed", "inconclusive", "passed"])
        {
            return Err("Select requires condition, passed, failed and inconclusive inputs".into());
        }
        let condition = &bound["condition"];
        if !self.outcomes.contains(condition) || !self.available(condition, conditions) {
            return Err("Select condition is not an available trusted receipt".into());
        }
        let first = self.port(&bound["passed"])?;
        let mut output = first.clone();
        output.affinity = PortAffinityV1::Unbound {};
        output.optional = false;
        output.root_default = None;
        output.covers.clear();
        let mut input_ports = BTreeMap::from([("condition".into(), self.port(condition)?.clone())]);
        input_ports
            .get_mut("condition")
            .expect("condition")
            .affinity = PortAffinityV1::Unbound {};
        let mut lineages = Vec::new();
        let mut evidence: Option<BTreeSet<String>> = None;
        let mut retained: Option<BTreeSet<Address>> = None;
        for outcome in [
            ReceiptOutcomeV1::Passed,
            ReceiptOutcomeV1::Failed,
            ReceiptOutcomeV1::Inconclusive,
        ] {
            let arm = outcome_name(outcome);
            let address = &bound[arm];
            let mut path = conditions.to_vec();
            path.push(CompiledCondition {
                source: condition.clone(),
                outcome,
            });
            if !self.available(address, &path) {
                return Err(format!("Select {arm} value is unavailable on that path"));
            }
            self.compatible(address, &output)?;
            let mut input = output.clone();
            // Physical ports permit the two inactive arms. The compiler proved the selected
            // arm required, and select_output checks its actual admitted value at runtime.
            input.optional = true;
            input_ports.insert(arm.into(), input);
            lineages.push(
                self.lineage
                    .get(address)
                    .cloned()
                    .ok_or("Missing Select lineage")?,
            );
            let policies = self.evidence.get(address).cloned().unwrap_or_default();
            evidence = Some(match evidence {
                None => policies,
                Some(previous) => previous.intersection(&policies).cloned().collect(),
            });
            let receipts = self
                .retained
                .get(address)
                .cloned()
                .unwrap_or_else(|| BTreeSet::from([address.clone()]));
            retained = Some(match retained {
                None => receipts,
                Some(previous) => previous.intersection(&receipts).cloned().collect(),
            });
        }
        self.require_node_capacity()?;
        self.graph.nodes.insert(
            qualified.into(),
            CompiledNode {
                operator: CompiledOperator::Select,
                contract: PipelineContractV1 {
                    inputs: input_ports,
                    outputs: BTreeMap::from([("output".into(), output)]),
                },
                inputs: bound.clone(),
                conditions: conditions.to_vec(),
            },
        );
        let address = Address {
            node: qualified.into(),
            port: "output".into(),
        };
        let lineage = if lineages.iter().all(|lineage| lineage == &lineages[0]) {
            lineages[0].clone()
        } else {
            Lineage::Choice(
                condition.clone(),
                Box::new(lineages.try_into().expect("three arms")),
            )
        };
        self.lineage.insert(address.clone(), lineage);
        self.availability
            .insert(address.clone(), conditions.to_vec());
        self.evidence
            .insert(address.clone(), evidence.unwrap_or_default());
        let mut retained = retained.unwrap_or_default();
        retained.insert(address.clone());
        self.retained.insert(address.clone(), retained);
        if ["passed", "failed", "inconclusive"]
            .iter()
            .all(|arm| self.outcomes.contains(&bound[*arm]))
        {
            self.outcomes.insert(address.clone());
        }
        Ok(BTreeMap::from([("output".into(), address)]))
    }

    /// A measure node's signature, composed from the installed per-measure signatures of the
    /// captured code policy: one `Measurement` output per named measure. Its repetitions
    /// (`repetitions × wall_ms` of every measure) must fit the one measure Attempt, whose wall
    /// is the captured `check_wall_ms`; a measure Attempt owns no checks.
    fn measure_signature(
        &self,
        qualified: &str,
        measures: &BTreeSet<String>,
    ) -> Result<OperatorSignature, String> {
        let base = self
            .context
            .signatures
            .get("operator/measure")
            .ok_or("The captured code policy declares no measures")?;
        let allowance = base
            .attempt
            .as_ref()
            .ok_or("operator/measure has no bounded Attempt cost")?;
        let mut composed = base.clone();
        composed.contract.outputs.clear();
        composed.outcome_port = None;
        let mut budget = 0u64;
        for measure in measures {
            let declared = self
                .context
                .signatures
                .get(&format!("operator/measure/{measure}"))
                .ok_or_else(|| {
                    format!("{qualified} names measure {measure}, which the captured code policy does not declare")
                })?;
            if declared.contract.inputs != base.contract.inputs
                || declared.effects != base.effects
                || declared.contract.outputs.keys().ne([measure])
            {
                return Err(format!("Measure {measure} changed its installed contract"));
            }
            composed
                .contract
                .outputs
                .extend(declared.contract.outputs.clone());
            let cost = declared
                .attempt
                .as_ref()
                .ok_or_else(|| format!("Measure {measure} has no bounded repetition budget"))?;
            budget = budget
                .checked_add(cost.wall_ms)
                .ok_or("Measure repetition budget overflow")?;
        }
        if budget > allowance.wall_ms {
            return Err(format!(
                "{qualified} needs {budget} ms for its repetitions (repetitions × wall_ms), more than the captured check_wall_ms of {} ms",
                allowance.wall_ms
            ));
        }
        if let [only] = measures.iter().collect::<Vec<_>>()[..] {
            composed.outcome_port = Some(only.clone());
        }
        Ok(composed)
    }

    /// A comparison folds two Measurements of the one measure its objective names. Both inputs
    /// must come straight from measure nodes, whose output ports are named by their measure.
    fn require_comparable(
        &self,
        qualified: &str,
        objective: &str,
        signature: &OperatorSignature,
        bound: &BTreeMap<String, Address>,
    ) -> Result<(), String> {
        if self
            .context
            .signatures
            .get(&format!("operator/compare/{objective}"))
            != Some(signature)
        {
            return Err(format!(
                "{qualified} names objective {objective}, which the captured code policy does not declare"
            ));
        }
        let mut measured = BTreeSet::new();
        for port in ["baseline", "candidate"] {
            let address = bound
                .get(port)
                .ok_or_else(|| format!("{qualified} lacks {port}"))?;
            let producer = self
                .graph
                .nodes
                .get(&address.node)
                .ok_or_else(|| format!("Unknown producer {}", address.qualified()))?;
            if !matches!(
                producer.operator,
                CompiledOperator::Primitive {
                    operator: TaskOperatorV1::Measure { .. },
                    ..
                }
            ) {
                return Err(format!(
                    "{qualified} {port} must be a Measurement straight from a measure node"
                ));
            }
            measured.insert(address.port.clone());
        }
        let [measure] = measured.iter().collect::<Vec<_>>()[..] else {
            return Err(format!(
                "{qualified} compares Measurements of different measures: {}",
                measured.into_iter().collect::<Vec<_>>().join(" and ")
            ));
        };
        if !self
            .context
            .signatures
            .contains_key(&format!("operator/compare/{objective}/{measure}"))
        {
            return Err(format!(
                "{qualified}: objective {objective} does not compare measure {measure}"
            ));
        }
        Ok(())
    }

    fn available(&self, address: &Address, conditions: &[CompiledCondition]) -> bool {
        self.availability.get(address).is_none_or(|required| {
            required
                .iter()
                .all(|condition| conditions.contains(condition))
        })
    }

    fn port(&self, address: &Address) -> Result<&PipelinePortV1, String> {
        self.graph
            .nodes
            .get(&address.node)
            .and_then(|n| n.contract.outputs.get(&address.port))
            .ok_or_else(|| format!("Unknown producer {}", address.qualified()))
    }

    /// The effective slot of an already compiled Worker node, or `None` for any other producer.
    fn worker_slot(&self, node: &str) -> Option<&str> {
        match &self.graph.nodes.get(node)?.operator {
            CompiledOperator::Primitive {
                operator: TaskOperatorV1::Worker { slot },
                ..
            } => Some(slot.as_str()),
            _ => None,
        }
    }

    fn compatible(&self, source: &Address, target: &PipelinePortV1) -> Result<(), String> {
        let produced = self.port(source)?;
        if produced.artifact_type != target.artifact_type
            || produced.cardinality != target.cardinality
            || (produced.optional && !target.optional)
        {
            return Err(format!("Incompatible producer {}", source.qualified()));
        }
        Ok(())
    }

    fn affinity(
        &self,
        address: &Address,
        affinity: &PortAffinityV1,
        inputs: &BTreeMap<String, Address>,
    ) -> Result<(), String> {
        let (input, derived) = match affinity {
            PortAffinityV1::Unbound {} => return Ok(()),
            PortAffinityV1::SameAs { input } => (input, false),
            PortAffinityV1::DerivedFrom { input } => (input, true),
        };
        let source = inputs
            .get(input)
            .and_then(|p| self.lineage.get(p))
            .ok_or_else(|| format!("Affinity input {input} is unavailable"))?;
        let lineage = self
            .lineage
            .get(address)
            .ok_or("Producer has no Snapshot lineage")?;
        if (!derived && lineage == source) || (derived && lineage.derived_from(source)) {
            Ok(())
        } else {
            Err(format!(
                "Producer {} violates Snapshot lineage",
                address.qualified()
            ))
        }
    }

    fn expand(
        &mut self,
        name: &str,
        scope: &str,
        inputs: &BTreeMap<String, Address>,
        slot_mapping: &BTreeMap<String, String>,
        inherited: &[CompiledCondition],
    ) -> Result<Boundary, String> {
        if self.stack.len() >= self.context.max_depth || self.stack.iter().any(|n| n == name) {
            return Err(format!(
                "Recursive Pipeline or expansion depth exceeded at {name}"
            ));
        }
        let definition = self
            .context
            .pipelines
            .get(name)
            .ok_or_else(|| format!("Pipeline {name} is not installed"))?
            .clone();
        definition.validate()?;
        if definition
            .contract
            .inputs
            .values()
            .chain(definition.contract.outputs.values())
            .any(|port| port.artifact_type == DIFF_SUBJECT_V1)
        {
            return Err(format!(
                "Pipeline {name} declares a {DIFF_SUBJECT_V1} port; the kernel builds the Diff \
                 Subject for each judging Worker, so no Pipeline takes or returns one"
            ));
        }
        refuse_retired_ports(&definition.contract)
            .map_err(|error| format!("Pipeline {name}: {error}"))?;
        self.stack.push(name.into());
        for (port_name, port) in &definition.contract.inputs {
            match inputs.get(port_name) {
                Some(source) => {
                    self.compatible(source, port)?;
                    self.affinity(source, &port.affinity, inputs)?;
                    if !port.optional && !self.available(source, inherited) {
                        return Err(format!(
                            "{scope} requires a conditionally unavailable input"
                        ));
                    }
                }
                None if port.optional => (),
                None => return Err(format!("{scope} lacks required input {port_name}")),
            }
        }
        if inputs
            .keys()
            .any(|p| !definition.contract.inputs.contains_key(p))
        {
            return Err(format!("{scope} binds an undeclared child input"));
        }
        let mut slots = BTreeMap::new();
        for (local, slot) in &definition.slots {
            let qualified = slot_mapping
                .get(local)
                .cloned()
                .unwrap_or_else(|| format!("{scope}.slots.{local}"));
            if let Some(parent) = self.graph.slots.get(&qualified) {
                if parent.role != slot.role
                    || parent.input_type != slot.input_type
                    || parent.output_type != slot.output_type
                    || parent.min_attempts < slot.min_attempts
                    || parent.max_attempts > slot.max_attempts
                    || parent.recovery_allowance() > slot.recovery_allowance()
                {
                    return Err(format!(
                        "Child slot {local} has an incompatible parent binding"
                    ));
                }
                if parent.worker != slot.worker && !slot.allow_local_replacement {
                    return Err(format!(
                        "Child slot {local} forbids replacing its Worker package"
                    ));
                }
            } else {
                let mut resolved = slot.clone();
                if let Some(worker) = self.context.slot_workers.get(&qualified) {
                    resolved.worker = worker.clone();
                }
                resolved.independent_from.clear();
                self.graph.slots.insert(qualified.clone(), resolved);
            }
            let effective = &self.graph.slots[&qualified].worker;
            if effective != &slot.worker {
                if !slot.allow_local_replacement {
                    return Err(format!("Slot {qualified} forbids Worker replacement"));
                }
                let original = self
                    .context
                    .signatures
                    .get(&format!("worker/{}", slot.worker))
                    .ok_or("Default Worker signature is missing")?;
                let replacement = self
                    .context
                    .signatures
                    .get(&format!("worker/{effective}"))
                    .ok_or("Replacement Worker signature is missing")?;
                if original.contract != replacement.contract
                    || original.worker_input_type != replacement.worker_input_type
                    || original.worker_output_type != replacement.worker_output_type
                    || original.outcome_port != replacement.outcome_port
                    || !replacement.roles.contains(&slot.role)
                    || !replacement.effects.is_subset(&original.effects)
                    || original.evidence.iter().any(|(port, policies)| {
                        !policies
                            .is_subset(replacement.evidence.get(port).unwrap_or(&BTreeSet::new()))
                    })
                    || original.retains.iter().any(|(port, inputs)| {
                        !inputs.is_subset(replacement.retains.get(port).unwrap_or(&BTreeSet::new()))
                    })
                {
                    return Err(format!(
                        "Replacement Worker violates slot {qualified}'s public contract or authority"
                    ));
                }
                self.graph
                    .replaced_workers
                    .entry(qualified.clone())
                    .or_default()
                    .insert(slot.worker.clone());
            }
            slots.insert(local.clone(), qualified);
        }
        if slot_mapping
            .keys()
            .any(|s| !definition.slots.contains_key(s))
        {
            return Err(format!("{scope} maps an undeclared child slot"));
        }
        for (local, slot) in &definition.slots {
            for other in &slot.independent_from {
                if slots[local] == slots[other] {
                    return Err(format!(
                        "{scope} maps independent slots to the same Worker slot"
                    ));
                }
                self.graph
                    .slots
                    .get_mut(&slots[local])
                    .expect("resolved slot")
                    .independent_from
                    .insert(slots[other].clone());
            }
        }
        let mut values: BTreeMap<(String, String), Address> = BTreeMap::new();
        let mut pending: BTreeMap<_, _> = definition
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.clone()))
            .collect();
        // Worker Notes are a node-private warm layer. A Worker node that declares an optional
        // Notes input and binds nothing receives the Notes of the one earlier Worker node on the
        // same effective slot, in definition order (a repair or a second pass), and nothing
        // else: the binding is inserted here so the scheduler orders the two nodes and the
        // cross-slot check below still validates it; two candidates are ambiguous and refused.
        {
            let notes_ports = |slot: &str| -> Option<(Option<String>, Option<String>)> {
                let effective = slots.get(slot)?;
                let declaration = self.graph.slots.get(effective)?;
                let signature = self
                    .context
                    .signatures
                    .get(&format!("worker/{}", declaration.worker))?;
                let notes = |port: &PipelinePortV1| {
                    port.artifact_type == af_contracts::task::WORKER_NOTES_V1
                };
                let input = signature
                    .contract
                    .inputs
                    .iter()
                    .find(|(_, port)| notes(port) && port.optional)
                    .map(|(name, _)| name.clone());
                let output = signature
                    .contract
                    .outputs
                    .iter()
                    .find(|(_, port)| notes(port))
                    .map(|(name, _)| name.clone());
                Some((input, output))
            };
            for (index, node) in definition.nodes.iter().enumerate() {
                let TaskOperatorV1::Worker { slot } = &node.operator else {
                    continue;
                };
                let Some((Some(input_port), _)) = notes_ports(slot) else {
                    continue;
                };
                if node.inputs.contains_key(&input_port) {
                    continue;
                }
                let sources: Vec<(String, String)> = definition.nodes[..index]
                    .iter()
                    .filter_map(|earlier| {
                        let TaskOperatorV1::Worker { slot: earlier_slot } = &earlier.operator
                        else {
                            return None;
                        };
                        if slots.get(earlier_slot) != slots.get(slot) {
                            return None;
                        }
                        let (_, output_port) = notes_ports(earlier_slot)?;
                        Some((earlier.id.clone(), output_port?))
                    })
                    .collect();
                match sources.len() {
                    0 => {}
                    1 => {
                        let (source, port) = sources.into_iter().next().expect("one source");
                        pending
                            .get_mut(&node.id)
                            .expect("every definition node is pending")
                            .inputs
                            .insert(input_port, ValueRefV1::Node { node: source, port });
                    }
                    _ => {
                        return Err(format!(
                            "{scope}.{} has more than one same-slot Notes source",
                            node.id
                        ));
                    }
                }
            }
        }
        while !pending.is_empty() {
            let mut progressed = false;
            for local in pending.keys().cloned().collect::<Vec<_>>() {
                let node = &pending[&local];
                if node
                    .when
                    .as_ref()
                    .is_some_and(|condition| pending.contains_key(&condition.node))
                    || node.inputs.values().any(|v| match v {
                        ValueRefV1::Input { .. } => false,
                        ValueRefV1::Node { node, .. } => pending.contains_key(node),
                    })
                {
                    continue;
                }
                let mut conditions = inherited.to_vec();
                if let Some(condition) = &node.when {
                    let receipts: BTreeSet<_> = values
                        .iter()
                        .filter(|((n, _), address)| {
                            n == &condition.node && self.outcomes.contains(*address)
                        })
                        .map(|(_, address)| address.clone())
                        .collect();
                    if receipts.len() != 1 {
                        return Err(format!(
                            "{}.{} condition requires one trusted outcome port",
                            scope, node.id
                        ));
                    }
                    let source = receipts.into_iter().next().expect("one receipt");
                    if !self.available(&source, inherited) {
                        return Err(
                            "Branch condition is not available on every enclosing path".into()
                        );
                    }
                    let compiled = CompiledCondition {
                        source,
                        outcome: condition.outcome,
                    };
                    if conditions
                        .iter()
                        .any(|old| old.source == compiled.source && old.outcome != compiled.outcome)
                    {
                        return Err("Branch condition contradicts its enclosing path".into());
                    }
                    if !conditions.contains(&compiled) {
                        conditions.push(compiled);
                    }
                }
                let mut bound = BTreeMap::new();
                for (port, reference) in &node.inputs {
                    match resolve(reference, inputs, &values) {
                        Some(address) => {
                            bound.insert(port.clone(), address);
                        }
                        None if matches!(reference, ValueRefV1::Input {port} if definition.contract.inputs[port].optional) =>
                            {}
                        None => {
                            return Err(format!("{}.{} has an unavailable input", scope, node.id));
                        }
                    }
                }
                let qualified = format!("{scope}.nodes.{}", node.id);
                let outputs = match &node.operator {
                    TaskOperatorV1::Call { pipeline, bindings } => {
                        let mapped = bindings
                            .iter()
                            .map(|(child, parent)| {
                                slots
                                    .get(parent)
                                    .cloned()
                                    .map(|p| (child.clone(), p))
                                    .ok_or("Unknown parent slot")
                            })
                            .collect::<Result<BTreeMap<_, _>, _>>()?;
                        let (outputs, _) =
                            self.expand(pipeline, &qualified, &bound, &mapped, &conditions)?;
                        outputs
                    }
                    TaskOperatorV1::Select {} => self.select(&qualified, &bound, &conditions)?,
                    operator => {
                        let (signature_name, operator) = match operator {
                            TaskOperatorV1::Worker { slot }
                            | TaskOperatorV1::Verify { slot }
                            | TaskOperatorV1::FixVerify { slot }
                            | TaskOperatorV1::ReviewScatter { slot, .. } => {
                                let effective = &slots[slot];
                                let declaration = &self.graph.slots[effective];
                                let key = format!("worker/{}", declaration.worker);
                                let signature = self
                                    .context
                                    .signatures
                                    .get(&key)
                                    .ok_or("Worker has no trusted signature")?;
                                if !signature.roles.contains(&declaration.role)
                                    || signature.worker_input_type.as_ref()
                                        != Some(&declaration.input_type)
                                    || signature.worker_output_type.as_ref()
                                        != Some(&declaration.output_type)
                                {
                                    return Err(format!(
                                        "Worker {} does not implement slot {slot}",
                                        declaration.worker
                                    ));
                                }
                                let operator = match operator {
                                    TaskOperatorV1::Worker { .. } => TaskOperatorV1::Worker {
                                        slot: effective.clone(),
                                    },
                                    TaskOperatorV1::Verify { .. } => TaskOperatorV1::Verify {
                                        slot: effective.clone(),
                                    },
                                    TaskOperatorV1::ReviewScatter { max_fanout, .. } => {
                                        TaskOperatorV1::ReviewScatter {
                                            slot: effective.clone(),
                                            max_fanout: *max_fanout,
                                        }
                                    }
                                    _ => TaskOperatorV1::FixVerify {
                                        slot: effective.clone(),
                                    },
                                };
                                (key, operator)
                            }
                            TaskOperatorV1::OptimizationExperiment {
                                baseline_slot,
                                candidate_slot,
                            } => (
                                "operator/optimization-experiment".into(),
                                TaskOperatorV1::OptimizationExperiment {
                                    baseline_slot: slots[baseline_slot].clone(),
                                    candidate_slot: slots[candidate_slot].clone(),
                                },
                            ),
                            TaskOperatorV1::ReviewReduce {}
                                if bound.get("decisions").is_some_and(|address| self.port(address).is_ok_and(|port| port.artifact_type == af_contracts::task::review_decisions::REVIEW_DECISIONS_V1)) =>
                            {
                                ("operator/review-decisions".into(), operator.clone())
                            }
                            other => (format!("operator/{}", operator_name(other)?), other.clone()),
                        };
                        let composed = match &operator {
                            TaskOperatorV1::ReviewIntegrate { reviewers, .. } => {
                                Some(review_integration_signature(
                                    self.context
                                        .signatures
                                        .get(&signature_name)
                                        .ok_or("No installed native Integration")?,
                                    reviewers,
                                )?)
                            }
                            TaskOperatorV1::Measure { measures } => {
                                Some(self.measure_signature(&qualified, measures)?)
                            }
                            TaskOperatorV1::ReviewScatter { .. } => {
                                let child = self
                                    .context
                                    .signatures
                                    .get(&signature_name)
                                    .ok_or("Review Scatter has no captured Worker signature")?;
                                diff_subject_port(
                                    &qualified,
                                    &TaskOperatorV1::Verify {
                                        slot: String::new(),
                                    },
                                    child,
                                    &bound,
                                )?;
                                let mut parent = child.clone();
                                parent.contract.inputs.remove(DIFF_SUBJECT_PORT);
                                let slice = parent.contract.inputs.remove("slice").ok_or(
                                    "Review Scatter Worker requires an explicit typed slice input",
                                )?;
                                if slice.artifact_type != af_contracts::contract::REVIEW_SLICE_V1
                                    || slice.optional
                                    || slice.cardinality != af_contracts::PortCardinality::One
                                    || child.contract.outputs.len() != 1
                                    || child.contract.outputs.get("result").is_none_or(|p| {
                                        p.artifact_type
                                            != af_contracts::contract::REVIEWER_RESULT_V2
                                            || p.optional
                                    })
                                    || !child.roles.contains("review")
                                {
                                    return Err("Review Scatter requires a Review Worker with one typed result and Slice".into());
                                }
                                let mut slices = slice;
                                slices.artifact_type = af_contracts::contract::SLICE_SET_V1.into();
                                parent.contract.inputs.insert("slices".into(), slices);
                                let mut output = child.contract.outputs["result"].clone();
                                output.artifact_type = af_contracts::contract::SHARD_SET_V1.into();
                                parent.contract.outputs =
                                    BTreeMap::from([("result".into(), output)]);
                                parent.attempt = None;
                                parent.outcome_port = None;
                                parent.retains = BTreeMap::from([(
                                    "result".into(),
                                    parent.contract.inputs.keys().cloned().collect(),
                                )]);
                                Some(parent)
                            }
                            TaskOperatorV1::ReviewReduceShards { reviewers, .. } => {
                                let mut signature = self
                                    .context
                                    .signatures
                                    .get("operator/review-reduce")
                                    .ok_or("Sharded Review has no installed reducer")?
                                    .clone();
                                for name in reviewers {
                                    let port = signature
                                        .contract
                                        .inputs
                                        .get_mut(name)
                                        .ok_or("Sharded Review names an unknown reviewer")?;
                                    port.artifact_type =
                                        af_contracts::contract::SHARD_SET_V1.into();
                                }
                                Some(signature)
                            }
                            _ => None,
                        };
                        let signature = match &composed {
                            Some(signature) => signature,
                            None => self
                                .context
                                .signatures
                                .get(&signature_name)
                                .ok_or_else(|| format!("Unsupported {signature_name}"))?,
                        };
                        signature.contract.validate()?;
                        validate_executable_review(signature)?;
                        refuse_retired_ports(&signature.contract)
                            .map_err(|error| format!("{signature_name}: {error}"))?;
                        if signature
                            .contract
                            .inputs
                            .values()
                            .any(PipelinePortV1::declares_brief)
                        {
                            return Err(format!(
                                "{signature_name} declares a Project Brief root default; only \
                                 a Pipeline root port names one"
                            ));
                        }
                        if signature.retains.iter().any(|(output, inputs)| {
                            !signature.contract.outputs.contains_key(output)
                                || inputs
                                    .iter()
                                    .any(|input| !signature.contract.inputs.contains_key(input))
                        }) {
                            return Err(
                                "Operator retention signature names an undeclared port".into()
                            );
                        }
                        if signature
                            .contract
                            .inputs
                            .keys()
                            .any(|name| name.starts_with("af_condition_"))
                        {
                            return Err("Operator input uses a reserved condition port".into());
                        }
                        if let Some(port) = &signature.outcome_port {
                            let receipt = signature
                                .contract
                                .outputs
                                .get(port)
                                .ok_or("Unknown outcome port")?;
                            if receipt.optional
                                || receipt.cardinality != af_contracts::PortCardinality::One
                            {
                                return Err("A branch outcome must be one required receipt".into());
                            }
                        }
                        if !signature
                            .effects
                            .is_subset(&self.task.authority.allowed_effects)
                        {
                            return Err(format!("Task authority does not permit {signature_name}"));
                        }
                        diff_subject_port(&qualified, &operator, signature, &bound)?;
                        for (port_name, port) in &signature.contract.inputs {
                            match bound.get(port_name) {
                                Some(source) => {
                                    self.compatible(source, port)?;
                                    self.affinity(source, &port.affinity, &bound)?;
                                    if !port.optional && !self.available(source, &conditions) {
                                        return Err(format!(
                                            "{qualified} requires an unavailable branch output"
                                        ));
                                    }
                                }
                                None if port.optional => (),
                                None => return Err(format!("{qualified} lacks {port_name}")),
                            }
                        }
                        if !matches!(operator, TaskOperatorV1::Worker { .. })
                            && signature.contract.outputs.values().any(|port| {
                                port.artifact_type == af_contracts::contract::BUILD_CACHE_V2
                            })
                        {
                            return Err(
                                "Development cache persistence requires a Worker node".into()
                            );
                        }
                        if bound
                            .contains_key(af_contracts::task::development::DEVELOPMENT_WARM_PORT)
                        {
                            return Err("Development Warm Sets are selected by the kernel, never wired by a pipeline".into());
                        }
                        for (port_name, port) in &signature.contract.inputs {
                            if port.artifact_type == af_contracts::contract::BUILD_CACHE_V2 {
                                if let Some(source) = bound.get(port_name) {
                                    let TaskOperatorV1::Worker { slot } = &operator else {
                                        return Err("Only same-slot Workers consume development Build Caches".into());
                                    };
                                    if self.worker_slot(&source.node) != Some(slot.as_str()) {
                                        return Err("Development cache continuation cannot cross Worker slots".into());
                                    }
                                }
                            }
                        }
                        if bound.contains_key(af_contracts::task::knowledge::KNOWLEDGE_PORT)
                            && signature
                                .contract
                                .inputs
                                .get(af_contracts::task::knowledge::KNOWLEDGE_PORT)
                                .is_some_and(|p| {
                                    p.artifact_type == af_contracts::task::knowledge::CONTEXT_TYPE
                                })
                        {
                            return Err("Knowledge contexts are selected by the kernel, never wired by a pipeline".into());
                        }
                        // Worker Notes are a node-private warm layer: a retry or repair node
                        // may receive the notes of an earlier node on the SAME slot, and nothing
                        // else. Slots declared independent are different slots by construction.
                        for (port_name, port) in &signature.contract.inputs {
                            if port.artifact_type != af_contracts::task::WORKER_NOTES_V1 {
                                continue;
                            }
                            let Some(source) = bound.get(port_name) else {
                                continue;
                            };
                            let TaskOperatorV1::Worker { slot } = &operator else {
                                return Err(format!(
                                    "{qualified} is not a Worker but consumes Worker Notes"
                                ));
                            };
                            if self.worker_slot(&source.node) != Some(slot.as_str()) {
                                return Err(format!(
                                    "{qualified} consumes Worker Notes from another slot; Notes never cross slots"
                                ));
                            }
                        }
                        if bound
                            .keys()
                            .any(|p| !signature.contract.inputs.contains_key(p))
                        {
                            return Err(format!("{qualified} binds an unknown operator input"));
                        }
                        if matches!(
                            operator,
                            TaskOperatorV1::RepairAccept {} | TaskOperatorV1::ReviewContinue {}
                        ) && !bound.contains_key("verification")
                        {
                            return Err(
                                "Repair acceptance must bind its reserved fix verifier".into()
                            );
                        }
                        if matches!(
                            operator,
                            TaskOperatorV1::ReviewReduce {}
                                | TaskOperatorV1::ReviewReduceShards { .. }
                        ) && signature.contract.inputs.keys().any(|input| {
                            !bound.contains_key(input) && !signature.unbound_allowed.contains(input)
                        }) {
                            return Err(format!(
                                "{qualified} must bind every configured reviewer and check; missing runtime results remain typed incomplete evidence"
                            ));
                        }
                        if matches!(operator, TaskOperatorV1::ReviewAccept {})
                            && !self.graph.calls.values().any(|call| {
                                call.coverage.get("reviewed") == bound.get("review")
                                    && call
                                        .outputs
                                        .values()
                                        .any(|address| Some(address) == bound.get("review"))
                            })
                        {
                            return Err("Implementation requires a child Pipeline's public reviewed coverage".into());
                        }
                        if let TaskOperatorV1::Compare { objective } = &operator {
                            self.require_comparable(&qualified, objective, signature, &bound)?;
                        }
                        self.require_node_capacity()?;
                        let paid = matches!(
                            operator,
                            TaskOperatorV1::Worker { .. }
                                | TaskOperatorV1::Verify { .. }
                                | TaskOperatorV1::FixVerify { .. }
                                | TaskOperatorV1::Check { .. }
                                | TaskOperatorV1::DocumentCheck {}
                                | TaskOperatorV1::ReportCheck {}
                                | TaskOperatorV1::Measure { .. }
                        );
                        if paid && signature.attempt.is_none() {
                            return Err(format!("{signature_name} has no bounded Attempt cost"));
                        }
                        if let TaskOperatorV1::Check {
                            checks,
                            remote_checks,
                        } = &operator
                        {
                            for check in checks.iter().chain(remote_checks) {
                                if self
                                    .context
                                    .signatures
                                    .get(&format!("operator/check/{check}"))
                                    != Some(signature)
                                {
                                    return Err(format!(
                                        "Pipeline {} node {}: check {check} is not installed under the captured check policy",
                                        definition.name, node.id
                                    ));
                                }
                            }
                            // Where a check runs is the pipeline's choice, but what its remote
                            // form is belongs to the policy (ADR-0140): only a check declared
                            // with a `remote` table installs its remote signature.
                            for check in remote_checks {
                                if !self.context.signatures.contains_key(&format!(
                                    "{REMOTE_CHECK_SIGNATURE_PREFIX}{check}"
                                )) {
                                    return Err(format!(
                                        "Pipeline {} node {} lists check {check} in \
                                         `remote_checks`, but the captured code policy declares \
                                         it without a `remote` table; declare \
                                         [checks.{check}.remote] or move it to `checks`",
                                        definition.name, node.id
                                    ));
                                }
                            }
                        }
                        if let Some(cost) = &signature.attempt {
                            let slot = match &operator {
                                TaskOperatorV1::Worker { slot }
                                | TaskOperatorV1::Verify { slot }
                                | TaskOperatorV1::FixVerify { slot } => self.graph.slots.get(slot),
                                _ => None,
                            };
                            self.graph.allowances.insert(
                                qualified.clone(),
                                NodeAllowance {
                                    tokens_per_attempt: cost.tokens,
                                    wall_ms_per_attempt: cost.wall_ms,
                                    max_attempts: slot.map_or(1, |s| s.max_attempts),
                                    verification_attempts: if matches!(
                                        operator,
                                        TaskOperatorV1::Verify { .. }
                                            | TaskOperatorV1::FixVerify { .. }
                                            | TaskOperatorV1::Check { .. }
                                            | TaskOperatorV1::DocumentCheck {}
                                            | TaskOperatorV1::ReportCheck {}
                                    ) || signature
                                        .evidence
                                        .values()
                                        .any(|policies| !policies.is_empty())
                                    {
                                        slot.map_or(1, |s| s.min_attempts.max(1))
                                    } else {
                                        0
                                    },
                                },
                            );
                        }
                        if let TaskOperatorV1::ReviewScatter { slot, max_fanout } = &operator {
                            let child = self
                                .context
                                .signatures
                                .get(&signature_name)
                                .ok_or("Missing Scatter Worker")?;
                            let cost = child
                                .attempt
                                .as_ref()
                                .ok_or("Review shard has no bounded Attempt allowance")?;
                            let declaration = &self.graph.slots[slot];
                            let mut inherited_inputs: BTreeMap<String, String> = child
                                .contract
                                .inputs
                                .keys()
                                .map(|n| (n.clone(), n.clone()))
                                .collect();
                            inherited_inputs.remove("slice");
                            inherited_inputs.remove(DIFF_SUBJECT_PORT);
                            self.graph.owned_children.insert(
                                qualified.clone(),
                                OwnedChildTemplateV1 {
                                    operator: CompiledOperator::Primitive {
                                        operator: TaskOperatorV1::Verify { slot: slot.clone() },
                                        signature: signature_name.clone(),
                                    },
                                    contract: child.contract.clone(),
                                    allowance: NodeAllowance {
                                        tokens_per_attempt: cost.tokens,
                                        wall_ms_per_attempt: cost.wall_ms,
                                        max_attempts: declaration.max_attempts,
                                        verification_attempts: 0,
                                    },
                                    max_children: *max_fanout,
                                    source_input: "slices".into(),
                                    item_input: "slice".into(),
                                    inherited_inputs,
                                },
                            );
                        }
                        let measures = matches!(operator, TaskOperatorV1::Measure { .. });
                        self.graph.nodes.insert(
                            qualified.clone(),
                            CompiledNode {
                                operator: CompiledOperator::Primitive {
                                    operator,
                                    signature: signature_name,
                                },
                                contract: signature.contract.clone(),
                                inputs: bound.clone(),
                                conditions: conditions.clone(),
                            },
                        );
                        let mut outputs = BTreeMap::new();
                        for (port_name, port) in &signature.contract.outputs {
                            let address = Address {
                                node: qualified.clone(),
                                port: port_name.clone(),
                            };
                            let lineage = match &port.affinity {
                                PortAffinityV1::Unbound {} => Lineage::Root(address.qualified()),
                                PortAffinityV1::SameAs { input } => self
                                    .lineage
                                    .get(bound.get(input).ok_or("Missing lineage input")?)
                                    .cloned()
                                    .ok_or("Missing lineage")?,
                                PortAffinityV1::DerivedFrom { input } => Lineage::Derived(
                                    address.clone(),
                                    Box::new(
                                        self.lineage
                                            .get(bound.get(input).ok_or("Missing lineage input")?)
                                            .cloned()
                                            .ok_or("Missing lineage")?,
                                    ),
                                ),
                            };
                            let mut retained = BTreeSet::from([address.clone()]);
                            let mut evidence = signature
                                .evidence
                                .get(port_name)
                                .cloned()
                                .unwrap_or_default();
                            if let Some(inputs) = signature.retains.get(port_name) {
                                for input in inputs {
                                    let Some(source) = bound.get(input) else {
                                        continue;
                                    };
                                    retained.insert(source.clone());
                                    if let Some(ancestors) = self.retained.get(source) {
                                        retained.extend(ancestors.iter().cloned());
                                    }
                                    if self.lineage.get(source) == Some(&lineage) {
                                        evidence.extend(
                                            self.evidence
                                                .get(source)
                                                .into_iter()
                                                .flatten()
                                                .cloned(),
                                        );
                                    }
                                }
                            }
                            self.lineage.insert(address.clone(), lineage);
                            self.retained.insert(address.clone(), retained);
                            self.availability
                                .insert(address.clone(), conditions.clone());
                            // Every Measurement of a measure node is its own outcome receipt;
                            // `when` still needs the node to have exactly one.
                            if signature.outcome_port.as_ref() == Some(port_name) || measures {
                                self.outcomes.insert(address.clone());
                            }
                            self.evidence.insert(address.clone(), evidence);
                            outputs.insert(port_name.clone(), address);
                        }
                        outputs
                    }
                };
                for (port, address) in outputs {
                    values.insert((local.clone(), port), address);
                }
                pending.remove(&local);
                progressed = true;
            }
            if !progressed {
                return Err(format!("Pipeline {name} contains a dependency cycle"));
            }
        }
        // A call must retain all verification reservations plus its unconditional paid work.
        // A declared child limit cannot make repair itself consume the protected verifier slot.
        let prefix = format!("{scope}.nodes.");
        let required_attempts = self
            .graph
            .allowances
            .iter()
            .filter(|(node, _)| node.starts_with(&prefix))
            .try_fold(0u32, |total, (node, allowance)| {
                let mandatory = if allowance.verification_attempts > 0 {
                    allowance.verification_attempts
                } else {
                    u32::from(self.graph.nodes[node].conditions == inherited)
                };
                total
                    .checked_add(mandatory)
                    .ok_or("Pipeline minimum Attempt count overflow")
            })?;
        if required_attempts > definition.max_attempts {
            self.resource_refusals.push(format!("Pipeline {name} cannot retain its verification reserves and mandatory work within {} Attempts",definition.max_attempts));
        }
        let mut outputs = BTreeMap::new();
        let mut coverage = BTreeMap::new();
        for (public, reference) in &definition.outputs {
            let address = resolve(reference, inputs, &values).ok_or("Unavailable public output")?;
            let contract = &definition.contract.outputs[public];
            self.compatible(&address, contract)?;
            self.affinity(&address, &contract.affinity, inputs)?;
            if !contract.optional && !self.available(&address, inherited) {
                return Err(format!(
                    "Required public output {public} is unavailable on some paths"
                ));
            }
            for obligation in &contract.covers {
                let producer = resolve(&definition.coverage[obligation], inputs, &values)
                    .ok_or("Unavailable evidence output")?;
                if producer != address
                    && !self
                        .retained
                        .get(&address)
                        .is_some_and(|retained| retained.contains(&producer))
                {
                    return Err(format!(
                        "Public output {public} does not retain coverage {obligation}"
                    ));
                }
                if self.evidence.get(&producer).is_none_or(BTreeSet::is_empty) {
                    return Err(format!("Coverage {obligation} has no trusted producer"));
                }
                coverage.insert(obligation.clone(), producer);
            }
            outputs.insert(public.clone(), address);
        }
        self.graph.calls.insert(
            scope.into(),
            CompiledCall {
                pipeline: name.into(),
                inputs: inputs.clone(),
                outputs: outputs.clone(),
                coverage: coverage.clone(),
                max_attempts: definition.max_attempts,
                max_parallel: definition.max_parallel,
            },
        );
        self.stack.pop();
        Ok((outputs, coverage))
    }
}

fn resolve(
    reference: &ValueRefV1,
    inputs: &BTreeMap<String, Address>,
    values: &BTreeMap<(String, String), Address>,
) -> Option<Address> {
    match reference {
        ValueRefV1::Input { port } => inputs.get(port).cloned(),
        ValueRefV1::Node { node, port } => values.get(&(node.clone(), port.clone())).cloned(),
    }
}

fn operator_name(operator: &TaskOperatorV1) -> Result<&'static str, String> {
    match operator {
        TaskOperatorV1::OptimizationProject {} => Ok("optimization-project"),
        TaskOperatorV1::OptimizationProfile {} => Ok("optimization-profile"),
        TaskOperatorV1::OptimizationPrepare {} => Ok("optimization-prepare"),
        TaskOperatorV1::OptimizationFinalize {} => Ok("optimization-finalize"),
        TaskOperatorV1::OptimizationExperiment { .. } => Ok("optimization-experiment"),
        TaskOperatorV1::PlanningContext {} => Ok("planning-context"),
        TaskOperatorV1::DocumentSeal {} => Ok("document-seal"),
        TaskOperatorV1::DocumentCheck {} => Ok("document-check"),
        TaskOperatorV1::DocumentAccept {} => Ok("document-accept"),
        TaskOperatorV1::StructuredAccept {} => Ok("structured-accept"),
        TaskOperatorV1::ReportSeal {} => Ok("report-seal"),
        TaskOperatorV1::ReportCheck {} => Ok("report-check"),
        TaskOperatorV1::ReportAccept {} => Ok("report-accept"),
        TaskOperatorV1::Seal {} => Ok("seal"),
        TaskOperatorV1::Accept {} => Ok("accept"),
        TaskOperatorV1::Check { .. } => Ok("check"),
        TaskOperatorV1::ReviewBind {} => Ok("review-bind"),
        TaskOperatorV1::ReviewBindIntegrated {} => Ok("review-bind-integrated"),
        TaskOperatorV1::ReviewIntegrate { .. } => Ok("review-integrate"),
        TaskOperatorV1::ReviewCommit {} => Ok("review-commit"),
        TaskOperatorV1::ReviewIntegrationSource {} => Ok("review-integration-source"),
        TaskOperatorV1::ReviewSlice { .. } => Ok("review-slice"),
        TaskOperatorV1::ReviewScatter { .. } => Ok("review-scatter"),
        TaskOperatorV1::ReviewReduceShards { .. } => Ok("review-reduce-shards"),
        TaskOperatorV1::ReviewReduce {} => Ok("review-reduce"),
        TaskOperatorV1::ReviewAccept {} => Ok("review-accept"),
        TaskOperatorV1::AttestFixes {} => Ok("attest-fixes"),
        TaskOperatorV1::RepairAccept {} => Ok("repair-accept"),
        TaskOperatorV1::ReviewContinue {} => Ok("review-continue"),
        TaskOperatorV1::Measure { .. } => Ok("measure"),
        TaskOperatorV1::Compare { .. } => Ok("compare"),
        _ => Err("Operator requires package expansion".into()),
    }
}

/// The Diff Subject a judging Worker reads (ADR-0254) is the kernel's: only a Worker that reads
/// its `source` without writing it declares it, on its optional `diff_subject` port with
/// `same_as source` affinity, and no Pipeline binds it, because the kernel builds it from the
/// node's source and the base it materializes, and checks it before dispatch. No operator returns
/// one.
fn diff_subject_port(
    qualified: &str,
    operator: &TaskOperatorV1,
    signature: &OperatorSignature,
    bound: &BTreeMap<String, Address>,
) -> Result<(), String> {
    if signature
        .contract
        .outputs
        .values()
        .any(|port| port.artifact_type == DIFF_SUBJECT_V1)
    {
        return Err(format!(
            "{qualified} returns a {DIFF_SUBJECT_V1}; only the kernel builds a Diff Subject"
        ));
    }
    for (name, port) in &signature.contract.inputs {
        // The name is the kernel's: invocation admission reads every `diff_subject` input as
        // the Diff Subject, so a port of another type under it would plan and then never run.
        if name == DIFF_SUBJECT_PORT && port.artifact_type != DIFF_SUBJECT_V1 {
            return Err(format!(
                "{qualified} declares `{DIFF_SUBJECT_PORT}` as {}; that input name is the \
                 kernel's Diff Subject, so it takes only {DIFF_SUBJECT_V1}; rename the port",
                port.artifact_type
            ));
        }
        if port.artifact_type != DIFF_SUBJECT_V1 {
            continue;
        }
        let judges = matches!(
            operator,
            TaskOperatorV1::Worker { .. }
                | TaskOperatorV1::Verify { .. }
                | TaskOperatorV1::FixVerify { .. }
        ) && !signature.effects.contains("write-source")
            && signature.contract.inputs.contains_key("source");
        if !judges
            || name != DIFF_SUBJECT_PORT
            || !port.optional
            || port.cardinality != af_contracts::PortCardinality::One
            || port.affinity
                != (PortAffinityV1::SameAs {
                    input: "source".into(),
                })
        {
            return Err(format!(
                "{qualified} declares {DIFF_SUBJECT_V1} on `{name}`; only a Worker that reads its \
                 `source` without writing it takes the Diff Subject, on its optional \
                 `{DIFF_SUBJECT_PORT}` port of cardinality one and `same_as source` affinity"
            ));
        }
        if bound.contains_key(name) {
            return Err(format!(
                "{qualified} binds `{name}`, which the kernel supplies; remove the binding"
            ));
        }
    }
    Ok(())
}

pub fn condition_input(index: usize) -> String {
    format!("af_condition_{index}")
}

fn outcome_name(outcome: ReceiptOutcomeV1) -> &'static str {
    match outcome {
        ReceiptOutcomeV1::Passed => "passed",
        ReceiptOutcomeV1::Failed => "failed",
        ReceiptOutcomeV1::Inconclusive => "inconclusive",
    }
}

impl CompiledTask {
    pub fn execution_allowances(&self) -> Result<BTreeMap<String, NodeAllowance>, String> {
        Ok(self.allowances.clone())
    }
}

#[cfg(test)]
mod downstream_tests {
    use super::*;

    /// `root → check → evaluate → accept`, with `report` beside `check` and `audit` gated by
    /// `check`'s outcome alone: everything that consumes `check`, through an input or a
    /// condition, directly or not, runs after it; `report` does not.
    #[test]
    fn downstream_follows_inputs_and_conditions_transitively() {
        let node = |inputs: &[(&str, &str)], conditions: &[&str]| CompiledNode {
            operator: CompiledOperator::Select,
            contract: PipelineContractV1 {
                inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
            },
            inputs: inputs
                .iter()
                .map(|(port, from)| {
                    (
                        (*port).to_owned(),
                        Address {
                            node: (*from).to_owned(),
                            port: "output".into(),
                        },
                    )
                })
                .collect(),
            conditions: conditions
                .iter()
                .map(|from| CompiledCondition {
                    source: Address {
                        node: (*from).to_owned(),
                        port: "result".into(),
                    },
                    outcome: ReceiptOutcomeV1::Passed,
                })
                .collect(),
        };
        let graph = CompiledTask {
            schema: COMPILED_TASK_SCHEMA_V7.into(),
            nodes: BTreeMap::from([
                ("root".into(), node(&[], &[])),
                ("check".into(), node(&[("source", "root")], &[])),
                ("report".into(), node(&[("source", "root")], &[])),
                ("evaluate".into(), node(&[("checks", "check")], &[])),
                ("accept".into(), node(&[("evaluation", "evaluate")], &[])),
                ("audit".into(), node(&[("source", "report")], &["check"])),
            ]),
            order: Vec::new(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            coverage: BTreeMap::new(),
            calls: BTreeMap::new(),
            slots: BTreeMap::new(),
            replaced_workers: BTreeMap::new(),
            max_parallel: 1,
            allowances: BTreeMap::new(),
            owned_children: BTreeMap::new(),
            experimental_slots: BTreeMap::new(),
            token_scopes: BTreeMap::new(),
        };
        assert_eq!(
            graph.downstream_of("check"),
            ["accept", "audit", "evaluate"]
                .map(str::to_owned)
                .into_iter()
                .collect()
        );
        assert!(graph.downstream_of("accept").is_empty());
        assert_eq!(graph.downstream_of("root").len(), 5);
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    /// One Worker node on slot `root.slots.implementer`, which declares `recovery`.
    fn graph(recovery: Option<u32>) -> CompiledTask {
        let slot = WorkerSlotV1 {
            worker: "fixture/implementer".into(),
            role: "implement".into(),
            input_type: "af/ImplementationInput@1".into(),
            output_type: "af/ImplementationReport@1".into(),
            min_attempts: 1,
            max_attempts: 1,
            allow_local_replacement: true,
            independent_from: BTreeSet::new(),
            recovery_attempts: recovery,
        };
        let node = CompiledNode {
            operator: CompiledOperator::Primitive {
                operator: TaskOperatorV1::Worker {
                    slot: "root.slots.implementer".into(),
                },
                signature: "worker/fixture/implementer".into(),
            },
            contract: PipelineContractV1 {
                inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
            },
            inputs: BTreeMap::new(),
            conditions: Vec::new(),
        };
        let mut graph = CompiledTask {
            schema: String::new(),
            nodes: BTreeMap::from([("root.nodes.implement".into(), node)]),
            order: Vec::new(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            coverage: BTreeMap::new(),
            calls: BTreeMap::new(),
            slots: BTreeMap::from([("root.slots.implementer".into(), slot)]),
            replaced_workers: BTreeMap::new(),
            max_parallel: 1,
            allowances: BTreeMap::from([(
                "root.nodes.implement".into(),
                NodeAllowance {
                    tokens_per_attempt: 10,
                    wall_ms_per_attempt: 1_000,
                    max_attempts: 1,
                    verification_attempts: 0,
                },
            )]),
            owned_children: BTreeMap::new(),
            experimental_slots: BTreeMap::new(),
            token_scopes: BTreeMap::new(),
        };
        graph.schema = COMPILED_TASK_SCHEMA_V7.into();
        graph
    }

    #[test]
    fn current_graph_preserves_recovery_defaults_and_refuses_all_retired_formats() {
        for allowance in [None, Some(0), Some(3), Some(8)] {
            let graph = graph(allowance);
            assert_eq!(graph.schema, COMPILED_TASK_SCHEMA_V7);
            graph.validate_schema().unwrap();
            let replay: CompiledTask =
                serde_json::from_slice(&serde_json::to_vec(&graph).unwrap()).unwrap();
            assert_eq!(graph, replay);
            assert_eq!(
                graph
                    .recovery_allowances()
                    .get("root.nodes.implement")
                    .copied(),
                allowance
            );
            for retired in [
                "af.compiled-task/1",
                "af.compiled-task/2",
                "af.compiled-task/3",
                "af.compiled-task/4",
                "af.compiled-task/5",
            ] {
                let mut old = graph.clone();
                old.schema = retired.into();
                assert!(old.validate_schema().is_err());
            }
        }
    }
}

#[cfg(test)]
mod executable_review_tests {
    use super::*;
    use af_contracts::task::verification::*;
    use serde_json::json;

    #[test]
    fn opt_in_requires_the_port_current_affinity_and_retention_but_ordinary_contracts_stay_valid() {
        let mut signature: OperatorSignature = serde_json::from_value(json!({
            "contract":{"inputs":{},"outputs":{}},"effects":[],"roles":[],"evidence":{},
            "worker_input_type":IMPLEMENTATION_EVALUATION_INPUT_V1
        }))
        .unwrap();
        assert!(validate_executable_review(&signature).is_err());
        let port: PipelinePortV1 = serde_json::from_value(json!({"artifact_type":IMPLEMENTATION_TEST_EVIDENCE_V1,
            "cardinality":"one","optional":false,"affinity":{"kind":"same_as","input":"source"},"covers":[]})).unwrap();
        signature
            .contract
            .inputs
            .insert("testing".into(), port.clone());
        let mut evaluation = port.clone();
        evaluation.artifact_type = TASK_EVALUATION_V1.into();
        signature
            .contract
            .outputs
            .insert("result".into(), evaluation);
        assert!(validate_executable_review(&signature).is_err());
        signature
            .retains
            .insert("result".into(), BTreeSet::from(["testing".into()]));
        validate_executable_review(&signature).unwrap();
        for field in ["optional", "affinity", "cardinality"] {
            let mut broken = signature.clone();
            let p = broken.contract.inputs.get_mut("testing").unwrap();
            match field {
                "optional" => p.optional = true,
                "affinity" => p.affinity = PortAffinityV1::Unbound {},
                _ => p.cardinality = af_contracts::PortCardinality::Many,
            }
            assert!(validate_executable_review(&broken).is_err(), "{field}");
        }
        signature.worker_input_type = Some("consumer/OrdinaryInput@1".into());
        signature.contract.inputs.clear();
        signature.retains.clear();
        validate_executable_review(&signature).unwrap();
        signature.contract.outputs.insert("testing".into(), port);
        assert!(validate_executable_review(&signature).is_err());
        signature.effects.insert("execute-checks".into());
        signature.retains.insert(
            "testing".into(),
            BTreeSet::from(["source".into(), "checks".into()]),
        );
        validate_executable_review(&signature).unwrap();
        signature.effects.insert("write-source".into());
        assert!(validate_executable_review(&signature).is_err());
    }
}
