//! Implementation domain handlers over the common Task runtime. Checks and evaluation refer
//! to the sealed Snapshot; negative checks produce a result without an evaluator dispatch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use af_check::{CheckDefinition, CheckResult, CheckRunner, CheckStatus};
use af_contracts::PortCardinality;
use af_contracts::task::check_containment::{
    ContainedCheckV1, ContainerExecutionV1, TASK_CHECK_CONTAINMENT_V1, TaskCheckContainmentV1,
};
use af_contracts::task::check_report::{
    CHECK_REPORT_ENV, CheckReportStateV1, MAX_CHECK_REPORT_BYTES, TASK_CHECK_REPORT_V1,
    TaskCheckHostV1, TaskCheckReportV1, TaskCheckRunV1, parse_check_report, render_load,
};
use af_contracts::task::execution::{TaskInvocationV1, TaskOutputV1};
use af_contracts::task::measurement::{
    ComparisonObjective, MEASUREMENT_COMPARISON_V1, MEASUREMENT_V1, MeasureDefinitionV1,
    MeasureObjectiveV1, MeasurementV1, compare_measurements,
};
use af_contracts::task::pipeline::*;
use af_contracts::task::plan::ExecutionPlan;
use af_contracts::task::remote_check::{
    PUBLISH_GATE_EFFECT, REMOTE_CHECK_EVIDENCE_V1, RemoteCheckEvidenceV1, RemoteCheckReasonV1,
    github_of_destination,
};
use af_contracts::task::runtime::{
    TASK_RUNTIME_EVIDENCE_V1, TaskRuntimeCheckOutcomeV1, TaskRuntimeCheckV1, TaskRuntimeEvidenceV1,
    TaskRuntimeSpanKindV1, TaskRuntimeSpanV1,
};
use af_contracts::task::verification::*;
use af_contracts::task::*;
use af_graph::task::{
    CompiledOperator, CompiledTask, OperatorAttemptCost, OperatorSignature,
    REMOTE_CHECK_SIGNATURE_PREFIX,
};
use af_graph::{NodeOutcome, RunReport};
use af_sandbox::toolchain::{ToolchainLimits, snapshot_toolchain};
use af_sandbox::{ContainerProvider, Mode, Policy, Sandbox, SandboxTemplate};
use af_source_git::task::{CANDIDATE_TREE_V1, SOURCE_TREE_V1, source_tree};
use af_store::Cas;
use af_store::store::task::TaskProjection;
use af_store::store::task::execution::PreparedTaskAttempt;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::host::TaskDomain;
use super::remote_check::github_pr::{self, RemotePhase};
use super::remote_check::{
    GithubPrTarget, MAPPING_KNOB, RemoteCheckHost, RemoteCheckMapping, RemoteCheckOutcome,
    RemoteCheckRequest, result_matches_evidence,
};
use super::source::{
    invocation_producer, seal_candidate, source_input, source_snapshot, validate_seal,
};
use super::warm_check::{
    CacheSourceResolver, CodeWarmPolicy, DEADLINE_EXHAUSTED, Excess, LayerFacts, PhaseDeadlines,
    PhaseRecord, PreparedCheck, RustupHome, ToolchainDeclaration, WARM_CACHE_BOUND_EXCEEDED,
    WARM_CACHE_SUSPECT, WarmBuildCacheKind, WarmCheckHost, WarmSession,
};
use super::{TaskOperatorHost, TaskWorkOutput, envelope};
use af_contracts::task::check_layer::{
    TASK_CHECK_LAYER_V1, TaskCheckLayerRunV1, TaskCheckLayerV1, TaskLayerEvictionV1,
    TaskLayerEvictorV1, TaskLayerPhaseV1, TaskLayerPhasesV1, TaskLayerStartV1,
};

mod measure;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeTaskPolicy {
    pub schema: String,
    pub checks: BTreeMap<String, CheckDefinition>,
    pub check_wall_ms: u64,
    /// Optional per-process cap within the aggregate check Attempt, so one slow check cannot
    /// borrow another's allowance when one Attempt owns several named checks.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub check_process_wall_ms: Option<u64>,
    pub require_container: bool,
    /// The Warm Check Cache (ADR-0131). Absent, every check builds cold and the captured policy
    /// is byte-identical to one written before the table existed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub warm: Option<CodeWarmPolicy>,
    /// Declared measured commands (ADR-0132). Absent, the captured policy is byte-identical to
    /// one written before the table existed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub measures: BTreeMap<String, MeasureDefinitionV1>,
    /// Declared objectives a `compare` node folds two Measurements under.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub objectives: BTreeMap<String, MeasureObjectiveV1>,
    /// Optional named native checks whose Rust tools come from an explicit machine mapping.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "af_contracts::task::present_option"
    )]
    pub rust_toolchain: Option<RustToolchainRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustToolchainRequest {
    pub version: String,
    pub host: String,
    pub components: BTreeSet<String>,
    pub checks: BTreeSet<String>,
}

