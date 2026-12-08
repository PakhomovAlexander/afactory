//! Native plan confirmation and execution in the selected cluster namespace.

mod bundle;
mod execution;
pub(crate) use bundle::pack_input;
pub(super) use execution::{
    Answer, AnswerVersion, Candidate, Choice, Completion, Execution, FinishAssignment, GateResult,
    Stage,
};
pub(crate) use execution::{DecisionArgs, configured, decision, inbox};

use std::collections::BTreeMap;

use af_contracts::task::{
    TaskAuthorityV1, TaskLimitsV1, cluster_placement::ClusterTaskPlacementV1, is_name,
    plan::ExecutionPlan,
};
use af_graph::task::CompiledTask;
use af_store::store::task::TaskProjection;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use super::etcd::Client;
use super::placement::{self, Capability};
use super::profile::{Profile, label};
use super::{Failure, Result};

pub(super) const MAX_CONFIRMATION_BYTES: usize = 64 * 1024;

#[derive(Debug, Args)]
pub(crate) struct WorkerArgs {
    #[command(subcommand)]
    command: WorkerCommand,
}

impl WorkerArgs {
    pub(crate) fn executes_task(&self) -> bool {
        matches!(self.command, WorkerCommand::Run { .. })
    }
}

#[derive(Debug, Subcommand)]
enum WorkerCommand {
    /// Advertise an epoch's availability for a short lease
    Advertise {
        /// Machine-local cluster context
        #[arg(long)]
        context: String,
        /// Worker ID provisioned in cluster capacity
        #[arg(long)]
        worker: String,
        /// Current worker epoch recorded by cluster metadata
        #[arg(long)]
        epoch: u64,
        /// Operator-provisioned host label
        #[arg(long)]
        host: String,
        /// Capability offered by the worker
        #[arg(long)]
        capability: Capability,
    },
    /// Claim and execute the next durable stage of a confirmed Task
    Run {
        /// Original Task ID in the cluster namespace
        task_id: String,
        /// Machine-local cluster context
        #[arg(long)]
        context: String,
        /// Worker ID of the live session
        #[arg(long)]
        worker: String,
        /// Current epoch of the live session
        #[arg(long)]
        epoch: u64,
        /// Require this exact candidate package digest before running or accepting a Gate
        #[arg(long)]
        candidate_digest: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum WorkerVersion {
    #[serde(rename = "af/cluster-worker-presence@1")]
    V1,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct WorkerPresence {
    schema: WorkerVersion,
    pub worker: String,
    pub epoch: u64,
    host: String,
    pub capability: Capability,
    os: String,
    arch: String,
}

impl WorkerPresence {
    pub fn machine_matches(&self) -> bool {
        self.os == std::env::consts::OS && self.arch == std::env::consts::ARCH
    }

    pub fn can_recover_candidate(&self, origin: &Self) -> bool {
        self.worker == origin.worker
            && self.host == origin.host
            && self.os == origin.os
            && self.arch == origin.arch
            && self.capability == Capability::Compute
            && origin.capability == Capability::Compute
            && self.epoch >= origin.epoch
    }

    pub fn valid(&self) -> bool {
        self.epoch > 0
            && [&self.worker, &self.host, &self.os, &self.arch]
                .into_iter()
                .all(|value| label(value))
    }
}

pub(crate) fn worker(args: WorkerArgs) -> std::result::Result<i32, String> {
    let (context, worker, epoch, host, capability) = match args.command {
        WorkerCommand::Advertise {
            context,
            worker,
            epoch,
            host,
            capability,
        } => (context, worker, epoch, host, capability),
        WorkerCommand::Run {
            task_id,
            context,
            worker,
            epoch,
            candidate_digest,
        } => {
            return execution::run(
                &context,
                &task_id,
                &worker,
                epoch,
                candidate_digest.as_deref(),
            );
        }
    };
    crate::umask_guard::ensure_non_group_writable_umask()?;
    crate::storage::ensure_worker_disk_floor()?;
    let profile = profile(&context)?;
    let presence = WorkerPresence {
        schema: WorkerVersion::V1,
        worker,
        epoch,
        host,
        capability,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
    };
    Client::with(&profile, None, |client| client.advertise_worker(&presence))
        .map_err(|failure| diagnostic(&context, failure))?;
    println!("Worker {} advertised at epoch {}", presence.worker, epoch);
    Ok(0)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Version {
    #[serde(rename = "af/cluster-task-confirmation@3")]
    V3,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    capability: Capability,
    required_host: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirmation {
    schema: Version,
    pub task_id: String,
    pub owner: String,
    pub plan_id: String,
    task_revision_id: String,
    source_snapshot_id: String,
    namespace_id: String,
    pub placement: ClusterTaskPlacementV1,
    authority: TaskAuthorityV1,
    pub limits: TaskLimitsV1,
    steps: BTreeMap<String, Step>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) parent: Option<super::scenario::Binding>,
}

impl Confirmation {
    fn eligible(&self, worker: &WorkerPresence, capability: Capability) -> bool {
        worker.capability == capability
            && self
                .steps
                .values()
                .filter(|step| step.capability == capability)
                .all(|step| {
                    step.required_host
                        .as_ref()
                        .is_none_or(|host| host == &worker.host)
                })
    }

    pub(super) fn eligible_worker(&self, worker: &WorkerPresence) -> bool {
        self.eligible(worker, worker.capability)
    }

    pub(super) fn bound_to(&self, binding: &super::scenario::Binding) -> bool {
        self.parent.as_ref() == Some(binding) && self.matches_child(binding)
    }

    fn matches_child(&self, binding: &super::scenario::Binding) -> bool {
        binding.valid()
            && self.task_id == binding.task_id
            && self.plan_id == binding.plan_id
            && self.task_revision_id == binding.revision_id
            && self.namespace_id == binding.namespace_id
    }

    pub fn validate(&self, task_id: &str, profile: &Profile) -> Result<()> {
        if !is_name(task_id)
            || self.task_id != task_id
            || self
                .parent
                .as_ref()
                .is_some_and(|binding| !self.matches_child(binding))
            || [
                &self.owner,
                &self.plan_id,
                &self.task_revision_id,
                &self.source_snapshot_id,
            ]
            .into_iter()
            .any(|id| !af_contracts::is_digest(id))
            || self.placement.validate().is_err()
            || self.namespace_id != profile.namespace_id(&self.placement.context)
            || self.authority.validate().is_err()
            || self.limits.validate().is_err()
            || self.steps.is_empty()
            || self.steps.iter().any(|(node, step)| {
                node.len() > 1024
                    || !node.split('.').all(is_name)
                    || step
                        .required_host
                        .as_deref()
                        .is_some_and(|host| !label(host))
                    || step.required_host.as_ref() != self.placement.required_hosts.get(node)
            })
            || self
                .placement
                .required_hosts
                .keys()
                .any(|node| !self.steps.contains_key(node))
        {
            return Err(Failure::InvalidInput);
        }
        Ok(())
    }
}

pub(crate) fn confirm(
    task: &TaskProjection,
    owner: String,
    plan: &ExecutionPlan,
    placement: ClusterTaskPlacementV1,
    graph: &CompiledTask,
    input_package: &std::path::Path,
    parent: Option<&super::scenario::Attachment>,
) -> std::result::Result<Status, String> {
    let steps = graph
        .nodes
        .keys()
        .filter_map(|node| {
            let capability = placement::step_capability(graph, node)?;
            Some((
                node.clone(),
                Step {
                    capability,
                    required_host: placement.required_hosts.get(node).cloned(),
                },
            ))
        })
        .collect();
    let profile = profile(&placement.context)?;
    if profile.plan_id(&placement.context, None) != placement.attach_plan_id {
        return Err("Cluster attach profile differs from the confirmed Task plan".into());
    }
    let record = Confirmation {
        schema: Version::V3,
        task_id: task.task_id.clone(),
        owner,
        plan_id: task.plan_id.clone().ok_or("Task has no captured plan")?,
        task_revision_id: plan.task_revision_id.clone(),
        source_snapshot_id: placement::source_snapshot(&task.revision)?.into(),
        namespace_id: profile.namespace_id(&placement.context),
        placement,
        authority: plan.authority.clone(),
        limits: plan.limits.clone(),
        steps,
        parent: parent.map(|attachment| attachment.binding.clone()),
    };
    Client::with(&profile, None, |client| {
        let known = match parent {
            Some(parent) => client.scenario_child(parent)?,
            None => client.confirmed_task(&record.task_id)?,
        };
        if let Some(known) = known {
            if known.record != record {
                return Err(Failure::RetryMismatch);
            }
            return Ok(known);
        }
        let input = execution::publish(
            &record.placement.context,
            &profile,
            client,
            &record,
            "input",
            input_package,
            parent,
        )?;
        let run = Execution {
            schema: execution::Version::V3,
            input,
            stage: Stage::ComputeQueued,
            artifact_unreadable: false,
        };
        client.confirm_task(&record, &run, parent)?;
        client
            .confirmed_task(&record.task_id)?
            .ok_or(Failure::InvalidResponse)
    })
    .map_err(|failure| diagnostic(&record.placement.context, failure))
}

pub(super) fn profile(context: &str) -> std::result::Result<Profile, String> {
    let profile = Profile::load(context).map_err(|failure| diagnostic(context, failure))?;
    super::artifacts::require_metadata_credentials(&profile)
        .map_err(|failure| diagnostic(context, failure))?;
    Ok(profile)
}

pub(crate) fn present_confirmed(
    context: &str,
    task: &str,
    plan: &str,
    json: bool,
) -> std::result::Result<bool, String> {
    let profile = profile(context)?;
    let Some(status) = Client::with(&profile, None, |client| client.confirmed_task(task))
        .map_err(|failure| diagnostic(context, failure))?
    else {
        return Ok(false);
    };
    if status.record.plan_id != plan || status.record.placement.context != context {
        return Err("Plan confirmation differs from the cluster's recorded Task plan".into());
    }
    status.present(json);
    Ok(true)
}

pub(crate) fn show(
    context: &str,
    task_id: &str,
    local_identity: Option<(&str, &str)>,
    json: bool,
) -> std::result::Result<bool, String> {
    let profile = profile(context)?;
    let receipt = Client::with(&profile, None, |client| client.confirmed_task(task_id))
        .map_err(|failure| diagnostic(context, failure))?;
    let Some(status) = receipt else {
        return Ok(false);
    };
    let record = &status.record;
    if record.placement.context != context
        || local_identity
            .is_some_and(|(owner, plan)| record.owner != owner || record.plan_id != plan)
    {
        return Err("Cluster confirmation differs from this context or native Task plan".into());
    }
    status.present(json);
    Ok(true)
}

pub(crate) struct Status {
    revision: u64,
    pub(super) record: Confirmation,
    missing_hosts: BTreeMap<String, String>,
    execution: Option<Execution>,
    execution_revision: u64,
    answer: Option<Answer>,
    reconciliation: bool,
}

impl Status {
    pub(super) fn new(revision: u64, record: Confirmation, workers: &[WorkerPresence]) -> Self {
        let missing_hosts = record
            .steps
            .iter()
            .filter_map(|(node, step)| {
                let host = step.required_host.as_ref()?;
                (!workers
                    .iter()
                    .any(|worker| worker.host == *host && worker.capability == step.capability))
                .then(|| (node.clone(), host.clone()))
            })
            .collect();
        Self {
            revision,
            record,
            missing_hosts,
            execution: None,
            execution_revision: 0,
            answer: None,
            reconciliation: false,
        }
    }

    pub(super) fn with_execution(
        mut self,
        revision: u64,
        run: Execution,
        answer: Option<Answer>,
        reconciliation: bool,
    ) -> Self {
        self.missing_hosts.retain(|node, _| match run.stage {
            Stage::ComputeQueued => true,
            Stage::Computing { .. } => false,
            Stage::Publishing { .. } | Stage::GateQueued { .. } => {
                self.record.steps[node].capability == Capability::Build
            }
            Stage::AwaitingDecision { .. } | Stage::Finishing { .. } if answer.is_some() => {
                self.record.steps[node].capability == Capability::Compute
            }
            _ => false,
        });
        self.execution_revision = revision;
        self.execution = Some(run);
        self.answer = answer;
        self.reconciliation = reconciliation;
        self
    }

    pub(super) fn decision(&self) -> Option<serde_json::Value> {
        if self.answer.is_some() {
            return None;
        }
        let Stage::AwaitingDecision { result } = &self.execution.as_ref()?.stage else {
            return None;
        };
        Some(serde_json::json!({
            "id": self.record.task_id,
            "revision": self.execution_revision.to_string(),
            "result": result.receipt,
            "passed": result.passed,
        }))
    }

    pub(super) fn phase(&self) -> &str {
        if self
            .answer
            .as_ref()
            .is_some_and(|answer| answer.choice == Choice::Reject)
            && self
                .execution
                .as_ref()
                .is_some_and(|run| matches!(run.stage, Stage::Finished { .. }))
        {
            "rejected"
        } else if self.reconciliation {
            "reconciliation_required"
        } else if !self.missing_hosts.is_empty() {
            "placement_wait"
        } else if self
            .execution
            .as_ref()
            .is_some_and(|run| run.artifact_unreadable)
        {
            "artifact_wait"
        } else if self.answer.is_some()
            && self
                .execution
                .as_ref()
                .is_some_and(|run| matches!(run.stage, Stage::AwaitingDecision { .. }))
        {
            "finish_queued"
        } else {
            self.execution
                .as_ref()
                .map_or("compute_queued", Execution::phase)
        }
    }

    pub(super) fn inbox_item(&self) -> serde_json::Value {
        serde_json::json!({
            "task_id": self.record.task_id,
            "status": self.phase(),
            "missing_hosts": self.missing_hosts,
        })
    }

    fn document(&self) -> serde_json::Value {
        serde_json::json!({
            "schema": "af/cluster-task-status@7",
            "metadata_revision": self.revision.to_string(),
            "status": self.phase(),
            "missing_hosts": self.missing_hosts,
            "confirmation": self.record,
            "execution": self.execution,
            "decision": self.decision(),
            "answer": self.answer,
        })
    }

    pub(crate) fn present(self, json: bool) {
        if json {
            println!("{}", self.document());
            return;
        }
        println!("Task {} · {}", self.record.task_id, self.phase());
        if let Some(decision) = self.decision() {
            println!(
                "Decision {} · revision {} · Gate result {}",
                decision["id"], decision["revision"], decision["result"]
            );
        }
        if let Some(answer) = &self.answer {
            println!(
                "Decision {:?} · Gate result {}",
                answer.choice, answer.result
            );
        }
        for (node, host) in self.missing_hosts {
            println!("  {node}: waiting for an eligible worker on host={host}");
        }
        if let Some(stage) = self.execution.as_ref().map(|execution| &execution.stage) {
            if let Some(candidate) = stage.candidate() {
                println!("Gate candidate Snapshot: {}", candidate.snapshot);
                println!("Gate candidate package: {}", candidate.package.content_id);
            }
            if let Some(result) = stage.result() {
                println!(
                    "Gate receipt: {} (worker {} epoch {})",
                    result.receipt, result.builder.worker, result.builder.epoch
                );
            }
            if let Stage::Finished { completion, .. } = stage {
                println!("Native Task result: {}", completion.result_id);
                println!("Native Task run report: {}", completion.report_id);
            }
        }
        let record = self.record;
        println!("Plan {}", record.plan_id);
        println!("Task source Snapshot: {}", record.source_snapshot_id);
        println!("Task token ceiling: {}", record.limits.tokens);
        for (node, step) in record.steps {
            let capability = step.capability.as_str();
            match step.required_host {
                Some(host) => println!("  {node}: {capability}, requires host={host}"),
                None => println!("  {node}: {capability}, any eligible host"),
            }
        }
    }
}

pub(super) fn diagnostic(context: &str, failure: Failure) -> String {
    let code = serde_json::to_value(failure).unwrap_or_default();
    let next = match failure {
        Failure::Ambiguous => "repeat the same request to reconcile its outcome",
        Failure::ScenarioFenced => "inspect the parent Scenario Run",
        Failure::Unavailable => "check the pinned metadata quorum",
        Failure::Unauthorized => "ask the owner for the cluster metadata grant",
        Failure::NotAttached => "attach the exact cluster profile",
        Failure::RetryMismatch => "inspect the existing confirmation and use a new Task ID",
        Failure::ProviderReconciliationRequired => {
            "reconcile the original Provider exposure before continuing"
        }
        _ => "check the captured plan and pinned cluster profile",
    };
    format!(
        "Cluster context {context}: {}; {next}",
        code.as_str().unwrap_or("invalid_response")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn presence_matches_the_shipped_schema() {
        let sample = json!({
            "schema": "af/cluster-worker-presence@1",
            "worker": "builder",
            "epoch": 1,
            "host": "macbook",
            "capability": "build",
            "os": "macos",
            "arch": "aarch64",
        });
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../schemas/cluster-worker-presence-v1.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let presence: WorkerPresence = serde_json::from_value(sample.clone()).unwrap();
        assert!(presence.valid());
        assert_eq!(serde_json::to_value(presence).unwrap(), sample);
        assert!(validator.is_valid(&sample));
        for (field, value) in [
            ("schema", json!("af/cluster-worker-presence@0")),
            ("host", json!("other/host")),
            ("epoch", json!(0)),
            ("capability", json!("unknown")),
            ("unexpected", json!(true)),
        ] {
            let mut rejected = sample.clone();
            rejected[field] = value;
            assert!(!validator.is_valid(&rejected));
            assert!(
                !serde_json::from_value::<WorkerPresence>(rejected)
                    .is_ok_and(|worker| worker.valid())
            );
        }
    }

    #[test]
    fn confirmation_and_status_match_the_shipped_schema() {
        let profile: Profile = serde_json::from_value(super::super::tests::profile()).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let value = json!({
            "schema": "af/cluster-task-confirmation@3",
            "task_id": "original-task",
            "owner": digest,
            "plan_id": digest,
            "task_revision_id": digest,
            "source_snapshot_id": digest,
            "namespace_id": profile.namespace_id("lab"),
            "placement": {
                "schema": "af/cluster-task-placement@1",
                "context": "lab",
                "attach_plan_id": profile.plan_id("lab", None),
                "required_hosts": {"root.nodes.gate": "macbook"},
            },
            "authority": {
                "policy_id": digest,
                "allowed_effects": ["execute-checks", "write-source"],
                "data_destinations": [],
            },
            "limits": {
                "tokens": 1,
                "max_attempts": 2,
                "deadline_unix_ms": 60_000,
                "verification": {"attempts": 1, "tokens": 0, "wall_ms": 1000},
            },
            "parent": null,
            "steps": {
                "root.nodes.gate": {"capability": "build", "required_host": "macbook"},
                "root.nodes.work": {"capability": "compute", "required_host": null},
            },
        });
        let record: Confirmation = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(record.validate("original-task", &profile), Ok(()));
        assert_eq!(
            record.validate("other-task", &profile),
            Err(Failure::InvalidInput)
        );
        assert_eq!(serde_json::to_value(&record).unwrap(), value);
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../schemas/cluster-task-status-v7.json"
        ))
        .unwrap();
        let registry = jsonschema::Registry::new()
            .add(
                "urn:af:schema:cluster-scenario-child:1",
                jsonschema::Resource::from_contents(
                    serde_json::from_str::<Value>(include_str!(
                        "../../../../schemas/cluster-scenario-child-v1.json"
                    ))
                    .unwrap(),
                ),
            )
            .unwrap()
            .add(
                "urn:af:schema:task-primitives:1",
                jsonschema::Resource::from_contents(
                    serde_json::from_str::<Value>(include_str!(
                        "../../../../schemas/task-primitives-v1.json"
                    ))
                    .unwrap(),
                ),
            )
            .unwrap()
            .prepare()
            .unwrap();
        let validator = jsonschema::options()
            .with_registry(&registry)
            .build(&schema)
            .unwrap();
        let input: crate::cluster::artifacts::Object = serde_json::from_value(json!({
            "cluster": profile.cluster_id,
            "generation": profile.generation,
            "namespace": profile.namespace,
            "version": "test-input",
            "content_id": digest,
            "length": 100,
        }))
        .unwrap();
        let execution = Execution {
            schema: execution::Version::V3,
            input,
            stage: Stage::ComputeQueued,
            artifact_unreadable: false,
        };
        let document = Status::new(42, record, &[])
            .with_execution(42, execution, None, false)
            .document();
        assert!(validator.is_valid(&document));
        let mut child = document.clone();
        child["confirmation"]["parent"] = json!({
            "schema": "af/cluster-scenario-child@1",
            "run_id": "parent", "execution_id": digest, "pin_id": digest,
            "namespace_id": profile.namespace_id("lab"),
            "controller_epoch": 1, "step": "root/work", "intent_id": digest,
            "task_id": "original-task", "plan_id": digest, "revision_id": digest,
            "deadline_unix_ms": 60_000,
        });
        assert!(validator.is_valid(&child));
        let bound: Confirmation = serde_json::from_value(child["confirmation"].clone()).unwrap();
        assert_eq!(bound.validate("original-task", &profile), Ok(()));
        child["confirmation"]["parent"]["task_id"] = json!("different-task");
        let mismatched: Confirmation =
            serde_json::from_value(child["confirmation"].take()).unwrap();
        assert_eq!(
            mismatched.validate("original-task", &profile),
            Err(Failure::InvalidInput)
        );
        let mut unbound = document.clone();
        unbound["confirmation"]
            .as_object_mut()
            .unwrap()
            .remove("parent");
        assert!(!validator.is_valid(&unbound));
        assert!(serde_json::from_value::<Confirmation>(unbound["confirmation"].take()).is_err());
        assert_eq!(document["status"], "placement_wait");
        assert_eq!(
            document["missing_hosts"],
            json!({"root.nodes.gate": "macbook"})
        );

        for (key, bad) in [
            ("schema", json!("af/cluster-task-confirmation@2")),
            ("namespace_id", json!(true)),
            ("unexpected", json!(true)),
        ] {
            let mut invalid = document.clone();
            invalid["confirmation"][key] = bad;
            assert!(!validator.is_valid(&invalid));
            assert!(
                serde_json::from_value::<Confirmation>(invalid["confirmation"].take()).is_err()
            );
        }
        let mut previous = document.clone();
        previous["execution"]["schema"] = json!("af/cluster-direct-execution@2");
        assert!(!validator.is_valid(&previous));
        assert!(serde_json::from_value::<Execution>(previous["execution"].take()).is_err());

        let object = &document["execution"]["input"];
        let compute = json!({
            "schema": "af/cluster-worker-presence@1",
            "worker": "compute", "epoch": 1, "host": "runner", "capability": "compute",
            "os": "linux", "arch": "x86_64",
        });
        let builder = json!({
            "schema": "af/cluster-worker-presence@1",
            "worker": "mac", "epoch": 1, "host": "macbook", "capability": "build",
            "os": "macos", "arch": "aarch64",
        });
        let candidate = json!({"compute": compute, "package": object, "snapshot": digest});
        let gate = json!({
            "candidate": candidate, "builder": builder, "package": object,
            "receipt": digest, "passed": true,
        });
        let assignment = json!({"worker": compute, "generation": 1});
        let completion = json!({
            "assignment": assignment, "package": object, "result_id": digest,
            "report_id": digest, "accepted": true,
        });
        for (status, stage) in [
            (
                "publishing",
                json!({"phase": "publishing", "candidate": candidate}),
            ),
            (
                "finishing",
                json!({"phase": "finishing", "result": gate, "assignment": assignment, "provider_started": false}),
            ),
            (
                "finishing",
                json!({"phase": "finishing", "result": gate, "assignment": assignment,
                       "provider_started": true, "completion_package": object}),
            ),
            (
                "reconciliation_required",
                json!({"phase": "finishing", "result": gate, "assignment": assignment,
                       "provider_started": true, "provider_reconciliation": true}),
            ),
            (
                "completed",
                json!({"phase": "finished", "result": gate, "completion": completion}),
            ),
        ] {
            let mut example = document.clone();
            example["status"] = json!(status);
            example["missing_hosts"] = json!({});
            example["execution"]["stage"] = stage.clone();
            if status != "publishing" {
                example["answer"] = json!({
                    "schema": "af/cluster-direct-decision@1",
                    "result": digest,
                    "choice": "accept",
                });
            }
            assert!(validator.is_valid(&example), "{example}");
            let execution: Execution = serde_json::from_value(example["execution"].take()).unwrap();
            assert_eq!(serde_json::to_value(execution.stage).unwrap(), stage);
        }

        let mut different_namespace = value.clone();
        different_namespace["namespace_id"] = json!(digest);
        let record: Confirmation = serde_json::from_value(different_namespace).unwrap();
        assert_eq!(
            record.validate("original-task", &profile),
            Err(Failure::InvalidInput)
        );
        let mut changed = value;
        changed["steps"]["root.nodes.gate"]["required_host"] = json!("different");
        let record: Confirmation = serde_json::from_value(changed).unwrap();
        assert_eq!(
            record.validate("original-task", &profile),
            Err(Failure::InvalidInput)
        );
    }
}
