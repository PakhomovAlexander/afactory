//! Bridge a captured Task input to the cluster's claim and acknowledgement transactions.
use super::*;
use af_contracts::task::execution::TaskInvocationV1;
use af_source_git::Manifest;
use af_store::Cas;

pub(crate) type NodeInputs = BTreeMap<String, TaskInput>;
pub(crate) type TaskInputs = BTreeMap<String, NodeInputs>;
pub(crate) const CONFIG: &str = ".af/cluster-task-inputs.json";

/// Select an existing authority binding. This never retargets an artifact or creates a claim.
pub(crate) fn select_context(
    context: &str,
    inputs: Option<&NodeInputs>,
    check_profile: bool,
) -> std::result::Result<(), String> {
    if !label(context) {
        return Err("Invalid cluster context name".into());
    }
    let inputs = inputs
        .filter(|inputs| {
            !inputs.is_empty() && inputs.values().all(|input| input.context == context)
        })
        .ok_or_else(|| {
            format!("Task has no exclusive captured artifact binding to cluster context {context}")
        })?;
    if check_profile {
        let profile = Profile::load(context).map_err(|_| {
            format!("Cluster context {context} needs a valid owner-provided attach profile")
        })?;
        if inputs
            .values()
            .any(|input| !input.object.matches(&profile, &input.object.version))
        {
            return Err(format!(
                "Cluster context {context} differs from the captured cluster, generation or namespace"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskInput {
    pub context: String,
    pub(super) kind: AdmissionKind,
    pub(super) object: Object,
    acknowledge: String,
    pub(super) assignment: String,
    pub(super) worker: String,
    pub(super) epoch: u64,
}

impl TaskInput {
    fn valid(&self) -> bool {
        [
            &self.context,
            &self.acknowledge,
            &self.assignment,
            &self.worker,
        ]
        .into_iter()
        .all(|name| label(name))
            && self.epoch > 0
            && self.epoch <= af_contracts::json::SAFE_INTEGER_MAX as u64
            && self.object.valid()
    }

    pub(crate) fn require_placement(
        &self,
        placement: &crate::cluster::placement::Captured,
    ) -> std::result::Result<(), String> {
        placement.require_claim_binding(&self.context, &self.worker)
    }

    pub(crate) fn is_work(&self) -> bool {
        matches!(self.kind, AdmissionKind::Work)
    }

    pub(crate) fn summary(&self, node: &str) -> [String; 2] {
        [
            format!(
                "Cluster artifact {node} ({}) in {} / {} / {} / {}",
                if self.is_work() { "Work" } else { "Gate" },
                self.context,
                self.object.cluster,
                self.object.generation,
                self.object.namespace
            ),
            format!(
                "  {} {} ({} bytes), assignment {} to worker {} at epoch {}",
                self.object.version,
                self.object.content_id,
                self.object.length,
                self.assignment,
                self.worker,
                self.epoch
            ),
        ]
    }

    fn acknowledgement(&self) -> Operation {
        Operation::acknowledge(
            self.acknowledge.clone(),
            self.object.generation.clone(),
            self.worker.clone(),
            self.epoch,
            self.assignment.clone(),
        )
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskTarget {
    pub owner: String,
    pub plan: String,
    pub node: String,
    pub acknowledge: String,
}

fn qualified_node(node: &str) -> bool {
    node.len() <= 1024 && node.split('.').all(af_contracts::task::is_name)
}

impl TaskTarget {
    pub fn valid(&self) -> bool {
        digest(&self.owner)
            && digest(&self.plan)
            && qualified_node(&self.node)
            && label(&self.acknowledge)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    schema: DeclarationVersion,
    tasks: TaskInputs,
}

#[derive(Deserialize)]
enum DeclarationVersion {
    #[serde(rename = "af/cluster-task-inputs@1")]
    V1,
}

pub(crate) fn load_task_inputs(
    cas: &Cas,
    manifest: &Manifest,
) -> std::result::Result<TaskInputs, String> {
    let Some(entry) = manifest.get(CONFIG) else {
        return Ok(BTreeMap::new());
    };
    if entry.kind == af_source_git::EntryKind::Symlink {
        return Err(format!("{CONFIG} must be a regular authority file"));
    }
    let bytes = cas
        .get_bounded(&entry.content, 65_536)
        .map_err(|e| e.to_string())?;
    let Declaration {
        schema: DeclarationVersion::V1,
        tasks,
    } = serde_json::from_slice(&bytes).map_err(|e| format!("{CONFIG}: {e}"))?;
    if tasks.len() > MAX_VERSIONS
        || tasks.iter().any(|(task, nodes)| {
            !af_contracts::task::is_name(task)
                || nodes.is_empty()
                || nodes.len() > MAX_VERSIONS
                || nodes
                    .iter()
                    .any(|(node, input)| !qualified_node(node) || !input.valid())
        })
    {
        return Err(format!("{CONFIG} contains an invalid Task, node or input"));
    }
    Ok(tasks)
}

pub(super) fn recorded_target(
    args: &TaskArgs,
) -> Result<(
    TaskInput,
    Target<'_>,
    Option<crate::cluster::placement::Captured>,
)> {
    let (declared, owner, plan, placement) = crate::task_commands::cluster_claim(
        &args.task,
        &args.node,
        &args.repo,
        args.state.as_deref(),
    )
    .map_err(|error| {
        eprintln!("af cluster artifact dispatch: {error}");
        Failure::InvalidPlan
    })?;
    let node = declared.target(owner, plan, &args.node);
    Ok((
        declared,
        Target {
            task_id: &args.task,
            node,
        },
        placement,
    ))
}

pub(super) fn claim_target<'a>(
    context: &str,
    args: &'a AdmissionArgs,
    kind: AdmissionKind,
    operation: &Operation,
) -> Result<(
    TaskInput,
    Target<'a>,
    Option<crate::cluster::placement::Captured>,
)> {
    let (declared, target, placement) = recorded_target(&args.task)?;
    if declared.context != context
        || declared.kind != kind
        || declared.object.version != args.version
        || operation.id == declared.acknowledge
        || !matches!(&operation.action, Action::Claim { worker, epoch, assignment, .. }
            if worker == &declared.worker && *epoch == declared.epoch && assignment == &declared.assignment)
    {
        return Err(Failure::Unauthorized);
    }
    Ok((declared, target, placement))
}

impl TaskInput {
    fn target(&self, owner: String, plan: String, node: &str) -> TaskTarget {
        TaskTarget {
            owner,
            plan,
            node: node.into(),
            acknowledge: self.acknowledge.clone(),
        }
    }
}

pub(crate) fn prepare_task_input(
    declared: &TaskInput,
    owner: String,
    invocation: &TaskInvocationV1,
    task_id: &str,
    placement: Option<&crate::cluster::placement::Captured>,
) -> std::result::Result<tempfile::NamedTempFile, String> {
    let operation = declared.acknowledgement();
    let target = declared.target(owner, invocation.plan_id.clone(), &invocation.node);
    let result = (|| {
        let profile = Profile::load(&declared.context)?;
        let topology = Topology::load(&declared.context, &profile)?.ok_or(Failure::NotAttached)?;
        let grants = Grants::load(&declared.context)?;
        let key = grants.read_key.as_deref().ok_or(Failure::Unauthorized)?;
        require_metadata_credentials(&profile)?;
        Client::with(&profile, None, |client| {
            let catalog = Catalog {
                profile: &profile,
                topology: &topology,
                client,
            };
            catalog.admitted_input(
                declared,
                &operation,
                Target {
                    task_id,
                    node: target.clone(),
                },
                key,
                None,
                placement,
            )
        })
    })();
    result.map(|(_, file)| file).map_err(|error| {
        let code = serde_json::to_value(error).unwrap_or_default();
        let action = match error {
            Failure::Unauthorized => "check the namespace read grant and exact dispatch bindings",
            Failure::MissingDispatch => "claim this exact recorded Task node",
            Failure::UnreadableBytes => "restore a verified replica of the declared version",
            Failure::Ambiguous => "retry the same Task plan to reconcile the acknowledgement",
            Failure::Unavailable => "restore the pinned metadata quorum",
            Failure::StaleEpoch => "reconcile the worker epoch before making a new plan",
            _ => "inspect the pinned cluster profile, placement and dispatch",
        };
        format!(
            "Cluster input for {}: {}; {action}",
            invocation.node,
            code.as_str().unwrap_or("invalid_response")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_declaration_matches_shipped_schema() {
        let value = json!({
            "schema": "af/cluster-task-inputs@1",
            "tasks": {"job": {"root.nodes.check": {
                "context": "lab", "kind": "gate", "acknowledge": "ack-1",
                "assignment": "assignment-1", "worker": "worker-1", "epoch": 1,
                "object": {"cluster": "42", "generation": "g1", "namespace": "project",
                    "version": "version-one", "content_id": af_store::canonical::blob_content_id(b"input"),
                    "length": 5}
            }}}
        });
        let schema = serde_json::from_str(include_str!(
            "../../../../../schemas/cluster-task-inputs-v1.json"
        ))
        .unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let parsed: Declaration = serde_json::from_value(value.clone()).unwrap();
        assert!(parsed.tasks["job"]["root.nodes.check"].valid());
        assert!(validator.is_valid(&value));
        for (key, bad) in [("epoch", json!(0)), ("unexpected", json!(true))] {
            let mut invalid = value.clone();
            invalid["tasks"]["job"]["root.nodes.check"][key] = bad;
            assert!(!validator.is_valid(&invalid));
            assert!(
                serde_json::from_value::<Declaration>(invalid)
                    .map_or(true, |declared| !declared.tasks["job"]["root.nodes.check"]
                        .valid())
            );
        }
    }
}
