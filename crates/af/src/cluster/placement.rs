//! Capture cluster placement in the revision before the native compiler hashes its plan.

use std::collections::BTreeMap;

use af_contracts::Producer;
use af_contracts::task::TaskRevisionV1;
use af_contracts::task::cluster_placement::{
    CLUSTER_TASK_PLACEMENT_V1, ClusterTaskPlacementV1, ClusterTaskPlacementVersion,
};
use af_contracts::task::pipeline::TaskOperatorV1;
use af_graph::task::{CompiledOperator, CompiledTask};
use af_store::Cas;
use serde::{Deserialize, Serialize};

use super::profile::Profile;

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
        .map(|profile| profile.plan_id(context))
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
