//! Captured Task packages. The caller supplies files from the trusted project Snapshot and
//! exact reviewed pins. Parsing happens only after checking the digest of those same bytes.

use std::collections::{BTreeMap, BTreeSet};

use af_contracts::task::pipeline::{PipelineDefinition, TaskOperatorV1};
use af_contracts::task::plan::{
    EffectiveWorkerBindingV4, ExecutionPlan, GeneratedOriginV1, IndependencePolicyV1,
    PlanDependencyV1, WorkerExecutionV4, validate_independent_bindings,
};
use af_contracts::task::{TaskRevisionV1, is_package_name};
use af_contracts::{ArtifactEnvelope, Producer};
use af_graph::task::{
    CompileContext, CompiledOperator, CompiledTask, OperatorSignature, compile_task,
};
use af_provider_api::{ProviderCatalogView, valid_kind_id};
use af_store::Cas;
use serde::{Deserialize, Serialize};

use super::kind::TaskKindManifest;
use crate::{CommandSpec, lock::package_digest_from_files};

pub const TASK_PACKAGE_V1: &str = "af/TaskPackage@1";
pub use af_graph::task::COMPILED_TASK_V5;

pub mod export;
mod local;
pub mod planning;
mod requirements;
mod validation;
pub use local::LocalTaskPackage;
pub use validation::CapturedTaskPlanValidator;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPackagePin {
    pub version: String,
    pub digest: String,
    /// Relative package root in an already captured project file set.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskWorkerManifest {
    pub schema: String,
    pub name: String,
    pub version: String,
    pub signature: OperatorSignature,
    pub runner: TaskWorkerRunner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskWorkerRunner {
    Command {
        command: CommandSpec,
    },
    Model {
        provider_kind: String,
        model: String,
        effort: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageBytes {
    schema: String,
    name: String,
    version: String,
    digest: String,
    files: BTreeMap<String, Vec<u8>>,
}

/// A fully validated captured Worker package. Runtime adapters use this only for a package
/// artifact already named by separately approved execution authority; loading it does not add it
/// to the ordinary compiler catalog or grant a new binding.
#[derive(Debug, Clone)]
pub struct CapturedWorkerPackage {
    pub name: String,
    pub version: String,
    pub digest: String,
    pub files: BTreeMap<String, Vec<u8>>,
    pub worker: TaskWorkerManifest,
}

#[derive(Debug, Clone)]
struct Package {
    bytes: PackageBytes,
    dependency: PlanDependencyV1,
}

#[derive(Debug)]
enum ParsedPackage {
    Pipeline(PipelineDefinition),
    Worker(TaskWorkerManifest),
    TaskKind(TaskKindManifest),
}

/// `af/WorkerNotes@1` ports are node-private warm layers: one optional Notes in, one optional
/// Notes out, never a required input and never a Subject-bound one. The compiler separately
/// refuses wiring them between different slots.
fn validate_notes_ports(
    contract: &af_contracts::task::pipeline::PipelineContractV1,
) -> Result<(), String> {
    use af_contracts::task::pipeline::PortAffinityV1;
    let is_notes = |port: &af_contracts::task::pipeline::PipelinePortV1| {
        port.artifact_type == af_contracts::task::WORKER_NOTES_V1
    };
    let notes_inputs = contract
        .inputs
        .values()
        .filter(|port| is_notes(port))
        .count();
    let notes_outputs = contract
        .outputs
        .values()
        .filter(|port| is_notes(port))
        .count();
    if notes_inputs > 1 || notes_outputs > 1 {
        return Err("A Worker declares at most one Notes input and one Notes output".into());
    }
    for (name, port) in contract.inputs.iter().filter(|(_, port)| is_notes(port)) {
        if !port.optional
            || port.cardinality != af_contracts::PortCardinality::One
            || port.affinity != (PortAffinityV1::Unbound {})
        {
            return Err(format!(
                "Worker notes input {name} must be one optional unbound af/WorkerNotes@1 port"
            ));
        }
    }
    for (name, port) in contract.outputs.iter().filter(|(_, port)| is_notes(port)) {
        if !port.optional || port.cardinality != af_contracts::PortCardinality::One {
            return Err(format!(
                "Worker notes output {name} must be one optional af/WorkerNotes@1 port"
            ));
        }
    }
    Ok(())
}

/// The constructor of a `project_brief` root default (ADR-0160), supplied by the host that owns
/// the Project Store, so this crate never reads one. Resolution is a pure function of what the
/// Task revision's initial capture pinned: the same revision renders the same Brief at every
/// `normalize_root_inputs` site, and none of them reads a Survey, a policy file or git.
pub trait ProjectBriefResolver: std::fmt::Debug + Send + Sync {
    /// The Brief `variant` renders for root `port` of `root`, published in `cas`; `None` when
    /// the port stays empty (variant `none`, or no Survey was pinned). `nodes` are the root
    /// nodes that wire the port, for an error that names them.
    fn resolve(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        port: &str,
        variant: &str,
        nodes: &[String],
    ) -> Result<Option<af_contracts::task::ArtifactInputV1>, String>;
}

/// Resolved by the host's Provider and invocation-policy admission, never by a Worker or a
/// plan declaration. The principal in Model execution must come from Provider identity proof.
#[derive(Debug, Clone)]
pub struct AdmittedWorkerSettings {
    pub execution: WorkerExecutionV4,
    pub invocation_policy_id: String,
}

/// Immutable plan compiler rooted in reviewed package pins and installed operator signatures.
/// It cannot be deserialized from a model response. Resume reconstructs it from captured
/// authority and calls validate_plan again instead of trusting a serialized compiled graph.
#[derive(Debug, Clone)]
pub struct TaskPlanCompiler {
    provider_catalog: ProviderCatalogView,
    engine_id: String,
    policy_id: String,
    packages: BTreeMap<String, Package>,
    pipelines: BTreeMap<String, PipelineDefinition>,
    pub(super) workers: BTreeMap<String, TaskWorkerManifest>,
    pub(super) kinds: BTreeMap<String, TaskKindManifest>,
    pub(super) active_kind: Option<String>,
    signatures: BTreeMap<String, OperatorSignature>,
    settings: BTreeMap<String, AdmittedWorkerSettings>,
    slot_workers: BTreeMap<String, String>,
    generated: BTreeMap<String, GeneratedOriginV1>,
    acceptance_outputs: BTreeMap<String, String>,
    independence: IndependencePolicyV1,
    provider_admission: Option<af_graph::task::OperatorAttemptCost>,
    preparation_roots: BTreeSet<String>,
    experimental_slots: BTreeMap<String, af_graph::task::ExperimentalSlotTemplateV1>,
    /// Installed domain artifact types that establish authorship independently of a
    /// Worker's removable role/effect declarations (for example a data-only document draft).
    authored_artifacts: BTreeSet<String>,
    project_briefs: Option<std::sync::Arc<dyn ProjectBriefResolver>>,
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.chars().any(char::is_control))
}

fn exact_version(version: &str) -> bool {
    let fields: Vec<_> = version.split('.').collect();
    fields.len() == 3
        && fields
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A plan publishes gate branches exactly when its graph has remote checks (ADR-0140): then
/// its authority carries the effect `publish-gate` and one `github:<owner/name>` destination,
/// which the coordinator added from this machine's push target and the preview prints;
/// otherwise it carries neither, so no authority promises a push that no node makes.
fn remote_check_authority(
    root: &str,
    task: &TaskRevisionV1,
    graph: &CompiledTask,
) -> Result<(), String> {
    use af_contracts::task::remote_check::{PUBLISH_GATE_EFFECT, github_of_destination};
    let remote = !graph.remote_checks().is_empty();
    let publishes = task.authority.allowed_effects.contains(PUBLISH_GATE_EFFECT);
    let destinations = task
        .authority
        .data_destinations
        .iter()
        .filter(|destination| github_of_destination(destination).is_some())
        .count();
    if remote && !(publishes && destinations == 1) {
        return Err(format!(
            "Pipeline {root} runs remote checks, so its plan's authority must carry \
             `{PUBLISH_GATE_EFFECT}` and one `github:` destination: plan it where the remote \
             check mapping names a push target for the repository"
        ));
    }
    if !remote && (publishes || destinations > 0) {
        return Err(format!(
            "Pipeline {root} runs no remote check, so its plan's authority carries neither \
             `{PUBLISH_GATE_EFFECT}` nor a `github:` destination"
        ));
    }
    Ok(())
}

fn capture_producer() -> Producer {
    Producer::KernelOperation {
        run_id: "task-catalog-v1".into(),
        node_id: None,
        operation_id: "capture-package@1".into(),
    }
}

fn read_envelope(cas: &Cas, id: &str, expected: &str) -> Result<ArtifactEnvelope, String> {
    let envelope = cas.get_artifact(id).map_err(|e| e.to_string())?;
    if envelope.artifact_id != id || envelope.artifact_type != expected {
        return Err(format!("Expected exact {expected} envelope"));
    }
    Ok(envelope)
}

/// One file of the Task package captured at `artifact_id`, as the package declares it (a
/// pipeline's `pipeline.toml`), once the package's digest is verified against its files; `None`
/// when the package has no such file.
pub fn captured_package_file(
    cas: &Cas,
    artifact_id: &str,
    name: &str,
) -> Result<Option<Vec<u8>>, String> {
    let envelope = read_envelope(cas, artifact_id, TASK_PACKAGE_V1)?;
    let mut bytes: PackageBytes =
        serde_json::from_value(envelope.payload).map_err(|e| e.to_string())?;
    if package_digest_from_files(&bytes.files) != bytes.digest {
        return Err("Captured Task package digest disagrees with its bytes".into());
    }
    Ok(bytes.files.remove(name))
}

impl TaskPlanCompiler {
    /// Validate an exact TaskPackage artifact as a Worker without installing it into the
    /// compiler's ordinary trusted package map.
    pub fn captured_worker_package(
        cas: &Cas,
        artifact_id: &str,
    ) -> Result<CapturedWorkerPackage, String> {
        let envelope = read_envelope(cas, artifact_id, TASK_PACKAGE_V1)?;
        let bytes: PackageBytes =
            serde_json::from_value(envelope.payload).map_err(|e| e.to_string())?;
        if package_digest_from_files(&bytes.files) != bytes.digest {
            return Err("Captured Worker package digest disagrees with its bytes".into());
        }
        let ParsedPackage::Worker(worker) = Self::parse_package(&bytes)? else {
            return Err("Captured experimental package is not a Worker".into());
        };
        Ok(CapturedWorkerPackage {
            name: bytes.name,
            version: bytes.version,
            digest: bytes.digest,
            files: bytes.files,
            worker,
        })
    }

    /// Publish the sole supported prospective Worker derivation: one replacement of
    /// `instructions.md`. All runner, manifest, contract, effects, limits, dependencies and
    /// remaining package bytes stay byte-identical to the originally captured package.
    #[allow(clippy::too_many_arguments)]
    pub fn derive_worker_instructions_package(
        cas: &Cas,
        original_artifact_id: &str,
        expected_original_digest: &str,
        expected_derived_digest: &str,
        instructions_id: &str,
        instructions: &str,
        producer: Producer,
        mut refs: Vec<String>,
    ) -> Result<String, String> {
        let original = Self::captured_worker_package(cas, original_artifact_id)?;
        if original.digest != expected_original_digest
            || af_store::canonical::blob_content_id(instructions.as_bytes()) != instructions_id
        {
            return Err(
                "Instruction derivation changed its original package or instruction bytes".into(),
            );
        }
        let mut files = original.files.clone();
        let old = files
            .insert("instructions.md".into(), instructions.as_bytes().to_vec())
            .ok_or("Instruction derivation requires an existing instructions.md")?;
        if old == instructions.as_bytes() {
            return Err("Instruction derivation did not change instructions.md".into());
        }
        let digest = package_digest_from_files(&files);
        if digest != expected_derived_digest {
            return Err("Instruction derivation disagrees with the trusted candidate repin".into());
        }
        let bytes = PackageBytes {
            schema: "af.task-package/1".into(),
            name: original.name,
            version: original.version,
            digest,
            files,
        };
        let ParsedPackage::Worker(derived) = Self::parse_package(&bytes)? else {
            return Err("Instruction derivation no longer describes a Worker".into());
        };
        if derived != original.worker {
            return Err("Instruction derivation changed Worker manifest authority".into());
        }
        refs.extend([original_artifact_id.into(), instructions_id.into()]);
        refs.sort();
        refs.dedup();
        cas.put_artifact(
            TASK_PACKAGE_V1,
            producer,
            refs,
            None,
            serde_json::to_value(bytes).map_err(|e| e.to_string())?,
        )
        .map(|(id, _)| id)
        .map_err(|e| e.to_string())
    }

    pub fn with_authored_artifacts(mut self, types: BTreeSet<String>) -> Result<Self, String> {
        if types.len() > 32 || types.iter().any(|ty| !af_contracts::is_artifact_type(ty)) {
            return Err("Domain authorship requires bounded versioned artifact types".into());
        }
        self.authored_artifacts = types;
        Ok(self)
    }
    /// A production host enables this when a fresh paid capability probe is required.
    /// Identity-only probes occur before planning; these model calls belong to Task execution.
    pub fn with_provider_catalog(mut self, catalog: &ProviderCatalogView) -> Self {
        self.provider_catalog = catalog.clone();
        self
    }

    fn requires_strict_schema_preflight(&self, runner: &TaskWorkerRunner) -> Result<bool, String> {
        let TaskWorkerRunner::Model { provider_kind, .. } = runner else {
            return Ok(false);
        };
        let descriptor = self.provider_catalog.resolve(provider_kind)?;
        Ok(descriptor.capabilities.requires_strict_schema_preflight)
    }

    pub fn with_provider_admission(mut self, cost: af_graph::task::OperatorAttemptCost) -> Self {
        self.provider_admission = Some(cost);
        self
    }

    /// Install a protected dynamic slot from trusted Task-kind policy. Pipeline or Worker bytes
    /// cannot call this method; recompilation retains the same slot artifact and parent.
    pub fn with_experimental_slot(
        mut self,
        parent: String,
        slot: af_graph::task::ExperimentalSlotTemplateV1,
    ) -> Result<Self, String> {
        if !parent.split('.').all(af_contracts::task::is_name)
            || !af_contracts::is_digest(&slot.slot_id)
            || slot.max_concurrency == 0
            || self.experimental_slots.insert(parent, slot).is_some()
        {
            return Err(
                "Experimental slot must have one exact trusted parent and bounded concurrency"
                    .into(),
            );
        }
        Ok(self)
    }
    /// Install the host's `project_brief` constructor. Without one, a root port declaring that
    /// default refuses to normalize rather than stay silently empty.
    pub fn with_project_briefs(
        mut self,
        resolver: std::sync::Arc<dyn ProjectBriefResolver>,
    ) -> Self {
        self.project_briefs = Some(resolver);
        self
    }

    /// Apply only constructors explicitly declared on this root contract to `task`'s inputs. A
    /// child call has no access to this adapter operation and must bind every required input
    /// itself. A port the Task already binds is never constructed.
    pub fn normalize_root_inputs(
        &self,
        cas: &Cas,
        root: &str,
        task: &TaskRevisionV1,
    ) -> Result<BTreeMap<String, af_contracts::task::ArtifactInputV1>, String> {
        use af_contracts::task::pipeline::RootDefaultV1;
        let mut inputs = task.inputs.clone();
        let pipeline = self.pipelines.get(root).ok_or("Unknown root Pipeline")?;
        if inputs
            .keys()
            .any(|name| !pipeline.contract.inputs.contains_key(name))
        {
            return Err("Task binds an undeclared root input".into());
        }
        for (name, port) in &pipeline.contract.inputs {
            if inputs.contains_key(name) {
                continue;
            }
            if let Some(RootDefaultV1::EmptyReviewHistory) = port.root_default {
                let id = cas
                    .put_artifact(
                        af_contracts::task::REVIEW_HISTORY_V1,
                        capture_producer(),
                        vec![],
                        None,
                        serde_json::to_value(af_contracts::task::review::ReviewHistoryV1::Empty {})
                            .map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?
                    .0;
                inputs.insert(
                    name.clone(),
                    af_contracts::task::ArtifactInputV1 {
                        artifact_ids: vec![id],
                        artifact_type: af_contracts::task::REVIEW_HISTORY_V1.into(),
                        cardinality: af_contracts::PortCardinality::One,
                        snapshot_id: None,
                    },
                );
            } else if let Some(RootDefaultV1::ProjectBrief) = port.root_default {
                let resolver = self.project_briefs.as_ref().ok_or_else(|| {
                    format!("Root input {name} is a Project Brief, but no Brief constructor is installed")
                })?;
                let variant = port
                    .brief
                    .as_deref()
                    .ok_or("Project Brief port names no variant")?;
                let nodes: Vec<String> = pipeline
                    .nodes
                    .iter()
                    .filter(|node| {
                        node.inputs.values().any(|value| {
                            matches!(value, af_contracts::task::pipeline::ValueRefV1::Input { port } if port == name)
                        })
                    })
                    .map(|node| node.id.clone())
                    .collect();
                if let Some(brief) = resolver.resolve(cas, task, name, variant, &nodes)? {
                    inputs.insert(name.clone(), brief);
                }
            } else if !port.optional {
                return Err(format!(
                    "Required Task input {name} has no declared root constructor"
                ));
            }
        }
        Ok(inputs)
    }

    /// Installed operators are supplied by the engine, not loaded from Pipeline source.
    pub fn new(
        engine_id: String,
        policy_id: String,
        installed: BTreeMap<String, OperatorSignature>,
        acceptance_outputs: BTreeMap<String, String>,
        independence: IndependencePolicyV1,
    ) -> Result<Self, String> {
        if !af_contracts::is_digest(&engine_id)
            || !af_contracts::is_digest(&policy_id)
            || installed.keys().any(|key| !key.starts_with("operator/"))
        {
            return Err("Task compiler needs exact trusted engine and policy identities".into());
        }
        for signature in installed.values() {
            signature.contract.validate()?;
        }
        Ok(Self {
            engine_id,
            policy_id,
            packages: BTreeMap::new(),
            pipelines: BTreeMap::new(),
            workers: BTreeMap::new(),
            kinds: BTreeMap::new(),
            active_kind: None,
            signatures: installed,
            settings: BTreeMap::new(),
            slot_workers: BTreeMap::new(),
            generated: BTreeMap::new(),
            acceptance_outputs,
            independence,
            provider_admission: None,
            provider_catalog: ProviderCatalogView::default(),
            preparation_roots: BTreeSet::new(),
            experimental_slots: BTreeMap::new(),
            authored_artifacts: BTreeSet::new(),
            project_briefs: None,
        })
    }

    /// Capture a project-local package from one immutable file map. This shares the release
    /// lock resolver's byte digest algorithm; no manifest is read from the live working tree.
    pub fn capture_package(
        &mut self,
        cas: &Cas,
        name: &str,
        pin: &TaskPackagePin,
        project: &BTreeMap<String, Vec<u8>>,
    ) -> Result<String, String> {
        if !is_package_name(name)
            || !safe_path(&pin.path)
            || !exact_version(&pin.version)
            || !af_contracts::is_digest(&pin.digest)
        {
            return Err("Task package has an invalid exact pin".into());
        }
        let prefix = format!("{}/", pin.path);
        let files: BTreeMap<_, _> = project
            .iter()
            .filter_map(|(path, bytes)| {
                path.strip_prefix(&prefix)
                    .map(|relative| (relative.to_owned(), bytes.clone()))
            })
            .collect();
        if files.is_empty()
            || files.len() > 4096
            || files.keys().any(|path| !safe_path(path))
            || files
                .values()
                .try_fold(0usize, |total, bytes| total.checked_add(bytes.len()))
                .is_none_or(|bytes| bytes > 16 * 1024 * 1024)
        {
            return Err("Task package is missing or exceeds safe capture bounds".into());
        }
        if package_digest_from_files(&files) != pin.digest {
            return Err(format!("Task package {name} changed since it was locked"));
        }
        let bytes = PackageBytes {
            schema: "af.task-package/1".into(),
            name: name.into(),
            version: pin.version.clone(),
            digest: pin.digest.clone(),
            files,
        };
        // Validate before publishing even an unreachable captured artifact.
        Self::parse_package(&bytes)?;
        let (id, _) = cas
            .put_artifact(
                TASK_PACKAGE_V1,
                capture_producer(),
                vec![],
                None,
                serde_json::to_value(&bytes).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        self.restore_package(cas, name, &pin.digest, &id)?;
        Ok(id)
    }

    /// The artifact ID and digest must come from captured trusted policy, not the proposed
    /// ExecutionPlan. This permits replay without consulting mutable registries or files.
    pub fn restore_package(
        &mut self,
        cas: &Cas,
        name: &str,
        expected_digest: &str,
        artifact_id: &str,
    ) -> Result<(), String> {
        let envelope = read_envelope(cas, artifact_id, TASK_PACKAGE_V1)?;
        let bytes: PackageBytes =
            serde_json::from_value(envelope.payload).map_err(|e| e.to_string())?;
        if bytes.name != name
            || bytes.digest != expected_digest
            || package_digest_from_files(&bytes.files) != expected_digest
        {
            return Err("Captured Task package does not match trusted authority".into());
        }
        let parsed = Self::parse_package(&bytes)?;
        if let Some(old) = self.packages.get(name) {
            if old.dependency.artifact_id == artifact_id {
                return Ok(());
            }
            return Err("Task package cannot change inside captured authority".into());
        }
        match parsed {
            ParsedPackage::Pipeline(pipeline) => {
                self.pipelines.insert(name.into(), pipeline);
            }
            ParsedPackage::Worker(worker) => {
                self.signatures
                    .insert(format!("worker/{name}"), worker.signature.clone());
                self.workers.insert(name.into(), worker);
            }
            ParsedPackage::TaskKind(kind) => {
                self.kinds.insert(name.into(), kind);
            }
        }
        self.packages.insert(
            name.into(),
            Package {
                bytes,
                dependency: PlanDependencyV1 {
                    name: name.into(),
                    content_digest: envelope.content_id,
                    artifact_id: artifact_id.into(),
                },
            },
        );
        Ok(())
    }

    fn parse_package(bytes: &PackageBytes) -> Result<ParsedPackage, String> {
        if bytes.schema != "af.task-package/1"
            || !is_package_name(&bytes.name)
            || !exact_version(&bytes.version)
            || bytes.files.keys().any(|path| !safe_path(path))
            || bytes.files.is_empty()
            || bytes.files.len() > 4096
            || bytes
                .files
                .values()
                .try_fold(0usize, |total, bytes| total.checked_add(bytes.len()))
                .is_none_or(|total| total > 16 * 1024 * 1024)
        {
            return Err("Invalid captured Task package".into());
        }
        if bytes
            .files
            .contains_key(af_contracts::task::development::DEVELOPMENT_FILE)
            && !bytes.files.contains_key("worker.toml")
        {
            return Err("A development.toml companion belongs only to a Worker package".into());
        }
        if bytes
            .files
            .contains_key(af_contracts::task::knowledge::KNOWLEDGE_FILE)
            && !bytes.files.contains_key("worker.toml")
        {
            return Err("A knowledge.toml companion belongs only to a Worker package".into());
        }
        match (
            bytes.files.get("pipeline.toml"),
            bytes.files.get("worker.toml"),
            bytes.files.get("kind.toml"),
        ) {
            (Some(source), None, None) => {
                let pipeline = super::parse_task_pipeline(
                    std::str::from_utf8(source).map_err(|e| e.to_string())?,
                )
                // The parser reports the TOML position of the node; say whose file it is.
                .map_err(|e| format!("Pipeline {}: {e}", bytes.name))?;
                if pipeline.name != bytes.name || pipeline.version != bytes.version {
                    return Err("Pipeline manifest disagrees with its pin".into());
                }
                Ok(ParsedPackage::Pipeline(pipeline))
            }
            (None, Some(source), None) => {
                let worker: TaskWorkerManifest =
                    toml::from_str(std::str::from_utf8(source).map_err(|e| e.to_string())?)
                        .map_err(|e| crate::excerpt::bounded(&e.to_string()))?;
                if worker.schema != "af.worker/1"
                    || worker.name != bytes.name
                    || worker.version != bytes.version
                    || worker.signature.roles.is_empty()
                    || worker.signature.worker_input_type.is_none()
                    || worker.signature.worker_output_type.is_none()
                {
                    return Err("Worker manifest has incompatible identity or protocol".into());
                }
                worker.signature.contract.validate()?;
                if let Some(development) = super::development::parse_development(&bytes.files)? {
                    super::development::validate_ports(&development, &worker.signature)?;
                    if !matches!(&worker.runner, TaskWorkerRunner::Command { command } if command.program == format!("@tool/{}", development.harness))
                    {
                        return Err("Worker development requires a Command runner naming its @tool/harness; model adapters do not support command evidence".into());
                    }
                    if !worker.signature.effects.contains("execute-checks")
                        || !worker.signature.effects.contains("read-source")
                        || !(worker.signature.effects.contains("write-source")
                            || worker.signature.roles.contains("review"))
                    {
                        return Err("Worker development requires declared read-source and execute-checks effects".into());
                    }
                    if !worker
                        .signature
                        .contract
                        .inputs
                        .get("source")
                        .is_some_and(|port| {
                            port.artifact_type == af_source_git::task::SOURCE_TREE_V1
                                && port.cardinality == af_contracts::PortCardinality::One
                                && !port.optional
                        })
                    {
                        return Err(
                            "Worker development requires one required typed source input".into(),
                        );
                    }
                    if development.limits.wall_ms
                        > worker
                            .signature
                            .attempt
                            .as_ref()
                            .map_or(0, |cost| cost.wall_ms)
                    {
                        return Err(
                            "Worker development exceeds its Attempt wall reservation".into()
                        );
                    }
                }
                if !bytes
                    .files
                    .contains_key(af_contracts::task::development::DEVELOPMENT_FILE)
                    && matches!(&worker.runner, TaskWorkerRunner::Command { command } if command.program.starts_with("@tool/"))
                {
                    return Err(
                        "A symbolic Worker tool requires a pinned development.toml companion"
                            .into(),
                    );
                }
                // Brief constructors and variants belong to Pipeline root ports (ADR-0160),
                // never Worker manifests.
                if let Some(port) = worker
                    .signature
                    .contract
                    .inputs
                    .iter()
                    .find(|(_, port)| port.declares_brief())
                    .map(|(name, _)| name)
                {
                    return Err(format!(
                        "Worker {} declares port {port} with a Project Brief root default or \
                         `brief` variant; a Worker admits a Brief as a plain optional input, and \
                         only a Pipeline root port names its variant",
                        worker.name
                    ));
                }
                let development = super::development::parse_development(&bytes.files)?;
                let cache_outputs: BTreeSet<_> = development
                    .iter()
                    .flat_map(|request| request.caches.values())
                    .filter_map(|policy| policy.output.as_ref())
                    .collect();
                for (name, port) in &worker.signature.contract.outputs {
                    if port.artifact_type == af_contracts::contract::WARM_SET_V3
                        || port.artifact_type == af_contracts::contract::BUILD_CACHE_V2
                            && !cache_outputs.contains(name)
                    {
                        return Err("Warm Sets and Build Caches are kernel-constructed, never Worker-authored".into());
                    }
                }
                validate_notes_ports(&worker.signature.contract)?;
                super::knowledge::validate_ports(
                    super::knowledge::parse_knowledge(&bytes.files)?.as_ref(),
                    &worker.signature,
                )?;
                let cost = worker
                    .signature
                    .attempt
                    .as_ref()
                    .ok_or("Worker signature requires bounded Attempt cost")?;
                if cost.wall_ms == 0 {
                    return Err("Worker Attempt wall limit is zero".into());
                }
                match &worker.runner {
                    TaskWorkerRunner::Command {command} if command.program.trim().is_empty() || cost.tokens != 0 => return Err("Command Worker requires a program and zero model-token reservation".into()),
                    TaskWorkerRunner::Model {provider_kind, model, effort} if !valid_kind_id(provider_kind) || model.trim().is_empty() || !af_contracts::task::is_name(effort) || cost.tokens == 0 => return Err("Model Worker needs explicit Provider/model/effort and token reservation".into()),
                    _ => (),
                }
                Ok(ParsedPackage::Worker(worker))
            }
            (None, None, Some(source)) => {
                let kind: TaskKindManifest =
                    toml::from_str(std::str::from_utf8(source).map_err(|e| e.to_string())?)
                        .map_err(|e| crate::excerpt::bounded(&e.to_string()))?;
                kind.validate()?;
                if kind.name != bytes.name || kind.version != bytes.version {
                    return Err("Task-kind manifest disagrees with its pin".into());
                }
                if kind.profile == super::kind::TaskKindProfile::Structured {
                    super::structured::parse_contract(
                        bytes
                            .files
                            .get("structured.json")
                            .ok_or("Structured kind requires structured.json")?,
                    )?;
                }
                Ok(ParsedPackage::TaskKind(kind))
            }
            _ => Err(
                "Task package must have exactly one pipeline.toml, worker.toml or kind.toml".into(),
            ),
        }
    }

    pub fn bind_worker(
        &mut self,
        name: &str,
        settings: AdmittedWorkerSettings,
    ) -> Result<(), String> {
        let worker = self
            .workers
            .get(name)
            .ok_or("Worker package is not captured")?;
        match (&worker.runner, &settings.execution) {
            (TaskWorkerRunner::Command { .. }, WorkerExecutionV4::Command {}) => (),
            (
                TaskWorkerRunner::Model {
                    provider_kind: wanted_kind,
                    model: wanted_model,
                    effort: wanted_effort,
                },
                WorkerExecutionV4::Model {
                    provider_kind,
                    model,
                    effort,
                    ..
                },
            ) if wanted_kind == provider_kind
                && wanted_model == model
                && wanted_effort == effort => {}
            _ => return Err("Provider admission disagrees with captured Worker settings".into()),
        }
        let package = &self.packages[name];
        if let Some(request) = super::development::parse_development(&package.bytes.files)? {
            super::development::resolve_binding(&request)?;
        }
        EffectiveWorkerBindingV4 {
            package_digest: package.bytes.digest.clone(),
            package_artifact_id: package.dependency.artifact_id.clone(),
            execution: settings.execution.clone(),
            invocation_policy_id: settings.invocation_policy_id.clone(),
        }
        .validate()?;
        settings
            .execution
            .validate_provider(&self.provider_catalog)?;
        if let WorkerExecutionV4::Model {
            provider,
            provider_kind,
            model,
            effort,
            ..
        } = &settings.execution
        {
            let kind = *self.provider_catalog.resolve(provider_kind)?;
            af_runner::models::check_static(kind, model, Some(effort)).map_err(|refusal| {
                refusal.hint(
                    af_runner::models::ProviderRef {
                        id: Some(provider),
                        kind,
                    },
                    model,
                    Some(effort),
                )
            })?;
        }
        self.settings.insert(name.into(), settings);
        Ok(())
    }

    /// The caller captures these local settings as part of Run authority. Replacement is
    /// checked against every Pipeline boundary by the compiler, then against payload schemas.
    pub fn replace_slot_workers(&mut self, slots: BTreeMap<String, String>) -> Result<(), String> {
        if slots.len() > 64
            || slots.iter().any(|(slot, worker)| {
                !slot.starts_with("root.")
                    || slot
                        .split('.')
                        .any(|part| !af_contracts::task::is_name(part))
                    || !self.workers.contains_key(worker)
            })
        {
            return Err(
                "Local bindings require qualified slots and captured Worker packages".into(),
            );
        }
        self.slot_workers = slots;
        Ok(())
    }

    fn validate_replacement_schemas(&self, graph: &CompiledTask) -> Result<(), String> {
        for (slot, defaults) in &graph.replaced_workers {
            let effective = &self.packages[&graph.slots[slot].worker].bytes.files;
            for original in defaults {
                let files = &self.packages[original].bytes.files;
                let schemas = |files: &BTreeMap<String, Vec<u8>>| -> Result<BTreeMap<String, serde_json::Value>, String> {
                    files.iter().filter(|(path, _)| path.as_str() == "input.schema.json" || (path.starts_with("outputs/") && path.ends_with(".schema.json")))
                        .map(|(path, bytes)| Ok((path.clone(), serde_json::from_slice(bytes).map_err(|e| format!("Worker schema {path}: {e}"))?))).collect()
                };
                if schemas(files)? != schemas(effective)? {
                    return Err(format!(
                        "Replacement for {slot} changes its payload schemas"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Token-free effective Worker pool, including every conditional child. The ordinary
    /// native planner subsequently proves contracts and resources before startup admission.
    pub fn startup_workers(&self, root: &str) -> Result<BTreeSet<String>, String> {
        fn visit(
            compiler: &TaskPlanCompiler,
            name: &str,
            scope: &str,
            mapping: &BTreeMap<String, String>,
            workers: &mut BTreeMap<String, String>,
            depth: usize,
        ) -> Result<(), String> {
            if depth >= 4 {
                return Err("Startup Pipeline expansion depth exceeded".into());
            }
            let pipeline = compiler
                .pipelines
                .get(name)
                .ok_or("Startup Pipeline missing from captured authority")?;
            pipeline.validate()?;
            let mut slots = BTreeMap::new();
            for (local, slot) in &pipeline.slots {
                let physical = mapping
                    .get(local)
                    .cloned()
                    .unwrap_or_else(|| format!("{scope}.slots.{local}"));
                let worker = workers.entry(physical.clone()).or_insert_with(|| {
                    compiler
                        .slot_workers
                        .get(&physical)
                        .unwrap_or(&slot.worker)
                        .clone()
                });
                if worker != &slot.worker && !slot.allow_local_replacement {
                    return Err("Startup slot forbids Worker replacement".into());
                }
                slots.insert(local.clone(), physical);
            }
            for node in &pipeline.nodes {
                match &node.operator {
                    TaskOperatorV1::Call { pipeline, bindings } => {
                        let mapped = bindings
                            .iter()
                            .map(|(child, parent)| {
                                Ok((
                                    child.clone(),
                                    slots
                                        .get(parent)
                                        .ok_or("Startup parent slot missing")?
                                        .clone(),
                                ))
                            })
                            .collect::<Result<BTreeMap<_, _>, String>>()?;
                        visit(
                            compiler,
                            pipeline,
                            &format!("{scope}.nodes.{}", node.id),
                            &mapped,
                            workers,
                            depth + 1,
                        )?;
                    }
                    TaskOperatorV1::Check { remote_checks, .. } if !remote_checks.is_empty() => {
                        return Err("Implementation startup requires local gates only".into());
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        let mut workers = BTreeMap::new();
        visit(self, root, "root", &BTreeMap::new(), &mut workers, 0)?;
        if self
            .slot_workers
            .keys()
            .any(|slot| !workers.contains_key(slot))
        {
            return Err("Startup replacement names an absent physical slot".into());
        }
        Ok(workers.into_values().collect())
    }

    pub fn pipelines(&self) -> &BTreeMap<String, PipelineDefinition> {
        &self.pipelines
    }
    pub fn task_kind(&self, name: &str) -> Option<&TaskKindManifest> {
        self.kinds.get(name)
    }
    pub fn select_task_kind(&mut self, name: &str) -> Result<(), String> {
        if !self.kinds.contains_key(name) {
            return Err("Task-kind package is not captured".into());
        }
        self.active_kind = Some(name.into());
        Ok(())
    }

    /// A sync validates names and dependency availability without installing or running any
    /// Worker. Exact Task compilation subsequently proves contracts, authority and resources.
    pub fn validate_dependency_closure(&self) -> Result<(), String> {
        for pipeline in self.pipelines.values() {
            for slot in pipeline.slots.values() {
                if !self.workers.contains_key(&slot.worker) {
                    return Err(format!(
                        "Pipeline {} requires missing Worker {}",
                        pipeline.name, slot.worker
                    ));
                }
            }
            for node in &pipeline.nodes {
                if let TaskOperatorV1::Call {
                    pipeline: child, ..
                } = &node.operator
                    && !self.pipelines.contains_key(child)
                {
                    return Err(format!(
                        "Pipeline {} requires missing child {child}",
                        pipeline.name
                    ));
                }
            }
        }
        Ok(())
    }
    pub fn worker(&self, name: &str) -> Option<&TaskWorkerManifest> {
        self.workers.get(name)
    }
    pub fn worker_contract(
        &self,
        cas: &Cas,
        name: &str,
        kernel_outputs: &BTreeSet<String>,
    ) -> Result<af_runner::task::WorkerContract, String> {
        let outputs = self.worker_output_schemas(name, kernel_outputs)?;
        let input = self.worker_schema(name, "input.schema.json")?;
        af_runner::task::WorkerContract::capture(cas, input, outputs)
    }

    /// The output schemas the Worker request of `name` carries: one per declared output the
    /// kernel does not produce itself. Read from the captured package, writing nothing.
    pub fn worker_output_schemas(
        &self,
        name: &str,
        kernel_outputs: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, serde_json::Value>, String> {
        let worker = self
            .worker(name)
            .ok_or("Missing captured Worker manifest")?;
        let development = super::development::parse_development(
            self.package_files(name).ok_or("Missing package")?,
        )?;
        let cache_outputs: BTreeSet<_> = development
            .iter()
            .flat_map(|request| request.caches.values())
            .filter_map(|policy| policy.output.clone())
            .collect();
        let outputs = worker
            .signature
            .contract
            .outputs
            .keys()
            .filter(|port| !kernel_outputs.contains(*port) && !cache_outputs.contains(*port))
            .map(|port| {
                let schema = self.worker_schema(name, &format!("outputs/{port}.schema.json"))?;
                Ok((port.clone(), schema))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        if self.requires_strict_schema_preflight(&worker.runner)? {
            af_runner::task::reply_schema::strict_outputs(&outputs)
                .map_err(|error| format!("Worker {name}: {error}"))?;
        }
        Ok(outputs)
    }

    pub(super) fn worker_schema(
        &self,
        name: &str,
        path: &str,
    ) -> Result<serde_json::Value, String> {
        let files = self
            .package_files(name)
            .ok_or("Missing captured Worker files")?;
        serde_json::from_slice(
            files
                .get(path)
                .ok_or_else(|| format!("Worker {name} lacks {path}"))?,
        )
        .map_err(|e| e.to_string())
    }
    pub fn package_files(&self, name: &str) -> Option<&BTreeMap<String, Vec<u8>>> {
        self.packages.get(name).map(|package| &package.bytes.files)
    }

    /// Read-only routing preflight. Resource refusals are distinct from a malformed graph;
    /// neither result constitutes Store admission or a generated-plan developer decision.
    pub fn candidate_structure(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        root: &str,
    ) -> Result<(TaskRevisionV1, CompiledTask, Vec<String>), String> {
        if task.authority.policy_id != self.policy_id {
            return Err("Task does not belong to captured authority".into());
        }
        if self
            .active_kind
            .as_ref()
            .is_some_and(|kind| self.kinds[kind].kind != task.kind)
        {
            return Err("Task kind differs from its captured kind package".into());
        }
        let mut normalized = task.clone();
        normalized.inputs = self.normalize_root_inputs(cas, root, task)?;
        let (graph, mut resources) = af_graph::task::compile_task_structure(
            &normalized,
            root,
            &CompileContext {
                pipelines: &self.pipelines,
                signatures: &self.signatures,
                slot_workers: self.slot_workers.clone(),
                acceptance_outputs: self.acceptance_outputs.clone(),
                max_nodes: 64,
                max_depth: 4,
            },
        )?;
        self.validate_requirements_inputs(&graph)?;
        self.validate_replacement_schemas(&graph)?;
        self.validate_provider_schemas(&graph)?;
        self.validate_structured(cas, &normalized, &graph)?;
        if let Err(reason) = graph.budget(task.limits.clone()) {
            resources.push(reason);
        }
        Ok((normalized, graph, resources))
    }

    fn effective_bindings(
        &self,
        cas: &Cas,
        graph: &CompiledTask,
    ) -> Result<BTreeMap<String, EffectiveWorkerBindingV4>, String> {
        let mut bindings = BTreeMap::new();
        for (slot, declaration) in &graph.slots {
            let package = self
                .packages
                .get(&declaration.worker)
                .ok_or("Compiled Worker is not captured")?;
            let settings = self
                .settings
                .get(&declaration.worker)
                .ok_or("Worker lacks trusted runtime admission")?;
            cas.verify(&settings.invocation_policy_id)
                .map_err(|e| e.to_string())?;
            bindings.insert(
                slot.clone(),
                EffectiveWorkerBindingV4 {
                    package_digest: package.bytes.digest.clone(),
                    package_artifact_id: package.dependency.artifact_id.clone(),
                    execution: settings.execution.clone(),
                    invocation_policy_id: settings.invocation_policy_id.clone(),
                },
            );
        }
        Ok(bindings)
    }

    /// Account identities are captured by the host before this check. Provider admission is
    /// still a paid runtime operation, whose full reservation must fit the selected Task.
    pub fn candidate_resources(
        &self,
        cas: &Cas,
        mut graph: CompiledTask,
        limits: &af_contracts::task::TaskLimitsV1,
        now_unix_ms: u64,
    ) -> Result<Vec<String>, String> {
        let bindings = self.effective_bindings(cas, &graph)?;
        if self.independence.distinct_principals
            && bindings.values().any(|binding| {
                matches!(
                    &binding.execution,
                    WorkerExecutionV4::Model { authority, .. } if authority.principal_id().is_none()
                )
            })
        {
            return Err(
                "Trusted distinct_principals policy requires known account identities".into(),
            );
        }
        if let Some(cost) = &self.provider_admission {
            graph.install_provider_admission(&bindings, cost)?;
        }
        self.compiled_resources(&graph, limits, now_unix_ms)
    }

    /// The smallest limits `graph` fits, Provider admission installed as `candidate_resources`
    /// installs it when the Workers are bound; `wall_ms` is the wall the Task has once it runs.
    pub fn candidate_fit(
        &self,
        cas: &Cas,
        mut graph: CompiledTask,
        limits: &af_contracts::task::TaskLimitsV1,
        wall_ms: u64,
    ) -> Result<af_contracts::task::limits_fit::TaskLimitsFitV1, String> {
        if let (Some(cost), Ok(bindings)) = (
            &self.provider_admission,
            self.effective_bindings(cas, &graph),
        ) {
            graph.install_provider_admission(&bindings, cost)?;
        }
        graph.limits_fit(limits, wall_ms)
    }

    /// A compiled graph already includes paid Provider admission. Recheck remaining capacity
    /// without inserting another operation or altering the recorded plan.
    pub fn compiled_resources(
        &self,
        graph: &CompiledTask,
        limits: &af_contracts::task::TaskLimitsV1,
        now_unix_ms: u64,
    ) -> Result<Vec<String>, String> {
        let mut reasons = Vec::new();
        if let Err(reason) = graph.budget(limits.clone()) {
            reasons.push(reason);
        }
        let remaining = limits.deadline_unix_ms.saturating_sub(now_unix_ms);
        // Bound mandatory non-verifier time along the dependency path; independent Workers
        // may overlap. Verification keeps its separately protected aggregate allocation.
        let path = graph.mandatory_path()?;
        let required = graph
            .mandatory_path_wall_ms()?
            .checked_add(limits.verification.wall_ms)
            .ok_or("Task wall reservation overflow")?;
        if now_unix_ms >= limits.deadline_unix_ms || remaining < required {
            reasons.push(deadline_refusal(
                &path,
                limits.verification.wall_ms,
                required,
                remaining,
            ));
        }
        Ok(reasons)
    }

    pub fn compile(
        &self,
        cas: &Cas,
        task_revision_id: &str,
        root: &str,
    ) -> Result<(ExecutionPlan, CompiledTask), String> {
        self.compile_inner(cas, task_revision_id, root, None)
    }

    fn validate_provider_schemas(&self, graph: &CompiledTask) -> Result<(), String> {
        for slot in graph.slots.values() {
            let name = &slot.worker;
            let worker = self.worker(name).ok_or("Missing captured Worker")?;
            if self.requires_strict_schema_preflight(&worker.runner)? {
                let kernel = worker
                    .signature
                    .contract
                    .outputs
                    .iter()
                    .filter(|(port, contract)| {
                        port.as_str() == "candidate"
                            && contract.artifact_type == "af/CandidateTree@1"
                            && worker.signature.effects.contains("write-source")
                    })
                    .map(|(port, _)| port.clone())
                    .collect();
                self.worker_output_schemas(name, &kernel)?;
            }
        }
        Ok(())
    }

    /// Pure preflight for the selected definition, before any account probes. Unused catalog
    /// Workers must not make an otherwise fitting Pipeline require unrelated credentials.
    pub fn required_worker_packages(
        &self,
        cas: &Cas,
        task_revision_id: &str,
        root: &str,
    ) -> Result<BTreeSet<String>, String> {
        let revision = read_envelope(cas, task_revision_id, af_contracts::task::TASK_REVISION_V1)?;
        let task: TaskRevisionV1 =
            serde_json::from_value(revision.payload).map_err(|e| e.to_string())?;
        if task.authority.policy_id != self.policy_id {
            return Err("Task does not belong to captured authority".into());
        }
        if self
            .active_kind
            .as_ref()
            .is_some_and(|kind| self.kinds[kind].kind != task.kind)
        {
            return Err("Task kind differs from its captured kind package".into());
        }
        let graph = self.compile_graph(&task, root)?;
        self.validate_replacement_schemas(&graph)?;
        self.validate_provider_schemas(&graph)?;
        self.validate_structured(cas, &task, &graph)?;
        Ok(graph
            .slots
            .values()
            .map(|slot| slot.worker.clone())
            .collect())
    }

    fn compile_inner(
        &self,
        cas: &Cas,
        task_revision_id: &str,
        root: &str,
        recorded_graph: Option<&ArtifactEnvelope>,
    ) -> Result<(ExecutionPlan, CompiledTask), String> {
        let revision = read_envelope(cas, task_revision_id, af_contracts::task::TASK_REVISION_V1)?;
        let task: TaskRevisionV1 =
            serde_json::from_value(revision.payload).map_err(|e| e.to_string())?;
        if task.authority.policy_id != self.policy_id {
            return Err("Task does not belong to captured project authority".into());
        }
        if self
            .active_kind
            .as_ref()
            .is_some_and(|kind| self.kinds[kind].kind != task.kind)
        {
            return Err("Task kind differs from its captured kind package".into());
        }
        cas.verify(&self.engine_id).map_err(|e| e.to_string())?;
        cas.verify(&self.policy_id).map_err(|e| e.to_string())?;
        let mut graph = self.compile_graph(&task, root)?;
        graph.experimental_slots = self.experimental_slots.clone();
        graph.validate_experimental_slots()?;
        self.validate_replacement_schemas(&graph)?;
        self.validate_provider_schemas(&graph)?;
        self.validate_structured(cas, &task, &graph)?;
        remote_check_authority(root, &task, &graph)?;
        let bindings = self.effective_bindings(cas, &graph)?;
        if self.independence.distinct_principals
            && bindings.values().any(|binding| {
                matches!(
                    &binding.execution,
                    WorkerExecutionV4::Model { authority, .. } if authority.principal_id().is_none()
                )
            })
        {
            return Err(
                "Trusted distinct_principals policy requires known account identities".into(),
            );
        }
        let mut used: BTreeSet<String> = graph
            .calls
            .values()
            .map(|call| call.pipeline.clone())
            .collect();
        used.extend(graph.replaced_workers.values().flatten().cloned());
        used.extend(self.active_kind.iter().cloned());
        used.extend(graph.slots.values().map(|slot| slot.worker.clone()));
        for (slot, declaration) in &graph.slots {
            for other in &declaration.independent_from {
                validate_independent_bindings(
                    &bindings[slot],
                    &bindings[other],
                    self.independence,
                )?;
            }
        }
        // An author cannot remove mandatory independence by omitting a slot annotation.
        // All verification Workers are independent from every source-writing Worker in this
        // Task, including embedded calls and bounded repair paths, under captured policy.
        let writers: BTreeSet<_> = graph
            .slots
            .iter()
            .filter(|(_, slot)| {
                self.workers[&slot.worker]
                    .signature
                    .effects
                    .contains("write-source")
                    || self.workers[&slot.worker]
                        .signature
                        .contract
                        .outputs
                        .values()
                        .any(|port| self.authored_artifacts.contains(&port.artifact_type))
            })
            .map(|(name, _)| name)
            .collect();
        for node in graph.nodes.values() {
            if let CompiledOperator::Primitive {
                operator:
                    TaskOperatorV1::Verify { slot }
                    | TaskOperatorV1::FixVerify { slot }
                    | TaskOperatorV1::ReviewScatter { slot, .. },
                ..
            } = &node.operator
            {
                for writer in &writers {
                    validate_independent_bindings(
                        &bindings[slot],
                        &bindings[*writer],
                        self.independence,
                    )?;
                }
            }
        }
        // A syntactically declared but unused slot cannot smuggle an unrelated package into
        // a Worker's context. Only used graph slots belong to executable authority.
        let used_slots: BTreeSet<_> = graph
            .nodes
            .values()
            .flat_map(|node| match &node.operator {
                CompiledOperator::Primitive {
                    operator:
                        TaskOperatorV1::Worker { slot }
                        | TaskOperatorV1::Verify { slot }
                        | TaskOperatorV1::FixVerify { slot }
                        | TaskOperatorV1::ReviewScatter { slot, .. },
                    ..
                } => vec![slot],
                CompiledOperator::Primitive {
                    operator:
                        TaskOperatorV1::OptimizationExperiment {
                            baseline_slot,
                            candidate_slot,
                        },
                    ..
                } => vec![baseline_slot, candidate_slot],
                _ => vec![],
            })
            .collect();
        if graph.slots.keys().any(|slot| !used_slots.contains(slot)) {
            return Err("Pipeline declares an unused Worker slot".into());
        }
        let dependencies: BTreeMap<_, _> = used
            .iter()
            .map(|name| (name.clone(), self.packages[name].dependency.clone()))
            .collect();
        for dependency in dependencies.values() {
            let current = read_envelope(cas, &dependency.artifact_id, TASK_PACKAGE_V1)?;
            if current.content_id != dependency.content_digest {
                return Err("Captured dependency changed".into());
            }
        }
        let generated_origins = used
            .iter()
            .filter_map(|name| self.generated.get(name).cloned())
            .collect();
        if let Some(cost) = &self.provider_admission {
            graph.require_provider_admission(&bindings, cost, &task.limits)?;
        }
        let graph_value = serde_json::to_value(&graph).map_err(|e| e.to_string())?;
        let compiled_graph_id = if let Some(recorded) = recorded_graph {
            if recorded.payload != graph_value
                || recorded.producer != af_graph::task::compiled_task_producer()
                || recorded.input_artifacts != [task_revision_id.to_owned(), self.engine_id.clone()]
                || recorded.subject_snapshot_id.is_some()
            {
                return Err("Recorded Task graph differs from trusted recompilation".into());
            }
            recorded.artifact_id.clone()
        } else {
            cas.put_artifact(
                COMPILED_TASK_V5,
                af_graph::task::compiled_task_producer(),
                vec![task_revision_id.into(), self.engine_id.clone()],
                None,
                graph_value,
            )
            .map_err(|e| e.to_string())?
            .0
        };
        let plan = ExecutionPlan {
            preparation: self
                .preparation_roots
                .contains(root)
                .then_some(af_contracts::task::plan::PlanPreparationV1::Planning {}),
            task_revision_id: task_revision_id.into(),
            engine_id: self.engine_id.clone(),
            pipeline_id: self.packages[root].dependency.artifact_id.clone(),
            compiled_graph_id,
            authority: task.authority,
            limits: task.limits,
            inputs: task.inputs,
            bindings,
            dependencies,
            generated_origins,
            acceptance: graph
                .coverage
                .iter()
                .map(|(name, address)| (name.clone(), BTreeSet::from([address.qualified()])))
                .collect(),
        };
        plan.validate()?;
        Ok((plan, graph))
    }

    /// Reconstruct from the compiler's trusted closure and compare every effective authority
    /// field. Neither an edited graph nor a stripped generated-origin marker can pass.
    pub fn validate_plan(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        plan: &ExecutionPlan,
    ) -> Result<Vec<GeneratedOriginV1>, String> {
        let revision = read_envelope(
            cas,
            &plan.task_revision_id,
            af_contracts::task::TASK_REVISION_V1,
        )?;
        if serde_json::from_value::<TaskRevisionV1>(revision.payload).map_err(|e| e.to_string())?
            != *task
        {
            return Err("Plan names another Task revision".into());
        }
        let root = self
            .packages
            .iter()
            .find(|(_, package)| package.dependency.artifact_id == plan.pipeline_id)
            .map(|(name, _)| name)
            .ok_or("Root is absent from trusted catalog")?;
        let recorded = read_envelope(cas, &plan.compiled_graph_id, COMPILED_TASK_V5)?;
        let (expected, _) =
            self.compile_inner(cas, &plan.task_revision_id, root, Some(&recorded))?;
        if &expected != plan {
            return Err("Execution Plan differs from recompilation of captured authority".into());
        }
        Ok(expected.generated_origins)
    }
}

/// The deadline refusal of a Task whose remaining wall cannot hold the longest path of
/// mandatory Attempts and the verification reserve: each node on that path with `1 × its
/// Attempt's wall`, the reserve, their total and the Task's wall, so the numbers add up.
fn deadline_refusal(
    path: &[(String, u64)],
    verification_ms: u64,
    required: u64,
    remaining: u64,
) -> String {
    let attempts = if path.is_empty() {
        "no mandatory Attempt".to_owned()
    } else {
        path.iter()
            .map(|(node, wall)| format!("{node} 1 × {wall}"))
            .collect::<Vec<_>>()
            .join(" + ")
    };
    format!(
        "Remaining Task deadline cannot protect verification and declared Attempts: it needs \
         wall_ms >= {required} = the longest path of mandatory Attempts ({attempts}) + the \
         verification reserve {verification_ms}, and the Task has {remaining}"
    )
}