impl RustToolchainRequest {
    fn validate(&self, checks: &BTreeMap<String, CheckDefinition>) -> Result<(), String> {
        let version = self.version.split('.').collect::<Vec<_>>();
        if version.len() != 3
            || version
                .iter()
                .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
            || self.host.is_empty()
            || self.host.len() > 128
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || self
                .components
                .iter()
                .any(|name| !matches!(name.as_str(), "rustfmt" | "clippy"))
            || self.checks.is_empty()
            || self.checks.iter().any(|name| !checks.contains_key(name))
        {
            return Err("Rust toolchain request needs an exact version, host, supported components and named checks".into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineToolchainPolicy {
    version: u32,
    rust: MachineRustToolchain,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineRustToolchain {
    version: String,
    host: String,
    components: BTreeSet<String>,
    source: PathBuf,
    expected_digest: String,
    max_bytes: u64,
    max_entries: u64,
    max_copy_bytes: u64,
}

/// End `af.remote_check`: the gate pull request every outcome names, and the phase's outcome.
fn remote_check_end(span: &tracing::Span, ran: &Result<Vec<RemoteCheckOutcome>, String>) {
    if span.is_disabled() {
        return;
    }
    if let Some(number) = ran.iter().flatten().find_map(|outcome| {
        outcome
            .evidence
            .pull_request
            .as_ref()
            .map(|pull| pull.number)
    }) {
        span.record("af.remote_check.pull_request", number);
    }
    af_telemetry::process::outcome(
        span,
        ran.as_ref().err().map(|reason| ("failed", reason.as_str())),
    );
}

/// What a check node's `af.gate` span records once its checks ran: how many, its decision, and
/// whether any check ran warm (telemetry only; nothing reads it back).
#[derive(Debug, Default)]
pub(super) struct GateObservation {
    pub(super) checks: usize,
    pub(super) decision: &'static str,
    warm_hit: bool,
    warm_declared: bool,
}

impl GateObservation {
    pub(super) fn observe(&mut self, warm: &'static str) {
        self.warm_hit |= warm == "hit";
        self.warm_declared |= warm != "none";
    }

    pub(super) fn warm(&self) -> &'static str {
        match (self.warm_declared, self.warm_hit) {
            (false, _) => "none",
            (true, true) => "hit",
            (true, false) => "miss",
        }
    }
}

/// The runtime paths a check node introduced into a check's environment, each with the
/// placeholder the check fingerprint puts in its place: the check's runtime directory (its
/// `HOME`, temporary directory, cold `CARGO_TARGET_DIR` and private toolchain), the kernel's
/// `RUSTUP_HOME`, and every warm directory and Cache Snapshot the warm layer bound.
pub(super) fn runtime_paths(
    runtime: &Path,
    rustup: Option<&super::warm_check::RustupHome>,
    prepared: Option<&super::warm_check::PreparedCheck>,
) -> Vec<(String, PathBuf)> {
    let mut paths = vec![("runtime".to_string(), runtime.to_path_buf())];
    if let Some(path) = rustup.and_then(|rustup| rustup.path.as_ref()) {
        paths.push(("rustup_home".into(), PathBuf::from(path)));
    }
    for (key, value) in prepared.iter().flat_map(|prepared| &prepared.environment) {
        if Path::new(value).is_absolute() {
            paths.push((format!("warm:{key}"), PathBuf::from(value)));
        }
    }
    paths
}

/// One started check's entry in `af/TaskCheckReport@1`: the host's load and CPUs when it
/// started (`start`) and now that it ended, and what it wrote to `report`, its
/// `$AF_CHECK_REPORT`. A report af cannot read or does not accept is `refused` with the reason;
/// the check's own result never depends on it.
fn check_run(start: (Option<f64>, u32), report: &Path) -> TaskCheckRunV1 {
    let (load_start, cpus_start) = start;
    let host = TaskCheckHostV1 {
        cpus_start,
        cpus_end: af_process::host::available_cpus(),
        load_1m_start: load_start.and_then(render_load),
        load_1m_end: af_process::host::load_average_1m().and_then(render_load),
    };
    let refused = |reason: String| TaskCheckRunV1 {
        host: host.clone(),
        report: CheckReportStateV1::Refused,
        refusal: Some(reason.chars().take(1024).collect()),
        steps: Vec::new(),
        tests: None,
    };
    match read_check_report(report) {
        Ok(None) => TaskCheckRunV1 {
            host,
            report: CheckReportStateV1::Absent,
            refusal: None,
            steps: Vec::new(),
            tests: None,
        },
        Ok(Some(bytes)) => match parse_check_report(&bytes) {
            Ok((steps, tests)) => TaskCheckRunV1 {
                host,
                report: CheckReportStateV1::Admitted,
                refusal: None,
                steps,
                tests,
            },
            Err(reason) => refused(reason),
        },
        Err(reason) => refused(reason),
    }
}

/// The bytes of a check's report file: `None` when it wrote none, an error when the path is not
/// a regular file reached without a link, changed while it was opened, or is over the bound.
fn read_check_report(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let named = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("the report cannot be inspected: {error}")),
    };
    if !named.file_type().is_file() {
        return Err("the report is not a regular file".into());
    }
    if named.len() > MAX_CHECK_REPORT_BYTES {
        return Err(format!(
            "the report holds more than {MAX_CHECK_REPORT_BYTES} bytes"
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("the report cannot be opened: {error}"))?;
    let held = file
        .metadata()
        .map_err(|error| format!("the report cannot be inspected: {error}"))?;
    if (held.dev(), held.ino()) != (named.dev(), named.ino()) || !held.file_type().is_file() {
        return Err("the report changed while it was opened".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CHECK_REPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("the report cannot be read: {error}"))?;
    Ok(Some(bytes))
}

fn native_host_matches(host: &str) -> bool {
    let architecture = std::env::consts::ARCH;
    match std::env::consts::OS {
        "linux" => {
            host == format!("{architecture}-unknown-linux-gnu")
                || host == format!("{architecture}-unknown-linux-musl")
        }
        "macos" => host == format!("{architecture}-apple-darwin"),
        _ => false,
    }
}

/// Returns `None` only when the operator made no machine mapping available. A selected,
/// malformed mapping is an error before the candidate command starts.
fn machine_toolchain(
    request: &RustToolchainRequest,
    mapping_file: Option<&Path>,
) -> Result<Option<MachineRustToolchain>, String> {
    let Some(path) = mapping_file else {
        return Ok(None);
    };
    if !path.is_absolute() {
        return Err("Rust toolchain mapping path must be absolute".into());
    }
    let data = af_sandbox::toolchain::read_toolchain_declaration(path, 64 * 1024)?;
    if data.len() > 64 * 1024 {
        return Err("Rust toolchain mapping exceeds 64 KiB".into());
    }
    let text =
        std::str::from_utf8(&data).map_err(|e| format!("invalid Rust toolchain mapping: {e}"))?;
    let policy: MachineToolchainPolicy =
        toml::from_str(text).map_err(|e| format!("invalid Rust toolchain mapping: {e}"))?;
    let entry = policy.rust;
    if policy.version != 1
        || entry.version != request.version
        || (request.host != "native" && entry.host != request.host)
        || (request.host == "native" && !native_host_matches(&entry.host))
        || entry.components != request.components
        || !entry.source.is_absolute()
        || !af_contracts::is_digest(&entry.expected_digest)
    {
        return Err("Rust toolchain mapping disagrees with captured request".into());
    }
    ToolchainLimits {
        max_bytes: entry.max_bytes,
        max_entries: entry.max_entries,
        max_copy_bytes: entry.max_copy_bytes,
    }
    .validate()?;
    Ok(Some(entry))
}

/// Verified identity and check environment; mapped source paths are never exposed.
#[derive(Debug)]
pub struct PreparedNativeRustToolchain {
    pub environment: Vec<(String, String)>,
    pub content_digest: String,
    pub resolved_host: String,
    pub verified_release: String,
}

/// Exact native preparation entry used by `CodeTaskDomain` after provider admission.
/// Operator mapping and source paths retain strict no-follow admission.
pub fn prepare_native_rust_toolchain(
    candidate: &Path,
    runtime: &Path,
    request: &RustToolchainRequest,
    mapping_file: Option<&Path>,
) -> Result<Option<PreparedNativeRustToolchain>, String> {
    let Some(mapping) = machine_toolchain(request, mapping_file)? else {
        return Ok(None);
    };
    let mut resolved = request.clone();
    resolved.host = mapping.host.clone();
    let request = &resolved;
    candidate_toolchain_matches(candidate, request)?;
    let private = runtime.join("toolchain");
    snapshot_toolchain(
        &mapping.source,
        &private,
        ToolchainLimits {
            max_bytes: mapping.max_bytes,
            max_entries: mapping.max_entries,
            max_copy_bytes: mapping.max_copy_bytes,
        },
        Some(&mapping.expected_digest),
    )?;
    verify_private_toolchain(&private, request)?;
    let cargo_home = runtime.join("cargo");
    let rustup_home = runtime.join("rustup");
    std::fs::create_dir(&cargo_home).map_err(|e| e.to_string())?;
    std::fs::create_dir(&rustup_home).map_err(|e| e.to_string())?;
    Ok(Some(PreparedNativeRustToolchain {
        content_digest: mapping.expected_digest,
        resolved_host: request.host.clone(),
        verified_release: request.version.clone(),
        environment: vec![
            (
                "PATH".into(),
                private_toolchain_path(&private, &mapping.source)?,
            ),
            ("CARGO_HOME".into(), cargo_home.display().to_string()),
            ("RUSTUP_HOME".into(), rustup_home.display().to_string()),
            (
                "RUSTUP_TOOLCHAIN".into(),
                format!("{}-{}", request.version, request.host),
            ),
        ],
    }))
}

fn private_toolchain_path(private: &Path, source: &Path) -> Result<String, String> {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(private.join("bin")).chain(
        std::env::split_paths(&inherited).filter(|path| {
            path.is_absolute()
                && !path.starts_with(source)
                && !path
                    .components()
                    .any(|component| component.as_os_str() == ".rustup")
        }),
    );
    std::env::join_paths(paths)
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|_| "native toolchain PATH is not UTF-8".into())
}

fn candidate_toolchain_matches(root: &Path, request: &RustToolchainRequest) -> Result<(), String> {
    let plain = root.join("rust-toolchain");
    let structured = root.join("rust-toolchain.toml");
    if plain.exists() && structured.exists() {
        return Err("candidate declares two Rust toolchain files".into());
    }
    let selected = if structured.exists() {
        structured
    } else {
        plain
    };
    if !selected.exists() {
        return Ok(());
    }
    let bytes = af_sandbox::toolchain::read_toolchain_declaration(&selected, 16 * 1024)?;
    if bytes.len() > 16 * 1024 {
        return Err("candidate Rust toolchain declaration is too large".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let channel = if selected.extension().is_some() {
        let value: toml::Value = toml::from_str(text).map_err(|e| e.to_string())?;
        if let Some(components) = value.get("toolchain").and_then(|t| t.get("components")) {
            let components = components
                .as_array()
                .ok_or("invalid candidate components")?;
            if components
                .iter()
                .any(|c| c.as_str().is_none_or(|c| !request.components.contains(c)))
            {
                return Err("candidate requires uncaptured Rust components".into());
            }
        }
        if value
            .get("toolchain")
            .and_then(|t| t.get("targets"))
            .is_some_and(|targets| targets.as_array().is_none_or(|t| !t.is_empty()))
        {
            return Err(
                "additional Rust targets are not supported by native toolchain snapshots".into(),
            );
        }
        value
            .get("toolchain")
            .and_then(|table| table.get("channel"))
            .and_then(toml::Value::as_str)
            .ok_or("candidate Rust toolchain has no channel")?
            .to_owned()
    } else {
        text.trim().to_owned()
    };
    if channel != request.version && channel != format!("{}-{}", request.version, request.host) {
        return Err("candidate Rust toolchain differs from captured request".into());
    }
    Ok(())
}

fn verify_private_toolchain(root: &Path, request: &RustToolchainRequest) -> Result<(), String> {
    for name in ["rustc", "cargo"] {
        if !root.join("bin").join(name).is_file() {
            return Err(format!("private Rust toolchain lacks {name}"));
        }
    }
    for component in &request.components {
        let names = if component == "clippy" {
            ["clippy-driver", "cargo-clippy"]
        } else {
            ["rustfmt", "cargo-fmt"]
        };
        for name in names {
            if !root.join("bin").join(name).is_file() {
                return Err(format!(
                    "private Rust toolchain lacks {component} executable {name}"
                ));
            }
        }
    }
    let mut command = std::process::Command::new(root.join("bin/rustc"));
    command.arg("--version").arg("--verbose").env_clear();
    let span = crate::telemetry::process("rustc", "toolchain_probe");
    let output = span.in_scope(|| {
        af_process::run_supervised_with_policy(
            &mut command,
            None,
            Duration::from_secs(10),
            af_process::ExitPolicy::KillProcessGroup,
        )
    });
    crate::telemetry::process_output(&span, &output);
    let output = output.map_err(|e| format!("probing private rustc: {e}"))?;
    let stdout = std::str::from_utf8(&output.stdout).map_err(|e| e.to_string())?;
    if !output.status.success()
        || !stdout
            .lines()
            .any(|line| line == format!("release: {}", request.version))
        || !stdout
            .lines()
            .any(|line| line == format!("host: {}", request.host))
    {
        return Err("private rustc release or host differs from captured request".into());
    }
    Ok(())
}

impl CodeTaskPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != "af.code-task-policy/1"
            || self.checks.is_empty()
            || self.checks.len() > 32
            || self.check_wall_ms == 0
            || self.check_wall_ms
                > self.check_process_wall_ms.map_or(5_400_000, |per_check| {
                    per_check
                        .saturating_mul(self.checks.len() as u64)
                        .max(3_600_000)
                })
            || self
                .check_process_wall_ms
                .is_some_and(|ms| ms == 0 || ms > 3_600_000 || ms > self.check_wall_ms)
            || !self.checks.values().any(|check| check.required)
            || self.checks.iter().any(|(name, check)| {
                !is_name(name) || name != &check.name || check.command.resolve().is_err()
            })
            || self.rust_toolchain.as_ref().is_some_and(|request| {
                self.require_container || request.validate(&self.checks).is_err()
            })
        {
            return Err(
                "Code Task requires bounded named checks and at least one required verifier".into(),
            );
        }
        for (name, check) in &self.checks {
            if let Some(remote) = &check.remote {
                remote
                    .validate()
                    .map_err(|error| format!("Code policy check {name}: {error}"))?;
            }
            if !check.npm_packages.is_empty() && !check.offline {
                return Err(format!(
                    "Code policy check {name} pins npm_packages without offline = true: only an \
                     offline check installs from the verified cache"
                ));
            }
            if check.npm_packages.len() > 16 {
                return Err(format!(
                    "Code policy check {name} pins more than 16 npm_packages"
                ));
            }
            for pin in &check.npm_packages {
                pin.validate()
                    .map_err(|error| format!("Code policy check {name}: {error}"))?;
            }
            if check.offline
                && !self.warm.as_ref().is_some_and(|warm| {
                    warm.build_cache
                        .contains(&super::warm_check::WarmBuildCacheKind::NpmCache)
                })
            {
                return Err(format!(
                    "Code policy check {name} declares offline = true, which needs [warm] \
                     build_cache to declare npm_cache: the offline check reads its packages from \
                     that cache"
                ));
            }
        }
        if let Some(warm) = &self.warm {
            if self.require_container {
                return Err(
                    "Code policy declares [warm] together with require_container = true: a Warm \
                     Check Cache is machine-local, candidate-built state that only trusted_local \
                     checks may use, so a container policy refuses it"
                        .into(),
                );
            }
            warm.validate()?;
        }
        if self.measures.len() > 32 || self.objectives.len() > 32 {
            return Err("Code policy declares at most 32 measures and 32 objectives".into());
        }
        for (name, measure) in &self.measures {
            if !is_name(name) {
                return Err(format!("Code policy measure name {name:?} is invalid"));
            }
            measure
                .validate()
                .map_err(|error| format!("Code policy measure {name}: {error}"))?;
            if measure.warm
                && !self.warm.as_ref().is_some_and(|warm| {
                    warm.build_cache
                        .contains(&super::warm_check::WarmBuildCacheKind::CargoTarget)
                })
            {
                return Err(format!(
                    "Code policy measure {name} declares warm = true, which needs [warm] \
                     build_cache to declare cargo_target"
                ));
            }
        }
        for (name, objective) in &self.objectives {
            if !is_name(name) {
                return Err(format!("Code policy objective name {name:?} is invalid"));
            }
            objective
                .validate(&self.measures)
                .map_err(|error| format!("Code policy objective {name}: {error}"))?;
        }
        Ok(())
    }
    /// The wall of one check Attempt: `check_wall_ms`, plus `[warm] build_wall_ms` when the
    /// policy declares one, whose checks get their build phase on top of the tests' deadline
    /// (ADR-0207).
    pub fn check_attempt_wall_ms(&self) -> u64 {
        self.check_wall_ms.saturating_add(
            self.warm
                .as_ref()
                .and_then(super::warm_check::CodeWarmPolicy::build_wall_ms)
                .unwrap_or(0),
        )
    }

    pub fn isolation(&self) -> Policy {
        if self.require_container {
            Policy::safe()
        } else {
            Policy::trusted_local()
        }
    }
}

/// The reason every declared warm kind of a remote check records (ADR-0140).
const REMOTE_SKIP: &str = "remote";

/// Refuse an evaluation that passes a Task with acceptance items without naming each by its ID
/// (ADR-0255): the reply breaks its output contract, so the evaluator answers again with this
/// reason as its feedback, or its node fails. The items are the check receipt's the evaluator
/// was handed; an evaluator that has none, or does not pass, judges nothing here.
fn judged_by_id(
    cas: &Cas,
    input: &TaskInvocationV1,
    evaluation: &TaskEvaluationV1,
) -> Result<(), String> {
    if evaluation.outcome != ReceiptOutcomeV1::Passed {
        return Ok(());
    }
    let Some(id) = input
        .inputs
        .get("checks")
        .and_then(|port| port.artifact_ids.first())
    else {
        return Ok(());
    };
    let artifact = envelope(cas, id)?;
    refuse_retired_receipt(&artifact.artifact_type)?;
    if artifact.artifact_type != TASK_CHECK_RECEIPT_V2 {
        return Ok(());
    }
    let receipt: TaskCheckReceiptV2 =
        serde_json::from_value(artifact.payload).map_err(|e| e.to_string())?;
    let Some(acceptance) = &receipt.acceptance else {
        return Ok(());
    };
    // The evaluator judges the items it was handed as its own input, never only the receipt's
    // copy: the plan routes the Task's `acceptance` record to it.
    let handed = input
        .inputs
        .get(af_contracts::task::acceptance::ACCEPTANCE_PORT)
        .map(|port| port.artifact_ids.as_slice());
    if handed != Some(std::slice::from_ref(&acceptance.record_id)) {
        return Err(
            "The evaluation passes a Task with acceptance items its evaluator was not handed on \
             its `acceptance` input; the Pipeline's `verify` node must take that input"
                .into(),
        );
    }
    let unjudged = af_contracts::task::acceptance::unjudged(&acceptance.items, &evaluation.reason);
    if unjudged.is_empty() {
        return Ok(());
    }
    Err(format!(
        "The evaluation passes the Task without judging acceptance item{} {} by ID; a passing \
         reason names every item ID with its verdict, as `ID: met`",
        if unjudged.len() == 1 { "" } else { "s" },
        unjudged
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// The wall a started check was stopped at, when the kernel stopped it there (ADR-0255): a warm
/// phase deadline (the build's, or the tests' from the build's end), or the timeout its process
/// ran under, `process_wall_ms`. `None` for a check that never started, ended on its own or was
/// cancelled.
fn wall_stop(
    elapsed_ms: Option<u64>,
    ending: Option<af_check::CheckEnding>,
    process_wall_ms: u64,
    phases: Option<(&PhaseRecord, PhaseDeadlines)>,
) -> Option<TaskCheckStopV2> {
    let elapsed_ms = elapsed_ms?;
    let phase_wall = phases.and_then(|(record, deadlines)| match record.deadline? {
        TaskLayerPhaseV1::Build => deadlines.build,
        TaskLayerPhaseV1::Tests => Some(record.build_end.unwrap_or_default() + deadlines.tests),
        TaskLayerPhaseV1::After => None,
    });
    let wall_ms = match (phase_wall, ending?) {
        (Some(wall), _) => wall.as_millis() as u64,
        (None, af_check::CheckEnding::TimedOut) => process_wall_ms,
        (None, _) => return None,
    };
    Some(TaskCheckStopV2 {
        cause: TaskCheckStopCauseV2::Wall,
        wall_ms: wall_ms.max(1),
        elapsed_ms,
    })
}

/// Newline-delimited list of repository-relative paths changed between the Task's root baseline
/// Snapshot and the candidate Snapshot (omitted when no distinct baseline exists, or when the
/// serialized list exceeds [`MAX_CHANGED_FILES_ENV_BYTES`] or contains control characters).
const CHECK_CHANGED_FILES_LIST_ENV: &str = "AF_CHECK_CHANGED_FILES_LIST";
const MAX_CHANGED_FILES_ENV_BYTES: usize = 32 * 1024;

fn encode_changed_files_env(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let mut decoded_paths = Vec::with_capacity(paths.len());
    for raw in paths {
        let decoded = String::from_utf8(af_source_git::decode_path(raw)).ok()?;
        if decoded.is_empty() || decoded.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
            return None;
        }
        decoded_paths.push(decoded);
    }
    let joined = decoded_paths.join("\n");
    (joined.len() <= MAX_CHANGED_FILES_ENV_BYTES).then_some(joined)
}

fn changed_paths_between(
    baseline: &af_source_git::Manifest,
    candidate: &af_source_git::Manifest,
) -> Vec<String> {
    let base: BTreeMap<&str, &af_source_git::Entry> = baseline
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let cand: BTreeMap<&str, &af_source_git::Entry> = candidate
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let mut changed = BTreeSet::new();
    for (path, entry) in &base {
        if cand.get(path) != Some(entry) {
            changed.insert((*path).to_owned());
        }
    }
    for (path, entry) in &cand {
        if base.get(path) != Some(entry) {
            changed.insert((*path).to_owned());
        }
    }
    changed.into_iter().collect()
}

const TASK_GATE_CONFIG: &str = ".config/task-gate.json";

fn task_gate_whitespace_only(
    cas: &Cas,
    baseline: &af_source_git::Manifest,
    candidate: &af_source_git::Manifest,
    changes: &[String],
) -> bool {
    if changes != [TASK_GATE_CONFIG] {
        return false;
    }
    let read = |manifest: &af_source_git::Manifest| {
        let entry = manifest.get(TASK_GATE_CONFIG)?;
        if entry.kind != af_source_git::EntryKind::File || entry.size > 32 * 1024 {
            return None;
        }
        cas.get_bounded(&entry.content, entry.size)
            .ok()
            .filter(|bytes| bytes.len() as u64 == entry.size)
    };
    match (read(baseline), read(candidate)) {
        (Some(base), Some(head)) => base.trim_ascii() == head.trim_ascii(),
        _ => false,
    }
}

/// The Task's captured source for `candidate`: its root ancestor along `parent_snapshot_id`,
/// or the candidate itself when it has no parent.
fn root_snapshot(
    cas: &Cas,
    candidate_id: &str,
    candidate: &af_source_git::task::TaskSnapshot,
) -> Result<(String, af_source_git::Manifest), String> {
    let mut id = candidate_id.to_owned();
    let mut parent = candidate.parent_snapshot_id.clone();
    let mut manifest = None;
    for _ in 0..4096 {
        let Some(next) = parent else {
            let manifest = match manifest {
                Some(manifest) => manifest,
                None => af_source_git::task::read_snapshot(cas, &id)?.1,
            };
            return Ok((id, manifest));
        };
        let (snapshot, read) = af_source_git::task::read_snapshot(cas, &next)?;
        id = next;
        parent = snapshot.parent_snapshot_id;
        manifest = Some(read);
    }
    Err("Task Snapshot ancestry is deeper than 4096 Snapshots".into())
}

fn port(artifact_type: &str, affinity: PortAffinityV1) -> PipelinePortV1 {
    PipelinePortV1 {
        artifact_type: artifact_type.into(),
        cardinality: PortCardinality::One,
        optional: false,
        affinity,
        root_default: None,
        brief: None,
        covers: BTreeSet::new(),
    }
}
fn same(input: &str) -> PortAffinityV1 {
    PortAffinityV1::SameAs {
        input: input.into(),
    }
}

pub fn code_signatures(
    policy_id: &str,
    policy: &CodeTaskPolicy,
) -> Result<BTreeMap<String, OperatorSignature>, String> {
    policy.validate()?;
    if !af_contracts::is_digest(policy_id) {
        return Err("Code policy identity is invalid".into());
    }
    let signature =
        |inputs, outputs, effects, evidence, retains, attempt, outcome_port| OperatorSignature {
            unbound_allowed: Default::default(),
            contract: PipelineContractV1 { inputs, outputs },
            effects,
            evidence,
            retains,
            roles: BTreeSet::new(),
            worker_input_type: None,
            worker_output_type: None,
            outcome_port,
            attempt,
        };
    let seal = signature(
        BTreeMap::from([(
            "candidate".into(),
            port(CANDIDATE_TREE_V1, PortAffinityV1::Unbound {}),
        )]),
        BTreeMap::from([(
            "snapshot".into(),
            port(
                SOURCE_TREE_V1,
                PortAffinityV1::DerivedFrom {
                    input: "candidate".into(),
                },
            ),
        )]),
        BTreeSet::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        None,
        None,
    );
    let check = signature(
        BTreeMap::from([(
            "source".into(),
            port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
        )]),
        BTreeMap::from([("result".into(), port(TASK_CHECK_RECEIPT_V2, same("source")))]),
        BTreeSet::from(["execute-checks".into()]),
        BTreeMap::from([("result".into(), BTreeSet::from([policy_id.into()]))]),
        BTreeMap::new(),
        Some(OperatorAttemptCost {
            tokens: 0,
            wall_ms: policy.check_attempt_wall_ms(),
        }),
        Some("result".into()),
    );
    let mut evaluator = port(TASK_EVALUATION_V1, same("source"));
    evaluator.optional = true;
    let accept = signature(
        BTreeMap::from([
            (
                "source".into(),
                port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
            ),
            ("checks".into(), port(TASK_CHECK_RECEIPT_V2, same("source"))),
            ("evaluation".into(), evaluator),
        ]),
        BTreeMap::from([
            (
                "result".into(),
                port(VERIFICATION_RESULT_V1, same("source")),
            ),
            ("snapshot".into(), port(SOURCE_TREE_V1, same("source"))),
        ]),
        BTreeSet::new(),
        BTreeMap::from([("result".into(), BTreeSet::from([policy_id.into()]))]),
        BTreeMap::from([
            (
                "result".into(),
                BTreeSet::from(["checks".into(), "evaluation".into()]),
            ),
            (
                "snapshot".into(),
                BTreeSet::from(["checks".into(), "evaluation".into()]),
            ),
        ]),
        None,
        Some("result".into()),
    );
    let mut signatures = BTreeMap::from([
        ("operator/seal".into(), seal),
        ("operator/check".into(), check.clone()),
        ("operator/accept".into(), accept),
    ]);
    for (name, definition) in &policy.checks {
        signatures.insert(format!("operator/check/{name}"), check.clone());
        // A check declared with a `remote` table installs its remote form, which a check node
        // may list in `remote_checks` (ADR-0140). Its effect names what running it there does,
        // so a Planner, offered only what the Task's authority already permits, never sees it.
        if definition.remote.is_some() {
            let mut remote = check.clone();
            remote.effects.insert(PUBLISH_GATE_EFFECT.into());
            signatures.insert(format!("{REMOTE_CHECK_SIGNATURE_PREFIX}{name}"), remote);
        }
    }
    signatures.extend(measure_signatures(policy));
    Ok(signatures)
}

fn measurement_port(name: &str) -> (String, PipelinePortV1) {
    (name.into(), port(MEASUREMENT_V1, same("source")))
}

/// The installed measure and compare operators of a policy that declares measures (ADR-0132).
/// `operator/measure` carries the one Attempt's wall, the captured `check_wall_ms`, and every
/// declared measure's output; `operator/measure/<name>` carries that measure's one output and
/// its repetition budget, which the compiler sums per node. `operator/compare/<objective>`
/// installs an objective, and `operator/compare/<objective>/<measure>` the one measure it
/// compares. A policy without measures installs nothing, so its signatures are unchanged.
fn measure_signatures(policy: &CodeTaskPolicy) -> BTreeMap<String, OperatorSignature> {
    let mut signatures = BTreeMap::new();
    if policy.measures.is_empty() {
        return signatures;
    }
    let measure =
        |outputs: BTreeMap<String, PipelinePortV1>, wall_ms, outcome_port| OperatorSignature {
            unbound_allowed: Default::default(),
            contract: PipelineContractV1 {
                inputs: BTreeMap::from([(
                    "source".into(),
                    port(SOURCE_TREE_V1, PortAffinityV1::Unbound {}),
                )]),
                outputs,
            },
            effects: BTreeSet::from(["execute-checks".into()]),
            evidence: BTreeMap::new(),
            retains: BTreeMap::new(),
            roles: BTreeSet::new(),
            worker_input_type: None,
            worker_output_type: None,
            outcome_port,
            attempt: Some(OperatorAttemptCost { tokens: 0, wall_ms }),
        };
    signatures.insert(
        "operator/measure".into(),
        measure(
            policy
                .measures
                .keys()
                .map(|name| measurement_port(name))
                .collect(),
            policy.check_wall_ms,
            None,
        ),
    );
    for (name, definition) in &policy.measures {
        signatures.insert(
            format!("operator/measure/{name}"),
            measure(
                BTreeMap::from([measurement_port(name)]),
                definition.budget_ms().unwrap_or(u64::MAX),
                Some(name.clone()),
            ),
        );
    }
    if policy.objectives.is_empty() {
        return signatures;
    }
    let compare = OperatorSignature {
        unbound_allowed: Default::default(),
        contract: PipelineContractV1 {
            inputs: BTreeMap::from([
                (
                    "baseline".into(),
                    port(MEASUREMENT_V1, PortAffinityV1::Unbound {}),
                ),
                (
                    "candidate".into(),
                    port(MEASUREMENT_V1, PortAffinityV1::Unbound {}),
                ),
            ]),
            outputs: BTreeMap::from([(
                "result".into(),
                port(MEASUREMENT_COMPARISON_V1, same("candidate")),
            )]),
        },
        effects: BTreeSet::new(),
        evidence: BTreeMap::new(),
        retains: BTreeMap::from([(
            "result".into(),
            BTreeSet::from(["baseline".into(), "candidate".into()]),
        )]),
        roles: BTreeSet::new(),
        worker_input_type: None,
        worker_output_type: None,
        outcome_port: Some("result".into()),
        attempt: None,
    };
    signatures.insert("operator/compare".into(), compare.clone());
    for (name, objective) in &policy.objectives {
        signatures.insert(format!("operator/compare/{name}"), compare.clone());
        signatures.insert(
            format!("operator/compare/{name}/{}", objective.measure),
            compare.clone(),
        );
    }
    signatures
}

/// The contract a compiled measure node must carry: the installed source input and one
/// Measurement per named measure.
fn measure_contract(
    installed: &BTreeMap<String, OperatorSignature>,
    measures: &BTreeSet<String>,
) -> Option<PipelineContractV1> {
    let base = installed.get("operator/measure")?;
    let mut outputs = BTreeMap::new();
    for name in measures {
        outputs.extend(
            installed
                .get(&format!("operator/measure/{name}"))?
                .contract
                .outputs
                .clone(),
        );
    }
    Some(PipelineContractV1 {
        inputs: base.contract.inputs.clone(),
        outputs,
    })
}

pub(super) const CLUSTER_ARTIFACT_INPUT_ENV: &str = "AF_CLUSTER_ARTIFACT_INPUT";

type ClusterInputLoader =
    dyn Fn(&TaskInvocationV1) -> Result<Option<tempfile::NamedTempFile>, String> + Send + Sync;

pub struct CodeTaskDomain {
    policy_id: String,
    policy: CodeTaskPolicy,
    graph: CompiledTask,
    warm: WarmCheckHost,
    rust_toolchain_mapping: Option<PathBuf>,
    remote: RemoteCheckHost,
    cluster_input_loader: Option<Box<ClusterInputLoader>>,
    cluster_inputs: std::sync::Mutex<BTreeMap<String, tempfile::NamedTempFile>>,
}

impl CodeTaskDomain {
    pub fn captured(cas: &Cas, policy_id: &str, graph: CompiledTask) -> Result<Self, String> {
        let policy: CodeTaskPolicy =
            serde_json::from_value(cas.get_json(policy_id).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let installed = code_signatures(policy_id, &policy)?;
        for node in graph.nodes.values() {
            if let CompiledOperator::Primitive {
                operator,
                signature,
            } = &node.operator
            {
                if matches!(
                    operator,
                    TaskOperatorV1::Seal {}
                        | TaskOperatorV1::Check { .. }
                        | TaskOperatorV1::Accept {}
                        | TaskOperatorV1::Compare { .. }
                ) && installed
                    .get(signature)
                    .is_none_or(|s| s.contract != node.contract)
                {
                    return Err("Compiled code operator changed its installed contract".into());
                }
                if let TaskOperatorV1::Compare { objective } = operator
                    && !policy.objectives.contains_key(objective)
                {
                    return Err("Compiled comparison names an objective the policy lacks".into());
                }
                if let TaskOperatorV1::Check {
                    checks,
                    remote_checks,
                } = operator
                    && (!checks.is_disjoint(remote_checks)
                        || remote_checks.iter().any(|name| {
                            policy
                                .checks
                                .get(name)
                                .is_none_or(|check| check.remote.is_none())
                        }))
                {
                    return Err(
                        "Compiled check node names a remote check the policy does not declare \
                         with a `remote` table"
                            .into(),
                    );
                }
                if let TaskOperatorV1::Measure { measures } = operator
                    && measure_contract(&installed, measures).as_ref() != Some(&node.contract)
                {
                    return Err("Compiled measure changed its installed contract".into());
                }
            }
        }
        Ok(Self {
            policy_id: policy_id.into(),
            policy,
            graph,
            warm: WarmCheckHost::default(),
            rust_toolchain_mapping: None,
            remote: RemoteCheckHost::default(),
            cluster_input_loader: None,
            cluster_inputs: Default::default(),
        })
    }

    pub fn with_cluster_input_loader(
        mut self,
        load: impl Fn(&TaskInvocationV1) -> Result<Option<tempfile::NamedTempFile>, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.cluster_input_loader = Some(Box::new(load));
        self
    }

    pub fn validate_cluster_input(&self, work: bool) -> Result<(), String> {
        if self.policy.require_container || (!work && self.policy.warm.is_some()) {
            return Err(
                "Cluster artifact execution requires trusted-local isolation and cold Gates".into(),
            );
        }
        Ok(())
    }

    /// Resolve a `[warm] caches` kind through the machine's cache policy, as a Gate resolves
    /// `[gate] caches`. Without a resolver a declared Cache Snapshot is unavailable and its check
    /// does not run.
    pub fn with_cache_source_resolver<F>(mut self, resolver: F) -> Self
    where
        F: Fn(af_sandbox::CacheKind) -> Result<af_sandbox::CacheSource, af_sandbox::CacheError>
            + Send
            + Sync
            + 'static,
    {
        self.warm.resolver =
            Some(std::sync::Arc::new(resolver) as std::sync::Arc<CacheSourceResolver>);
        self
    }

    /// Keep warm build directories below `root` instead of `$XDG_CACHE_HOME/af/task-build-cache`.
    pub fn with_task_build_cache_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.warm.root = Some(root.into());
        self
    }

    /// How long a check waits for another holder of its warm directory before it runs cold.
    pub fn with_task_build_cache_lock_wait(mut self, wait: Duration) -> Self {
        self.warm.lock_wait = Some(wait);
        self
    }

    /// Machine-local coordinator selection, never captured candidate authority.
    pub fn with_rust_toolchain_mapping(mut self, mapping: Option<PathBuf>) -> Self {
        self.rust_toolchain_mapping = mapping;
        self
    }

    /// Machine-local Remote Check configuration (ADR-0140): the operator's mapping, the Task
    /// owner resolver and the executor's settings. Never captured candidate authority.
    pub fn with_remote_checks(mut self, remote: RemoteCheckHost) -> Self {
        self.remote = remote;
        self
    }

    /// The push target of a check node with remote checks, read again at run time (ADR-0140).
    /// The pipeline chose the checks and the plan recorded the destination its developer
    /// confirmed; the mapping must still name exactly that `github` for the source Snapshot's
    /// repository. Anything else ends the Attempt before any check starts, so nothing is pushed.
    /// A node without remote checks never calls this, and never reads the mapping.
    fn remote_target(
        &self,
        cas: &Cas,
        plan_id: &str,
        snapshot: &af_source_git::task::TaskSnapshot,
    ) -> Result<GithubPrTarget, String> {
        let plan: ExecutionPlan =
            serde_json::from_value(envelope(cas, plan_id)?.payload).map_err(|e| e.to_string())?;
        let recorded: Vec<&str> = plan
            .authority
            .data_destinations
            .iter()
            .filter_map(|destination| github_of_destination(destination))
            .collect();
        let ([recorded], true) = (
            recorded.as_slice(),
            plan.authority.allowed_effects.contains(PUBLISH_GATE_EFFECT),
        ) else {
            return Err(format!(
                "A check node with remote checks needs a plan whose authority carries \
                 `{PUBLISH_GATE_EFFECT}` and one `github:` destination; plan the Task again"
            ));
        };
        let origin = af_source_git::task::read_origin(cas, &snapshot.origin_id)?;
        let repository = origin.repository_id();
        let mapping = match &self.remote.mapping {
            Some(path) => RemoteCheckMapping::read(path)?,
            None => None,
        };
        let target = mapping
            .as_ref()
            .and_then(|mapping| mapping.target(repository))
            .ok_or_else(|| {
                format!(
                    "{MAPPING_KNOB} no longer names a push target for repository {repository}, \
                     which this plan publishes to github:{recorded}; nothing was pushed. \
                     Restore its [[github_pr]] entry, or plan the Task again"
                )
            })?;
        if target.github != *recorded {
            return Err(format!(
                "{MAPPING_KNOB} now names github {} for repository {repository}, but the plan \
                 recorded github:{recorded}, the destination its developer confirmed; nothing \
                 was pushed. Restore the entry, or plan the Task again",
                target.github
            ));
        }
        Ok(target.clone())
    }

    /// The reader of one recorded check receipt: every result validated against its captured
    /// definition — a local result by its command, a remote result by its evidence — and the
    /// outcome those results derive.
    pub fn check_receipt_outcome(
        &self,
        cas: &Cas,
        receipt: &TaskCheckReceiptV2,
    ) -> Result<ReceiptOutcomeV1, String> {
        self.check_outcome(cas, receipt)
    }

    fn operator(&self, input: &TaskInvocationV1) -> Result<&TaskOperatorV1, String> {
        match &self
            .graph
            .nodes
            .get(&input.node)
            .ok_or("Unknown code operator")?
            .operator
        {
            CompiledOperator::Primitive { operator, .. } => Ok(operator),
            _ => Err("Not a domain operator".into()),
        }
    }

    /// Read the declared evidence edge, including its envelope and payload Snapshot binding.
    fn validate_testing(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        outcome: ReceiptOutcomeV1,
    ) -> Result<(), String> {
        let definition = self
            .graph
            .nodes
            .get(&input.node)
            .ok_or("Unknown evaluator")?;
        for (name, declaration) in &definition.contract.inputs {
            if declaration.artifact_type != IMPLEMENTATION_TEST_EVIDENCE_V1 {
                continue;
            }
            let testing = input
                .inputs
                .get(name)
                .ok_or("Missing required executable-review evidence")?;
            let [id] = testing.artifact_ids.as_slice() else {
                return Err("Executable review requires one exact evidence artifact".into());
            };
            let source = input
                .inputs
                .get("source")
                .and_then(|p| p.snapshot_id.as_deref())
                .ok_or("Evaluation has no source Snapshot")?;
            let recorded = envelope(cas, id)?;
            if testing.cardinality != PortCardinality::One
                || testing.artifact_type != IMPLEMENTATION_TEST_EVIDENCE_V1
                || recorded.artifact_type != IMPLEMENTATION_TEST_EVIDENCE_V1
                || testing.snapshot_id.as_deref() != Some(source)
                || recorded.subject_snapshot_id.as_deref() != Some(source)
            {
                return Err("Executable review evidence has a stale type or Snapshot".into());
            }
            let tests: ImplementationTestEvidenceV1 =
                serde_json::from_value(recorded.payload).map_err(|e| e.to_string())?;
            tests.permits_evaluation(source, outcome)?;
        }
        Ok(())
    }

    fn check_outcome(
        &self,
        cas: &Cas,
        receipt: &TaskCheckReceiptV2,
    ) -> Result<ReceiptOutcomeV1, String> {
        receipt.validate()?;
        if receipt.policy_id != self.policy_id {
            return Err("Check receipt uses another verifier policy".into());
        }
        let mut failed = false;
        let mut unavailable = false;
        let mut required = false;
        for (name, id) in &receipt.checks {
            let definition = self
                .policy
                .checks
                .get(name)
                .ok_or("Receipt names an unconfigured check")?;
            let result: CheckResult =
                serde_json::from_value(cas.get_json(id).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if result.name != *name
                || result.required != definition.required
                || !result.has_one_shape()
            {
                return Err("Check result changed its captured definition".into());
            }
            match &result.remote {
                None => {
                    if result.program.as_ref() != Some(&definition.command.program)
                        || result.args != definition.command.args
                    {
                        return Err("Check result changed its captured definition".into());
                    }
                }
                Some(evidence_id) => {
                    // A remote result is validated by its evidence, never by a command: the
                    // definition must declare `remote`, the evidence must be exactly that
                    // declaration's for this Snapshot, and the status the one it derives.
                    let declared = definition
                        .remote
                        .as_ref()
                        .ok_or("Check result changed its captured definition")?;
                    let artifact = envelope(cas, evidence_id)?;
                    if artifact.artifact_type != REMOTE_CHECK_EVIDENCE_V1
                        || artifact.subject_snapshot_id.as_ref() != Some(&receipt.snapshot_id)
                    {
                        return Err("Remote check evidence has another type or Snapshot".into());
                    }
                    let evidence: RemoteCheckEvidenceV1 =
                        serde_json::from_value(artifact.payload).map_err(|e| e.to_string())?;
                    evidence.validate()?;
                    // Only jobs can have left a log: an excerpt beside evidence that observed
                    // none is a result nobody recorded.
                    if result.stdout.is_some()
                        && evidence.state
                            != af_contracts::task::remote_check::RemoteCheckStateV1::Observed
                    {
                        return Err("Check result changed its captured definition".into());
                    }
                    // The plan recorded where its remote checks publish, and its developer
                    // confirmed that destination: evidence gathered at any other repository
                    // is not this plan's, whatever it says about the Snapshot.
                    let plan: ExecutionPlan =
                        serde_json::from_value(envelope(cas, &receipt.plan_id)?.payload)
                            .map_err(|e| e.to_string())?;
                    let destinations: Vec<&str> = plan
                        .authority
                        .data_destinations
                        .iter()
                        .filter_map(|destination| github_of_destination(destination))
                        .collect();
                    if destinations.as_slice() != [evidence.github.as_str()] {
                        return Err(
                            "Remote check evidence names another repository than its plan's \
                             recorded destination"
                                .into(),
                        );
                    }
                    if evidence.declaration() != *declared
                        || evidence.snapshot_id != receipt.snapshot_id
                        || !result_matches_evidence(
                            result.status,
                            result.reason.as_deref(),
                            &evidence,
                        )
                    {
                        return Err("Check result changed its captured definition".into());
                    }
                }
            }
            for id in result.stdout.iter().chain(result.stderr.iter()) {
                cas.verify(id).map_err(|e| e.to_string())?;
            }
            // Only a local check the kernel ran can be stopped at its wall, and it never passed.
            if receipt.stopped.contains_key(name)
                && (result.status == CheckStatus::Passed || result.remote.is_some())
            {
                return Err("Check receipt stops a check that passed or ran remotely".into());
            }
            if definition.required {
                required = true;
                failed |= result.status == CheckStatus::Failed;
                unavailable |= result.status == CheckStatus::NotRun;
            }
        }
        Ok(if !required || unavailable {
            ReceiptOutcomeV1::Inconclusive
        } else if failed {
            ReceiptOutcomeV1::Failed
        } else {
            ReceiptOutcomeV1::Passed
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn checks(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        attempt: &PreparedTaskAttempt,
        local: &BTreeSet<String>,
        remote_names: &BTreeSet<String>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
        observed: &mut GateObservation,
    ) -> Result<(ArtifactInputV1, Vec<String>), String> {
        let cluster_input = self.take_cluster_input(input);
        let source = input.inputs.get("source").ok_or("Check needs source")?;
        let (snapshot_id, snapshot, manifest) = source_snapshot(cas, source)?;
        let (changed_files, task_gate_whitespace) =
            match root_snapshot(cas, &snapshot_id, &snapshot) {
                Ok((root_id, root_manifest)) if root_id != snapshot_id => {
                    let paths = changed_paths_between(&root_manifest, &manifest);
                    let whitespace =
                        task_gate_whitespace_only(cas, &root_manifest, &manifest, &paths);
                    ((!paths.is_empty()).then_some(paths), whitespace)
                }
                _ => (None, false),
            };
        // The pipeline chose the remote checks (ADR-0140); their target is settled before any
        // check starts: a mapping that no longer names the plan's destination, or a Task whose
        // Store identity cannot be read, ends the Attempt here.
        let remote = if remote_names.is_empty() {
            None
        } else {
            let target = self.remote_target(cas, &input.plan_id, &snapshot)?;
            let resolver = self
                .remote
                .owner
                .as_ref()
                .ok_or("Remote checks need the Task's Store identity, which this host lacks")?;
            Some((target, remote_names, resolver(attempt.task_id())?))
        };
        let mut local_failed = Vec::new();
        let mut session = match &self.policy.warm {
            Some(warm) => Some(WarmSession::new(
                &self.warm,
                warm,
                af_source_git::task::read_origin(cas, &snapshot.origin_id)?.repository_id(),
                ToolchainDeclaration::from_manifest(cas, &manifest)?,
            )),
            None => None,
        };
        // Under [warm] the probe and the check see the kernel's rustup home, so an installed
        // toolchain answers at once and a missing one fails instead of downloading.
        let rustup = session.as_ref().map(|_| RustupHome::of_kernel());
        let mut checks = BTreeMap::new();
        let mut spans = Vec::new();
        let mut unstarted_local = 0;
        // Under [warm] every check, started or not, has one group naming it, holding its span
        // and its cache observations, so a reader never has to guess which check an
        // observation belongs to.
        let mut warm_evidence = Vec::new();
        // What each local check that started was observed doing: the host's load around it and
        // its own account through `$AF_CHECK_REPORT` (`af/TaskCheckReport@1`).
        let mut check_runs = BTreeMap::new();
        let mut contained_checks = BTreeMap::new();
        // Under [warm], what each started check found of its layer (`af/TaskCheckLayer@1`).
        let mut layer_runs = BTreeMap::new();
        // Each local check the kernel stopped at its wall (ADR-0255).
        let mut stopped = BTreeMap::new();
        // Under [warm] every check has a build phase and then its tests, each with a deadline.
        let deadlines = self.policy.warm.as_ref().map(|warm| PhaseDeadlines {
            build: warm.build_wall_ms().map(Duration::from_millis),
            tests: Duration::from_millis(
                self.policy
                    .check_process_wall_ms
                    .unwrap_or(self.policy.check_wall_ms),
            ),
        });
        // Local checks first, in name order; a remote check never executes candidate code on
        // this machine.
        for name in local {
            let definition = self
                .policy
                .checks
                .get(name)
                .ok_or("Named check is not captured")?;
            // Below the machine's free-disk floor the check does not start, and nothing is
            // prepared for it either: no sandbox, no runtime. It reports `insufficient_disk` as
            // its result, and every declared warm kind keeps its one observation (ADR-0144).
            if let Some(refusal) = crate::storage::ensure_free_disk().err() {
                unstarted_local += 1;
                let observations = match session.as_mut() {
                    Some(session) => session.skipped(cas, crate::storage::INSUFFICIENT_DISK)?,
                    None => Vec::new(),
                };
                let result = CheckResult {
                    name: name.clone(),
                    status: CheckStatus::NotRun,
                    exit_code: None,
                    reason: Some(refusal),
                    program: Some(definition.command.program.clone()),
                    args: definition.command.args.clone(),
                    stdout: None,
                    stderr: None,
                    required: definition.required,
                    remote: None,
                };
                if let Some(rustup) = &rustup {
                    let caches = observations
                        .into_iter()
                        .map(|observation| {
                            observation
                                .record(cas, [attempt.task_id(), attempt.id(), &input.node, name])
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let check = TaskRuntimeCheckV1 {
                        name: name.clone(),
                        outcome: TaskRuntimeCheckOutcomeV1::NotRun,
                        rustup_home: rustup.source,
                    };
                    warm_evidence.push((check, None, caches));
                }
                if definition.required {
                    local_failed.push(name.clone());
                }
                let id = cas
                    .put_json(&serde_json::to_value(result).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
                checks.insert(name.clone(), id);
                continue;
            }
            // Probe only contained checks, inside the existing Attempt deadline. The provider
            // alone may attach Container isolation; an absent runtime still fails admission.
            let container = self.policy.require_container.then(|| {
                let remaining = attempt
                    .host_deadline_unix_ms()
                    .saturating_sub(super::warm_check::unix_ms());
                ContainerProvider::detect_before(
                    std::time::Instant::now() + Duration::from_millis(remaining),
                )
                .with_check_runtime()
            });
            let sandbox = match &container {
                Some(provider) => {
                    let template =
                        SandboxTemplate::materialize(&manifest, cas).map_err(|e| e.to_string())?;
                    provider
                        .sandbox_from_template(&template, Mode::ReadOnly)
                        .map_err(|e| e.to_string())?
                }
                None => Sandbox::materialize(&manifest, cas, Mode::ReadOnly)
                    .map_err(|e| e.to_string())?,
            };
            af_sandbox::admit(self.policy.isolation(), &sandbox).map_err(|e| e.to_string())?;
            // HOME, TMPDIR, AF_CHECK_SCRATCH and XDG_CACHE_HOME live in this af-owned directory,
            // created empty here and removed with it when the check ends.
            let runtime = af_sandbox::CheckRuntime::new().map_err(|e| e.to_string())?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis() as u64;
            let remaining = attempt.host_deadline_unix_ms().saturating_sub(now);
            // A warm check with a build deadline has it on top of its tests' (ADR-0207).
            let per_check = match deadlines {
                Some(PhaseDeadlines {
                    build: Some(build),
                    tests,
                }) => Some((build + tests).as_millis() as u64),
                _ => self.policy.check_process_wall_ms,
            };
            let remaining = per_check.map_or(remaining, |limit| limit.min(remaining));
            // The check may account for itself here: the steps it ran, its tests, its flakes.
            let report_path = runtime.path().join("check-report.jsonl");
            let environment = if container.is_some() {
                af_sandbox::CheckRuntime::container_environment()
            } else {
                runtime.environment()
            };
            let runner = environment.into_iter().fold(
                CheckRunner::new(cas, sandbox.root())
                    .with_cancellation(cancellation)
                    .with_timeout(Duration::from_millis(remaining))
                    .with_local_env(CHECK_REPORT_ENV, report_path.display().to_string()),
                |runner, (key, value)| runner.with_env(key, value),
            );
            let mut runner = rustup
                .iter()
                .flat_map(RustupHome::environment)
                .fold(runner, |runner, (key, value)| runner.with_env(key, value));
            runner = runner.with_env("AF_CHECK_SOURCE_SNAPSHOT", snapshot_id.clone());
            if task_gate_whitespace {
                runner = runner.with_env("AF_CHECK_TASK_GATE_WHITESPACE_ONLY", "1");
            }
            if let Some(list) = changed_files.as_deref().and_then(encode_changed_files_env) {
                runner = runner.with_env(CHECK_CHANGED_FILES_LIST_ENV, list);
            }
            if let Some(file) = &cluster_input {
                runner = runner.with_local_env(
                    CLUSTER_ARTIFACT_INPUT_ENV,
                    file.path()
                        .to_str()
                        .ok_or("Cluster artifact input path is not UTF-8")?,
                );
            }

            let mut toolchain_evidence = None;
            let mut native_digest = None;
            if let Some(request) = self
                .policy
                .rust_toolchain
                .as_ref()
                .filter(|request| request.checks.contains(name))
            {
                // Only this kernel-owned materialized root is canonicalized. Operator
                // mapping and seed paths retain their no-follow ancestor admission.
                let candidate_root = sandbox.root().canonicalize().map_err(|e| e.to_string())?;
                toolchain_evidence = Some(json!({"schema":"af.native-rust-toolchain/1",
                    "version":request.version,"requested_host":request.host,
                    "components":request.components,"materialization":"cold"}));
                if let Some(prepared) = prepare_native_rust_toolchain(
                    &candidate_root,
                    runtime.path(),
                    request,
                    self.rust_toolchain_mapping.as_deref(),
                )? {
                    toolchain_evidence = Some(json!({"schema":"af.native-rust-toolchain/1",
                        "content_digest":prepared.content_digest,"version":request.version,
                        "verified_release":prepared.verified_release,
                        "requested_host":request.host,"resolved_host":prepared.resolved_host,
                        "components":request.components,"materialization":"private_copy"}));
                    native_digest = Some(prepared.content_digest.clone());
                    for (key, value) in prepared.environment {
                        runner = runner.with_env(key, value);
                    }
                }
            }
            // Preparation is charged to the same bounded check Attempt.
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis() as u64;
            let remaining = remaining.min(attempt.host_deadline_unix_ms().saturating_sub(now));
            runner = runner.with_timeout(Duration::from_millis(remaining));
            let mut prepared = match session.as_mut() {
                Some(session) if remaining > 0 => {
                    let restore = crate::telemetry::warm("af.warm.restore");
                    let prepared = restore.in_scope(|| {
                        session.prepare(
                            cas,
                            runner.local_environment(),
                            sandbox.root(),
                            runtime.path(),
                            native_digest.as_deref(),
                            cancellation,
                            Duration::from_millis(remaining),
                        )
                    });
                    super::warm_check::record_restore(&restore, &prepared);
                    Some(prepared?)
                }
                // The deadline ran out before this check could prepare: it keeps its name and
                // one observation per declared kind.
                Some(session) => Some(PreparedCheck {
                    key_lock: None,
                    environment: Vec::new(),
                    directories: Vec::new(),
                    clones: Vec::new(),
                    observations: session.skipped(cas, DEADLINE_EXHAUSTED)?,
                    refusal: None,
                    layer: LayerFacts::unresolved(),
                    _storage_admission: None,
                }),
                None => None,
            };
            // Refresh only after warm preparation holds the key: a previous holder may have
            // built another Snapshot while this check waited for the lock. Never retime the CAS
            // or cache inputs, only this private materialization, before dispatching a command.
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis() as u64;
            let refresh_budget = remaining.min(attempt.host_deadline_unix_ms().saturating_sub(now));
            let refresh =
                if refresh_budget == 0 || prepared.as_ref().is_some_and(|p| p.refusal.is_some()) {
                    Ok(0)
                } else {
                    let budget = Duration::from_millis(refresh_budget);
                    match prepared.as_mut() {
                        Some(prepared) => prepared.refresh_source_mtimes(
                            &sandbox,
                            runtime.path(),
                            cancellation,
                            budget,
                        ),
                        None => sandbox.refresh_source_mtimes(None, cancellation, budget),
                    }
                };
            super::control::check(cancellation)?;
            let refresh_timed_out = match refresh {
                Ok(_) => false,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => true,
                Err(error) => return Err(format!("refresh check source mtimes: {error}")),
            };
            // An offline check (ADR-0207) runs only on verified pinned packages: its npm cache
            // is filled once, with the network, when a pin is absent, then it runs without it.
            let mut offline_refusal = None;
            if definition.offline
                && !refresh_timed_out
                && prepared.as_ref().is_some_and(|p| p.refusal.is_none())
            {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|e| e.to_string())?
                    .as_millis() as u64;
                let budget = remaining.min(attempt.host_deadline_unix_ms().saturating_sub(now));
                let cache = prepared
                    .iter()
                    .flat_map(|p| &p.environment)
                    .rev()
                    .find(|(key, _)| key == WarmBuildCacheKind::NpmCache.variable())
                    .map_or_else(
                        || runtime.path().join("npm-cache"),
                        |(_, value)| PathBuf::from(value),
                    );
                let mut environment = runner.local_environment().to_vec();
                environment.extend(prepared.iter().flat_map(|p| p.environment.clone()));
                match af_check::offline::prepare_offline(
                    &definition.npm_packages,
                    &cache,
                    &environment,
                    sandbox.root(),
                    Duration::from_millis(budget),
                ) {
                    Ok(_) => {
                        for (key, value) in af_check::offline::offline_environment() {
                            runner = runner.with_env(key, value);
                        }
                    }
                    Err(refusal) => offline_refusal = Some(refusal),
                }
            }
            // Preparation — the toolchain probe, the lock wait, a Cache Snapshot copy — spent
            // Attempt time. The check runs against what is left now, not what was left before.
            let prepared_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis() as u64;
            let exhausted_before = remaining == 0;
            let remaining = if refresh_timed_out {
                0
            } else {
                attempt
                    .host_deadline_unix_ms()
                    .saturating_sub(prepared_at)
                    .min(remaining)
            };
            let runner = runner.with_timeout(Duration::from_millis(remaining));
            let exhausted_preparing = prepared.is_some() && !exhausted_before && remaining == 0;
            let runner = match &prepared {
                None => runner.with_split_env(
                    "CARGO_TARGET_DIR",
                    runtime.path().join("target").display().to_string(),
                    "/af-check/scratch/target",
                ),
                Some(prepared) => prepared
                    .environment
                    .iter()
                    .fold(runner, |runner, (key, value)| {
                        runner.with_env(key.clone(), value.clone())
                    }),
            };
            // What the check fingerprint covers beyond the runner's own knowledge (telemetry
            // design §9): the Snapshot, the toolchain when one is declared for this check, and
            // every runtime path this node introduced into the environment.
            let warm = super::warm_check::warm_result(session.is_some(), prepared.as_ref());
            observed.observe(warm);
            let runner =
                runner
                    .with_warm_result(warm)
                    .with_fingerprint(af_check::FingerprintInputs {
                        snapshot_id: snapshot_id.clone(),
                        toolchain: self
                            .policy
                            .rust_toolchain
                            .as_ref()
                            .filter(|request| request.checks.contains(name))
                            .map(|_| native_digest.clone()),
                        runtime_paths: runtime_paths(
                            runtime.path(),
                            rustup.as_ref(),
                            prepared.as_ref(),
                        ),
                    });
            // Preparation (the sandbox, a private toolchain copy, a Cache Snapshot) spent disk:
            // the floor is read again right before the check would start (ADR-0144).
            let refusal = prepared
                .as_ref()
                .and_then(|p| p.refusal.clone())
                .or(offline_refusal)
                .or_else(|| {
                    (remaining > 0)
                        .then(crate::storage::ensure_free_disk)
                        .and_then(Result::err)
                });
            let started = remaining > 0 && refusal.is_none();
            let mut exceeded: Option<Excess> = None;
            let mut phases: Option<PhaseRecord> = None;
            let layer_before = prepared
                .as_ref()
                .map(|prepared| (prepared.layer.clone(), prepared.started_warm()));
            let host_start = started.then(|| {
                (
                    af_process::host::load_average_1m(),
                    af_process::host::available_cpus(),
                )
            });
            let mut cleanup_confirmed = true;
            let mut container_execution = ContainerExecutionV1::NotStarted;
            let (mut result, timing, ending) = if started {
                let execution = match (session.as_ref(), deadlines) {
                    // Every warm check runs monitored: its phases against their deadlines, and,
                    // whenever the key is held — even when every declared kind is superseded and
                    // nothing is bound — the key, measured during and after it and judged before
                    // the check is accepted.
                    (Some(session), Some(deadlines)) => {
                        let held = prepared.as_ref().and_then(|p| {
                            p.key_lock
                                .as_ref()
                                .map(|key| (key, p.directories.as_slice()))
                        });
                        let (execution, over, record) = session.run_monitored(
                            runner,
                            definition,
                            held,
                            &report_path,
                            deadlines,
                            cancellation,
                        );
                        exceeded = over;
                        phases = Some(record);
                        execution
                    }
                    _ => match &container {
                        Some(provider) => {
                            runner.run_with_observed(definition, |program, args, env, timeout| {
                                container_execution = ContainerExecutionV1::Refused;
                                provider
                                    .exec_evidenced_controlled(
                                        sandbox.root(),
                                        program,
                                        args,
                                        env,
                                        timeout,
                                        cancellation,
                                    )
                                    .map(|execution| {
                                        container_execution = ContainerExecutionV1::Completed;
                                        (execution.output, execution.stderr_held)
                                    })
                                    .map_err(|error| {
                                        cleanup_confirmed = error.cleanup_confirmed();
                                        error.to_string()
                                    })
                            })
                        }
                        None => runner.run_observed(definition),
                    },
                };
                check_runs.insert(
                    name.clone(),
                    check_run(host_start.unwrap_or((None, 1)), &report_path),
                );
                (
                    execution.result,
                    Some((execution.started_unix_ms, execution.elapsed_ms)),
                    Some(execution.ending),
                )
            } else {
                (
                    CheckResult {
                        name: name.clone(),
                        status: CheckStatus::NotRun,
                        exit_code: None,
                        reason: Some(refusal.unwrap_or_else(|| {
                            if refresh_timed_out {
                                "Task check deadline expired during source refresh".into()
                            } else if exhausted_preparing {
                                "Task check deadline expired during warm preparation".into()
                            } else {
                                "Task check deadline expired".into()
                            }
                        })),
                        program: Some(definition.command.program.clone()),
                        args: definition.command.args.clone(),
                        stdout: None,
                        stderr: None,
                        required: definition.required,
                        remote: None,
                    },
                    None,
                    None,
                )
            };
            if !cleanup_confirmed {
                sandbox.preserve();
                runtime.preserve();
                return Err(
                    "Contained check cleanup was not confirmed; private roots preserved".into(),
                );
            }
            if container.is_some() {
                contained_checks.insert(
                    name.clone(),
                    ContainedCheckV1 {
                        isolation: "container".into(),
                        image: af_sandbox::container::DEFAULT_IMAGE.into(),
                        admitted: true,
                        execution: container_execution,
                    },
                );
            }
            if let (Some(record), Some(deadlines)) = (&phases, deadlines)
                && let Some(reason) = record.deadline_reason(deadlines)
            {
                result.status = CheckStatus::NotRun;
                result.exit_code = None;
                result.reason = Some(reason);
            }
            // A check the kernel killed at its wall says so, with the wall and how long it ran
            // (ADR-0255): never read as a check that did not start.
            if let Some(stop) = wall_stop(
                timing.map(|(_, elapsed)| elapsed),
                ending,
                remaining,
                phases.as_ref().zip(deadlines),
            ) {
                stopped.insert(name.clone(), stop);
            }
            // Evicted after the check by the kernel itself: the bound or suspicion, with the
            // time the eviction happened.
            let evicted_after = exceeded.as_ref().map(|excess| match excess {
                Excess::Suspect(_) => TaskLayerEvictorV1::Suspect,
                Excess::Evict(_) | Excess::Bound(_) => TaskLayerEvictorV1::Bound,
            });
            let mut observations = Vec::new();
            if let (Some(session), Some(prepared)) = (session.as_ref(), prepared.take()) {
                observations = prepared.observations;
                if !started {
                    // Nothing prepared was used; the locks are released without a removal.
                    drop(prepared.directories);
                    if exhausted_preparing {
                        observations =
                            session.not_started(cas, observations, DEADLINE_EXHAUSTED)?;
                    }
                } else {
                    // `fails` is the reason the check fails with, when the excess ends it: the
                    // hard bound or suspicion. Above only `max_bytes` the directories are
                    // evicted and the check's own result stands (ADR-0135).
                    let (fails, why, bound) = match &exceeded {
                        Some(Excess::Suspect(detail)) => {
                            eprintln!(
                                "warm check cache diagnostic: suspect after the check: {detail}"
                            );
                            (Some(WARM_CACHE_SUSPECT), "suspect", None)
                        }
                        Some(Excess::Evict(_)) => (
                            None,
                            "bound_exceeded",
                            Some(af_contracts::task::runtime::TaskCacheBoundV1::MaxBytes),
                        ),
                        Some(Excess::Bound(_)) => (
                            Some(WARM_CACHE_BOUND_EXCEEDED),
                            "bound_exceeded",
                            Some(af_contracts::task::runtime::TaskCacheBoundV1::HardMaxBytes),
                        ),
                        None => (None, "bound_exceeded", None),
                    };
                    // Every kind below the key goes, held by this check or left by another; the
                    // key stays locked until the last one is removed.
                    let excess = exceeded.is_some();
                    let save = crate::telemetry::warm("af.warm.save");
                    let saved = save.in_scope(|| {
                        session.finish(prepared.key_lock, prepared.directories, exceeded)
                    });
                    super::warm_check::record_save(&save, &observations, &saved);
                    let evicted = saved?;
                    if let Some(reason) = fails {
                        // Above the hard bound or suspect once the check ended, however fast it
                        // was and whether or not anything was left to remove — a check that
                        // deleted its own warm root is suspect too: the check fails.
                        result.status = CheckStatus::Failed;
                        result.exit_code = None;
                        result.reason = Some(reason.into());
                    }
                    if excess {
                        // Each declared kind's eviction lands on the record that measured it
                        // before the check, with the bound that acted.
                        let base_of =
                            |kind: &str| kind.split(':').next().unwrap_or_default().to_string();
                        // Every declared observation of this check — a warm kind, superseded or
                        // not, and a Cache Snapshot — carries the eviction and its cause; a kind
                        // that had no entry below the key records zero bytes.
                        for observation in observations.iter_mut() {
                            let base = base_of(&observation.kind);
                            let bytes = evicted
                                .iter()
                                .find(|(kind, _)| *kind == base)
                                .map_or(0, |(_, bytes)| *bytes);
                            observation.evicted_bytes = Some(bytes);
                            observation.evicted_reason = Some(why.into());
                            observation.bound = bound;
                        }
                        for (kind, bytes) in &evicted {
                            if !observations.iter().any(|o| base_of(&o.kind) == *kind) {
                                // An entry this check never declared has no observation to carry
                                // its removal; the key's business, logged only.
                                eprintln!(
                                    "warm check cache diagnostic: removed undeclared `{kind}` ({bytes} bytes)"
                                );
                            }
                        }
                    }
                }
            }
            let evicted_during = phases.as_ref().and_then(|record| record.evicted.clone());
            if let Some(eviction) = &evicted_during
                && result.status != CheckStatus::Passed
            {
                // The layer went under the check: that is the cause, ahead of what followed
                // from it (a cold rebuild past the deadline, a key gone from its name).
                let sentence = eviction.sentence(&super::warm_check::utc_time(eviction.at_unix_ms));
                result.reason = Some(match result.reason.take() {
                    Some(then) => format!("{sentence}; then: {then}"),
                    None => sentence,
                });
            }
            if !started {
                unstarted_local += 1;
            }
            if started
                && let (Some(record), Some(deadlines), Some((facts, warm_start))) =
                    (&phases, deadlines, layer_before)
            {
                let elapsed_ms = timing.map_or(0, |(_, elapsed)| elapsed);
                let build_ms = record
                    .build_end
                    .map(|end| (end.as_millis() as u64).min(elapsed_ms));
                layer_runs.insert(
                    name.clone(),
                    TaskCheckLayerRunV1 {
                        key: facts.key,
                        lock: facts.lock,
                        waited_ms: facts.waited_ms,
                        holder: facts.holder,
                        start: if warm_start {
                            TaskLayerStartV1::Warm
                        } else {
                            TaskLayerStartV1::Cold
                        },
                        sources: facts.sources,
                        phases: TaskLayerPhasesV1 {
                            build_wall_ms: deadlines.build.map(|build| build.as_millis() as u64),
                            check_wall_ms: deadlines.tests.as_millis() as u64,
                            build_ms,
                            tests_ms: build_ms.map(|build| elapsed_ms - build),
                            elapsed_ms,
                            deadline: record.deadline,
                        },
                        evicted: evicted_during.or_else(|| {
                            evicted_after.map(|by| TaskLayerEvictionV1 {
                                phase: TaskLayerPhaseV1::After,
                                by,
                                at_unix_ms: super::warm_check::unix_ms(),
                            })
                        }),
                    },
                );
            }
            if let Some(evidence) = toolchain_evidence {
                let mut diagnostic = match &result.stderr {
                    Some(id) => cas.get(id).map_err(|e| e.to_string())?,
                    None => Vec::new(),
                };
                diagnostic.extend_from_slice(
                    b"
AF_TOOLCHAIN_SNAPSHOT ",
                );
                diagnostic.extend_from_slice(evidence.to_string().as_bytes());
                diagnostic.push(10);
                result.stderr = Some(cas.put(&diagnostic).map_err(|e| e.to_string())?);
            }
            let span = match timing {
                Some((started_unix_ms, elapsed_ms)) => {
                    let span_id = cas
                        .put_json(&json!([
                            attempt.task_id(),
                            attempt.id(),
                            input.node,
                            name,
                            started_unix_ms,
                            elapsed_ms
                        ]))
                        .map_err(|e| e.to_string())?;
                    Some(TaskRuntimeSpanV1 {
                        span_id,
                        kind: TaskRuntimeSpanKindV1::Check,
                        label: name.clone(),
                        started_unix_ms,
                        elapsed_ms,
                    })
                }
                None => None,
            };
            let sealed = sandbox.seal().map_err(|e| e.to_string())?;
            if !sealed.unchanged() {
                result.status = CheckStatus::Failed;
                result.reason = Some("Check mutated its input Snapshot".into());
            }
            match &rustup {
                Some(rustup) => {
                    let caches = observations
                        .into_iter()
                        .map(|observation| {
                            observation
                                .record(cas, [attempt.task_id(), attempt.id(), &input.node, name])
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let check = TaskRuntimeCheckV1 {
                        name: name.clone(),
                        outcome: match result.status {
                            CheckStatus::Passed => TaskRuntimeCheckOutcomeV1::Passed,
                            CheckStatus::Failed => TaskRuntimeCheckOutcomeV1::Failed,
                            CheckStatus::NotRun => TaskRuntimeCheckOutcomeV1::NotRun,
                        },
                        rustup_home: rustup.source,
                    };
                    warm_evidence.push((check, span, caches));
                }
                None => spans.extend(span),
            }
            if definition.required && result.status != CheckStatus::Passed {
                local_failed.push(name.clone());
            }
            let id = cas
                .put_json(&serde_json::to_value(result).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            checks.insert(name.clone(), id);
        }
        let mut remote_evidence = Vec::new();
        if let Some((target, selected, owner)) = &remote {
            let (source_id, source_manifest) = root_snapshot(cas, &snapshot_id, &snapshot)?;
            let requests: Vec<RemoteCheckRequest> = selected
                .iter()
                .map(|name| {
                    let definition = self
                        .policy
                        .checks
                        .get(name)
                        .ok_or("Named check is not captured")?;
                    Ok(RemoteCheckRequest {
                        name: name.clone(),
                        declaration: definition
                            .remote
                            .clone()
                            .ok_or("Remote check lost its remote table")?,
                    })
                })
                .collect::<Result<_, String>>()?;
            // The remote phase starts nothing below the machine's free-disk floor either: its
            // private repository and its push are work like any check's (ADR-0144).
            let floor = if local_failed.is_empty() {
                crate::storage::ensure_free_disk().err()
            } else {
                None
            };
            let outcomes = if let Some(refusal) = floor {
                let base = super::remote_check::EvidenceBase {
                    github: &target.github,
                    snapshot_id: &snapshot_id,
                    source_snapshot_id: &source_id,
                };
                requests
                    .iter()
                    .map(|request| {
                        base.refused(
                            request,
                            RemoteCheckReasonV1::InsufficientDisk,
                            format!(
                                "remote check `{}` was not dispatched: {refusal}",
                                request.name
                            ),
                            None,
                        )
                    })
                    .collect::<Vec<RemoteCheckOutcome>>()
            } else if local_failed.is_empty() {
                // One clock for the whole remote phase: it ends at the earlier of the per-check
                // wall on this timer and the Attempt's deadline.
                let started = std::time::Instant::now();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|e| e.to_string())?
                    .as_millis() as u64;
                let remaining = attempt.host_deadline_unix_ms().saturating_sub(now);
                let limit = self
                    .policy
                    .check_process_wall_ms
                    .map_or(remaining, |limit| limit.min(remaining));
                let span = crate::telemetry::remote_check(
                    &format!("af-gate/{}/head", attempt.task_id()),
                    requests.len(),
                );
                let ran = span.in_scope(|| {
                    github_pr::run(
                        &RemotePhase {
                            cas,
                            task_id: attempt.task_id(),
                            owner,
                            candidate_id: &snapshot_id,
                            candidate: &manifest,
                            source_id: &source_id,
                            source: &source_manifest,
                            target,
                            mapping: self.remote.mapping.as_deref(),
                            checks: &requests,
                            deadline: started + Duration::from_millis(limit),
                            cancellation,
                        },
                        &self.remote.github_pr,
                    )
                });
                remote_check_end(&span, &ran);
                ran?
            } else {
                let base = super::remote_check::EvidenceBase {
                    github: &target.github,
                    snapshot_id: &snapshot_id,
                    source_snapshot_id: &source_id,
                };
                let failed = local_failed
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                requests
                    .iter()
                    .map(|request| {
                        base.refused(
                            request,
                            RemoteCheckReasonV1::RemoteSkippedLocalFailed,
                            format!(
                                "remote check `{}` was not dispatched because required local \
                                 check(s) {failed} did not pass; fix the local failure and run \
                                 the checks again",
                                request.name
                            ),
                            None,
                        )
                    })
                    .collect::<Vec<RemoteCheckOutcome>>()
            };
            if outcomes.len() != requests.len()
                || outcomes
                    .iter()
                    .zip(&requests)
                    .any(|(o, r)| o.name != r.name)
            {
                return Err("The remote executor did not conclude every remote check".into());
            }
            for outcome in outcomes {
                outcome.evidence.validate()?;
                let definition = self
                    .policy
                    .checks
                    .get(&outcome.name)
                    .ok_or("Named check is not captured")?;
                let evidence_id = cas
                    .put_artifact(
                        REMOTE_CHECK_EVIDENCE_V1,
                        invocation_producer(cas, input, Some(attempt))?,
                        vec![snapshot_id.clone(), source_id.clone()],
                        Some(snapshot_id.clone()),
                        serde_json::to_value(&outcome.evidence).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?
                    .0;
                let (status, reason) = outcome.result(definition);
                // The log excerpt of the jobs that did not succeed is the result's `stdout`,
                // where a local failure's output is.
                let log = match (&outcome.log, status) {
                    (Some(log), CheckStatus::Failed | CheckStatus::NotRun) => {
                        Some(cas.put(log).map_err(|e| e.to_string())?)
                    }
                    _ => None,
                };
                let result =
                    CheckResult::remote(definition, status, reason, evidence_id.clone(), log);
                if let (Some(session), Some(rustup)) = (session.as_ref(), &rustup) {
                    // Under [warm] a remote check keeps its evidence group: every declared kind
                    // skipped for the reason `remote`, and no span — it ran nothing here.
                    let caches = session
                        .skipped(cas, REMOTE_SKIP)?
                        .into_iter()
                        .map(|observation| {
                            observation.record(
                                cas,
                                [attempt.task_id(), attempt.id(), &input.node, &outcome.name],
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    warm_evidence.push((
                        TaskRuntimeCheckV1 {
                            name: outcome.name.clone(),
                            outcome: match status {
                                CheckStatus::Passed => TaskRuntimeCheckOutcomeV1::Passed,
                                CheckStatus::Failed => TaskRuntimeCheckOutcomeV1::Failed,
                                CheckStatus::NotRun => TaskRuntimeCheckOutcomeV1::NotRun,
                            },
                            rustup_home: rustup.source,
                        },
                        None,
                        caches,
                    ));
                }
                let id = cas
                    .put_json(&serde_json::to_value(result).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
                checks.insert(outcome.name.clone(), id);
                remote_evidence.push(evidence_id);
            }
        }
        // A stopped check never passed; one the seal or the layer failed afterwards is still
        // the check its wall stopped.
        stopped.retain(|name: &String, _| {
            checks
                .get(name)
                .and_then(|id| cas.get_json(id).ok())
                .is_some_and(|result| result["status"] != "passed")
        });
        let acceptance = super::source::task_acceptance(cas, &input.plan_id)?;
        let summaries = checks
            .iter()
            .filter_map(|(name, id)| {
                let value = cas.get_json(id).ok()?;
                let status = match value.get("status").and_then(|v| v.as_str())? {
                    "passed" => af_contracts::task::verification::TaskCheckStatusV2::Passed,
                    "failed" => af_contracts::task::verification::TaskCheckStatusV2::Failed,
                    "not_run" => af_contracts::task::verification::TaskCheckStatusV2::NotRun,
                    _ => return None,
                };
                let exit_code = value
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .and_then(|v| i32::try_from(v).ok());
                let duration_ms = value.get("duration_ms").and_then(|v| v.as_u64());
                let reason = value
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        if s.len() <= 512 {
                            s.to_string()
                        } else {
                            let mut end = 512;
                            while !s.is_char_boundary(end) {
                                end -= 1;
                            }
                            s[..end].to_string()
                        }
                    });
                Some((
                    name.clone(),
                    af_contracts::task::verification::TaskCheckSummaryV2 {
                        status,
                        exit_code,
                        duration_ms,
                        reason,
                    },
                ))
            })
            .collect();
        let mut receipt = TaskCheckReceiptV2 {
            plan_id: input.plan_id.clone(),
            snapshot_id: snapshot_id.clone(),
            policy_id: self.policy_id.clone(),
            outcome: ReceiptOutcomeV1::Inconclusive,
            checks,
            stopped,
            summaries,
            acceptance,
        };
        receipt.outcome = self.check_outcome(cas, &receipt)?;
        observed.checks = receipt.checks.len();
        observed.decision = match receipt.outcome {
            ReceiptOutcomeV1::Passed => "passed",
            ReceiptOutcomeV1::Failed => "failed",
            ReceiptOutcomeV1::Inconclusive => "inconclusive",
        };
        let refs = receipt
            .checks
            .values()
            .cloned()
            .chain(
                receipt
                    .acceptance
                    .iter()
                    .map(|acceptance| acceptance.record_id.clone()),
            )
            .chain(source.artifact_ids.iter().cloned())
            .chain([input.plan_id.clone(), self.policy_id.clone()])
            .chain(remote_evidence)
            .collect();
        let id = cas
            .put_artifact(
                TASK_CHECK_RECEIPT_V2,
                invocation_producer(cas, input, Some(attempt))?,
                refs,
                Some(snapshot_id.clone()),
                serde_json::to_value(receipt).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?
            .0;
        let mut evidence_ids = Vec::new();
        if !contained_checks.is_empty() {
            let evidence = TaskCheckContainmentV1 {
                receipt_id: id.clone(),
                checks: contained_checks,
            };
            evidence.validate()?;
            evidence_ids.push(
                cas.put_artifact(
                    TASK_CHECK_CONTAINMENT_V1,
                    invocation_producer(cas, input, Some(attempt))?,
                    vec![id.clone(), self.policy_id.clone()],
                    Some(snapshot_id.clone()),
                    serde_json::to_value(evidence).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .0,
            );
        }
        if !check_runs.is_empty() {
            let report = TaskCheckReportV1 {
                receipt_id: id.clone(),
                checks: check_runs,
            };
            report.validate()?;
            evidence_ids.push(
                cas.put_artifact(
                    TASK_CHECK_REPORT_V1,
                    invocation_producer(cas, input, Some(attempt))?,
                    vec![id.clone()],
                    Some(snapshot_id.clone()),
                    serde_json::to_value(report).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .0,
            );
        }
        if !layer_runs.is_empty() {
            let layer = TaskCheckLayerV1 {
                receipt_id: id.clone(),
                checks: layer_runs,
            };
            layer.validate()?;
            evidence_ids.push(
                cas.put_artifact(
                    TASK_CHECK_LAYER_V1,
                    invocation_producer(cas, input, Some(attempt))?,
                    vec![id.clone()],
                    Some(snapshot_id.clone()),
                    serde_json::to_value(layer).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .0,
            );
        }
        let evidence = |check, spans: Vec<TaskRuntimeSpanV1>, caches| TaskRuntimeEvidenceV1 {
            task_id: attempt.task_id().into(),
            attempt_id: attempt.id().into(),
            node: input.node.clone(),
            context_id: attempt.context_id().into(),
            check,
            spans,
            caches,
        };
        let no_local_work = !local.is_empty() && unstarted_local == local.len();
        let groups = if session.is_some() {
            warm_evidence
                .into_iter()
                .map(|(check, span, caches)| {
                    evidence(Some(check), span.into_iter().collect(), caches)
                })
                .collect::<Vec<_>>()
        } else if no_local_work || (local.is_empty() && !remote_names.is_empty()) {
            // No local command started: its exact NotRun result (including disk/deadline
            // refusal) is already in the receipt, as is any remote evidence. Do not fabricate
            // a runtime span or replace that diagnostic with an invalid empty evidence group.
            Vec::new()
        } else {
            vec![evidence(None, spans, vec![])]
        };
        if groups.is_empty() && remote_names.is_empty() && !no_local_work {
            evidence(None, vec![], vec![]).validate()?;
        }
        for evidence in groups {
            evidence.validate()?;
            let evidence_id = cas
                .put_artifact(
                    TASK_RUNTIME_EVIDENCE_V1,
                    invocation_producer(cas, input, Some(attempt))?,
                    std::iter::once(attempt.context_id().to_owned())
                        .chain(evidence.spans.iter().map(|span| span.span_id.clone()))
                        .chain(evidence.caches.iter().flat_map(|cache| {
                            [cache.observation_id.clone(), cache.source_digest.clone()]
                        }))
                        .collect(),
                    Some(snapshot_id.clone()),
                    serde_json::to_value(evidence).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?
                .0;
            evidence_ids.push(evidence_id);
        }
        Ok((
            ArtifactInputV1 {
                artifact_ids: vec![id],
                artifact_type: TASK_CHECK_RECEIPT_V2.into(),
                cardinality: PortCardinality::One,
                snapshot_id: Some(snapshot_id),
            },
            evidence_ids,
        ))
    }

    fn verification(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
    ) -> Result<VerificationResultV1, String> {
        let snapshot_id = source_input(
            cas,
            input
                .inputs
                .get("source")
                .ok_or("Verification needs source")?,
        )?;
        let checks = input
            .inputs
            .get("checks")
            .ok_or("Verification needs exact checks")?;
        let check_receipt_id = checks
            .artifact_ids
            .first()
            .ok_or("Empty check receipt")?
            .clone();
        let artifact = envelope(cas, &check_receipt_id)?;
        // A receipt of the version before ADR-0255 is refused by name, never read as this one.
        refuse_retired_receipt(&artifact.artifact_type)?;
        if artifact.artifact_type != TASK_CHECK_RECEIPT_V2
            || checks.snapshot_id.as_ref() != Some(&snapshot_id)
        {
            return Err("Verification checks have stale type or Snapshot".into());
        }
        let receipt: TaskCheckReceiptV2 =
            serde_json::from_value(artifact.payload).map_err(|e| e.to_string())?;
        if receipt.snapshot_id != snapshot_id
            || receipt.plan_id != input.plan_id
            || receipt.outcome != self.check_outcome(cas, &receipt)?
        {
            return Err("Verification check receipt has stale or invalid authority".into());
        }
        // The receipt carries exactly the acceptance its Task stated (ADR-0255).
        if receipt.acceptance != super::source::task_acceptance(cas, &input.plan_id)? {
            return Err(
                "Verification check receipt carries other acceptance items than its Task's".into(),
            );
        }
        // All mandatory policy checks must be retained, even if a Pipeline names a subset.
        if self
            .policy
            .checks
            .iter()
            .any(|(name, definition)| definition.required && !receipt.checks.contains_key(name))
        {
            return Err("Verification omitted a required check".into());
        }
        let evaluation_id = input
            .inputs
            .get("evaluation")
            .and_then(|p| p.artifact_ids.first())
            .cloned();
        let outcome = match (receipt.outcome, &evaluation_id) {
            (ReceiptOutcomeV1::Passed, Some(id)) => {
                let artifact = envelope(cas, id)?;
                if artifact.artifact_type != TASK_EVALUATION_V1
                    || artifact.subject_snapshot_id.as_ref() != Some(&snapshot_id)
                {
                    return Err("Evaluator receipt is stale".into());
                }
                let evaluation: TaskEvaluationV1 =
                    serde_json::from_value(artifact.payload).map_err(|e| e.to_string())?;
                evaluation.validate()?;
                // A pass that leaves an acceptance item unjudged verifies nothing (ADR-0255).
                match &receipt.acceptance {
                    Some(acceptance)
                        if evaluation.outcome == ReceiptOutcomeV1::Passed
                            && !af_contracts::task::acceptance::unjudged(
                                &acceptance.items,
                                &evaluation.reason,
                            )
                            .is_empty() =>
                    {
                        ReceiptOutcomeV1::Inconclusive
                    }
                    _ => evaluation.outcome,
                }
            }
            (ReceiptOutcomeV1::Passed, None) => ReceiptOutcomeV1::Inconclusive,
            (other, _) => other,
        };
        let result = VerificationResultV1 {
            plan_id: input.plan_id.clone(),
            snapshot_id,
            policy_id: self.policy_id.clone(),
            outcome,
            check_receipt_id,
            evaluation_id,
        };
        result.validate()?;
        Ok(result)
    }

    /// Review uses the same current-Snapshot check validation without requiring an additional
    /// implementation evaluator. This grants no review or generic Task acceptance by itself.
    pub(super) fn review_checks(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
    ) -> Result<ReceiptOutcomeV1, String> {
        let mut checks_only = input.clone();
        checks_only.inputs.remove("evaluation");
        let validated = self.verification(cas, &checks_only)?;
        let receipt: TaskCheckReceiptV2 =
            serde_json::from_value(envelope(cas, &validated.check_receipt_id)?.payload)
                .map_err(|e| e.to_string())?;
        Ok(receipt.outcome)
    }

    fn accept(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
    ) -> Result<BTreeMap<String, ArtifactInputV1>, String> {
        let result = self.verification(cas, input)?;
        let snapshot_id = result.snapshot_id.clone();
        let producer = invocation_producer(cas, input, None)?;
        let refs: Vec<_> = input
            .inputs
            .values()
            .flat_map(|p| p.artifact_ids.iter().cloned())
            .collect();
        let id = cas
            .put_artifact(
                VERIFICATION_RESULT_V1,
                producer.clone(),
                refs.clone(),
                Some(snapshot_id.clone()),
                serde_json::to_value(result).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?
            .0;
        let snapshot = source_tree(
            cas,
            producer,
            &snapshot_id,
            refs.into_iter().chain([id.clone()]).collect(),
        )?;
        Ok(BTreeMap::from([
            ("snapshot".into(), snapshot),
            (
                "result".into(),
                ArtifactInputV1 {
                    artifact_ids: vec![id],
                    artifact_type: VERIFICATION_RESULT_V1.into(),
                    cardinality: PortCardinality::One,
                    snapshot_id: Some(snapshot_id),
                },
            ),
        ]))
    }

    pub fn result(
        &self,
        cas: &Cas,
        state: &TaskProjection,
        report: &RunReport,
    ) -> Result<TaskResultV1, String> {
        let execution = state.execution.as_ref().ok_or("Task has no execution")?;
        let outcome = if execution.budget.breached()
            || report.outcomes.iter().any(|(_, outcome)| {
                matches!(
                    outcome,
                    NodeOutcome::Failed {
                        class: Some(af_graph::NodeFailureClass::RunBudgetExhausted),
                        ..
                    }
                )
            }) {
            TaskExecutionV1::Exhausted
        } else if report
            .outcomes
            .iter()
            .any(|(_, outcome)| matches!(outcome, NodeOutcome::Failed { .. }))
        {
            TaskExecutionV1::Incomplete
        } else {
            TaskExecutionV1::Completed
        };
        self.result_from_execution(cas, state, outcome)
    }

    pub fn result_from_execution(
        &self,
        cas: &Cas,
        state: &TaskProjection,
        outcome: TaskExecutionV1,
    ) -> Result<TaskResultV1, String> {
        let execution = state.execution.as_ref().ok_or("Task has no execution")?;
        let outputs = self
            .graph
            .outputs
            .iter()
            .filter_map(|(name, address)| {
                execution
                    .outputs
                    .get(&address.node)
                    .and_then(|(_, out)| out.outputs.get(&address.port))
                    .map(|value| (name.clone(), value.clone()))
            })
            .collect();
        let evidence = self
            .graph
            .coverage
            .values()
            .filter_map(|address| {
                execution
                    .outputs
                    .get(&address.node)
                    .and_then(|(_, out)| out.outputs.get(&address.port))
            })
            .flat_map(|port| port.artifact_ids.iter().cloned())
            .collect();
        let mut result = TaskResultV1 {
            task_revision_id: state.revision_id.clone(),
            execution: outcome,
            acceptance: TaskAcceptanceV1::Inconclusive,
            domain_conclusion: "incomplete".into(),
            outputs,
            evidence,
            missing_obligations: BTreeSet::new(),
        };
        self.assess(cas, &state.revision, &mut result)?;
        result.validate()?;
        Ok(result)
    }

    pub(super) fn assess(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        result: &mut TaskResultV1,
    ) -> Result<(), String> {
        let mut missing = BTreeSet::new();
        let mut failed = false;
        for (name, obligation) in &task.acceptance {
            let address = self
                .graph
                .coverage
                .get(name)
                .ok_or("Code Task lacks named acceptance coverage")?;
            let origins = self.graph.evidence_origins(address)?;
            let mut found = false;
            let mut passed = false;
            for id in &result.evidence {
                let artifact = envelope(cas, id)?;
                if !matches!(&artifact.producer, af_contracts::Producer::KernelOperation {node_id:Some(node),..} if origins.iter().any(|a| &a.node == node))
                {
                    continue;
                }
                if found {
                    return Err("Ambiguous named code acceptance evidence".into());
                }
                found = true;
                if artifact.artifact_type != obligation.evidence_type {
                    continue;
                }
                if artifact.artifact_type != VERIFICATION_RESULT_V1 {
                    return Err("Unsupported code acceptance evidence".into());
                }
                let receipt: VerificationResultV1 =
                    serde_json::from_value(artifact.payload.clone()).map_err(|e| e.to_string())?;
                receipt.validate()?;
                self.validate_result_chain(cas, task, result, &artifact, &receipt)?;
                if receipt.policy_id != obligation.verifier_policy
                    || receipt.policy_id != self.policy_id
                {
                    return Err("Code acceptance uses another verifier policy".into());
                }
                failed |= receipt.outcome == ReceiptOutcomeV1::Failed;
                passed |= receipt.outcome == ReceiptOutcomeV1::Passed;
            }
            if !passed {
                missing.insert(name.clone());
            }
        }
        // Passed public receipts cannot make incomplete planned work a completed Task.
        // A genuine negative receipt remains Unsatisfied independently of execution status.
        // Use the same rule when Store revalidates the terminal result.
        result.acceptance = if missing.is_empty() && result.execution == TaskExecutionV1::Completed
        {
            TaskAcceptanceV1::Satisfied
        } else if failed {
            TaskAcceptanceV1::Unsatisfied
        } else {
            TaskAcceptanceV1::Inconclusive
        };
        result.domain_conclusion = match result.acceptance {
            TaskAcceptanceV1::Satisfied => "verified",
            TaskAcceptanceV1::Unsatisfied => "changes_requested",
            TaskAcceptanceV1::Inconclusive => "incomplete",
        }
        .into();
        result.missing_obligations = missing;
        Ok(())
    }

    fn validate_result_chain(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        result: &TaskResultV1,
        artifact: &af_contracts::ArtifactEnvelope,
        receipt: &VerificationResultV1,
    ) -> Result<(), String> {
        let plan_envelope = envelope(cas, &receipt.plan_id)?;
        if plan_envelope.artifact_type != EXECUTION_PLAN_V6 {
            return Err("Verification result has no exact ExecutionPlan".into());
        }
        let plan: ExecutionPlan =
            serde_json::from_value(plan_envelope.payload).map_err(|e| e.to_string())?;
        if plan.task_revision_id != result.task_revision_id
            || plan.authority != task.authority
            || envelope(cas, &plan.compiled_graph_id)?.payload
                != serde_json::to_value(&self.graph).map_err(|e| e.to_string())?
        {
            return Err("Verification result belongs to another Task or compiled plan".into());
        }
        let run_id =
            af_store::store::task::task_run_id(&task.task_id).map_err(|e| e.to_string())?;
        let node = match &artifact.producer {
            af_contracts::Producer::KernelOperation {
                run_id: recorded,
                node_id: Some(node),
                ..
            } if *recorded == run_id => node,
            _ => {
                return Err(
                    "Verification result was not assembled by this Task's installed operator"
                        .into(),
                );
            }
        };
        if !matches!(
            self.graph.nodes.get(node).map(|n| &n.operator),
            Some(CompiledOperator::Primitive {
                operator: TaskOperatorV1::Accept {},
                ..
            })
        ) {
            return Err("Verification result was not produced by accept".into());
        }
        let source = result
            .outputs
            .get("snapshot")
            .ok_or("Verification result has no public Snapshot")?;
        if source_input(cas, source)? != receipt.snapshot_id
            || artifact.subject_snapshot_id.as_ref() != Some(&receipt.snapshot_id)
        {
            return Err("Verification result is stale for the public Snapshot".into());
        }
        let receipt_port = |id: &str, artifact_type: &str| ArtifactInputV1 {
            artifact_ids: vec![id.into()],
            artifact_type: artifact_type.into(),
            cardinality: PortCardinality::One,
            snapshot_id: Some(receipt.snapshot_id.clone()),
        };
        let mut inputs = BTreeMap::from([
            ("source".into(), source.clone()),
            (
                "checks".into(),
                receipt_port(&receipt.check_receipt_id, TASK_CHECK_RECEIPT_V2),
            ),
        ]);
        for (id, evaluator) in std::iter::once((&receipt.check_receipt_id, false))
            .chain(receipt.evaluation_id.iter().map(|id| (id, true)))
        {
            let evidence = envelope(cas, id)?;
            if evaluator {
                let requirements = task
                    .inputs
                    .get("requirements")
                    .ok_or("Evaluation lacks the exact Task Requirements")?;
                if requirements.artifact_type != "af/Requirements@1"
                    || requirements.artifact_ids.is_empty()
                    || requirements
                        .artifact_ids
                        .iter()
                        .any(|id| !evidence.input_artifacts.contains(id))
                {
                    return Err("Evaluation did not retain the exact Task Requirements".into());
                }
            }
            let upstream = match &evidence.producer {
                af_contracts::Producer::Attempt {
                    run_id: recorded,
                    node_id,
                    ..
                } if *recorded == run_id => node_id,
                _ => return Err("Verification evidence has no current Task Attempt".into()),
            };
            if evaluator {
                let definition = self.graph.nodes.get(upstream).ok_or("Unknown evaluator")?;
                if definition
                    .contract
                    .inputs
                    .values()
                    .any(|port| port.artifact_type == IMPLEMENTATION_TEST_EVIDENCE_V1)
                {
                    let contexts = evidence
                        .input_artifacts
                        .iter()
                        .map(|id| envelope(cas, id))
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter()
                        .filter(|artifact| {
                            artifact.artifact_type == af_runner::task::TASK_CONTEXT_V1
                        })
                        .collect::<Vec<_>>();
                    let [context] = contexts.as_slice() else {
                        return Err("Evaluation lacks one exact recorded Worker context".into());
                    };
                    let context: af_runner::task::TaskContext =
                        serde_json::from_value(context.payload.clone())
                            .map_err(|e| e.to_string())?;
                    context.validate()?;
                    let invocation = &context.invocation;
                    if invocation.plan_id != receipt.plan_id
                        || invocation.node != *upstream
                        || source_input(
                            cas,
                            invocation
                                .inputs
                                .get("source")
                                .ok_or("Evaluation context lacks its source")?,
                        )? != receipt.snapshot_id
                    {
                        return Err("Evaluation context belongs to another invocation".into());
                    }
                    for (name, declaration) in &definition.contract.inputs {
                        if declaration.artifact_type == IMPLEMENTATION_TEST_EVIDENCE_V1 {
                            let bound = invocation
                                .inputs
                                .get(name)
                                .ok_or("Missing required executable-review evidence")?;
                            if bound
                                .artifact_ids
                                .iter()
                                .any(|id| !evidence.input_artifacts.contains(id))
                            {
                                return Err("Evaluation lost its exact testing input".into());
                            }
                        }
                    }
                    let evaluation: TaskEvaluationV1 =
                        serde_json::from_value(evidence.payload.clone())
                            .map_err(|e| e.to_string())?;
                    self.validate_testing(cas, invocation, evaluation.outcome)?;
                }
            }
            let operator = self.graph.nodes.get(upstream).map(|n| &n.operator);
            if if evaluator {
                !matches!(
                    operator,
                    Some(CompiledOperator::Primitive {
                        operator: TaskOperatorV1::Verify { .. },
                        ..
                    })
                )
            } else {
                !matches!(
                    operator,
                    Some(CompiledOperator::Primitive {
                        operator: TaskOperatorV1::Check { .. },
                        ..
                    })
                )
            } {
                return Err("Verification evidence came from another operator role".into());
            }
        }
        if let Some(id) = &receipt.evaluation_id {
            inputs.insert("evaluation".into(), receipt_port(id, TASK_EVALUATION_V1));
        }
        if self.verification(
            cas,
            &TaskInvocationV1 {
                plan_id: receipt.plan_id.clone(),
                node: node.clone(),
                inputs,
            },
        )? != *receipt
        {
            return Err(
                "Verification outcome contradicts its retained check/evaluator receipts".into(),
            );
        }
        Ok(())
    }
}

impl CodeTaskDomain {
    /// The built-in context bytes for this invocation. The trait entry point and the
    /// admission recheck must render identically, so both go through here.
    fn render_context(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        feedback: &[String],
    ) -> Result<String, String> {
        let refs = input
            .inputs
            .values()
            .flat_map(|p| p.artifact_ids.iter().cloned())
            .chain(feedback.iter().cloned())
            .chain([input.plan_id.clone(), self.policy_id.clone()])
            .collect();
        cas.put_artifact(
            "af/TaskBuiltinContext@1",
            invocation_producer(cas, input, None)?,
            refs,
            None,
            json!({"invocation":input,"feedback_ids":feedback,"policy_id":self.policy_id}),
        )
        .map(|(id, _)| id)
        .map_err(|e| e.to_string())
    }
}

impl TaskOperatorHost for CodeTaskDomain {
    fn admit_execution(&self, input: &TaskInvocationV1) -> Result<(), String> {
        if let Some(load) = &self.cluster_input_loader
            && let Some(file) = load(input)?
        {
            self.cluster_inputs
                .lock()
                .map_err(|e| e.to_string())?
                .insert(input.node.clone(), file);
        }
        Ok(())
    }

    fn prepare_context(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        _definition: &af_graph::task::CompiledNode,
        attempt: &af_store::store::task::execution::ReservedTaskAttempt,
    ) -> Result<String, String> {
        self.render_context(cas, input, attempt.feedback_ids())
    }
    fn execute(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        _definition: &af_graph::task::CompiledNode,
        attempt: Option<&PreparedTaskAttempt>,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> TaskWorkOutput {
        if let Err(error) = super::control::check(cancellation) {
            return super::control::refused(error);
        }

        let mut raw_artifact_ids = Vec::new();
        let outputs = (|| match self.operator(input)? {
            TaskOperatorV1::Seal {} => Ok(BTreeMap::from([(
                "snapshot".into(),
                seal_candidate(cas, input)?,
            )])),
            TaskOperatorV1::Check {
                checks,
                remote_checks,
            } => {
                // The node's checks are one `af.gate`, each check an `af.check` below it.
                let gate = crate::telemetry::gate();
                let mut observed = GateObservation::default();
                let checked = gate.in_scope(|| {
                    self.checks(
                        cas,
                        input,
                        attempt.ok_or("Check has no started Attempt")?,
                        checks,
                        remote_checks,
                        cancellation,
                        &mut observed,
                    )
                });
                crate::telemetry::gate_end(
                    &gate,
                    observed.checks,
                    match &checked {
                        Ok(_) => Ok(observed.decision),
                        Err(reason) => Err(reason.as_str()),
                    },
                    observed.warm(),
                );
                let (receipt, evidence_ids) = checked?;
                raw_artifact_ids.extend(evidence_ids);
                Ok(BTreeMap::from([("result".into(), receipt)]))
            }
            TaskOperatorV1::Accept {} => self.accept(cas, input),
            TaskOperatorV1::Measure { measures } => self.measure(
                cas,
                input,
                attempt.ok_or("Measure has no started Attempt")?,
                measures,
                cancellation,
            ),
            TaskOperatorV1::Compare { objective } => self.compare(cas, input, objective),
            _ => Err("Code operator requires its captured Worker or domain adapter".into()),
        })();
        TaskWorkOutput {
            notes: Default::default(),
            usage_observation: None,
            usage: None,
            outputs,
            charged_tokens: Some(0),
            raw_artifact_ids,
            usage_id: None,
            feedback_id: None,
            unknown_usage_cause: None,
            refused_input: false,
        }
    }
}

/// The bound of the admission toolchain probe: a loaded host's first `rustc -vV` through a
/// rustup proxy, not the check's own 30-second bound (ADR-0114). A probe that answers ends when
/// it answers.
const ADMISSION_PROBE_TIMEOUT: Duration = Duration::from_secs(120);

impl CodeTaskDomain {
    /// The admission half of [`TaskDomain::admit_checks`]: resolve, on the Task's captured
    /// source Snapshot, the toolchain a field names for the local checks. A policy with `[warm]`
    /// build caches over a Snapshot whose `rust-toolchain.toml` (or `rust-toolchain`) pins one
    /// probes `rustc -vV` and `cargo -vV` exactly as the check's warm layer does, with the
    /// kernel's rustup home and `RUSTUP_AUTO_INSTALL=0`; a `[rust_toolchain]` with a machine
    /// mapping checks the mapping and its source `rustc`. A Snapshot that pins nothing names no
    /// toolchain to refuse: its checks resolve whatever the machine has when they run, and a
    /// probe that fails then keeps the check cold with its reason. Nothing is copied or built.
    pub fn admit_toolchains(&self, cas: &Cas, task: &TaskRevisionV1) -> Result<(), String> {
        let warm = self
            .policy
            .warm
            .as_ref()
            .filter(|warm| !warm.build_cache.is_empty());
        let mapped = self
            .policy
            .rust_toolchain
            .as_ref()
            .zip(self.rust_toolchain_mapping.as_deref());
        if warm.is_none() && mapped.is_none() {
            return Ok(());
        }
        let Some(source) = task
            .inputs
            .values()
            .find(|input| input.artifact_type == SOURCE_TREE_V1)
        else {
            return Ok(());
        };
        let Some(first) = self.policy.checks.keys().next() else {
            return Ok(());
        };
        if let Some((request, mapping)) = mapped {
            machine_toolchain(request, Some(mapping))
                .and_then(|entry| {
                    let entry = entry.ok_or("no machine mapping is selected")?;
                    let mut resolved = request.clone();
                    resolved.host = entry.host.clone();
                    verify_private_toolchain(&entry.source, &resolved)
                })
                .map_err(|detail| {
                    format!(
                        "[rust_toolchain] version = {:?}, host = {:?} of check `{}` does not \
                         resolve through the machine mapping {}: {detail}; fix the mapping or \
                         the field and run the Task again",
                        request.version,
                        request.host,
                        request.checks.iter().next().map_or("", String::as_str),
                        mapping.display()
                    )
                })?;
        }
        let Some(warm) = warm else {
            return Ok(());
        };
        let (_, _, manifest) = source_snapshot(cas, source)?;
        let declaration = ToolchainDeclaration::from_manifest(cas, &manifest)?;
        if declaration.path.is_none() {
            return Ok(());
        }
        let sandbox =
            Sandbox::materialize(&manifest, cas, Mode::ReadOnly).map_err(|e| e.to_string())?;
        let runtime = af_sandbox::CheckRuntime::new().map_err(|e| e.to_string())?;
        let environment: Vec<(String, String)> = CheckRunner::new(cas, sandbox.root())
            .local_environment()
            .iter()
            .cloned()
            .chain(runtime.environment())
            .chain(RustupHome::of_kernel().environment())
            .collect();
        let probed = super::warm_check::toolchain_identity(
            sandbox.root(),
            &environment,
            &declaration,
            super::warm_check::ToolchainContext {
                runtime: Some(runtime.path()),
                native_digest: None,
            },
            None,
            ADMISSION_PROBE_TIMEOUT,
        );
        let kinds = warm
            .build_cache
            .iter()
            .map(|kind| format!("{:?}", kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let path = declaration.path.as_deref().unwrap_or("rust-toolchain.toml");
        let text = String::from_utf8_lossy(&declaration.bytes);
        let channel = text
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "channel").then(|| value.trim().trim_matches('"').to_owned())
            })
            .unwrap_or_else(|| text.trim().to_owned());
        // The candidate's bytes reach an operator's terminal: printable and bounded only.
        let channel: String = channel
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        let pinned = format!("the toolchain `{channel}` its Snapshot's {path} pins");
        probed.map(drop).map_err(|detail| {
            format!(
                "[warm] build_cache = [{kinds}] makes check `{first}` resolve its Rust toolchain \
                 before it runs, and {pinned} does not resolve on this machine ({detail}); \
                 install it into the kernel's rustup home with `rustup toolchain install \
                 {channel}`, or remove the [warm] table, and run the Task again"
            )
        })
    }
}

impl TaskDomain for CodeTaskDomain {
    fn take_cluster_input(&self, input: &TaskInvocationV1) -> Option<tempfile::NamedTempFile> {
        self.cluster_input_loader.as_ref()?;
        self.cluster_inputs
            .lock()
            .expect("cluster input files")
            .remove(&input.node)
    }

    fn admit_checks(&self, cas: &Cas, task: &TaskRevisionV1) -> Result<(), String> {
        self.admit_toolchains(cas, task)
    }
    fn assemble_result(
        &self,
        cas: &Cas,
        state: &TaskProjection,
        report: &RunReport,
    ) -> Result<TaskResultV1, String> {
        self.result(cas, state, report)
    }
    fn validate_context(
        &self,
        cas: &Cas,
        input: &TaskInvocationV1,
        attempt: &af_store::store::task::execution::ReservedTaskAttempt,
        id: &str,
    ) -> Result<(), String> {
        let feedback = attempt.feedback_ids();
        match self.operator(input)? {
            TaskOperatorV1::Verify { .. } => {
                let result = self.verification(cas, input)?;
                let check: TaskCheckReceiptV2 =
                    serde_json::from_value(envelope(cas, &result.check_receipt_id)?.payload)
                        .map_err(|e| e.to_string())?;
                if check.outcome != ReceiptOutcomeV1::Passed {
                    return Err("Evaluator cannot dispatch before its current checks pass".into());
                }
                Ok(())
            }
            TaskOperatorV1::Worker { .. } => Ok(()),
            _ => {
                envelope(cas, id)?;
                if self.render_context(cas, input, feedback)? != id {
                    return Err("Built-in context changed its exact invocation".into());
                }
                Ok(())
            }
        }
    }
    fn validate_output(
        &self,
        cas: &Cas,
        _: &TaskRevisionV1,
        _: &ExecutionPlan,
        input: &TaskInvocationV1,
        output: &TaskOutputV1,
        _definition: &af_graph::task::CompiledNode,
    ) -> Result<(), String> {
        match self.operator(input)? {
            TaskOperatorV1::Seal {} => validate_seal(cas, input, output),
            TaskOperatorV1::Check {
                checks,
                remote_checks,
            } => {
                let value = &output.outputs["result"];
                let receipt: TaskCheckReceiptV2 =
                    serde_json::from_value(envelope(cas, &value.artifact_ids[0])?.payload)
                        .map_err(|e| e.to_string())?;
                if !receipt
                    .checks
                    .keys()
                    .eq(checks.union(remote_checks).collect::<BTreeSet<_>>())
                    || receipt.plan_id != input.plan_id
                    || receipt.snapshot_id != source_input(cas, &input.inputs["source"])?
                    || receipt.outcome != self.check_outcome(cas, &receipt)?
                    || receipt.acceptance != super::source::task_acceptance(cas, &input.plan_id)?
                {
                    return Err("Check receipt changed its invocation or results".into());
                }
                // Each check ran where its node said: a `checks` result is local, a
                // `remote_checks` result names its evidence (ADR-0140).
                for (name, id) in &receipt.checks {
                    let result: CheckResult =
                        serde_json::from_value(cas.get_json(id).map_err(|e| e.to_string())?)
                            .map_err(|e| e.to_string())?;
                    if result.remote.is_some() != remote_checks.contains(name) {
                        return Err("Check receipt ran a check where its node did not say".into());
                    }
                }
                Ok(())
            }
            TaskOperatorV1::Accept {} => {
                let actual: VerificationResultV1 = serde_json::from_value(
                    envelope(cas, &output.outputs["result"].artifact_ids[0])?.payload,
                )
                .map_err(|e| e.to_string())?;
                if actual != self.verification(cas, input)?
                    || source_input(cas, &output.outputs["snapshot"])? != actual.snapshot_id
                {
                    return Err(
                        "Acceptance output differs from its current verification evidence".into(),
                    );
                }
                Ok(())
            }
            TaskOperatorV1::Verify { .. } => {
                for port in output.outputs.values() {
                    for id in &port.artifact_ids {
                        let artifact = envelope(cas, id)?;
                        if artifact.artifact_type != TASK_EVALUATION_V1
                            || artifact.subject_snapshot_id.as_ref()
                                != input.inputs["source"].snapshot_id.as_ref()
                        {
                            return Err("Evaluation output has a stale Snapshot".into());
                        }
                        let value: TaskEvaluationV1 =
                            serde_json::from_value(artifact.payload).map_err(|e| e.to_string())?;
                        value.validate()?;
                        self.validate_testing(cas, input, value.outcome)?;
                        judged_by_id(cas, input, &value)?;
                    }
                }
                Ok(())
            }
            TaskOperatorV1::Measure { measures } => {
                let source = source_input(cas, &input.inputs["source"])?;
                if !output.outputs.keys().eq(measures.iter()) {
                    return Err("Measure output names other measures".into());
                }
                for (name, value) in &output.outputs {
                    let [id] = value.artifact_ids.as_slice() else {
                        return Err("Measure output is not one Measurement".into());
                    };
                    let measurement = self.measurement(cas, input, id, Some(name))?;
                    if measurement.snapshot_id != source
                        || value.snapshot_id.as_ref() != Some(&source)
                    {
                        return Err("Measurement names another Snapshot".into());
                    }
                }
                Ok(())
            }
            TaskOperatorV1::Compare { objective } => {
                if self.compare(cas, input, objective)? != output.outputs {
                    return Err("Comparison differs from its exact deterministic fold".into());
                }
                Ok(())
            }
            // A Project Brief is the kernel's alone (ADR-0160): a Worker that declares one as
            // an output is refused here, before anything could forward it.
            TaskOperatorV1::Worker { .. } => {
                for value in output.outputs.values() {
                    af_contracts::task::project_brief::refuse_worker_authored(
                        &value.artifact_type,
                    )?;
                    for id in &value.artifact_ids {
                        let artifact = envelope(cas, id)?;
                        af_contracts::task::project_brief::refuse_worker_authored(
                            &artifact.artifact_type,
                        )?;
                    }
                }
                Ok(())
            }
            _ => Err("Unsupported code output admission".into()),
        }
    }
    fn validate_result(
        &self,
        cas: &Cas,
        task: &TaskRevisionV1,
        result: &TaskResultV1,
    ) -> Result<(), String> {
        let mut expected = result.clone();
        self.assess(cas, task, &mut expected)?;
        // The Store checks the native Decision before admitting this conclusion. The Code
        // domain still validates the receipt-derived outputs and missing obligations.
        if result.domain_conclusion == "gate_rejected"
            && result.execution != TaskExecutionV1::Completed
        {
            expected.acceptance = TaskAcceptanceV1::Unsatisfied;
            expected.domain_conclusion = "gate_rejected".into();
        }
        if expected != *result {
            return Err("Task result changed its receipt-derived acceptance".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_gate_whitespace_shortcut_needs_exact_regular_file_diff() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let manifest = |bytes: &[u8], kind| af_source_git::Manifest {
            entries: vec![af_source_git::Entry {
                path: TASK_GATE_CONFIG.into(),
                kind,
                content: cas.put(bytes).unwrap(),
                size: bytes.len() as u64,
            }],
        };
        use af_source_git::EntryKind::{File, Symlink};
        let base = manifest(b"{\"labels\":[\"test:functional\"]}\n", File);
        let whitespace = manifest(b" \n{\"labels\":[\"test:functional\"]}\r\n", File);
        let different = manifest(b"{\"labels\":[\"test:uix\"]}\n", File);
        let symlink = manifest(b" \n{\"labels\":[\"test:functional\"]}\r\n", Symlink);
        let mut missing = whitespace.clone();
        missing.entries[0].content = format!("sha256:{}", "f".repeat(64));
        let exact = [TASK_GATE_CONFIG.to_owned()];
        let mixed = [TASK_GATE_CONFIG.to_owned(), "Cargo.toml".to_owned()];
        assert!(task_gate_whitespace_only(&cas, &base, &whitespace, &exact));
        for (head, changes) in [
            (&different, exact.as_slice()),
            (&symlink, exact.as_slice()),
            (&missing, exact.as_slice()),
            (&whitespace, mixed.as_slice()),
            (&whitespace, &[]),
        ] {
            assert!(!task_gate_whitespace_only(&cas, &base, head, changes));
        }
    }

    #[test]
    fn executable_evaluation_refuses_wrong_envelopes_missing_ports_and_stale_payloads() {
        use af_contracts::Producer;
        let dir = tempfile::tempdir().unwrap();
        let cas = Cas::open(dir.path()).unwrap();
        let snapshot = format!("sha256:{}", "1".repeat(64));
        let other = format!("sha256:{}", "2".repeat(64));
        let policy: CodeTaskPolicy = serde_json::from_value(json!({"schema":"af.code-task-policy/1",
            "checks":{"test":{"name":"test","required":true,"command":{"program":"true","args":[]}}},
            "check_wall_ms":1000,"require_container":false})).unwrap();
        let policy_id = cas
            .put_json(&serde_json::to_value(policy).unwrap())
            .unwrap();
        let graph: CompiledTask = serde_json::from_value(json!({"schema":af_contracts::schema_versions::COMPILED_TASK_SCHEMA_V7,
            "nodes":{"judge":{"operator":{"kind":"primitive","operator":{"op":"verify","slot":"judge"},"signature":"worker/judge"},
                "contract":{"inputs":{"testing":{"artifact_type":IMPLEMENTATION_TEST_EVIDENCE_V1,"cardinality":"one","optional":false,"affinity":{"kind":"same_as","input":"source"},"covers":[]}},"outputs":{}},
                "inputs":{},"conditions":[]}},
            "order":[],"inputs":{},"outputs":{},"coverage":{},"calls":{},"slots":{},"max_parallel":1,"allowances":{}})).unwrap();
        let domain = CodeTaskDomain::captured(&cas, &policy_id, graph).unwrap();
        for case in [
            "passed",
            "failed",
            "unavailable",
            "wrong_envelope",
            "wrong_payload",
            "missing",
            "wrong_type",
            "many",
        ] {
            let payload = json!({"schema":"af/implementation-test-evidence@1",
                "snapshot_id":if case == "wrong_payload" { &other } else { &snapshot },
                "status":match case { "failed"=>"failed", "unavailable"=>"unavailable", _=>"passed" },
                "reason":"Recorded execution", "commands":[
                    {"purpose":"build","command":"cc program.c -o target/program","exit_code":0,"evidence":"Built"},
                    {"purpose":"install","command":"cp target/program target/private/program","exit_code":0,"evidence":"Installed privately"},
                    {"purpose":"test","command":"target/private/program exact","exit_code":0,"evidence":"Executed installed bytes"}]});
            let id = cas
                .put_artifact(
                    if case == "wrong_type" {
                        "consumer/Other@1"
                    } else {
                        IMPLEMENTATION_TEST_EVIDENCE_V1
                    },
                    Producer::KernelOperation {
                        run_id: "fixture".into(),
                        node_id: None,
                        operation_id: "test".into(),
                    },
                    vec![],
                    Some(if case == "wrong_envelope" {
                        other.clone()
                    } else {
                        snapshot.clone()
                    }),
                    payload,
                )
                .unwrap()
                .0;
            let source = ArtifactInputV1 {
                artifact_ids: vec![id.clone()],
                artifact_type: SOURCE_TREE_V1.into(),
                cardinality: PortCardinality::One,
                snapshot_id: Some(snapshot.clone()),
            };
            let mut testing = source.clone();
            testing.artifact_type = IMPLEMENTATION_TEST_EVIDENCE_V1.into();
            if case == "many" {
                testing.artifact_ids.push(id);
            }
            let mut invocation = TaskInvocationV1 {
                plan_id: policy_id.clone(),
                node: "judge".into(),
                inputs: BTreeMap::from([("source".into(), source), ("testing".into(), testing)]),
            };
            if case == "missing" {
                invocation.inputs.remove("testing");
            }
            assert_eq!(
                domain
                    .validate_testing(&cas, &invocation, ReceiptOutcomeV1::Passed)
                    .is_ok(),
                case == "passed",
                "{case}"
            );
            if matches!(case, "failed" | "unavailable") {
                domain
                    .validate_testing(&cas, &invocation, ReceiptOutcomeV1::Inconclusive)
                    .unwrap();
            }
        }
    }

    /// A check the kernel killed at its wall records that wall and how long it ran (ADR-0255):
    /// the timeout its process ran under, or the warm phase deadline that ended it; a check that
    /// ended on its own, was cancelled or never started records nothing.
    #[test]
    fn a_check_stopped_at_its_wall_records_the_wall_it_ran_under() {
        use af_check::CheckEnding;
        let wall = |wall_ms, elapsed_ms| {
            Some(TaskCheckStopV2 {
                cause: TaskCheckStopCauseV2::Wall,
                wall_ms,
                elapsed_ms,
            })
        };
        assert_eq!(
            wall_stop(Some(2_013), Some(CheckEnding::TimedOut), 2_000, None),
            wall(2_000, 2_013)
        );
        for ending in [
            CheckEnding::Exited,
            CheckEnding::Signaled,
            CheckEnding::Cancelled,
            CheckEnding::NotStarted,
        ] {
            assert_eq!(wall_stop(Some(5), Some(ending), 2_000, None), None);
        }
        assert_eq!(wall_stop(None, None, 2_000, None), None, "never started");
        let deadlines = PhaseDeadlines {
            build: Some(Duration::from_millis(2_400_000)),
            tests: Duration::from_millis(5_400_000),
        };
        let build = PhaseRecord {
            deadline: Some(TaskLayerPhaseV1::Build),
            ..PhaseRecord::default()
        };
        assert_eq!(
            wall_stop(
                Some(2_400_100),
                Some(CheckEnding::Cancelled),
                7_800_000,
                Some((&build, deadlines))
            ),
            wall(2_400_000, 2_400_100)
        );
        let tests = PhaseRecord {
            build_end: Some(Duration::from_millis(600_000)),
            deadline: Some(TaskLayerPhaseV1::Tests),
            ..PhaseRecord::default()
        };
        assert_eq!(
            wall_stop(
                Some(6_000_050),
                Some(CheckEnding::Cancelled),
                7_800_000,
                Some((&tests, deadlines))
            ),
            wall(6_000_000, 6_000_050)
        );
        // A warm check its phases did not end is stopped only by its process's timeout.
        let ran = PhaseRecord::default();
        assert_eq!(
            wall_stop(
                Some(10),
                Some(CheckEnding::Exited),
                7_800_000,
                Some((&ran, deadlines))
            ),
            None
        );
    }

    #[test]
    fn admitted_check_wall_is_reserved_exactly_by_generic_and_named_operators() {
        let mut policy: CodeTaskPolicy = serde_json::from_value(json!({
            "schema": "af.code-task-policy/1",
            "checks": {"kernel": {"name": "kernel", "required": true,
                "command": {"program": "true", "args": []}}},
            "check_wall_ms": 3_600_000,
            "require_container": false
        }))
        .unwrap();
        let id = format!("sha256:{}", "a".repeat(64));
        for wall in [3_600_000, 5_400_000] {
            policy.check_wall_ms = wall;
            let signatures = code_signatures(&id, &policy).unwrap();
            for name in ["operator/check", "operator/check/kernel"] {
                let attempt = signatures[name].attempt.as_ref().unwrap();
                assert_eq!(attempt.wall_ms, wall);
                assert_eq!(attempt.tokens, 0);
            }
        }
        policy.check_wall_ms = 5_400_001;
        assert!(code_signatures(&id, &policy).is_err());
    }
}
