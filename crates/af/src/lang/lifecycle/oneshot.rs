//! One-shot AFL execution (`af lang run`) and durable trace inspection (`af lang trace`).
//!
//! Executes `pkg lock -> authorize (via af auth grant / --approve-once / standing YOLO) -> pin -> start`
//! atomically in seconds with zero manual `minisign` or `sudo` ceremony, while preserving
//! durable `runs.sqlite` state, per-run trace archives under `~/.local/state/af/afl/runs/<run_id>/`,
//! and atomic grant budget accounting.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use afl_engine::{
    approval::{self, KeyQuorum, Proof, RunContext, VerifiedTrust},
    storage::Store,
};
use afl_ir::package::{self, LockMode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Args;
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::auth::{
    BoundUserGrant, DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS, GrantMode, RunUsageOutcome,
    approve_once_interactive, parse_token_budget, rebind_reservation_run_id, reconcile_run_usage,
    release_unlaunched_reservation, reserve_grant_for_run, verify_bound_grant_active,
};

use super::{
    Inputs, LoadedPin, Result, State, TERMINAL_FRAME, advance, cluster_slot, digest, emit,
    execution, finish, host, invalid, now, observed_outcome, provider, refused, terminal,
};

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// AFL workflow source file (`.afl`)
    pub(crate) file: PathBuf,
    /// Path to afl.env.toml (auto-discovers `afl.env.toml` next to the workflow if omitted)
    #[arg(long)]
    pub(crate) env: Option<PathBuf>,
    /// Path to workflow inputs JSON file, or `-` to read JSON from stdin
    #[arg(long)]
    pub(crate) inputs: Option<PathBuf>,
    /// Inline workflow input `key=value` (repeatable; value parsed as JSON or text)
    #[arg(long = "input", value_name = "KEY=VALUE")]
    pub(crate) inline_inputs: Vec<String>,
    /// Load a workflow text input from a file `key=/path/to/file` (repeatable)
    #[arg(long = "input-file", value_name = "KEY=PATH")]
    pub(crate) input_files: Vec<String>,
    /// Optional explicit signed trust document (auto-generated for active `af auth` grants if omitted)
    #[arg(long)]
    pub(crate) trust: Option<PathBuf>,
    /// Optional workflow policy TOML file
    #[arg(long)]
    pub(crate) policy: Option<PathBuf>,
    /// Target repository slug for workflow scope (defaults to `inputs.repo` or `local/dev`)
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Read-only workspace directory exposed to agents declaring `workspace_access: readonly`
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Write the full result and usage summary JSON to this path
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Explicit `af auth` grant ID to authorize this run
    #[arg(long)]
    pub(crate) grant: Option<String>,
    /// Prompt interactively once to authorize this single run if no active grant covers it
    #[arg(long)]
    pub(crate) approve_once: bool,
    /// Optional token budget cap when using `--approve-once` (e.g. `500k`, `2M`)
    #[arg(long)]
    pub(crate) tokens: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct TraceArgs {
    /// Run ID to inspect (or omit with `--latest`)
    pub(crate) run_id: Option<String>,
    /// Inspect the most recent durable AFL run
    #[arg(long)]
    pub(crate) latest: bool,
    /// Optional filter matching a step/frame path substring
    #[arg(long)]
    pub(crate) step: Option<String>,
    /// Include full decoded step outputs in text mode
    #[arg(long)]
    pub(crate) outputs: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct TraceRecord {
    schema: String,
    af_version: String,
    run_id: String,
    workflow_id: String,
    pin_digest: String,
    grant_id: Option<String>,
    status: String,
    started_at_ms: i64,
    finished_at_ms: i64,
    duration_ms: i64,
    usage: TraceUsage,
    outputs: Option<Value>,
    reason: Option<String>,
    steps: Vec<TraceStep>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct TraceUsage {
    pub(super) cost_microusd: u64,
    pub(super) tokens: u64,
    pub(super) attempts: u64,
    #[serde(default)]
    pub(super) unknown_usage: bool,
    #[serde(default)]
    pub(super) retained_cost_microusd: u64,
    #[serde(default)]
    pub(super) retained_tokens: u64,
}

#[derive(Debug)]
pub(super) struct QueriedRunUsage {
    pub(super) trace: TraceUsage,
    pub(super) unknown_usage: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedRunGrantBinding {
    schema: String,
    run_id: String,
    pin_digest: String,
    grant: BoundUserGrant,
    #[serde(default)]
    readonly_workspace: Option<PathBuf>,
}

const RUN_GRANT_BINDING_SCHEMA: &str = "afl/run-grant-binding@1";

fn run_grant_binding_path(state: &State, run_id: &str) -> PathBuf {
    state.0.join("run-grants").join(format!("{run_id}.json"))
}

pub(super) fn save_run_grant_binding(
    state: &State,
    run_id: &str,
    pin_digest: &str,
    grant: &BoundUserGrant,
    readonly_workspace: Option<PathBuf>,
) -> Result<()> {
    let dir = state.0.join("run-grants");
    fs::create_dir_all(&dir).map_err(refused)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let doc = PersistedRunGrantBinding {
        schema: RUN_GRANT_BINDING_SCHEMA.into(),
        run_id: run_id.to_owned(),
        pin_digest: pin_digest.to_owned(),
        grant: grant.clone(),
        readonly_workspace,
    };
    let bytes = serde_json::to_vec_pretty(&doc).map_err(invalid)?;
    let path = run_grant_binding_path(state, run_id);
    fs::write(&path, bytes).map_err(refused)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(())
}

pub(super) fn load_run_grant_binding(
    state: &State,
    run_id: &str,
) -> Result<Option<(BoundUserGrant, Option<PathBuf>)>> {
    let path = run_grant_binding_path(state, run_id);
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(refused)?;
    let doc: PersistedRunGrantBinding = serde_json::from_str(&raw).map_err(refused)?;
    if doc.schema != RUN_GRANT_BINDING_SCHEMA || doc.run_id != run_id || doc.grant.run_id != run_id
    {
        return Err(refused("corrupt run grant binding"));
    }
    Ok(Some((doc.grant, doc.readonly_workspace)))
}

fn format_utc_rfc3339(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[derive(Debug, Serialize, Deserialize)]
struct TraceStep {
    frame: String,
    bytes: usize,
    value: Option<Value>,
}

pub(super) fn run_oneshot(args: &RunArgs) -> i32 {
    finish("run", &args.file, args.json, run_oneshot_inner(args))
}

pub(super) fn trace(args: &TraceArgs) -> i32 {
    let label = args.run_id.as_deref().unwrap_or("latest");
    finish("trace", Path::new(label), args.json, trace_inner(args))
}

fn assemble_inputs(args: &RunArgs) -> Result<String> {
    let mut obj: Map<String, Value> = match &args.inputs {
        Some(path) if path == Path::new("-") => {
            let mut buf = String::new();
            io::stdin()
                .take(16 * 1024 * 1024 + 1)
                .read_to_string(&mut buf)
                .map_err(refused)?;
            if buf.len() > 16 * 1024 * 1024 {
                return Err(refused("stdin inputs exceed 16 MiB limit"));
            }
            let val: Value = serde_json::from_str(&buf).map_err(invalid)?;
            val.as_object()
                .cloned()
                .ok_or_else(|| invalid("workflow inputs JSON must be an object"))?
        }
        Some(path) => {
            let raw = fs::read_to_string(path).map_err(refused)?;
            let val: Value = serde_json::from_str(&raw).map_err(invalid)?;
            val.as_object()
                .cloned()
                .ok_or_else(|| invalid("workflow inputs JSON must be an object"))?
        }
        None => Map::new(),
    };

    for pair in &args.inline_inputs {
        let Some((key, raw_val)) = pair.split_once('=') else {
            return Err(invalid(format!(
                "invalid `--input` `{pair}`; expected `key=value`"
            )));
        };
        let parsed = serde_json::from_str::<Value>(raw_val)
            .unwrap_or_else(|_| Value::String(raw_val.to_owned()));
        obj.insert(key.trim().to_owned(), parsed);
    }

    for pair in &args.input_files {
        let Some((key, path_str)) = pair.split_once('=') else {
            return Err(invalid(format!(
                "invalid `--input-file` `{pair}`; expected `key=/path/to/file`"
            )));
        };
        let contents = fs::read_to_string(path_str)
            .map_err(|err| refused(format!("reading `--input-file` `{path_str}`: {err}")))?;
        obj.insert(key.trim().to_owned(), Value::String(contents));
    }

    serde_json::to_string(&Value::Object(obj)).map_err(invalid)
}

fn resolve_env_path(workflow: &Path, explicit: Option<&Path>, scratch: &Path) -> Result<PathBuf> {
    if let Some(env) = explicit {
        return fs::canonicalize(env).map_err(|err| {
            refused(format!(
                "opening environment file `{}`: {err}",
                env.display()
            ))
        });
    }
    if let Some(parent) = workflow.parent() {
        let sibling = parent.join("afl.env.toml");
        if sibling.is_file() {
            return fs::canonicalize(sibling).map_err(refused);
        }
    }
    let cwd_env = PathBuf::from("afl.env.toml");
    if cwd_env.is_file() {
        return fs::canonicalize(cwd_env).map_err(refused);
    }
    // Synthesize a minimal environment file for workflows that use no `env.*` providers
    // (or let compilation report missing env aliases if providers are referenced).
    let minimal = scratch.join("afl.env.toml");
    fs::write(
        &minimal,
        "schema = \"afl-env/1\"\n\n[runtime]\nmax_slew_ppm = 100500\n",
    )
    .map_err(refused)?;
    let _ = fs::set_permissions(&minimal, fs::Permissions::from_mode(0o600));
    fs::canonicalize(minimal).map_err(refused)
}

struct DurableInputsGuard(Option<PathBuf>);

impl DurableInputsGuard {
    fn new(dir: PathBuf) -> Self {
        Self(Some(dir))
    }

    fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("durable inputs path accessed after disarm")
    }

    fn disarm(&mut self) {
        if let Some(dir) = self.0.take() {
            // Remove the directory only if nothing was synthesized inside it.
            let is_empty = fs::read_dir(&dir)
                .ok()
                .is_some_and(|mut entries| entries.next().is_none());
            if is_empty {
                let _ = fs::remove_dir(&dir);
            }
        }
    }
}

impl Drop for DurableInputsGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn create_durable_inputs_dir(state: &State, id: &str) -> Result<DurableInputsGuard> {
    let parent = state.0.join("oneshot-inputs");
    fs::create_dir_all(&parent).map_err(refused)?;
    let _ = fs::set_permissions(&parent, fs::Permissions::from_mode(0o700));
    let dir = parent.join(id);
    fs::create_dir_all(&dir).map_err(refused)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(DurableInputsGuard::new(dir))
}

fn ensure_lock_for_run(
    workflow: &Path,
    allow_unsafe_local: bool,
    has_bound_grant: bool,
) -> Result<()> {
    let require_lock = || package::load(workflow, LockMode::Require).map_err(super::load_failure);

    // Strict signed runs (and unauthorized runs) must never create or rewrite `afl.lock`.
    if !allow_unsafe_local || !has_bound_grant {
        require_lock()?;
        return Ok(());
    }

    let lock_path = workflow.with_file_name("afl.lock");
    if lock_path.exists() {
        require_lock()?;
        return Ok(());
    }

    let generated = package::load(workflow, LockMode::Generate).map_err(super::load_failure)?;
    let expected = generated.lock_bytes();
    super::super::scaffold::write_lock(workflow, &expected)
        .map_err(|err| refused(format!("cannot write afl.lock: {err}")))?;
    require_lock()?;
    Ok(())
}

/// Build an ephemeral signed `afl/unsafe-local-trust@1` scoped strictly to the workflow,
/// repository, and operations declared in the workflow IR (authorized by an active `af auth` grant).
fn synthesize_scoped_trust(
    dir: &Path,
    workflow_id: &str,
    repo: &str,
    allowed_ops: &[String],
    expires_at_ms: Option<i64>,
) -> Result<PathBuf> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(refused)?;
    let signing_key = SigningKey::from_bytes(&seed);
    let public = format!(
        "ed25519:{}",
        af_contracts::hex::encode(signing_key.verifying_key().as_bytes())
    );
    let principal = "principal:afl-local-dev";
    let ops_toml: Vec<String> = if allowed_ops.is_empty() {
        vec!["\"structural\"".into()]
    } else {
        allowed_ops
            .iter()
            .map(|op| serde_json::to_string(op).unwrap_or_else(|_| format!("\"{op}\"")))
            .collect()
    };
    let mut pkg_sections = String::new();
    let mut pkg_ops: BTreeMap<String, (BTreeSet<String>, BTreeSet<&'static str>)> = BTreeMap::new();
    for op in allowed_ops {
        if let Some((pkg, rest)) = op.split_once('.') {
            let op_name = rest.split('@').next().unwrap_or(rest);
            let effect = if pkg == "@std/agent@1" {
                "sandbox_exec"
            } else if pkg == "@std/control@1" {
                "pure"
            } else {
                "read_only"
            };
            let entry = pkg_ops.entry(pkg.to_string()).or_default();
            entry.0.insert(op_name.to_string());
            entry.1.insert(effect);
        }
    }
    for (pkg, (ops_set, effects_set)) in &pkg_ops {
        let ops_list: Vec<String> = ops_set.iter().map(|s| format!("\"{s}\"")).collect();
        let eff_list: Vec<String> = effects_set.iter().map(|s| format!("\"{s}\"")).collect();
        pkg_sections.push_str(&format!(
            "\n[packages.\"{pkg}\"]\nallowed_ops = [{}]\nallowed_effect_classes = [{}]\nmax_output_trust = \"VerifiedOp\"\n",
            ops_list.join(", "),
            eff_list.join(", ")
        ));
    }
    let packages_header = if pkg_sections.is_empty() {
        "packages = {}\n".to_string()
    } else {
        String::new()
    };
    let expires_at = expires_at_ms
        .map(format_utc_rfc3339)
        .unwrap_or_else(|| "2100-01-01T00:00:00Z".to_string());
    let mut body = format!(
        r#"schema = "afl-trust/1"
serial = 1
expires_at = "{expires_at}"
{packages_header}
[principals."{principal}"]
pubkey = "{public}"

[owners]
local_dev = ["{principal}"]

[workflows.{workflow_id}]
repositories = [{repo_lit}]
allowed_ops = [{ops}]
allow_self_approval = true
sole_operator = "{principal}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
{pkg_sections}"#,
        repo_lit = serde_json::to_string(repo).map_err(refused)?,
        ops = ops_toml.join(", "),
    );
    let preimage = VerifiedTrust::signing_bytes(&body).map_err(refused)?;
    let proof = Proof {
        signer: "local-dev".into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(signing_key.sign(&preimage).to_bytes())
        ),
    };
    let mut value: toml::Table = toml::from_str(&body).map_err(refused)?;
    for name in ["root_signatures", "policy_admin_signatures"] {
        value.insert(
            name.into(),
            toml::Value::try_from([&proof]).map_err(refused)?,
        );
    }
    body = toml::to_string(&value).map_err(refused)?;
    let quorum = || KeyQuorum {
        threshold: 1,
        keys: BTreeMap::from([(proof.signer.clone(), public.clone())]),
    };
    let dev_doc = json!({
        "schema": "afl/unsafe-local-trust@1",
        "anchor": {
            "minimum_serial": 1,
            "roots": quorum(),
            "policy_admins": quorum(),
        },
        "trust": body,
    });
    let toml_bytes = toml::to_string(&dev_doc).map_err(refused)?;
    let path = dir.join("ephemeral-trust.toml");
    fs::write(&path, toml_bytes).map_err(refused)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(path)
}

fn synthesize_empty_policy(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("ephemeral-policy.toml");
    fs::write(&path, "schema = \"afl/policy@9\"\n").map_err(refused)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(path)
}

fn synthesized_local_owners() -> afl_ir::OwnerGroups {
    let mut owners = BTreeMap::new();
    owners.insert(
        "local_dev".to_string(),
        BTreeSet::from(["principal:afl-local-dev".to_string()]),
    );
    owners
}

fn should_bind_user_grant(
    required_providers: &[String],
    has_trust: bool,
    has_grant: bool,
    approve_once: bool,
) -> bool {
    !required_providers.is_empty() || !has_trust || has_grant || approve_once
}

fn resolve_inspection_owners(
    trust_path: Option<&Path>,
    grant_bound_opt_in: bool,
) -> Result<afl_ir::OwnerGroups> {
    let Some(path) = trust_path else {
        return Ok(synthesized_local_owners());
    };
    let canonical = fs::canonicalize(path).map_err(refused)?;
    let bytes = super::read_text(&canonical)?;
    let host = host::Host::load()?;
    let (verified, _unsafe_local) =
        host.verify_for_preflight(&bytes, grant_bound_opt_in, now()?)?;
    Ok(verified.owners().clone())
}

fn inspect_workflow_requirements(
    workflow: &Path,
    env_path: &Path,
    lock_mode: LockMode<'_>,
    pinned_owners: &afl_ir::OwnerGroups,
) -> Result<(String, Vec<String>, Vec<String>, bool)> {
    let loaded = package::load(workflow, lock_mode).map_err(super::load_failure)?;
    let env_bytes = fs::read_to_string(env_path).map_err(refused)?;
    let environment = super::super::config::parse_environment(&env_bytes).map_err(refused)?;
    let program = afl_engine::reducer::Program::compile_pinned(
        &loaded,
        &workflow.to_string_lossy(),
        pinned_owners,
    )
    .map_err(invalid)?;
    let ir = program.ir();
    let mut provider_backends = BTreeSet::new();
    let mut ops = BTreeSet::new();
    let mut strictly_read_only = true;
    for op in &ir.opcodes {
        if op.op == "decide" {
            ops.insert(approval::STRUCTURAL_DECISION_OP.to_string());
        } else if op.op == "call" && op.operands["harness"] == "afl-harness@1" {
            ops.insert("@std/agent@1.run@1".to_string());
            if let Some(alias) = provider::alias(&op.operands["args"]["provider"])
                && let Some(prov) = environment.provider(alias)
            {
                provider_backends.insert(prov.backend.clone());
            }
            let tools = op.operands["tools"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if provider::readonly_workspace::required_grant_mode(
                op.operands["read_only"] == Value::Bool(true),
                op.operands.get("workspace_access").and_then(Value::as_str),
                tools,
            ) != GrantMode::ReadOnly
            {
                strictly_read_only = false;
            }
        } else if let Some(operation) = op.operands["operation"].as_str() {
            ops.insert(operation.to_string());
            if afl_ir::is_remote_mutation(operation) || super::local_git::handles(operation) {
                strictly_read_only = false;
            }
        }
    }
    Ok((
        ir.workflow_id.clone(),
        provider_backends.into_iter().collect(),
        ops.into_iter().collect(),
        strictly_read_only,
    ))
}

fn collect_run_tree_ids(
    conn: &rusqlite::Connection,
    store_path: &Path,
    root_run_id: &str,
) -> Result<Vec<String>> {
    let mut visited = BTreeSet::new();
    let mut ordered = Vec::new();
    let mut queue = VecDeque::new();
    visited.insert(root_run_id.to_owned());
    ordered.push(root_run_id.to_owned());
    queue.push_back(root_run_id.to_owned());

    let mut stmt = conn
        .prepare(
            "SELECT effect_id FROM effects WHERE authority_id = 'afl/local-subrun@1' AND run_id = ?1",
        )
        .map_err(|err| refused(format!("preparing subrun lineage query: {err}")))?;
    let mut candidates = Vec::new();
    while let Some(parent) = queue.pop_front() {
        let rows = stmt
            .query_map([parent.as_str()], |r| r.get::<_, String>(0))
            .map_err(|err| refused(format!("querying subrun lineage: {err}")))?;
        for row in rows {
            let child_id =
                row.map_err(|err| refused(format!("reading subrun lineage row: {err}")))?;
            if visited.insert(child_id.clone()) {
                candidates.push(child_id.clone());
                queue.push_back(child_id);
            }
        }
    }
    drop(stmt);

    if !candidates.is_empty() {
        let store = Store::open(store_path).map_err(|err| {
            refused(format!(
                "opening AFL store for subrun lineage verification: {err}"
            ))
        })?;
        for child_id in candidates {
            let recorded_root = approval::recorded_root_id(&store, &child_id).map_err(|err| {
                refused(format!(
                    "validating subrun lineage for `{child_id}` during usage accounting: {err}"
                ))
            })?;
            if recorded_root != root_run_id {
                return Err(refused(format!(
                    "subrun `{child_id}` resolved to root `{recorded_root}`, expected `{root_run_id}`"
                )));
            }
            ordered.push(child_id);
        }
    }
    Ok(ordered)
}

pub(super) fn query_run_usage(store_path: &Path, run_id: &str) -> Result<QueriedRunUsage> {
    let conn = rusqlite::Connection::open(store_path)
        .map_err(|err| refused(format!("opening AFL store for usage accounting: {err}")))?;
    let run_ids = collect_run_tree_ids(&conn, store_path, run_id)?;
    let mut stmt = conn
        .prepare(
            "SELECT oa.cost_microusd, oa.tokens, oa.reserved_cost_microusd, oa.reserved_tokens,
                    oa.launched, oa.usage_reported, oa.provider_failure_usage, COALESCE(e.state, '')
             FROM operation_attempts oa
             LEFT JOIN effects e USING (authority_id, effect_id)
             WHERE oa.run_id = ?1",
        )
        .map_err(|err| refused(format!("preparing usage accounting query: {err}")))?;
    let mut observed_cost = 0u64;
    let mut observed_tokens = 0u64;
    let mut retained_cost = 0u64;
    let mut retained_tokens = 0u64;
    let mut attempts = 0u64;
    let mut unknown_usage = false;
    for target_run_id in &run_ids {
        let rows = stmt
            .query_map([target_run_id.as_str()], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(|err| refused(format!("querying run usage: {err}")))?;
        for row in rows {
            let (
                cost,
                tokens,
                res_cost,
                res_tokens,
                launched,
                usage_reported,
                provider_failure_usage,
                state,
            ) = row.map_err(|err| refused(format!("reading run usage row: {err}")))?;
            attempts = attempts.saturating_add(1);
            if launched == 0 {
                continue;
            }
            let r_cost = res_cost.max(0) as u64;
            let r_tokens = res_tokens.max(0) as u64;
            let failure_usage: Option<afl_engine::reducer::execution::Allowance> =
                provider_failure_usage
                    .as_deref()
                    .map(|raw| {
                        serde_json::from_str(raw).map_err(|err| {
                            refused(format!("parsing provider_failure_usage receipt: {err}"))
                        })
                    })
                    .transpose()?;

            if usage_reported != 0 {
                let obs_cost = cost.max(0) as u64;
                let obs_tokens = tokens.max(0) as u64;
                observed_cost = observed_cost.saturating_add(obs_cost);
                observed_tokens = observed_tokens.saturating_add(obs_tokens);
                if state != "completed" {
                    unknown_usage = true;
                    retained_cost = retained_cost.saturating_add(obs_cost.max(r_cost));
                    retained_tokens = retained_tokens.saturating_add(obs_tokens.max(r_tokens));
                } else {
                    retained_cost = retained_cost.saturating_add(obs_cost);
                    retained_tokens = retained_tokens.saturating_add(obs_tokens);
                }
            } else if let Some(failure) = failure_usage {
                observed_cost = observed_cost.saturating_add(failure.cost_microusd);
                observed_tokens = observed_tokens.saturating_add(failure.tokens);
                unknown_usage = true;
                retained_cost = retained_cost.saturating_add(failure.cost_microusd.max(r_cost));
                retained_tokens = retained_tokens.saturating_add(failure.tokens.max(r_tokens));
            } else if state == "completed" && r_cost == 0 && r_tokens == 0 {
                // Zero-budget operation (e.g. local read-only connector or subrun) completed with no reservation.
            } else {
                // Launched attempt without an exact usage receipt: keep observed spend at zero
                // and retain the conservative reservation floor.
                unknown_usage = true;
                retained_cost = retained_cost.saturating_add(r_cost);
                retained_tokens = retained_tokens.saturating_add(r_tokens);
            }
        }
    }
    Ok(QueriedRunUsage {
        trace: TraceUsage {
            cost_microusd: observed_cost,
            tokens: observed_tokens,
            attempts,
            unknown_usage,
            retained_cost_microusd: if unknown_usage { retained_cost } else { 0 },
            retained_tokens: if unknown_usage { retained_tokens } else { 0 },
        },
        unknown_usage,
    })
}

pub(super) fn reconcile_bound_grant_for_run(
    store_path: &Path,
    grant: &BoundUserGrant,
    run_id: &str,
    terminal: bool,
) -> Result<Option<QueriedRunUsage>> {
    match query_run_usage(store_path, run_id) {
        Ok(queried) => {
            if !terminal {
                return Ok(Some(queried));
            }
            let outcome = if queried.unknown_usage {
                RunUsageOutcome::Unknown {
                    retained_tokens: Some(queried.trace.retained_tokens),
                    retained_cost_microusd: Some(queried.trace.retained_cost_microusd),
                }
            } else {
                RunUsageOutcome::Known {
                    tokens: queried.trace.tokens,
                    cost_microusd: queried.trace.cost_microusd,
                }
            };
            reconcile_run_usage(&grant.grant_id, run_id, outcome).map_err(refused)?;
            Ok(Some(queried))
        }
        Err(query_err) => {
            if terminal {
                let _ = reconcile_run_usage(
                    &grant.grant_id,
                    run_id,
                    RunUsageOutcome::Unknown {
                        retained_tokens: None,
                        retained_cost_microusd: None,
                    },
                );
            }
            Err(query_err)
        }
    }
}

pub(super) fn settle_ended_grant(
    store: &Store,
    state: &State,
    context: &RunContext,
    grant: Option<&BoundUserGrant>,
) {
    if let Some(grant) = grant
        && matches!(terminal(store, context), Ok(Some(_)))
    {
        let _ = reconcile_bound_grant_for_run(&state.store_path(), grant, &context.run_id, true);
    }
}

fn collect_step_traces(store: &Store, run_id: &str) -> Vec<TraceStep> {
    let Ok(Some(snapshot)) = store.inspect_run(run_id) else {
        return Vec::new();
    };
    snapshot
        .checkpoints
        .into_iter()
        .filter(|cp| cp.frame.as_str() != TERMINAL_FRAME)
        .map(|cp| {
            let value = serde_json::from_slice::<Value>(&cp.bytes).ok();
            TraceStep {
                frame: cp.frame.as_str().to_owned(),
                bytes: cp.bytes.len(),
                value,
            }
        })
        .collect()
}

fn run_oneshot_inner(args: &RunArgs) -> Result<()> {
    let started_at_ms = now()?;
    let workflow = fs::canonicalize(&args.file)
        .map_err(|err| refused(format!("opening `{}`: {err}", args.file.display())))?;
    let state = State::locate(true)?;
    let mut rand_res = [0u8; 16];
    getrandom::fill(&mut rand_res).map_err(refused)?;
    let initial_res_id = format!("run-res-{}", af_contracts::hex::encode(&rand_res));
    let mut durable_inputs = create_durable_inputs_dir(&state, &initial_res_id)?;

    let env_path = resolve_env_path(&workflow, args.env.as_deref(), durable_inputs.path())?;
    let inputs_raw = assemble_inputs(args)?;
    let inputs = Inputs::parse(inputs_raw)?;
    let repo = args
        .repo
        .clone()
        .or_else(|| {
            inputs
                .values
                .get("repo")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "local/dev".to_string());

    let inspect_lock_mode = if args.trust.is_some() {
        LockMode::Require
    } else {
        LockMode::Generate
    };
    let pinned_owners = resolve_inspection_owners(
        args.trust.as_deref(),
        args.grant.is_some() || args.approve_once,
    )?;
    let (workflow_id, required_providers, required_ops, strictly_read_only) =
        inspect_workflow_requirements(&workflow, &env_path, inspect_lock_mode, &pinned_owners)?;
    let required_mode = if strictly_read_only {
        GrantMode::ReadOnly
    } else {
        GrantMode::All
    };

    // Atomically reserve a run slot & bounded allowance via Session Grant, Standing/YOLO, or --approve-once.

    let mut bound_grant: Option<BoundUserGrant> = if should_bind_user_grant(
        &required_providers,
        args.trust.is_some(),
        args.grant.is_some(),
        args.approve_once,
    ) {
        let providers_query = if required_providers.is_empty() {
            vec!["*".to_string()]
        } else {
            required_providers.clone()
        };
        match reserve_grant_for_run(
            &initial_res_id,
            &providers_query,
            Some(&repo),
            required_mode,
            args.grant.as_deref(),
            DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS,
        )
        .map_err(refused)?
        {
            Some(bound) => Some(bound),
            None if args.approve_once => {
                let cap = match &args.tokens {
                    Some(raw) => parse_token_budget(raw).map_err(invalid)?,
                    None => Some(2_000_000),
                };
                let issued = approve_once_interactive(
                    &workflow_id,
                    &providers_query,
                    Some(&repo),
                    required_mode,
                    cap,
                    false,
                )
                .map_err(refused)?;
                let bound = reserve_grant_for_run(
                    &initial_res_id,
                    &providers_query,
                    Some(&repo),
                    required_mode,
                    Some(&issued.scope.id),
                    DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS,
                )
                .map_err(refused)?
                .ok_or_else(|| {
                    refused("newly issued `--approve-once` grant could not be reserved")
                })?;
                Some(bound)
            }
            None => {
                let prov_str = if required_providers.is_empty() {
                    "all".to_string()
                } else {
                    required_providers.join(",")
                };
                return Err(refused(format!(
                    "no active `af auth` grant authorizes workflow `{workflow_id}` (mode={}, providers={prov_str}). Authorize once with:\n  af auth grant --providers {prov_str} --ttl 1h --tokens 2M --mode {}\nOr for single-run interactive approval pass `--approve-once`, or enable standing VM mode with `af auth yolo --enable`.",
                    required_mode.as_str(),
                    required_mode.as_str(),
                )));
            }
        }
    } else {
        None
    };

    // Setup phase before any dispatch: if anything fails here, release the unlaunched reservation.
    let setup = (|| -> Result<(LoadedPin, String, afl_engine::approval::RunContext, Store, Option<super::super::otlp::Export>, host::Host)> {
        let (trust_path, allow_unsafe) = match &args.trust {
            Some(path) => (fs::canonicalize(path).map_err(refused)?, bound_grant.is_some()),
            None => (
                synthesize_scoped_trust(
                    durable_inputs.path(),
                    &workflow_id,
                    &repo,
                    &required_ops,
                    bound_grant.as_ref().and_then(|g| g.expires_at_ms),
                )?,
                true,
            ),
        };
        ensure_lock_for_run(&workflow, args.trust.is_none(), bound_grant.is_some())?;
        let policy_path = match args.policy.as_deref() {
            Some(p) => Some(fs::canonicalize(p).map_err(refused)?),
            None if bound_grant.is_some()
                && required_ops
                    .iter()
                    .any(|op| op == approval::STRUCTURAL_DECISION_OP) =>
            {
                Some(synthesize_empty_policy(durable_inputs.path())?)
            }
            None => None,
        };

        let mut host = host::Host::load()?;
        if let Some(grant) = &bound_grant {
            host.attach_user_grant(grant.clone())?;
        }
        if let Some(ws) = &args.workspace {
            let canonical = fs::canonicalize(ws).map_err(|err| {
                refused(format!("resolving `--workspace` `{}`: {err}", ws.display()))
            })?;
            host.readonly_workspace_override = Some(canonical);
        }
        let pin = LoadedPin::load(workflow, env_path, trust_path, policy_path, None, |trust| {
            host.verify(trust, allow_unsafe, now()?)
        })?;

        let encoded_pin = serde_json::to_vec(&pin.pin).map_err(invalid)?;
        let pin_id = digest(&encoded_pin);
        state.put("pin", &pin_id, &encoded_pin)?;

        let mut context = pin.context(&pin_id, &inputs, &host, None)?;
        let mut store = state.store(true)?;
        let export = super::super::otlp::Export::observe(&mut store);
        approval::check_run(&context, &pin.trust, &host.revoked_principals, now()?)
            .map_err(refused)?;
        execution::BoundExecution::bind(&state, &mut context, &pin, &host)?;
        if let Some(grant) = bound_grant.as_mut() {
            rebind_reservation_run_id(&grant.grant_id, &grant.run_id, &context.run_id)
                .map_err(refused)?;
            grant.run_id = context.run_id.clone();
            if let Some(host_grant) = host.bound_grant.as_mut() {
                host_grant.run_id = context.run_id.clone();
            }
            save_run_grant_binding(
                &state,
                &context.run_id,
                &pin_id,
                grant,
                host.readonly_workspace_override.clone(),
            )?;
            let providers_query = if required_providers.is_empty() {
                vec!["*".to_string()]
            } else {
                required_providers.clone()
            };
            verify_bound_grant_active(
                &grant.grant_id,
                &context.run_id,
                &providers_query,
                Some(&context.repository),
                required_mode,
            )
            .map_err(refused)?;
        }
        cluster_slot::bind(&state, &context, &host)?;
        state.put("inputs", &inputs.id, inputs.bytes.as_bytes())?;
        approval::admit_local_actor(
            &mut store,
            context.clone(),
            &pin.trust,
            &host.revoked_principals,
            now()?,
        )
        .map_err(refused)?;
        durable_inputs.disarm();
        Ok((pin, pin_id, context, store, export, host))
    })();

    let (pin, pin_id, context, mut store, export, host) = match setup {
        Ok(val) => val,
        Err(err) => {
            if let Some(grant) = &bound_grant {
                let _ = release_unlaunched_reservation(&grant.grant_id, &grant.run_id);
            }
            return Err(err);
        }
    };

    let slot = match cluster_slot::Slot::open(&state, &mut store, &context, &host) {
        Ok(slot) => slot,
        Err(error) => {
            settle_ended_grant(&store, &state, &context, bound_grant.as_ref());
            return Err(refused(format!(
                "AFL run {}: {}",
                context.run_id, error.message
            )));
        }
    };

    let advance_res = advance(
        &state,
        &mut store,
        &context,
        &pin,
        &inputs,
        &host,
        slot.as_ref(),
        None,
    );

    let status_doc = match advance_res {
        Ok(doc) => doc,
        Err(err) => {
            settle_ended_grant(&store, &state, &context, bound_grant.as_ref());
            return Err(err.for_run(&context.run_id));
        }
    };

    // The run is recorded, so every error below has to name it.
    let report = || -> Result<TraceRecord> {
        let finished_at_ms = now()?;
        let usage = if let Some(grant) = &bound_grant {
            let is_terminal = terminal(&store, &context)?.is_some();
            reconcile_bound_grant_for_run(&state.store_path(), grant, &context.run_id, is_terminal)?
                .expect("reconcile returns queried usage on Ok")
                .trace
        } else {
            query_run_usage(&state.store_path(), &context.run_id)?.trace
        };

        // Persist durable per-run trace directory under `~/.local/state/af/afl/runs/<run_id>/`.
        let run_dir = state.0.join("runs").join(&context.run_id);
        fs::create_dir_all(&run_dir).map_err(refused)?;
        let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700));
        fs::write(run_dir.join("inputs.json"), inputs.bytes.as_bytes()).map_err(refused)?;

        let steps = collect_step_traces(&store, &context.run_id);
        let trace_record = TraceRecord {
            schema: "afl/trace@1".into(),
            af_version: env!("CARGO_PKG_VERSION").into(),
            run_id: context.run_id.clone(),
            workflow_id: context.workflow.clone(),
            pin_digest: pin_id.clone(),
            grant_id: bound_grant.as_ref().map(|g| g.grant_id.clone()),
            status: status_doc.status.into(),
            started_at_ms,
            finished_at_ms,
            duration_ms: finished_at_ms.saturating_sub(started_at_ms),
            usage,
            outputs: status_doc.outputs.clone(),
            reason: status_doc.reason.clone(),
            steps,
        };
        let trace_path = run_dir.join("trace.json");
        let trace_bytes = serde_json::to_string_pretty(&trace_record).map_err(invalid)?;
        fs::write(&trace_path, &trace_bytes).map_err(refused)?;

        if let Some(out_path) = &args.out {
            if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(refused)?;
            }
            fs::write(out_path, &trace_bytes).map_err(refused)?;
        }

        if let Some(export) = export {
            export.send(&state.store_path(), &store, &context.run_id);
        }

        let summary_human = format!(
            "Run {} [{}] ({} ms, {})\n  trace: {}\n{}",
            context.run_id,
            trace_record.status,
            trace_record.duration_ms,
            format_usage_summary(&trace_record.usage),
            trace_path.display(),
            serde_json::to_string_pretty(&trace_record.outputs).unwrap_or_default(),
        );
        emit(args.json, &trace_record, &summary_human)?;
        Ok(trace_record)
    };
    let trace_record = report().map_err(|error| error.for_run(&context.run_id))?;
    let exit_code = oneshot_exit_code(&trace_record.status);
    if exit_code != 0 {
        return Err(super::Failure {
            exit: exit_code,
            message: String::new(),
            unavailable: false,
        });
    }
    Ok(())
}

fn format_usage_summary(usage: &TraceUsage) -> String {
    if usage.unknown_usage {
        format!(
            "unknown usage (observed {} tokens, {} microusd; retained reservation {} tokens, {} microusd), {} attempts",
            usage.tokens,
            usage.cost_microusd,
            usage.retained_tokens,
            usage.retained_cost_microusd,
            usage.attempts,
        )
    } else {
        format!(
            "{} tokens, {} microusd, {} attempts",
            usage.tokens, usage.cost_microusd, usage.attempts,
        )
    }
}

fn oneshot_exit_code(status: &str) -> i32 {
    match status {
        "succeeded" => 0,
        _ => 1,
    }
}

fn find_latest_run_id(state: &State) -> Result<String> {
    let runs_dir = state.0.join("runs");
    let mut best: Option<(std::time::SystemTime, String)> = None;
    if runs_dir.is_dir() {
        for entry in fs::read_dir(&runs_dir).map_err(refused)?.flatten() {
            let trace = entry.path().join("trace.json");
            if let Ok(meta) = fs::metadata(&trace)
                && let Ok(mtime) = meta.modified()
                && let Some(name) = entry.file_name().to_str()
                && best.as_ref().is_none_or(|(prev, _)| mtime > *prev)
            {
                best = Some((mtime, name.to_owned()));
            }
        }
    }
    if let Some((_, id)) = best {
        return Ok(id);
    }
    // Fallback to querying runs.sqlite directly.
    if state.store_path().exists() {
        let conn = rusqlite::Connection::open(state.store_path()).map_err(refused)?;
        if let Ok(id) = conn.query_row(
            "SELECT run_id FROM runs ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            return Ok(id);
        }
    }
    Err(refused("no AFL runs found in local store"))
}

fn trace_inner(args: &TraceArgs) -> Result<()> {
    let state = State::locate(false)?;
    let run_id = match (&args.run_id, args.latest) {
        (Some(id), _) => id.clone(),
        (None, true) => find_latest_run_id(&state)?,
        (None, false) => return Err(invalid("specify a RUN_ID or pass `--latest`")),
    };
    let trace_path = state.0.join("runs").join(&run_id).join("trace.json");
    let mut record: TraceRecord = if trace_path.is_file() {
        let raw = fs::read_to_string(&trace_path).map_err(refused)?;
        serde_json::from_str(&raw).map_err(refused)?
    } else {
        // Synthesize trace directly from runs.sqlite for runs started via raw `af lang start`.
        let store = state.store(false)?;
        let snapshot = store
            .inspect_run(&run_id)
            .map_err(refused)?
            .ok_or_else(|| refused(format!("run `{run_id}` was not found")))?;
        let outcome = observed_outcome(&store, &snapshot)?;
        let status = outcome
            .as_ref()
            .map(|o| o.status_label().to_string())
            .unwrap_or_else(|| "running".to_string());
        let (outputs, reason) = match outcome {
            Some(super::TerminalOutcome::Succeeded { outputs }) => (Some(outputs), None),
            Some(super::TerminalOutcome::Failed { reason })
            | Some(super::TerminalOutcome::Cancelled { reason })
            | Some(super::TerminalOutcome::Escalated { reason }) => (None, Some(reason)),
            None => (None, None),
        };
        let usage = query_run_usage(&state.store_path(), &run_id)?.trace;
        let steps = collect_step_traces(&store, &run_id);
        let workflow_id = serde_json::from_slice::<Value>(&snapshot.header_bytes)
            .ok()
            .and_then(|v| v.get("workflow").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        TraceRecord {
            schema: "afl/trace@1".into(),
            af_version: env!("CARGO_PKG_VERSION").into(),
            run_id: snapshot.run_id,
            workflow_id,
            pin_digest: snapshot.pin_digest,
            grant_id: None,
            status,
            started_at_ms: 0,
            finished_at_ms: 0,
            duration_ms: 0,
            usage,
            outputs,
            reason,
            steps,
        }
    };

    if let Some(filter) = &args.step {
        record.steps.retain(|s| s.frame.contains(filter.as_str()));
    }

    let mut human = format!(
        "=== AFL Run Trace ===\nRun:      {}\nWorkflow: {}\nStatus:   {}\nDuration: {} ms\nUsage:    {}\nSteps ({}):\n",
        record.run_id,
        record.workflow_id,
        record.status,
        record.duration_ms,
        format_usage_summary(&record.usage),
        record.steps.len(),
    );
    for step in &record.steps {
        human.push_str(&format!("  - {} ({} bytes)\n", step.frame, step.bytes));
        if args.outputs
            && let Some(val) = &step.value
        {
            human.push_str(&format!(
                "    {}\n",
                serde_json::to_string(val).unwrap_or_default()
            ));
        }
    }
    if args.outputs
        && let Some(out) = &record.outputs
    {
        human.push_str(&format!(
            "\nOutputs:\n{}\n",
            serde_json::to_string_pretty(out).unwrap_or_default()
        ));
    }
    emit(args.json, &record, &human)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_utc_rfc3339_matches_known_timestamps() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_utc_rfc3339(1_700_000_000_000),
            "2023-11-14T22:13:20Z"
        );
    }

    #[test]
    fn query_run_usage_handles_unknown_usage_and_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist/runs.sqlite");
        assert!(query_run_usage(&missing, "run-1").is_err());

        let db_path = dir.path().join("runs.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE effects (
                authority_id TEXT NOT NULL,
                effect_id TEXT NOT NULL,
                run_id TEXT NOT NULL,
                state TEXT NOT NULL
            );
            CREATE TABLE operation_attempts (
                authority_id TEXT NOT NULL,
                effect_id TEXT NOT NULL,
                run_id TEXT NOT NULL,
                cost_microusd INTEGER NOT NULL,
                tokens INTEGER NOT NULL,
                reserved_cost_microusd INTEGER NOT NULL,
                reserved_tokens INTEGER NOT NULL,
                launched INTEGER NOT NULL,
                usage_reported INTEGER NOT NULL,
                provider_failure_usage TEXT
            );
            INSERT INTO effects VALUES ('auth', 'e1', 'run-known', 'completed');
            INSERT INTO operation_attempts VALUES ('auth', 'e1', 'run-known', 10, 250, 100, 1000, 1, 1, NULL);

            INSERT INTO effects VALUES ('auth', 'e2', 'run-missing-usage', 'completed');
            INSERT INTO operation_attempts VALUES ('auth', 'e2', 'run-missing-usage', 50, 500, 50, 500, 1, 0, NULL);

            INSERT INTO effects VALUES ('auth', 'e3', 'run-ambiguous', 'ambiguous');
            INSERT INTO operation_attempts VALUES ('auth', 'e3', 'run-ambiguous', 80, 800, 80, 800, 1, 0, NULL);

            INSERT INTO effects VALUES ('auth', 'e4', 'run-provider-failure', 'ambiguous');
            INSERT INTO operation_attempts VALUES ('auth', 'e4', 'run-provider-failure', 80, 800, 80, 800, 1, 0, '{\"cost_microusd\":7,\"tokens\":120}');

            INSERT INTO effects VALUES ('auth', 'e5', 'run-zero-budget', 'completed');
            INSERT INTO operation_attempts VALUES ('auth', 'e5', 'run-zero-budget', 0, 0, 0, 0, 1, 0, NULL);",
        )
        .unwrap();
        drop(conn);

        let known = query_run_usage(&db_path, "run-known").unwrap();
        assert!(!known.unknown_usage);
        assert!(!known.trace.unknown_usage);
        assert_eq!(known.trace.tokens, 250);
        assert_eq!(known.trace.cost_microusd, 10);
        assert_eq!(known.trace.retained_tokens, 0);
        assert_eq!(known.trace.retained_cost_microusd, 0);

        let missing_usage = query_run_usage(&db_path, "run-missing-usage").unwrap();
        assert!(missing_usage.unknown_usage);
        assert!(missing_usage.trace.unknown_usage);
        assert_eq!(missing_usage.trace.tokens, 0);
        assert_eq!(missing_usage.trace.cost_microusd, 0);
        assert_eq!(missing_usage.trace.retained_tokens, 500);
        assert_eq!(missing_usage.trace.retained_cost_microusd, 50);
        assert!(format_usage_summary(&missing_usage.trace).contains("unknown usage"));
        assert!(format_usage_summary(&missing_usage.trace).contains("retained reservation 500"));

        let ambiguous = query_run_usage(&db_path, "run-ambiguous").unwrap();
        assert!(ambiguous.unknown_usage);
        assert!(ambiguous.trace.unknown_usage);
        assert_eq!(ambiguous.trace.tokens, 0);
        assert_eq!(ambiguous.trace.cost_microusd, 0);
        assert_eq!(ambiguous.trace.retained_tokens, 800);
        assert_eq!(ambiguous.trace.retained_cost_microusd, 80);

        let failure = query_run_usage(&db_path, "run-provider-failure").unwrap();
        assert!(failure.unknown_usage);
        assert!(failure.trace.unknown_usage);
        assert_eq!(failure.trace.tokens, 120);
        assert_eq!(failure.trace.cost_microusd, 7);
        assert_eq!(failure.trace.retained_tokens, 800);
        assert_eq!(failure.trace.retained_cost_microusd, 80);

        let zero = query_run_usage(&db_path, "run-zero-budget").unwrap();
        assert!(!zero.unknown_usage);
        assert!(!zero.trace.unknown_usage);
        assert_eq!(zero.trace.tokens, 0);
        assert_eq!(zero.trace.cost_microusd, 0);
        assert_eq!(zero.trace.retained_tokens, 0);
        assert_eq!(zero.trace.retained_cost_microusd, 0);
    }

    #[test]
    fn oneshot_exit_code_returns_zero_only_for_succeeded() {
        assert_eq!(oneshot_exit_code("succeeded"), 0);
        for status in ["failed", "cancelled", "escalated", "waiting", "running"] {
            assert_ne!(
                oneshot_exit_code(status),
                0,
                "status `{status}` must exit nonzero"
            );
        }
    }

    #[test]
    fn durable_inputs_guard_persists_generated_files_when_disarmed_and_cleans_up_before_admission()
    {
        let root = tempfile::tempdir().unwrap();
        let state = State(root.path().to_path_buf());

        // Pre-admission failure: armed guard cleans up generated inputs on drop.
        let pre_dir;
        {
            let guard = create_durable_inputs_dir(&state, "run-res-pre").unwrap();
            pre_dir = guard.path().to_path_buf();
            let trust = synthesize_scoped_trust(&pre_dir, "demo", "acme/repo", &[], None).unwrap();
            assert!(trust.is_file());
        }
        assert!(!pre_dir.exists());

        // Post-admission: disarmed guard keeps generated trust & env files with protected perms.
        let post_dir;
        let trust_path;
        let env_path;
        {
            let mut guard = create_durable_inputs_dir(&state, "run-res-post").unwrap();
            post_dir = guard.path().to_path_buf();
            trust_path =
                synthesize_scoped_trust(&post_dir, "demo", "acme/repo", &[], None).unwrap();
            let wf = root.path().join("demo.afl");
            fs::write(&wf, "afl 1\n").unwrap();
            env_path = resolve_env_path(&wf, None, &post_dir).unwrap();
            guard.disarm();
        }
        assert!(post_dir.is_dir());
        assert!(trust_path.is_file());
        assert!(env_path.is_file());
        assert_eq!(
            fs::metadata(&post_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&trust_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn readonly_workspace_required_grant_mode_matches_supported_tools() {
        use provider::readonly_workspace::{
            LIST_FILES_TOOL, READ_FILE_TOOL, SEARCH_TOOL, required_grant_mode,
        };
        let supported = vec![
            json!({"operation": LIST_FILES_TOOL, "path": "docs"}),
            json!({"operation": READ_FILE_TOOL, "path": "docs/a.txt"}),
            json!({"operation": SEARCH_TOOL, "path": "docs"}),
        ];
        assert_eq!(
            required_grant_mode(true, Some("readonly"), &supported),
            GrantMode::ReadOnly
        );
        assert_eq!(required_grant_mode(true, None, &[]), GrantMode::ReadOnly);
        assert_eq!(required_grant_mode(true, None, &supported), GrantMode::All);
        assert_eq!(
            required_grant_mode(false, Some("readonly"), &supported),
            GrantMode::All
        );
        assert_eq!(
            required_grant_mode(true, Some("readonly"), &[json!("@af/shell@1.exec@1")]),
            GrantMode::All
        );
    }

    #[test]
    fn ensure_lock_for_run_preserves_existing_locks_on_package_or_tool_contract_drift() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join("demo.afl");
        let lock_path = dir.path().join("afl.lock");
        let pkg = dir.path().join("package.toml");
        fs::write(
            &pkg,
            "schema = \"afl-package/1\"\npackage = \"@ext/demo@1\"\n",
        )
        .unwrap();
        fs::write(
            &wf,
            "afl 1\nimport \"./package.toml\" as demo\nworkflow demo {\n  outputs { ok: true }\n}\n",
        )
        .unwrap();

        // 1) Strict signed run with missing afl.lock must refuse without creating a lock.
        assert!(ensure_lock_for_run(&wf, false, false).is_err());
        assert!(!lock_path.exists());

        // 2) Unauthorized local run must refuse without creating a lock.
        assert!(ensure_lock_for_run(&wf, true, false).is_err());
        assert!(!lock_path.exists());

        // 3) Authorized local run with missing afl.lock creates and validates the lock.
        ensure_lock_for_run(&wf, true, true).unwrap();
        assert!(lock_path.is_file());
        let original_lock = fs::read(&lock_path).unwrap();

        // 4) Modify the imported package manifest: both strict and authorized local runs
        //    must refuse the mismatched existing lock without overwriting it.
        fs::write(
            &pkg,
            "schema = \"afl-package/1\"\npackage = \"@ext/demo@1\"\n# modified\n",
        )
        .unwrap();
        assert!(ensure_lock_for_run(&wf, false, false).is_err());
        assert_eq!(fs::read(&lock_path).unwrap(), original_lock);
        assert!(ensure_lock_for_run(&wf, true, true).is_err());
        assert_eq!(fs::read(&lock_path).unwrap(), original_lock);

        // 5) A contract change requires an explicit re-lock even for an authorized local run.
        let simple_dir = tempfile::tempdir().unwrap();
        let simple_wf = simple_dir.path().join("simple.afl");
        let simple_lock = simple_dir.path().join("afl.lock");
        fs::write(
            &simple_wf,
            "afl 1\nworkflow s {\n  outputs { ok: true }\n}\n",
        )
        .unwrap();
        ensure_lock_for_run(&simple_wf, true, true).unwrap();
        let v1_lock = fs::read(&simple_lock).unwrap();
        fs::write(
            &simple_wf,
            "afl 1\ntool_contract \"afl.tools/1\"\nworkflow s {\n  outputs { ok: true }\n}\n",
        )
        .unwrap();
        assert!(ensure_lock_for_run(&simple_wf, false, false).is_err());
        assert_eq!(fs::read(&simple_lock).unwrap(), v1_lock);
        assert!(ensure_lock_for_run(&simple_wf, true, true).is_err());
        assert_eq!(fs::read(&simple_lock).unwrap(), v1_lock);
    }

    #[test]
    fn inc02_inspect_workflow_requirements_compiles_pinned_decide_groups_and_rejects_undefined_groups()
     {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("afl.env.toml");
        fs::write(
            &env_path,
            "schema = \"afl-env/1\"\n\n[runtime]\nmax_slew_ppm = 100500\n",
        )
        .unwrap();

        // 1) Local `decide(quorum: 1 of policy.local_dev)` passes preflight inspection with synthesized_local_owners.
        let local_decide_wf = dir.path().join("local-decide.afl");
        fs::write(
            &local_decide_wf,
            r#"afl 1
workflow local_decide_demo {
  limits { max_wall: 5m, max_active_wall: 30s }
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    expires: 1m
  )
  outputs { ok: true }
}
"#,
        )
        .unwrap();
        let local_owners = synthesized_local_owners();
        let (wf_id, _providers, ops, _ro) = inspect_workflow_requirements(
            &local_decide_wf,
            &env_path,
            LockMode::Generate,
            &local_owners,
        )
        .expect("policy.local_dev must pass preflight inspection");
        assert_eq!(wf_id, "local_decide_demo");
        assert!(ops.iter().any(|op| op == approval::STRUCTURAL_DECISION_OP));

        // 2) Undefined owner group STILL fails closed with E0406 during preflight inspection!
        let bad_decide_wf = dir.path().join("bad-decide.afl");
        fs::write(
            &bad_decide_wf,
            r#"afl 1
workflow bad_decide_demo {
  limits { max_wall: 5m, max_active_wall: 30s }
  step gate = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.nonexistent_group,
    expires: 1m
  )
  outputs { ok: true }
}
"#,
        )
        .unwrap();
        let err = inspect_workflow_requirements(
            &bad_decide_wf,
            &env_path,
            LockMode::Generate,
            &local_owners,
        )
        .expect_err("undefined policy group must fail closed");
        assert_eq!(err.exit, 1);
        assert!(
            err.message.contains("E0406"),
            "expected E0406 for undefined policy group, got: {}",
            err.message
        );

        // 3) Explicit pinned owners permit custom groups while rejecting missing groups.
        let mut custom_owners = afl_ir::OwnerGroups::new();
        custom_owners.insert(
            "nonexistent_group".into(),
            BTreeSet::from(["principal:maintainer@example.com".into()]),
        );
        let (custom_wf_id, _, custom_ops, _) = inspect_workflow_requirements(
            &bad_decide_wf,
            &env_path,
            LockMode::Generate,
            &custom_owners,
        )
        .expect("explicitly defined pinned owner group must pass preflight inspection");
        assert_eq!(custom_wf_id, "bad_decide_demo");
        assert!(
            custom_ops
                .iter()
                .any(|op| op == approval::STRUCTURAL_DECISION_OP)
        );

        // 4) Unsafe local trust passed without grant opt-in must still fail closed.
        let dev_trust = synthesize_scoped_trust(
            dir.path(),
            "local_decide_demo",
            "local/dev",
            &[approval::STRUCTURAL_DECISION_OP.to_string()],
            None,
        )
        .unwrap();
        assert!(
            resolve_inspection_owners(Some(&dev_trust), false).is_err(),
            "unsafe local trust without grant opt-in must be refused"
        );
        let verified_owners = resolve_inspection_owners(Some(&dev_trust), true)
            .expect("grant-bound unsafe local trust should verify for preflight owner extraction");
        assert!(verified_owners.contains_key("local_dev"));
    }

    #[test]
    fn approve_once_aligns_preflight_opt_in_with_grant_binding_for_providerless_dev_trust() {
        // Explicit `--trust` on a provider-less workflow with `--approve-once` MUST enter the
        // grant-binding path so preflight (`args.grant.is_some() || args.approve_once`) and setup
        // stay consistent.
        assert!(should_bind_user_grant(&[], true, false, true));
        assert!(should_bind_user_grant(&[], true, true, false));
        assert!(should_bind_user_grant(&[], false, false, false));
        assert!(should_bind_user_grant(
            &["codex".into()],
            true,
            false,
            false
        ));
        // Signed `--trust` on a provider-less workflow without `--grant` or `--approve-once`
        // does not require a user grant.
        assert!(!should_bind_user_grant(&[], true, false, false));
    }
}
