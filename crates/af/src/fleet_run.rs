//! One-shot local or remote fleet dispatch (`af fleet run`).
//!
//! Packages an AFL workflow bundle (`.afl`, `afl.env.toml`, `afl.lock`, inputs) and runs it
//! either locally (`--worker local`) or on a remote Linux/macOS worker over SSH
//! (`--worker <ssh-host>` or `--worker auto`), streaming progress and retrieving both
//! the final result and durable trace into `~/.local/state/af/afl/runs/<run_id>/`.

use std::{
    fs::{self, OpenOptions},
    io::{Read as _, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use afl_ir::package::{self, LockMode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use crate::lang::RunArgs;

#[derive(Debug, Args)]
pub(crate) struct FleetNamespace {
    #[command(subcommand)]
    pub(crate) command: FleetSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum FleetSubcommand {
    /// Dispatch and run an AFL workflow one-shot on a local or remote worker
    Run(FleetRunArgs),
}

#[derive(Debug, Args)]
pub(crate) struct FleetRunArgs {
    /// AFL workflow source file (`.afl`)
    pub(crate) file: PathBuf,
    /// Target worker: `auto`, `local`, or an SSH destination (e.g. `task-604` or `lab@task-604`)
    #[arg(long, default_value = "auto")]
    pub(crate) worker: String,
    /// Optional SSH jump host (e.g. `control-01` for `ssh -J control-01 task-604`)
    #[arg(long)]
    pub(crate) jump: Option<String>,
    /// Remote `af` binary path when dispatching via SSH [default: `af`]
    #[arg(long, default_value = "af")]
    pub(crate) remote_af: String,
    /// Path to afl.env.toml (auto-discovers sibling `afl.env.toml` if omitted)
    #[arg(long)]
    pub(crate) env: Option<PathBuf>,
    /// Path to workflow inputs JSON file, or `-` for stdin
    #[arg(long)]
    pub(crate) inputs: Option<PathBuf>,
    /// Inline workflow input `key=value` (repeatable)
    #[arg(long = "input", value_name = "KEY=VALUE")]
    pub(crate) inline_inputs: Vec<String>,
    /// Load a workflow text input from a file `key=/path/to/file` (repeatable)
    #[arg(long = "input-file", value_name = "KEY=PATH")]
    pub(crate) input_files: Vec<String>,
    /// Optional signed trust document
    #[arg(long)]
    pub(crate) trust: Option<PathBuf>,
    /// Optional workflow policy TOML file
    #[arg(long)]
    pub(crate) policy: Option<PathBuf>,
    /// Target repository slug
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Read-only workspace directory on the target worker for `workspace_access: readonly` agents
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Write the full result & trace JSON to this local path
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Explicit `af auth` grant ID (for local runs)
    #[arg(long)]
    pub(crate) grant: Option<String>,
    /// Prompt once interactively if no active grant covers a local run
    #[arg(long)]
    pub(crate) approve_once: bool,
    /// Optional token budget for `--approve-once` (for local runs)
    #[arg(long)]
    pub(crate) tokens: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

pub(crate) fn run(args: &FleetNamespace) -> i32 {
    match &args.command {
        FleetSubcommand::Run(run_args) => fleet_run(run_args),
    }
}

fn resolve_auto_worker() -> String {
    if let Ok(default_worker) = std::env::var("AF_FLEET_WORKER")
        && !default_worker.trim().is_empty()
    {
        return default_worker.trim().to_owned();
    }
    "local".to_string()
}

fn fleet_run(args: &FleetRunArgs) -> i32 {
    let target = if args.worker == "auto" {
        resolve_auto_worker()
    } else {
        args.worker.clone()
    };

    if target == "local" {
        let local_args = RunArgs {
            job: None,
            file: args.file.clone(),
            env: args.env.clone(),
            inputs: args.inputs.clone(),
            inline_inputs: args.inline_inputs.clone(),
            input_files: args.input_files.clone(),
            trust: args.trust.clone(),
            policy: args.policy.clone(),
            repo: args.repo.clone(),
            workspace: args.workspace.clone(),
            out: args.out.clone(),
            grant: args.grant.clone(),
            approve_once: args.approve_once,
            tokens: args.tokens.clone(),
            json: args.json,
        };
        return crate::lang::run(&crate::lang::Command::Run(local_args));
    }
    // Check before copying any workflow, environment or input bytes to SSH.
    if crate::lang::managed::enrolled() {
        return crate::lang::managed::blocked("E_PROTECTED_ROUTE_UNAVAILABLE", args.json);
    }

    match run_remote(&target, args) {
        Ok(code) => code,
        Err(message) => {
            if args.json {
                println!(
                    "{}",
                    crate::error_document::document("af fleet run", &message, 1, None)
                );
            } else {
                eprintln!("error: {message}");
            }
            1
        }
    }
}

const MAX_REMOTE_STDIN_INPUT_BYTES: usize = 16 * 1024 * 1024;

fn read_stdin_inputs_object<R: std::io::Read>(reader: R) -> Result<Map<String, Value>, String> {
    let mut buf = Vec::new();
    reader
        .take((MAX_REMOTE_STDIN_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading stdin inputs: {e}"))?;
    if buf.len() > MAX_REMOTE_STDIN_INPUT_BYTES {
        return Err("stdin inputs exceed 16 MiB limit".to_string());
    }
    let text = String::from_utf8(buf).map_err(|e| format!("reading stdin inputs: {e}"))?;
    serde_json::from_str::<Value>(&text)
        .map_err(|e| format!("invalid stdin JSON: {e}"))?
        .as_object()
        .cloned()
        .ok_or_else(|| "inputs JSON must be an object".to_string())
}

fn assemble_remote_inputs(args: &FleetRunArgs) -> Result<String, String> {
    let mut obj: Map<String, Value> = match &args.inputs {
        Some(path) if path == Path::new("-") => read_stdin_inputs_object(std::io::stdin())?,
        Some(path) => {
            let raw = fs::read_to_string(path)
                .map_err(|e| format!("reading `{}`: {e}", path.display()))?;
            serde_json::from_str::<Value>(&raw)
                .map_err(|e| format!("invalid inputs JSON: {e}"))?
                .as_object()
                .cloned()
                .ok_or("inputs JSON must be an object")?
        }
        None => Map::new(),
    };
    for pair in &args.inline_inputs {
        let (key, val) = pair
            .split_once('=')
            .ok_or_else(|| format!("invalid `--input` `{pair}`; expected `key=value`"))?;
        let parsed =
            serde_json::from_str::<Value>(val).unwrap_or_else(|_| Value::String(val.to_owned()));
        obj.insert(key.trim().to_owned(), parsed);
    }
    for pair in &args.input_files {
        let (key, path) = pair
            .split_once('=')
            .ok_or_else(|| format!("invalid `--input-file` `{pair}`; expected `key=/path`"))?;
        let contents = fs::read_to_string(path)
            .map_err(|e| format!("reading `--input-file` `{path}`: {e}"))?;
        obj.insert(key.trim().to_owned(), Value::String(contents));
    }
    serde_json::to_string(&Value::Object(obj)).map_err(|e| e.to_string())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

const REMOTE_BUNDLE_DIR: &str = ".af-bundle";
const REMOTE_ENV_REL: &str = ".af-bundle/afl.env.toml";
const REMOTE_INPUTS_REL: &str = ".af-bundle/inputs.json";
const REMOTE_TRUST_REL: &str = ".af-bundle/trust.toml";
const REMOTE_POLICY_REL: &str = ".af-bundle/policy.toml";

fn validated_bundle_rel_path(rel_path: &str, wf_name: &str) -> Result<PathBuf, String> {
    let path = Path::new(rel_path);
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => {
                return Err(format!(
                    "refusing non-relative package path `{rel_path}` in remote bundle"
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err("refusing empty package path in remote bundle".into());
    }
    if parts[0] == REMOTE_BUNDLE_DIR || rel_path == wf_name || rel_path == "afl.lock" {
        return Err(format!(
            "package file `{rel_path}` collides with reserved remote bundle entry"
        ));
    }
    Ok(parts.into_iter().collect())
}

fn stage_remote_bundle(
    stage_dir: &Path,
    wf_path: &Path,
    wf_name: &str,
    env_path: &Path,
    inputs_json: &str,
    trust_path: Option<&Path>,
    policy_path: Option<&Path>,
) -> Result<(bool, bool), String> {
    let loaded = package::load(wf_path, LockMode::Compile)
        .map_err(|e| format!("validating workflow package closure: {e}"))?;
    fs::write(stage_dir.join(wf_name), loaded.source().as_bytes())
        .map_err(|e| format!("staging workflow: {e}"))?;
    for (rel_path, encoded) in loaded.package_files() {
        let rel = validated_bundle_rel_path(rel_path, wf_name)?;
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|e| format!("decoding validated package file `{rel_path}`: {e}"))?;
        let dest = stage_dir.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating package dir for `{rel_path}`: {e}"))?;
        }
        fs::write(&dest, bytes).map_err(|e| format!("staging package file `{rel_path}`: {e}"))?;
    }
    let lock_src = wf_path.with_file_name("afl.lock");
    if lock_src.is_file() || !loaded.package_files().is_empty() {
        fs::write(stage_dir.join("afl.lock"), loaded.lock_bytes())
            .map_err(|e| format!("staging afl.lock: {e}"))?;
    }
    let bundle_dir = stage_dir.join(REMOTE_BUNDLE_DIR);
    fs::create_dir_all(&bundle_dir).map_err(|e| format!("creating bundle dir: {e}"))?;
    fs::copy(env_path, stage_dir.join(REMOTE_ENV_REL))
        .map_err(|e| format!("staging afl.env.toml: {e}"))?;
    fs::write(stage_dir.join(REMOTE_INPUTS_REL), inputs_json)
        .map_err(|e| format!("staging inputs.json: {e}"))?;
    let has_trust = if let Some(trust) = trust_path {
        let canonical = fs::canonicalize(trust)
            .map_err(|e| format!("opening `--trust` `{}`: {e}", trust.display()))?;
        let dest = stage_dir.join(REMOTE_TRUST_REL);
        fs::copy(&canonical, &dest).map_err(|e| format!("staging `--trust`: {e}"))?;
        true
    } else {
        false
    };
    let has_policy = if let Some(policy) = policy_path {
        let canonical = fs::canonicalize(policy)
            .map_err(|e| format!("opening `--policy` `{}`: {e}", policy.display()))?;
        let dest = stage_dir.join(REMOTE_POLICY_REL);
        fs::copy(&canonical, &dest).map_err(|e| format!("staging `--policy`: {e}"))?;
        true
    } else {
        false
    };
    Ok((has_trust, has_policy))
}

fn build_remote_script(
    remote_af: &str,
    wf_name: &str,
    has_trust: bool,
    has_policy: bool,
    repo: Option<&str>,
    workspace: Option<&str>,
) -> String {
    let trust_flag = if has_trust {
        format!(" --trust {}", shell_quote(REMOTE_TRUST_REL))
    } else {
        String::new()
    };
    let policy_flag = if has_policy {
        format!(" --policy {}", shell_quote(REMOTE_POLICY_REL))
    } else {
        String::new()
    };
    let repo_flag = repo
        .map(|r| format!(" --repo {}", shell_quote(r)))
        .unwrap_or_default();
    let ws_flag = workspace
        .map(|w| format!(" --workspace {}", shell_quote(w)))
        .unwrap_or_default();
    format!(
        "set -eu; umask 077; state_base=\"${{XDG_STATE_HOME:-$HOME/.local/state}}\"; bundle_root=\"$state_base/af/afl/fleet-bundles\"; mkdir -p -- \"$bundle_root\"; chmod -- 700 \"$state_base/af/afl\" \"$bundle_root\"; dir=$(mktemp -d \"$bundle_root/bundle-XXXXXX\"); out=$(mktemp \"$bundle_root/.out-XXXXXX\"); keep_bundle=0; cleanup() {{ cd / 2>/dev/null || true; rm -f -- \"$out\"; if [ \"$keep_bundle\" -eq 0 ]; then rm -rf -- \"$dir\"; fi; }}; trap cleanup EXIT INT TERM HUP; tar xzf - -C \"$dir\"; cd \"$dir\"; keep_bundle=1; rc=0; {af} lang run {wf} --env {env} --inputs {inputs}{trust_flag}{policy_flag}{repo_flag}{ws_flag} --json >\"$out\" || rc=$?; cat -- \"$out\"; if grep -Eq '^  \"schema\": \"afl/trace@1\",?$' \"$out\" && grep -Eq '^  \"status\": \"(succeeded|failed|cancelled|escalated)\",?$' \"$out\"; then keep_bundle=0; fi; exit \"$rc\"",
        af = shell_quote(remote_af),
        wf = shell_quote(wf_name),
        env = shell_quote(REMOTE_ENV_REL),
        inputs = shell_quote(REMOTE_INPUTS_REL),
    )
}

fn format_remote_usage(usage: &Value) -> String {
    let tokens = usage["tokens"].as_u64().unwrap_or(0);
    if usage["unknown_usage"].as_bool().unwrap_or(false) {
        let retained = usage["retained_tokens"].as_u64().unwrap_or(0);
        format!("unknown usage: observed {tokens} tokens, retained reservation {retained} tokens")
    } else {
        format!("{tokens} tokens")
    }
}

/// Validates a remote `run_id` against the exact locally accepted root run-ID grammar
/// (`run-<32 lowercase hex>` or `run-exec-<64 lowercase hex>`) so untrusted remote output
/// can never traverse or redirect local trace writes outside `afl/runs/`.
fn is_valid_remote_run_id(run_id: &str) -> bool {
    if let Some(hex) = run_id.strip_prefix("run-exec-") {
        return hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    if let Some(hex) = run_id.strip_prefix("run-") {
        return hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    }
    false
}

struct RemoteTrace {
    value: Value,
    run_id: String,
    status: String,
}

fn parse_remote_trace(stdout: &[u8]) -> Result<RemoteTrace, String> {
    let value: Value =
        serde_json::from_slice(stdout).map_err(|e| format!("invalid JSON trace: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "remote trace must be a JSON object".to_string())?;
    let schema = obj
        .get("schema")
        .and_then(Value::as_str)
        .ok_or_else(|| "remote trace missing `schema`".to_string())?;
    if schema != "afl/trace@1" {
        return Err(format!("unexpected remote trace schema `{schema}`"));
    }
    let run_id = obj
        .get("run_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "remote trace missing `run_id`".to_string())?;
    if !is_valid_remote_run_id(run_id) {
        return Err(format!("invalid remote trace `run_id` `{run_id}`"));
    }
    let run_id = run_id.to_owned();
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "remote trace missing `status`".to_string())?
        .to_owned();
    Ok(RemoteTrace {
        value,
        run_id,
        status,
    })
}

struct RemoteStatus<'a> {
    success: bool,
    code: Option<i32>,
    display: &'a str,
}

fn persist_remote_trace(
    root: &Path,
    worker: &str,
    run_id: &str,
    trace_value: &Value,
    pretty: &str,
) -> Result<(), String> {
    let afl_dir = crate::lang::admit_afl_state_dir(root, true)?;
    let runs_dir = afl_dir.join("runs");
    let mut dir_builder = fs::DirBuilder::new();
    dir_builder.mode(0o700);
    match dir_builder.create(&runs_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(&runs_dir)
                .map_err(|e| format!("inspecting `{}`: {e}", runs_dir.display()))?;
            if !meta.file_type().is_dir() {
                return Err(format!(
                    "refusing to write remote trace into non-directory `{}`",
                    runs_dir.display()
                ));
            }
        }
        Err(e) => return Err(format!("creating `{}`: {e}", runs_dir.display())),
    }
    let local_run_dir = runs_dir.join(run_id);
    let trace_path = local_run_dir.join("trace.json");
    match dir_builder.create(&local_run_dir) {
        Ok(()) => {
            let _ = fs::set_permissions(&local_run_dir, fs::Permissions::from_mode(0o700));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&trace_path)
                .map_err(|e| format!("creating `{}`: {e}", trace_path.display()))?;
            if let Err(e) = file.write_all(pretty.as_bytes()) {
                let _ = fs::remove_file(&trace_path);
                let _ = fs::remove_dir(&local_run_dir);
                return Err(format!("writing `{}`: {e}", trace_path.display()));
            }
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let dir_meta = fs::symlink_metadata(&local_run_dir)
                .map_err(|e| format!("inspecting `{}`: {e}", local_run_dir.display()))?;
            if !dir_meta.file_type().is_dir() {
                return Err(format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with remote trace from `{worker}`",
                    local_run_dir.display()
                ));
            }
            let trace_meta = fs::symlink_metadata(&trace_path).map_err(|_| {
                format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with remote trace from `{worker}`",
                    local_run_dir.display()
                )
            })?;
            if !trace_meta.file_type().is_file() {
                return Err(format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with remote trace from `{worker}`",
                    local_run_dir.display()
                ));
            }
            let existing_raw = fs::read_to_string(&trace_path).map_err(|_| {
                format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with remote trace from `{worker}`",
                    local_run_dir.display()
                )
            })?;
            let existing_val = serde_json::from_str::<Value>(&existing_raw).map_err(|_| {
                format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with remote trace from `{worker}`",
                    local_run_dir.display()
                )
            })?;
            if existing_val == *trace_value {
                Ok(())
            } else {
                Err(format!(
                    "refusing to overwrite existing local run `{run_id}` at `{}` with conflicting remote trace from `{worker}`",
                    local_run_dir.display()
                ))
            }
        }
        Err(e) => Err(format!("creating `{}`: {e}", local_run_dir.display())),
    }
}

fn handle_remote_output(
    worker: &str,
    status: RemoteStatus<'_>,
    stdout: &[u8],
    state_root: Option<&Path>,
    out_path: Option<&Path>,
    as_json: bool,
) -> Result<i32, String> {
    let trace = match parse_remote_trace(stdout) {
        Ok(trace) => trace,
        Err(parse_err) => {
            if !status.success {
                return Err(format!(
                    "remote worker `{worker}` exited with status {}:\n{}",
                    status.display,
                    String::from_utf8_lossy(stdout)
                ));
            }
            return Err(format!(
                "invalid trace returned from worker `{worker}`: {parse_err}\n{}",
                String::from_utf8_lossy(stdout)
            ));
        }
    };

    let pretty = serde_json::to_string_pretty(&trace.value).map_err(|e| e.to_string())?;

    // Save durable local copy of the remote trace under `~/.local/state/af/afl/runs/<run_id>/`.
    if let Some(root) = state_root {
        persist_remote_trace(root, worker, &trace.run_id, &trace.value, &pretty)?;
    }

    if let Some(out) = out_path {
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(out, &pretty).map_err(|e| format!("writing `{}`: {e}", out.display()))?;
    }

    if as_json {
        println!("{pretty}");
    } else {
        println!(
            "Remote run {} on `{worker}` [{}] ({}, {} ms)",
            trace.run_id,
            trace.status,
            format_remote_usage(&trace.value["usage"]),
            trace.value["duration_ms"].as_i64().unwrap_or(0),
        );
        if let Some(out) = out_path {
            println!("  saved: {}", out.display());
        } else if trace.status == "succeeded" {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!(trace.value["outputs"])).unwrap_or_default()
            );
        } else if let Some(reason) = trace.value.get("reason").and_then(Value::as_str) {
            println!("  reason: {reason}");
        }
    }

    if status.success && trace.status == "succeeded" {
        Ok(0)
    } else {
        if !as_json {
            eprintln!(
                "error: remote workflow on `{worker}` did not succeed (status: {})",
                trace.status
            );
        }
        Ok(status.code.filter(|&c| c != 0).unwrap_or(1))
    }
}

fn validate_remote_args(worker: &str, args: &FleetRunArgs) -> Result<(), String> {
    let mut unsupported = Vec::new();
    if args.grant.is_some() {
        unsupported.push("`--grant`");
    }
    if args.approve_once {
        unsupported.push("`--approve-once`");
    }
    if args.tokens.is_some() {
        unsupported.push("`--tokens`");
    }
    if !unsupported.is_empty() {
        let verb = if unsupported.len() == 1 { "is" } else { "are" };
        return Err(format!(
            "{} {verb} only supported for local runs (`--worker local`) and cannot be used when dispatching to remote worker `{worker}`; configure a standing grant on `{worker}` with `af auth grant` instead",
            unsupported.join(", "),
        ));
    }
    Ok(())
}

fn run_remote(worker: &str, args: &FleetRunArgs) -> Result<i32, String> {
    validate_remote_args(worker, args)?;
    let wf_path = fs::canonicalize(&args.file)
        .map_err(|e| format!("opening `{}`: {e}", args.file.display()))?;
    let wf_name = wf_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid workflow filename")?;
    let env_path = match &args.env {
        Some(p) => fs::canonicalize(p).map_err(|e| format!("opening `{}`: {e}", p.display()))?,
        None => {
            let sibling = wf_path.with_file_name("afl.env.toml");
            if sibling.is_file() {
                sibling
            } else {
                return Err(
                    "missing `afl.env.toml`: pass `--env <path>` or place `afl.env.toml` beside the workflow"
                        .into(),
                );
            }
        }
    };
    let workspace_str = match &args.workspace {
        Some(path) => Some(
            path.to_str()
                .ok_or("`--workspace` path must be valid UTF-8 for remote dispatch")?,
        ),
        None => None,
    };
    let inputs_json = assemble_remote_inputs(args)?;

    let stage = tempfile::tempdir().map_err(|e| format!("creating staging dir: {e}"))?;
    let (has_trust, has_policy) = stage_remote_bundle(
        stage.path(),
        &wf_path,
        wf_name,
        &env_path,
        &inputs_json,
        args.trust.as_deref(),
        args.policy.as_deref(),
    )?;

    let tar_bytes = af_process::reap::output(
        Command::new("tar")
            .args(["czf", "-", "-C"])
            .arg(stage.path())
            .arg("."),
    )
    .map_err(|e| format!("creating bundle tar: {e}"))?;
    if !tar_bytes.status.success() {
        return Err(format!(
            "tar failed: {}",
            String::from_utf8_lossy(&tar_bytes.stderr)
        ));
    }

    let mut ssh_cmd = Command::new("ssh");
    ssh_cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    if let Some(jump) = &args.jump {
        ssh_cmd.args(["-J", jump]);
    }
    let remote_script = build_remote_script(
        &args.remote_af,
        wf_name,
        has_trust,
        has_policy,
        args.repo.as_deref(),
        workspace_str,
    );
    ssh_cmd
        .arg(worker)
        .arg(&remote_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    if !args.json {
        eprintln!("Dispatching `{wf_name}` to worker `{worker}`...");
    }
    let mut child = ssh_cmd
        .spawn()
        .map_err(|e| format!("spawning ssh to `{worker}`: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&tar_bytes.stdout)
            .map_err(|e| format!("streaming workflow bundle to `{worker}`: {e}"))?;
    }
    let output = af_process::reap::wait_with_output(child)
        .map_err(|e| format!("waiting on remote worker `{worker}`: {e}"))?;
    let state_root = crate::xdg_state_root().ok();
    let status_display = output.status.to_string();
    handle_remote_output(
        worker,
        RemoteStatus {
            success: output.status.success(),
            code: output.status.code(),
            display: &status_display,
        },
        &output.stdout,
        state_root.as_deref(),
        args.out.as_deref(),
        args.json,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fleet_run_args() -> FleetRunArgs {
        FleetRunArgs {
            file: PathBuf::from("workflow.afl"),
            worker: "worker-07".to_string(),
            jump: None,
            remote_af: "af".to_string(),
            env: None,
            inputs: None,
            inline_inputs: Vec::new(),
            input_files: Vec::new(),
            trust: None,
            policy: None,
            repo: None,
            workspace: None,
            out: None,
            grant: None,
            approve_once: false,
            tokens: None,
            json: false,
        }
    }

    #[test]
    fn remote_dispatch_rejects_local_only_grant_and_budget_options() {
        let base = sample_fleet_run_args();
        assert!(validate_remote_args("worker-07", &base).is_ok());

        let mut with_grant = sample_fleet_run_args();
        with_grant.grant = Some("grant-123".to_string());
        let err = run_remote("worker-07", &with_grant).unwrap_err();
        assert!(err.contains("`--grant`"), "{err}");
        assert!(err.contains("worker-07"), "{err}");

        let mut with_approve = sample_fleet_run_args();
        with_approve.approve_once = true;
        with_approve.tokens = Some("100k".to_string());
        let err = run_remote("worker-07", &with_approve).unwrap_err();
        assert!(err.contains("`--approve-once`"), "{err}");
        assert!(err.contains("`--tokens`"), "{err}");
        assert!(err.contains("worker-07"), "{err}");

        let mut with_tokens = sample_fleet_run_args();
        with_tokens.tokens = Some("50k".to_string());
        let err = run_remote("worker-07", &with_tokens).unwrap_err();
        assert!(err.contains("`--tokens`"), "{err}");
    }

    #[test]
    fn build_remote_script_forwards_trust_and_policy_and_installs_private_cleanup() {
        let script = build_remote_script(
            "/usr/local/bin/af",
            "workflow.afl",
            true,
            true,
            Some("org/repo"),
            Some("/srv/ws"),
        );
        assert!(script.contains("umask 077"));
        assert!(script.contains("fleet-bundles"));
        assert!(script.contains("mktemp -d \"$bundle_root/bundle-XXXXXX\""));
        assert!(script.contains("trap cleanup EXIT INT TERM HUP"));
        assert!(script.contains("--trust '.af-bundle/trust.toml'"));
        assert!(script.contains("--policy '.af-bundle/policy.toml'"));
        assert!(script.contains("--repo 'org/repo'"));
        assert!(script.contains("--workspace '/srv/ws'"));
    }

    #[test]
    fn remote_script_retains_bundle_for_nonterminal_runs_and_cleans_terminal_runs() {
        let fixture = tempfile::tempdir().unwrap();
        let src = fixture.path().join("src");
        let stage = fixture.path().join("stage");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&stage).unwrap();
        let wf = src.join("demo.afl");
        let env = src.join("afl.env.toml");
        let trust = src.join("trust.toml");
        let policy = src.join("policy.toml");
        fs::write(&wf, "afl 1\n").unwrap();
        fs::write(&env, "schema = \"afl-env/1\"\n").unwrap();
        fs::write(&trust, "trust-bytes").unwrap();
        fs::write(&policy, "policy-bytes").unwrap();
        let (has_trust, has_policy) = stage_remote_bundle(
            &stage,
            &wf,
            "demo.afl",
            &env,
            "{}",
            Some(&trust),
            Some(&policy),
        )
        .unwrap();
        let tar_bytes = Command::new("tar")
            .args(["czf", "-", "-C"])
            .arg(&stage)
            .arg(".")
            .output()
            .unwrap();
        assert!(tar_bytes.status.success());

        let run_case = |label: &str, body: &str| {
            let case_dir = fixture.path().join(label);
            let xdg_state = case_dir.join("state");
            fs::create_dir_all(&xdg_state).unwrap();
            let fake_af = case_dir.join("fake-af");
            fs::write(&fake_af, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&fake_af, fs::Permissions::from_mode(0o755)).unwrap();
            let script = build_remote_script(
                fake_af.to_str().unwrap(),
                "demo.afl",
                has_trust,
                has_policy,
                None,
                None,
            );
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .env("XDG_STATE_HOME", &xdg_state)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&tar_bytes.stdout)
                .unwrap();
            let output = child.wait_with_output().unwrap();
            let bundles_dir = xdg_state.join("af/afl/fleet-bundles");
            let entries: Vec<PathBuf> = fs::read_dir(&bundles_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            (output, entries)
        };

        // Nonterminal waiting run (even with nested "status": "succeeded" in outputs) retains its exact pinned bundle.
        let waiting_json = serde_json::to_string_pretty(&json!({
            "schema": "afl/trace@1",
            "run_id": "run-0123456789abcdef0123456789abcdef",
            "status": "waiting",
            "outputs": { "status": "succeeded" }
        }))
        .unwrap();
        let (wait_out, wait_entries) = run_case(
            "waiting",
            &format!("cat <<'EOF'\n{waiting_json}\nEOF\nexit 1"),
        );
        assert_eq!(wait_out.status.code(), Some(1));
        assert_eq!(wait_entries.len(), 1);
        let retained = &wait_entries[0];
        assert!(retained.join("demo.afl").is_file());
        assert!(retained.join(REMOTE_ENV_REL).is_file());
        assert!(retained.join(REMOTE_TRUST_REL).is_file());
        assert!(retained.join(REMOTE_POLICY_REL).is_file());

        // Terminal succeeded run cleans up both bundle and temp stdout file.
        let succeeded_json = serde_json::to_string_pretty(&json!({
            "schema": "afl/trace@1",
            "run_id": "run-0123456789abcdef0123456789abcdef",
            "status": "succeeded",
            "outputs": {}
        }))
        .unwrap();
        let (ok_out, ok_entries) = run_case(
            "succeeded",
            &format!("cat <<'EOF'\n{succeeded_json}\nEOF\nexit 0"),
        );
        assert!(ok_out.status.success());
        assert!(ok_entries.is_empty());

        // Terminal failed run cleans up bundle while preserving exit code.
        let failed_json = serde_json::to_string_pretty(&json!({
            "schema": "afl/trace@1",
            "run_id": "run-0123456789abcdef0123456789abcdef",
            "status": "failed",
            "reason": "boom"
        }))
        .unwrap();
        let (fail_out, fail_entries) = run_case(
            "failed",
            &format!("cat <<'EOF'\n{failed_json}\nEOF\nexit 1"),
        );
        assert_eq!(fail_out.status.code(), Some(1));
        assert!(fail_entries.is_empty());
    }

    #[test]
    fn stage_remote_bundle_copies_exact_trust_and_policy_and_rejects_missing_files() {
        let src = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let wf = src.path().join("demo.afl");
        let env = src.path().join("afl.env.toml");
        let trust = src.path().join("signed-trust.toml");
        let policy = src.path().join("strict-policy.toml");
        fs::write(&wf, "afl 1\n").unwrap();
        fs::write(&env, "schema = \"afl-env/1\"\n").unwrap();
        fs::write(&trust, "trust-bytes-v1").unwrap();
        fs::write(&policy, "policy-bytes-v1").unwrap();

        let (has_trust, has_policy) = stage_remote_bundle(
            stage.path(),
            &wf,
            "demo.afl",
            &env,
            "{}",
            Some(&trust),
            Some(&policy),
        )
        .unwrap();
        assert!(has_trust);
        assert!(has_policy);
        assert_eq!(
            fs::read_to_string(stage.path().join(REMOTE_TRUST_REL)).unwrap(),
            "trust-bytes-v1"
        );
        assert_eq!(
            fs::read_to_string(stage.path().join(REMOTE_POLICY_REL)).unwrap(),
            "policy-bytes-v1"
        );
        assert_eq!(
            fs::read_to_string(stage.path().join(REMOTE_ENV_REL)).unwrap(),
            "schema = \"afl-env/1\"\n"
        );
        assert_eq!(
            fs::read_to_string(stage.path().join(REMOTE_INPUTS_REL)).unwrap(),
            "{}"
        );

        let missing = src.path().join("does-not-exist.toml");
        assert!(
            stage_remote_bundle(
                stage.path(),
                &wf,
                "demo.afl",
                &env,
                "{}",
                Some(&missing),
                None,
            )
            .is_err()
        );
        assert!(
            stage_remote_bundle(
                stage.path(),
                &wf,
                "demo.afl",
                &env,
                "{}",
                None,
                Some(&missing),
            )
            .is_err()
        );
    }

    #[test]
    fn stage_remote_bundle_stages_validated_local_and_transitive_packages_with_artifacts() {
        use sha2::{Digest as _, Sha256};

        let src = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let wf = src.path().join("demo.afl");
        let env = src.path().join("afl.env.toml");
        fs::write(&env, "schema = \"afl-env/1\"\n").unwrap();

        let prompt_bytes = b"system prompt payload\n";
        let prompt_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(prompt_bytes))
        );
        fs::write(src.path().join("prompt.txt"), prompt_bytes).unwrap();

        let ext_dir = src.path().join("packages/helper/1");
        fs::create_dir_all(&ext_dir).unwrap();
        let ext_asset = b"helper asset bytes\n";
        let ext_digest = format!(
            "sha256:{}",
            af_contracts::hex::encode(&Sha256::digest(ext_asset))
        );
        fs::write(ext_dir.join("helper.txt"), ext_asset).unwrap();
        fs::write(
            ext_dir.join("afl-package.toml"),
            format!(
                "schema = \"afl-package/1\"\npackage = \"@ext/helper@1\"\n\n[[artifacts]]\npath = \"helper.txt\"\ndigest = \"{ext_digest}\"\n"
            ),
        )
        .unwrap();

        fs::write(
            src.path().join("package.toml"),
            format!(
                "schema = \"afl-package/1\"\npackage = \"@ext/rootpkg@1\"\nimports = [\"@ext/helper@1\"]\n\n[[artifacts]]\npath = \"prompt.txt\"\ndigest = \"{prompt_digest}\"\n"
            ),
        )
        .unwrap();

        fs::write(
            &wf,
            "afl 1\nimport \"./package.toml\" as rootpkg\nworkflow demo {\n  outputs { ok: true }\n}\n",
        )
        .unwrap();

        // Missing afl.lock must fail closed when local packages are imported.
        let unlocked_err =
            stage_remote_bundle(stage.path(), &wf, "demo.afl", &env, "{}", None, None).unwrap_err();
        assert!(
            unlocked_err.contains("afl.lock"),
            "expected lock error, got: {unlocked_err}"
        );

        // Generate valid afl.lock and stage the validated closure.
        let generated = package::load(&wf, LockMode::Generate).unwrap();
        fs::write(src.path().join("afl.lock"), generated.lock_bytes()).unwrap();

        stage_remote_bundle(stage.path(), &wf, "demo.afl", &env, "{}", None, None).unwrap();
        assert!(stage.path().join("demo.afl").is_file());
        assert!(stage.path().join("afl.lock").is_file());
        assert!(stage.path().join("package.toml").is_file());
        assert!(stage.path().join("prompt.txt").is_file());
        assert!(
            stage
                .path()
                .join("packages/helper/1/afl-package.toml")
                .is_file()
        );
        assert!(stage.path().join("packages/helper/1/helper.txt").is_file());

        // The staged directory itself must pass strict Require package loading.
        let reloaded = package::load(&stage.path().join("demo.afl"), LockMode::Require).unwrap();
        assert_eq!(reloaded.closure_digest(), generated.closure_digest());

        // Tampering with a transitive artifact must fail closed during staging.
        fs::write(ext_dir.join("helper.txt"), b"tampered").unwrap();
        let stage_bad = tempfile::tempdir().unwrap();
        let tampered_err =
            stage_remote_bundle(stage_bad.path(), &wf, "demo.afl", &env, "{}", None, None)
                .unwrap_err();
        assert!(
            tampered_err.contains("digest mismatch"),
            "expected digest mismatch error, got: {tampered_err}"
        );
    }

    #[test]
    fn format_remote_usage_distinguishes_unknown_usage_and_retained_reservation() {
        assert_eq!(
            format_remote_usage(
                &json!({"tokens": 250, "unknown_usage": false, "retained_tokens": 0})
            ),
            "250 tokens"
        );
        assert_eq!(
            format_remote_usage(
                &json!({"tokens": 0, "unknown_usage": true, "retained_tokens": 500})
            ),
            "unknown usage: observed 0 tokens, retained reservation 500 tokens"
        );
    }

    #[test]
    fn validates_remote_run_id_grammar_strictly() {
        assert!(is_valid_remote_run_id(&format!("run-{}", "a".repeat(32))));
        assert!(is_valid_remote_run_id(&format!(
            "run-exec-{}",
            "0123456789abcdef".repeat(4)
        )));
        for bad in [
            "",
            ".",
            "..",
            "/tmp/evil",
            "../../etc/cron.d/pwn",
            "run-../../escape",
            "run-short",
            &format!("run-{}", "A".repeat(32)),
            &format!("run-exec-{}", "a".repeat(32)),
            &format!("run-{}/nested", "a".repeat(32)),
        ] {
            assert!(
                !is_valid_remote_run_id(bad),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn failed_remote_run_persists_local_trace_and_out_file_before_nonzero_exit() {
        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("state");
        let out_path = dir.path().join("out/failed-trace.json");
        let run_id = format!("run-exec-{}", "a".repeat(64));
        let payload = serde_json::to_vec(&json!({
            "schema": "afl/trace@1",
            "run_id": run_id,
            "status": "failed",
            "reason": "step failed",
            "duration_ms": 42,
            "usage": {"tokens": 100, "unknown_usage": false, "retained_tokens": 0},
            "outputs": null
        }))
        .unwrap();

        let code = handle_remote_output(
            "worker-x",
            RemoteStatus {
                success: false,
                code: Some(1),
                display: "exit status: 1",
            },
            &payload,
            Some(&state_root),
            Some(&out_path),
            true,
        )
        .unwrap();
        assert_eq!(code, 1);

        let saved_local = state_root.join("afl/runs").join(&run_id).join("trace.json");
        assert!(saved_local.is_file());
        assert!(out_path.is_file());
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&saved_local).unwrap()).unwrap();
        assert_eq!(parsed["status"], "failed");
        assert_eq!(parsed["run_id"], run_id);
    }

    #[test]
    fn remote_trace_creates_private_afl_state_dir_admitted_by_trace_and_rejects_non_private() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("fresh-state");
        let run_id = format!("run-{}", "b".repeat(32));
        let payload = serde_json::to_vec(&json!({
            "schema": "afl/trace@1",
            "run_id": run_id,
            "status": "succeeded",
            "duration_ms": 17,
            "usage": {"tokens": 42, "unknown_usage": false, "retained_tokens": 0},
            "outputs": {"ok": true}
        }))
        .unwrap();

        let code = handle_remote_output(
            "worker-x",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &payload,
            Some(&state_root),
            None,
            true,
        )
        .unwrap();
        assert_eq!(code, 0);

        let afl_dir = state_root.join("afl");
        let afl_mode = fs::symlink_metadata(&afl_dir).unwrap().mode() & 0o777;
        assert_eq!(afl_mode, 0o700, "afl state dir must be private 0700");
        assert_eq!(
            crate::lang::admit_afl_state_dir(&state_root, false).unwrap(),
            afl_dir
        );
        let runs_mode = fs::symlink_metadata(afl_dir.join("runs")).unwrap().mode() & 0o777;
        assert_eq!(runs_mode, 0o700);
        let run_dir_mode = fs::symlink_metadata(afl_dir.join("runs").join(&run_id))
            .unwrap()
            .mode()
            & 0o777;
        assert_eq!(run_dir_mode, 0o700);
        let trace_mode =
            fs::symlink_metadata(afl_dir.join("runs").join(&run_id).join("trace.json"))
                .unwrap()
                .mode()
                & 0o777;
        assert_eq!(trace_mode, 0o600);

        // Existing non-private afl state dir must be refused without writing a trace.
        let bad_root = dir.path().join("bad-state");
        let bad_afl = bad_root.join("afl");
        fs::create_dir_all(&bad_afl).unwrap();
        fs::set_permissions(&bad_afl, fs::Permissions::from_mode(0o755)).unwrap();
        let err = handle_remote_output(
            "worker-x",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &payload,
            Some(&bad_root),
            None,
            true,
        )
        .unwrap_err();
        assert!(
            err.contains("AFL state must be a private user-owned directory"),
            "{err}"
        );
        assert!(
            !bad_afl
                .join("runs")
                .join(&run_id)
                .join("trace.json")
                .exists()
        );
    }

    #[test]
    fn invalid_remote_run_id_and_ssh_errors_are_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("state");
        let out_path = dir.path().join("out.json");
        let malicious = serde_json::to_vec(&json!({
            "schema": "afl/trace@1",
            "run_id": "../../escape",
            "status": "succeeded",
            "duration_ms": 1,
            "usage": {"tokens": 0, "unknown_usage": false, "retained_tokens": 0},
            "outputs": {}
        }))
        .unwrap();
        let err = handle_remote_output(
            "worker-x",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &malicious,
            Some(&state_root),
            Some(&out_path),
            true,
        )
        .unwrap_err();
        assert!(err.contains("invalid remote trace `run_id`"));
        assert!(!out_path.exists());
        assert!(!dir.path().join("escape").exists());

        let ssh_err = handle_remote_output(
            "worker-x",
            RemoteStatus {
                success: false,
                code: Some(255),
                display: "exit status: 255",
            },
            b"ssh: connect to host worker-x port 22: Connection refused",
            Some(&state_root),
            Some(&out_path),
            true,
        )
        .unwrap_err();
        assert!(ssh_err.contains("exited with status exit status: 255"));
        assert!(!out_path.exists());
    }

    #[test]
    fn remote_trace_refuses_to_overwrite_existing_local_run_and_allows_identical_reimport() {
        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("state");
        let out_path = dir.path().join("out/conflict.json");
        let run_id = format!("run-{}", "c".repeat(32));
        let original = json!({
            "schema": "afl/trace@1",
            "run_id": run_id,
            "status": "succeeded",
            "duration_ms": 10,
            "usage": {"tokens": 5, "unknown_usage": false, "retained_tokens": 0},
            "outputs": {"result": "original"}
        });
        let original_bytes = serde_json::to_vec(&original).unwrap();

        // First import creates the local trace record.
        let code = handle_remote_output(
            "worker-a",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &original_bytes,
            Some(&state_root),
            None,
            true,
        )
        .unwrap();
        assert_eq!(code, 0);

        let saved_trace = state_root.join("afl/runs").join(&run_id).join("trace.json");
        let saved_before = fs::read_to_string(&saved_trace).unwrap();

        // Re-importing the exact same immutable trace succeeds without corrupting it.
        let repeat_code = handle_remote_output(
            "worker-a",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &original_bytes,
            Some(&state_root),
            None,
            true,
        )
        .unwrap();
        assert_eq!(repeat_code, 0);
        assert_eq!(fs::read_to_string(&saved_trace).unwrap(), saved_before);

        // A conflicting remote trace claiming the same run_id must be refused without modifying
        // the existing trace.json or writing --out.
        let conflicting = serde_json::to_vec(&json!({
            "schema": "afl/trace@1",
            "run_id": run_id,
            "status": "succeeded",
            "duration_ms": 99,
            "usage": {"tokens": 999, "unknown_usage": false, "retained_tokens": 0},
            "outputs": {"result": "spoofed"}
        }))
        .unwrap();
        let err = handle_remote_output(
            "worker-evil",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &conflicting,
            Some(&state_root),
            Some(&out_path),
            true,
        )
        .unwrap_err();
        assert!(
            err.contains("refusing to overwrite existing local run"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&saved_trace).unwrap(), saved_before);
        assert!(!out_path.exists());

        // An existing local run directory that has no trace.json yet must also be refused.
        let partial_id = format!("run-{}", "d".repeat(32));
        let partial_dir = state_root.join("afl/runs").join(&partial_id);
        fs::create_dir_all(&partial_dir).unwrap();
        let partial_payload = serde_json::to_vec(&json!({
            "schema": "afl/trace@1",
            "run_id": partial_id,
            "status": "succeeded",
            "duration_ms": 1,
            "usage": {"tokens": 1, "unknown_usage": false, "retained_tokens": 0},
            "outputs": {}
        }))
        .unwrap();
        let partial_err = handle_remote_output(
            "worker-evil",
            RemoteStatus {
                success: true,
                code: Some(0),
                display: "exit status: 0",
            },
            &partial_payload,
            Some(&state_root),
            None,
            true,
        )
        .unwrap_err();
        assert!(
            partial_err.contains("refusing to overwrite existing local run"),
            "{partial_err}"
        );
        assert!(!partial_dir.join("trace.json").exists());
    }

    #[test]
    fn remote_stdin_inputs_rejects_payloads_exceeding_16_mib() {
        let valid = read_stdin_inputs_object(std::io::Cursor::new(br#"{"ok": true}"#)).unwrap();
        assert_eq!(valid.get("ok"), Some(&json!(true)));

        // Valid JSON object followed by trailing whitespace exceeding 16 MiB must be rejected,
        // never silently truncated at the 16 MiB boundary.
        let mut oversized = br#"{"ok": true}"#.to_vec();
        oversized.resize(MAX_REMOTE_STDIN_INPUT_BYTES + 1, b' ');
        let err = read_stdin_inputs_object(std::io::Cursor::new(oversized)).unwrap_err();
        assert!(err.contains("16 MiB"), "{err}");

        // Exactly 16 MiB is still accepted.
        let mut exact = br#"{"ok": true}"#.to_vec();
        exact.resize(MAX_REMOTE_STDIN_INPUT_BYTES, b' ');
        let exact_obj = read_stdin_inputs_object(std::io::Cursor::new(exact)).unwrap();
        assert_eq!(exact_obj.get("ok"), Some(&json!(true)));
    }
}
