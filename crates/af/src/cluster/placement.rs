//! Capture cluster placement in the revision before the native compiler hashes its plan, and
//! authenticate the exact enrolled Mac guest authorized by a captured plan.

use std::collections::BTreeMap;
use std::path::PathBuf;

use af_contracts::Producer;
use af_contracts::task::TaskRevisionV1;
use af_contracts::task::cluster_placement::{
    CLUSTER_TASK_PLACEMENT_V1, ClusterTaskPlacementV1, ClusterTaskPlacementVersion,
};
use af_contracts::task::pipeline::TaskOperatorV1;
use af_graph::task::{CompiledOperator, CompiledTask};
use af_store::Cas;
use clap::Args;
use serde::{Deserialize, Serialize};

use super::profile::Profile;
use crate::fleet::{self, MacWorker};

const CAPTURE: &str = "capture-cluster-placement@1";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Capability {
    Compute,
    Build,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Build => "build",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Selection {
    pub context: String,
    pub required_hosts: Vec<String>,
}

pub(crate) fn capture(selection: &Selection) -> Result<ClusterTaskPlacementV1, String> {
    let mut required_hosts = BTreeMap::new();
    for selector in &selection.required_hosts {
        let (node, host) = selector
            .split_once('=')
            .ok_or("--require-host expects NODE=HOST")?;
        if required_hosts
            .insert(node.to_owned(), host.to_owned())
            .is_some()
        {
            return Err("--require-host names a node more than once".into());
        }
    }
    let record = ClusterTaskPlacementV1 {
        schema: ClusterTaskPlacementVersion::V1,
        context: selection.context.clone(),
        attach_plan_id: attach_plan(&selection.context)?,
        required_hosts,
    };
    record.validate()?;
    Ok(record)
}

fn attach_plan(context: &str) -> Result<String, String> {
    Profile::load(context)
        .map(|profile| profile.plan_id(context, None))
        .map_err(|_| "Cluster context needs a valid owner-provided attach profile".into())
}

pub(crate) fn require_context(
    record: &ClusterTaskPlacementV1,
    context: &str,
) -> Result<(), String> {
    if record.context != context {
        return Err(format!("Task captured cluster context {}", record.context));
    }
    Ok(())
}

pub(crate) fn validate_steps(
    record: &ClusterTaskPlacementV1,
    graph: &CompiledTask,
) -> Result<(), String> {
    let mut compute = None;
    for (node, host) in &record.required_hosts {
        match step_capability(graph, node) {
            None => {
                return Err(format!(
                    "Required host selector for {node} must name a compiled Worker or local Gate"
                ));
            }
            Some(Capability::Compute) if compute.is_some_and(|previous| previous != host) => {
                return Err(
                    "Required compute hosts differ within one direct Task assignment".into(),
                );
            }
            Some(Capability::Compute) => compute = Some(host),
            Some(Capability::Build) => {}
        }
    }
    Ok(())
}

pub(super) fn step_capability(graph: &CompiledTask, node: &str) -> Option<Capability> {
    let CompiledOperator::Primitive { operator, .. } = &graph.nodes.get(node)?.operator else {
        return None;
    };
    match operator {
        TaskOperatorV1::Worker { .. } | TaskOperatorV1::Verify { .. } => Some(Capability::Compute),
        TaskOperatorV1::Check {
            checks,
            remote_checks,
        } if !checks.is_empty() && remote_checks.is_empty() => Some(Capability::Build),
        _ => None,
    }
}

pub(super) fn source_snapshot(revision: &TaskRevisionV1) -> Result<&str, String> {
    revision
        .inputs
        .get("source")
        .and_then(|source| source.snapshot_id.as_deref())
        .ok_or_else(|| "Direct cluster placement requires an exact source Snapshot".into())
}

pub(crate) fn record(
    cas: &Cas,
    revision: &TaskRevisionV1,
    placement: &ClusterTaskPlacementV1,
) -> Result<String, String> {
    cas.put_artifact(
        CLUSTER_TASK_PLACEMENT_V1,
        Producer::KernelOperation {
            run_id: revision.task_id.clone(),
            node_id: None,
            operation_id: CAPTURE.into(),
        },
        Vec::new(),
        Some(source_snapshot(revision)?.to_owned()),
        serde_json::to_value(placement).map_err(|error| error.to_string())?,
    )
    .map(|(id, _)| id)
    .map_err(|error| error.to_string())
}

pub(crate) fn recorded(
    cas: &Cas,
    revision: &TaskRevisionV1,
) -> Result<Option<ClusterTaskPlacementV1>, String> {
    let mut record = None;
    for id in &revision.provenance.input_artifact_ids {
        if revision
            .inputs
            .values()
            .any(|port| port.artifact_ids.contains(id))
        {
            continue;
        }
        let Some(envelope) = cas
            .get_optional_artifact_shared(id)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        if envelope.artifact_type != CLUSTER_TASK_PLACEMENT_V1 {
            continue;
        }
        if !matches!(&envelope.producer,
            Producer::KernelOperation { run_id, node_id: None, operation_id }
                if run_id == &revision.task_id && operation_id == CAPTURE)
            || envelope.subject_snapshot_id.as_deref() != Some(source_snapshot(revision)?)
        {
            return Err(
                "Cluster placement record differs from its Task and source Snapshot".into(),
            );
        }
        if record.is_some() {
            return Err("Task revision has multiple cluster placement records".into());
        }
        let placement: ClusterTaskPlacementV1 =
            serde_json::from_value(envelope.payload.clone()).map_err(|e| e.to_string())?;
        placement.validate()?;
        record = Some(placement);
    }
    Ok(record)
}

pub(crate) fn refuse_local_execution(cas: &Cas, revision: &TaskRevisionV1) -> Result<(), String> {
    if let Some(record) = recorded(cas, revision)? {
        return Err(format!(
            "Direct Task in cluster context {} needs foreground run with --confirm-plan",
            record.context
        ));
    }
    Ok(())
}

pub(crate) fn lines(record: &ClusterTaskPlacementV1, graph: &CompiledTask) -> Vec<String> {
    let mut lines = vec![format!(
        "Cluster context {} (attach plan {})",
        record.context, record.attach_plan_id
    )];
    for node in &graph.order {
        if let Some(capability) = step_capability(graph, node) {
            let host = record.required_hosts.get(node).map_or_else(
                || "any eligible host".to_owned(),
                |host| format!("requires host={host}"),
            );
            lines.push(format!("  {node}: {}, {host}", capability.as_str()));
        }
    }
    lines
}

// The controller issues SHA-256 worker IDs. Their unprefixed labels are
// reserved even before enrollment or the first metadata operation.
pub(super) fn reserved_worker(label: &str) -> bool {
    label.len() == 64
        && label
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The runtime and live supervisor have authenticated this exact enrollment.
pub(super) struct Execution {
    context: String,
    controller: String,
    worker: MacWorker,
}

impl Execution {
    fn prove(context: &str, controller: &str, worker: &MacWorker) -> super::Result<Self> {
        fleet::verify_mac_execution(context, controller, worker).map_err(proof_error)?;
        Ok(Self {
            context: context.into(),
            controller: controller.into(),
            worker: worker.clone(),
        })
    }

    pub fn for_epoch(context: &str, label: &str) -> super::Result<Self> {
        let (worker, controller) =
            fleet::registered_mac_worker(context, label).map_err(proof_error)?;
        Self::prove(context, &controller, &worker)
    }

    pub fn controller(&self) -> &str {
        &self.controller
    }

    pub fn worker(&self) -> &MacWorker {
        &self.worker
    }

    pub fn signing_key(&self) -> super::Result<PathBuf> {
        fleet::mac_epoch_signing_key(&self.context, &self.controller).map_err(proof_error)
    }
}

fn proof_error(error: String) -> super::Failure {
    eprintln!("af cluster Mac execution: {error}");
    super::Failure::Unauthorized
}

#[derive(Debug, Args)]
pub(crate) struct EligibilityArgs {
    /// Native Task JSON or TOML file declaring placement
    #[arg(long, value_name = "FILE")]
    pub file: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Requirement {
    pub context: String,
    host: String,
    os: GuestOs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GuestOs {
    Macos,
}

impl Requirement {
    fn eligible(&self) -> Result<Option<(MacWorker, String)>, String> {
        let os = match self.os {
            GuestOs::Macos => "macos",
        };
        fleet::eligible_mac_worker(&self.context, &self.host, os)
    }

    pub(crate) fn capture(&self) -> Result<Captured, String> {
        let (worker, controller) = self.eligible()?.ok_or_else(|| {
            format!(
                "No eligible macOS worker for placement host {} in context {}",
                self.host, self.context
            )
        })?;
        Ok(Captured {
            requirement: self.clone(),
            worker,
            controller,
        })
    }

    pub(crate) fn print_eligibility(&self, task_id: &str) -> Result<i32, String> {
        let worker = self.eligible()?.map(|(worker, _)| worker);
        let exit = i32::from(worker.is_none());
        let receipt = serde_json::json!({
            "schema": "af/task-eligibility@1",
            "task_id": task_id,
            "context": self.context,
            "host": self.host,
            "os": self.os,
            "worker": worker,
        });
        println!("{receipt}");
        Ok(exit)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Captured {
    pub requirement: Requirement,
    worker: MacWorker,
    controller: String,
}

impl Captured {
    pub(super) fn worker(&self) -> &MacWorker {
        &self.worker
    }

    pub(super) fn controller(&self) -> &str {
        &self.controller
    }

    pub(super) fn prove_dispatch(&self, context: &str, label: &str) -> super::Result<Execution> {
        self.require_claim_binding(context, label)
            .map_err(proof_error)?;
        Execution::prove(context, &self.controller, &self.worker)
    }

    pub(crate) fn revalidate(&self) -> Result<(), String> {
        let current = self.requirement.capture()?;
        if current.controller != self.controller {
            return Err("Mac execution controller differs from the captured fleet binding".into());
        }
        if current.worker != self.worker {
            return Err(
                "Task placement worker or supervisor session changed; plan a new Task".into(),
            );
        }
        Ok(())
    }

    pub(crate) fn authorize_execution(&self) -> Result<(), String> {
        fleet::verify_mac_execution(&self.requirement.context, &self.controller, &self.worker)
    }

    pub(crate) fn require_claim_binding(&self, context: &str, worker: &str) -> Result<(), String> {
        if context != self.requirement.context || Some(worker) != self.worker.metadata_label() {
            return Err(
                "Cluster claim does not name the captured placement context and worker".into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn placement_record_matches_shipped_schema() {
        assert!(af_contracts::is_artifact_type(CLUSTER_TASK_PLACEMENT_V1));
        let schema = serde_json::from_str(include_str!(
            "../../../../schemas/cluster-task-placement-v1.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let valid = json!({
            "schema": "af/cluster-task-placement@1",
            "context": "lab",
            "attach_plan_id": format!("sha256:{}", "8".repeat(64)),
            "required_hosts": {"root.nodes.check": "macbook"}
        });
        let parsed: ClusterTaskPlacementV1 = serde_json::from_value(valid.clone()).unwrap();
        assert!(parsed.validate().is_ok());
        assert!(validator.is_valid(&valid));
        for (key, bad) in [
            ("schema", json!("af/cluster-task-placement@2")),
            ("context", json!("lab/project")),
            ("attach_plan_id", json!("sha256:f")),
            ("required_hosts", json!({"root..check": "macbook"})),
            ("required_hosts", json!({"root.nodes.check": "macbook pro"})),
            ("unknown", json!(true)),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = bad;
            assert!(!validator.is_valid(&invalid));
            assert!(
                serde_json::from_value::<ClusterTaskPlacementV1>(invalid)
                    .and_then(|record| record.validate().map_err(serde::de::Error::custom))
                    .is_err()
            );
        }
    }
}
