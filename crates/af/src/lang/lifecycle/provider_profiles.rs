//! Reusable host and local provider profiles (`providers.d/*.toml`) and `af worker enroll-provider`.
//!
//! Decouples provider installation admission (executable path, SHA-256 digest, private home,
//! model allowlist, ceilings) from per-workflow `pin_digest`, so editing an `.afl` workflow
//! never requires root `/etc/af/host-admission.toml` edits while preserving fail-closed binary
//! and directory verification.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

use afl_engine::pool::{
    ANTIGRAVITY_BACKEND, CLAUDE_SUBSCRIPTION_BACKEND, CODEX_SUBSCRIPTION_BACKEND,
};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::lang::lifecycle::host;
#[cfg(not(test))]
use crate::lang::lifecycle::text;
use crate::lang::{
    config::Provider,
    lifecycle::{
        Result, digest,
        provider::{antigravity, claude_subscription, codex_subscription},
        refused,
    },
};

pub(crate) const PROFILE_SCHEMA: &str = "af/provider-profile@2";
const SYSTEM_PROVIDERS_DIR: &str = "/etc/af/providers.d";

/// A reusable host- or user-admitted provider profile loaded from `providers.d/*.toml`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderProfile {
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) backend: String,
    pub(crate) authority_instance_id: String,
    pub(crate) executable: PathBuf,
    pub(crate) executable_digest: String,
    pub(crate) home: PathBuf,
    #[serde(default = "default_wildcard")]
    pub(crate) credential_ref: String,
    #[serde(default)]
    pub(crate) allowed_models: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_repositories: BTreeSet<String>,
    #[serde(default = "default_max_attempts")]
    pub(crate) max_attempts: usize,
    #[serde(default = "default_max_attempt_ms")]
    pub(crate) max_attempt_ms: u64,
    #[serde(default = "default_max_input_tokens")]
    pub(crate) max_input_tokens: u64,
    #[serde(default = "default_max_output_tokens")]
    pub(crate) max_output_tokens: u64,
    #[serde(default = "default_max_stream_bytes")]
    pub(crate) max_stream_bytes: usize,
    #[serde(default = "default_max_result_bytes")]
    pub(crate) max_result_bytes: usize,
    #[serde(default = "default_max_request_bytes")]
    pub(crate) max_request_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) readonly_workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_readonly_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code_mode_host_digest: Option<String>,
    #[serde(skip)]
    pub(crate) user_local: bool,
    #[serde(skip)]
    pub(crate) source_path: Option<PathBuf>,
}

fn default_wildcard() -> String {
    "*".into()
}
fn default_max_attempts() -> usize {
    32
}
fn default_max_attempt_ms() -> u64 {
    600_000
}
fn default_max_input_tokens() -> u64 {
    200_000
}
fn default_max_output_tokens() -> u64 {
    64_000
}
fn default_max_stream_bytes() -> usize {
    4 * 1024 * 1024
}
fn default_max_result_bytes() -> usize {
    261_888
}
fn default_max_request_bytes() -> Option<usize> {
    Some(524_288)
}

impl ProviderProfile {
    pub(in crate::lang) fn matches(&self, alias: &str, env_provider: &Provider) -> bool {
        if self.backend != env_provider.backend {
            return false;
        }
        let alias_or_cred = self.name == alias
            || self.credential_ref == "*"
            || self.credential_ref == env_provider.credential_ref;
        if !alias_or_cred {
            return false;
        }
        if !self.allowed_models.is_empty()
            && !self
                .allowed_models
                .iter()
                .any(|m| m == "*" || m == &env_provider.model)
        {
            return false;
        }
        true
    }

    pub(in crate::lang::lifecycle) fn to_antigravity(
        &self,
        env_provider: &Provider,
        readonly_workspace: Option<PathBuf>,
        allow_user_grant_local: bool,
    ) -> antigravity::Configuration {
        antigravity::Configuration {
            pin_digest: None,
            repository: None,
            allowed_repositories: self.allowed_repositories.clone(),
            authority_instance_id: self.authority_instance_id.clone(),
            executable: self.executable.clone(),
            executable_digest: self.executable_digest.clone(),
            antigravity_home: self.home.clone(),
            credential_ref: self.credential_ref.clone(),
            model: env_provider.model.clone(),
            effort: env_provider.reasoning_effort.clone(),
            max_attempts: self.max_attempts,
            max_attempt_ms: self.max_attempt_ms,
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            max_stream_bytes: self.max_stream_bytes,
            max_result_bytes: self.max_result_bytes,
            result_schema: self.result_schema.clone(),
            artifact_directory: None,
            readonly_workspace,
            max_readonly_turns: self.max_readonly_turns,
            max_request_bytes: self.max_request_bytes,
            implementer: None,
            allow_user_home: self.user_local && allow_user_grant_local,
        }
    }

    pub(in crate::lang::lifecycle) fn to_codex_subscription(
        &self,
        env_provider: &Provider,
        readonly_workspace: Option<PathBuf>,
        allow_user_grant_local: bool,
    ) -> codex_subscription::Configuration {
        codex_subscription::Configuration {
            pin_digest: None,
            repository: None,
            allowed_repositories: self.allowed_repositories.clone(),
            authority_instance_id: self.authority_instance_id.clone(),
            executable: self.executable.clone(),
            executable_digest: self.executable_digest.clone(),
            codex_home: self.home.clone(),
            credential_ref: self.credential_ref.clone(),
            model: env_provider.model.clone(),
            effort: env_provider.reasoning_effort.clone(),
            max_attempts: self.max_attempts,
            max_attempt_ms: self.max_attempt_ms,
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            max_stream_bytes: self.max_stream_bytes,
            max_result_bytes: self.max_result_bytes,
            result_schema: self.result_schema.clone(),
            artifact_directory: None,
            readonly_workspace,
            max_readonly_turns: self.max_readonly_turns,
            max_request_bytes: self.max_request_bytes,
            codex_implementer: None,
            code_mode_host_digest: self.code_mode_host_digest.clone(),
            allow_user_home: self.user_local && allow_user_grant_local,
        }
    }

    pub(in crate::lang::lifecycle) fn to_claude_subscription(
        &self,
        env_provider: &Provider,
        readonly_workspace: Option<PathBuf>,
        allow_user_grant_local: bool,
    ) -> claude_subscription::Configuration {
        claude_subscription::Configuration {
            pin_digest: None,
            repository: None,
            allowed_repositories: self.allowed_repositories.clone(),
            authority_instance_id: self.authority_instance_id.clone(),
            executable: self.executable.clone(),
            executable_digest: self.executable_digest.clone(),
            claude_config_dir: self.home.clone(),
            credential_ref: self.credential_ref.clone(),
            model: env_provider.model.clone(),
            effort: env_provider.reasoning_effort.clone(),
            max_attempts: self.max_attempts,
            max_attempt_ms: self.max_attempt_ms,
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            max_stream_bytes: self.max_stream_bytes,
            max_result_bytes: self.max_result_bytes,
            result_schema: self.result_schema.clone(),
            artifact_directory: None,
            readonly_workspace,
            max_readonly_turns: self.max_readonly_turns,
            max_request_bytes: self.max_request_bytes,
            implementer: None,
            allow_user_home: self.user_local && allow_user_grant_local,
        }
    }
}

pub(crate) fn system_providers_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = std::env::var_os("AF_TEST_AFL_PROVIDERS_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(SYSTEM_PROVIDERS_DIR)
}

pub(crate) fn user_providers_dir() -> std::result::Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("AF_TEST_AFL_USER_PROVIDERS_DIR") {
        return Ok(PathBuf::from(dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return Ok(p.join("af/providers.d"));
        }
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/af/providers.d"))
}

pub(in crate::lang::lifecycle) fn load_system_profiles() -> Result<Vec<ProviderProfile>> {
    let dir = system_providers_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let canonical_dir = fs::canonicalize(&dir).map_err(refused)?;
    #[cfg(not(test))]
    {
        host::check_root_directories(&canonical_dir)?;
        let meta = fs::symlink_metadata(&canonical_dir).map_err(refused)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "system provider profiles directory `{}` must be root-owned and non-group/world-writable",
                canonical_dir.display()
            )));
        }
    }
    load_profiles_from_dir(&canonical_dir, false)
}

pub(in crate::lang::lifecycle) fn load_user_profiles() -> Result<Vec<ProviderProfile>> {
    let dir = match user_providers_dir() {
        Ok(dir) => dir,
        Err(_) => return Ok(Vec::new()),
    };
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let canonical_dir = fs::canonicalize(&dir).map_err(refused)?;
    let meta = fs::symlink_metadata(&canonical_dir).map_err(refused)?;
    let expected_uid = nix::unistd::geteuid().as_raw();
    if !meta.is_dir() || meta.uid() != expected_uid || meta.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "user provider profiles directory `{}` must be owned by uid {} and not group/world-writable",
            canonical_dir.display(),
            expected_uid
        )));
    }
    load_profiles_from_dir(&canonical_dir, true)
}

fn load_profiles_from_dir(dir: &Path, user_local: bool) -> Result<Vec<ProviderProfile>> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(refused)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    entries.sort();
    let mut profiles = Vec::new();
    let expected_uid = nix::unistd::geteuid().as_raw();
    for path in entries {
        let raw = if user_local {
            let meta = fs::symlink_metadata(&path).map_err(refused)?;
            if !meta.is_file() || meta.uid() != expected_uid || meta.mode() & 0o022 != 0 {
                return Err(refused(format!(
                    "user provider profile `{}` must be a regular file owned by uid {} with no group/other write bits",
                    path.display(),
                    expected_uid
                )));
            }
            fs::read_to_string(&path).map_err(refused)?
        } else {
            #[cfg(test)]
            {
                fs::read_to_string(&path).map_err(refused)?
            }
            #[cfg(not(test))]
            {
                text(host::root_file(&path)?)?
            }
        };
        let mut profile: ProviderProfile = toml::from_str(&raw).map_err(|err| {
            refused(host::safe_toml_parse_error(
                "provider profile",
                &path,
                &raw,
                &err,
            ))
        })?;
        if profile.schema != PROFILE_SCHEMA {
            let detail = if profile.schema == "af/provider-profile@1" {
                format!(
                    "provider profile `{}` has unsupported schema `af/provider-profile@1` (expected `{PROFILE_SCHEMA}`)",
                    path.display(),
                )
            } else {
                format!(
                    "provider profile `{}` has unsupported schema (expected `{PROFILE_SCHEMA}`)",
                    path.display(),
                )
            };
            return Err(refused(detail));
        }
        if !matches!(
            profile.backend.as_str(),
            ANTIGRAVITY_BACKEND | CODEX_SUBSCRIPTION_BACKEND | CLAUDE_SUBSCRIPTION_BACKEND
        ) {
            return Err(refused(format!(
                "provider profile `{}` has unsupported backend (expected `{ANTIGRAVITY_BACKEND}`, `{CODEX_SUBSCRIPTION_BACKEND}`, or `{CLAUDE_SUBSCRIPTION_BACKEND}`)",
                path.display(),
            )));
        }
        if let Some(turns) = profile.max_readonly_turns {
            crate::lang::lifecycle::provider::readonly_workspace::effective_turns(Some(turns))
                .map_err(|err| {
                    refused(format!(
                        "provider profile `{}` has invalid max_readonly_turns: {}",
                        path.display(),
                        err.message
                    ))
                })?;
        }
        profile.user_local = user_local;
        profile.source_path = Some(path);
        profiles.push(profile);
    }
    Ok(profiles)
}

pub(crate) fn list_all_profiles() -> std::result::Result<Vec<ProviderProfile>, String> {
    let mut out = load_system_profiles().map_err(|e| e.message)?;
    out.extend(load_user_profiles().map_err(|e| e.message)?);
    Ok(out)
}

/// Top-level `af worker` CLI namespace for provider enrollment and worker readiness.
#[derive(Debug, Args)]
pub(crate) struct WorkerNamespace {
    #[command(subcommand)]
    pub(crate) command: WorkerSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorkerSubcommand {
    /// Enroll an Antigravity (`agy`), Codex subscription (`codex`), or Claude subscription (`claude`) provider profile
    EnrollProvider(EnrollProviderArgs),
    /// Show enrolled provider profiles and worker readiness
    Status(WorkerStatusArgs),
}

#[derive(Debug, Args)]
pub(crate) struct EnrollProviderArgs {
    /// Provider backend to enroll (`antigravity`, `codex-subscription`, or `claude-subscription`)
    pub(crate) backend: String,
    /// Optional profile name [default: backend name]
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Explicit path to the provider CLI executable (auto-detected on PATH if omitted)
    #[arg(long)]
    pub(crate) executable: Option<PathBuf>,
    /// Explicit private provider home directory (auto-detected if omitted)
    #[arg(long)]
    pub(crate) home: Option<PathBuf>,
    /// Credential reference tag matched against afl.env.toml (`*` matches any)
    #[arg(long, default_value = "*")]
    pub(crate) credential_ref: String,
    /// Restrict profile to specific models (repeatable; omit to allow all valid models)
    #[arg(long = "allow-model")]
    pub(crate) allowed_models: Vec<String>,
    /// Restrict profile to specific repositories (repeatable; omit to allow any authorized repo)
    #[arg(long = "allow-repo")]
    pub(crate) allowed_repositories: Vec<String>,
    /// Optional default read-only workspace directory for `workspace_access: readonly` workflows
    #[arg(long)]
    pub(crate) readonly_workspace: Option<PathBuf>,
    /// Write system-wide root-owned profile under /etc/af/providers.d (requires root)
    #[arg(long, conflicts_with = "local")]
    pub(crate) system: bool,
    /// Write user-local profile under ~/.config/af/providers.d (default when non-root)
    #[arg(long, conflicts_with = "system")]
    pub(crate) local: bool,
    /// Skip CLI capability/login smoke probe (useful for offline provisioning)
    #[arg(long)]
    pub(crate) skip_probe: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct WorkerStatusArgs {
    /// Include detailed enrolled provider profiles and executable digest checks
    #[arg(long)]
    pub(crate) providers: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

pub(crate) fn run_worker_namespace(args: &WorkerNamespace) -> i32 {
    let result = match &args.command {
        WorkerSubcommand::EnrollProvider(enroll) => enroll_provider(enroll),
        WorkerSubcommand::Status(status) => worker_status(status),
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("error: {message}");
            1
        }
    }
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Check common user/system install locations as fallback.
    if let Some(home) = std::env::var_os("HOME") {
        let local_bin = PathBuf::from(home).join(".local/bin").join(binary);
        if local_bin.is_file() {
            return Some(local_bin);
        }
    }
    let usr_local = PathBuf::from("/usr/local/bin").join(binary);
    if usr_local.is_file() {
        return Some(usr_local);
    }
    None
}

fn enroll_provider(args: &EnrollProviderArgs) -> std::result::Result<(), String> {
    let backend = match args.backend.as_str() {
        "antigravity" | "agy" => ANTIGRAVITY_BACKEND,
        "codex-subscription" | "codex" => CODEX_SUBSCRIPTION_BACKEND,
        "claude-subscription" | "claude" => CLAUDE_SUBSCRIPTION_BACKEND,
        other => {
            return Err(format!(
                "unsupported provider backend `{other}`; expected `antigravity`, `codex-subscription`, or `claude-subscription`"
            ));
        }
    };
    let bin_name = match backend {
        ANTIGRAVITY_BACKEND => "agy",
        CODEX_SUBSCRIPTION_BACKEND => "codex",
        CLAUDE_SUBSCRIPTION_BACKEND => "claude",
        _ => unreachable!(),
    };
    let raw_exe = match &args.executable {
        Some(path) => path.clone(),
        None => find_on_path(bin_name).ok_or_else(|| {
            format!(
                "could not find `{bin_name}` on PATH; install it or pass `--executable /path/to/{bin_name}`"
            )
        })?,
    };
    let executable = fs::canonicalize(&raw_exe)
        .map_err(|err| format!("resolving executable `{}`: {err}", raw_exe.display()))?;
    let exe_bytes = fs::read(&executable)
        .map_err(|err| format!("reading executable `{}`: {err}", executable.display()))?;
    let executable_digest = digest(&exe_bytes);

    let is_root = nix::unistd::geteuid().as_raw() == 0;
    let use_system = if args.system {
        true
    } else if args.local {
        false
    } else {
        is_root
    };
    if use_system && !is_root && std::env::var_os("AF_TEST_AFL_PROVIDERS_DIR").is_none() {
        return Err(
            "--system requires root privileges (re-run with `sudo` or pass `--local` for user-scoped enrollment)"
                .into(),
        );
    }

    let raw_home = match &args.home {
        Some(path) => path.clone(),
        None => {
            let user_home = PathBuf::from(
                std::env::var_os("HOME").ok_or("HOME is not set; pass `--home <DIR>`")?,
            );
            if use_system {
                let user = std::env::var("SUDO_USER")
                    .or_else(|_| std::env::var("USER"))
                    .unwrap_or_else(|_| "root".into());
                let base = match backend {
                    ANTIGRAVITY_BACKEND => "/var/lib/af-antigravity",
                    CODEX_SUBSCRIPTION_BACKEND => "/var/lib/af-codex",
                    CLAUDE_SUBSCRIPTION_BACKEND => "/var/lib/af-claude",
                    _ => unreachable!(),
                };
                PathBuf::from(base).join(user)
            } else {
                match backend {
                    ANTIGRAVITY_BACKEND => user_home.join(".gemini/antigravity-cli"),
                    CODEX_SUBSCRIPTION_BACKEND => std::env::var_os("CODEX_HOME")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| user_home.join(".codex")),
                    CLAUDE_SUBSCRIPTION_BACKEND => std::env::var_os("CLAUDE_CONFIG_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| user_home.join(".claude")),
                    _ => unreachable!(),
                }
            }
        }
    };
    if !raw_home.exists() {
        fs::create_dir_all(&raw_home)
            .map_err(|err| format!("creating provider home `{}`: {err}", raw_home.display()))?;
    }
    let home = fs::canonicalize(&raw_home)
        .map_err(|err| format!("resolving provider home `{}`: {err}", raw_home.display()))?;
    // Tighten directory mode to 0700 so AFL's private-home check passes cleanly.
    let home_meta =
        fs::symlink_metadata(&home).map_err(|err| format!("stat `{}`: {err}", home.display()))?;
    if home_meta.uid() == nix::unistd::geteuid().as_raw() && home_meta.mode() & 0o077 != 0 {
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).map_err(|err| {
            format!(
                "tightening permissions on `{}` to 0700: {err}",
                home.display()
            )
        })?;
    }

    let (code_mode_host_digest, code_mode_host_status) = if backend == CODEX_SUBSCRIPTION_BACKEND {
        match codex_subscription::inspect_codex_code_mode_host(&executable, use_system) {
            Ok((helper_path, helper_digest)) => (
                Some(helper_digest.clone()),
                Some(format!(
                    "verified {} ({helper_digest})",
                    helper_path.display()
                )),
            ),
            Err(err) => (
                None,
                Some(format!(
                    "not pinned ({err}; filesystem-tool Codex workflows require `codex-code-mode-host`)"
                )),
            ),
        }
    } else {
        (None, None)
    };

    let mut probe_summary = "skipped".to_string();
    if !args.skip_probe {
        if backend == ANTIGRAVITY_BACKEND {
            let out = af_process::reap::output(Command::new(&executable).arg("--help"))
                .map_err(|err| format!("probing `{}` --help: {err}", executable.display()))?;
            if !out.status.success() {
                return Err(format!(
                    "`{}` --help exited with status {}",
                    executable.display(),
                    out.status
                ));
            }
            probe_summary = "agy --help verified".into();
        } else if backend == CODEX_SUBSCRIPTION_BACKEND {
            let out = af_process::reap::output(
                Command::new(&executable).env("CODEX_HOME", &home).args([
                    "-c",
                    "cli_auth_credentials_store=\"file\"",
                    "-c",
                    "forced_login_method=\"chatgpt\"",
                    "login",
                    "status",
                ]),
            )
            .map_err(|err| format!("probing `{}` login status: {err}", executable.display()))?;
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if out.status.success() && combined.contains("Logged in using ChatGPT") {
                probe_summary = "codex ChatGPT login verified".into();
            } else {
                probe_summary =
                    "codex binary verified (ChatGPT login not detected yet; run `codex login`)"
                        .into();
            }
        } else {
            let out = af_process::reap::output(
                Command::new(&executable)
                    .env("CLAUDE_CONFIG_DIR", &home)
                    .args(["auth", "status", "--json"]),
            )
            .map_err(|err| format!("probing `{}` auth status: {err}", executable.display()))?;
            let logged_in = out.status.success()
                && serde_json::from_slice::<Value>(&out.stdout)
                    .ok()
                    .and_then(|v| v.get("loggedIn").and_then(Value::as_bool))
                    == Some(true);
            if logged_in {
                probe_summary = "claude.ai login verified".into();
            } else {
                probe_summary = format!(
                    "claude binary verified (Claude login not detected yet; run `CLAUDE_CONFIG_DIR='{}' claude auth login`)",
                    home.display()
                );
            }
        }
    }

    let profile_name = args.name.clone().unwrap_or_else(|| backend.to_string());
    if profile_name.is_empty()
        || !profile_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(format!(
            "invalid profile name `{profile_name}`; use ASCII letters, digits, `-`, or `_`"
        ));
    }

    let profile = ProviderProfile {
        schema: PROFILE_SCHEMA.into(),
        name: profile_name.clone(),
        backend: backend.into(),
        authority_instance_id: format!(
            "{}-{profile_name}",
            if use_system { "host" } else { "local" }
        ),
        executable: executable.clone(),
        executable_digest: executable_digest.clone(),
        home: home.clone(),
        credential_ref: args.credential_ref.clone(),
        allowed_models: args.allowed_models.clone(),
        allowed_repositories: args.allowed_repositories.iter().cloned().collect(),
        max_attempts: default_max_attempts(),
        max_attempt_ms: default_max_attempt_ms(),
        max_input_tokens: default_max_input_tokens(),
        max_output_tokens: default_max_output_tokens(),
        max_stream_bytes: default_max_stream_bytes(),
        max_result_bytes: default_max_result_bytes(),
        max_request_bytes: default_max_request_bytes(),
        result_schema: None,
        readonly_workspace: args
            .readonly_workspace
            .as_deref()
            .map(fs::canonicalize)
            .transpose()
            .map_err(|err| format!("resolving `--readonly-workspace`: {err}"))?,
        max_readonly_turns: None,
        code_mode_host_digest: code_mode_host_digest.clone(),
        user_local: !use_system,
        source_path: None,
    };

    let target_dir = if use_system {
        system_providers_dir()
    } else {
        user_providers_dir()?
    };
    fs::create_dir_all(&target_dir).map_err(|err| {
        format!(
            "creating provider profile directory `{}`: {err}",
            target_dir.display()
        )
    })?;
    if !use_system {
        let _ = fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o700));
    }
    let target_path = target_dir.join(format!("{profile_name}.toml"));
    let body = toml::to_string_pretty(&profile)
        .map_err(|err| format!("serializing provider profile: {err}"))?;
    fs::write(&target_path, body).map_err(|err| {
        format!(
            "writing provider profile `{}`: {err}",
            target_path.display()
        )
    })?;
    fs::set_permissions(
        &target_path,
        fs::Permissions::from_mode(if use_system { 0o644 } else { 0o600 }),
    )
    .map_err(|err| format!("setting permissions on `{}`: {err}", target_path.display()))?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/worker-enroll-provider@1",
                "profile": profile_name,
                "backend": backend,
                "scope": if use_system { "system" } else { "local" },
                "path": target_path,
                "executable": executable,
                "executable_digest": executable_digest,
                "code_mode_host_digest": code_mode_host_digest,
                "code_mode_host_status": code_mode_host_status,
                "home": home,
                "probe": probe_summary,
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Enrolled {} provider `{}` ({}) -> {}",
            if use_system { "system" } else { "local" },
            profile_name,
            backend,
            target_path.display()
        );
        println!(
            "  executable: {} ({})",
            executable.display(),
            executable_digest
        );
        if let Some(status) = &code_mode_host_status {
            println!("  code-mode:  {status}");
        }
        println!("  home:       {}", home.display());
        println!("  probe:      {probe_summary}");
    }
    Ok(())
}

fn worker_status(args: &WorkerStatusArgs) -> std::result::Result<(), String> {
    let profiles = list_all_profiles()?;
    let mut rows = Vec::new();
    for p in &profiles {
        let digest_ok = fs::read(&p.executable)
            .ok()
            .map(|bytes| digest(&bytes) == p.executable_digest)
            .unwrap_or(false);
        let home_ok = fs::symlink_metadata(&p.home)
            .ok()
            .is_some_and(|m| m.is_dir() && m.mode() & 0o077 == 0);
        let code_mode_host_verified = if p.backend == CODEX_SUBSCRIPTION_BACKEND {
            Some(
                codex_subscription::verify_codex_code_mode_host_for(
                    &p.executable,
                    p.code_mode_host_digest.as_deref(),
                    !p.user_local,
                )
                .is_ok(),
            )
        } else {
            None
        };
        rows.push(json!({
            "name": p.name,
            "backend": p.backend,
            "scope": if p.user_local { "local" } else { "system" },
            "path": p.source_path,
            "executable": p.executable,
            "executable_digest": p.executable_digest,
            "executable_verified": digest_ok,
            "code_mode_host_digest": p.code_mode_host_digest,
            "code_mode_host_verified": code_mode_host_verified,
            "home": p.home,
            "home_private": home_ok,
            "credential_ref": p.credential_ref,
            "allowed_models": p.allowed_models,
            "max_attempts": p.max_attempts,
            "ready": digest_ok && home_ok,
        }));
    }
    let auth_summary = crate::auth::status_json().unwrap_or_else(|_| json!({"grants": []}));
    if args.json {
        let mut doc = BTreeMap::new();
        doc.insert("schema", json!("af/worker-status@1"));
        doc.insert("providers_count", json!(rows.len()));
        doc.insert("providers", json!(rows));
        doc.insert("auth", auth_summary);
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
        );
    } else {
        println!("Enrolled AFL providers: {}", rows.len());
        if rows.is_empty() {
            println!("  (none) — enroll one with: af worker enroll-provider antigravity");
        }
        for row in &rows {
            let ready = if row["ready"].as_bool().unwrap_or(false) {
                "ready"
            } else {
                "needs-attention"
            };
            println!(
                "  {}  [{}] ({})  {}  exe={}",
                row["name"].as_str().unwrap_or("-"),
                row["backend"].as_str().unwrap_or("-"),
                row["scope"].as_str().unwrap_or("-"),
                ready,
                row["executable"].as_str().unwrap_or("-"),
            );
            if args.providers {
                println!(
                    "    home={} (private={})  digest_ok={}  cred={}",
                    row["home"].as_str().unwrap_or("-"),
                    row["home_private"].as_bool().unwrap_or(false),
                    row["executable_verified"].as_bool().unwrap_or(false),
                    row["credential_ref"].as_str().unwrap_or("-"),
                );
            }
        }
    }
    Ok(())
}

/// Arguments for `af lang provider-info [BACKEND]`.
#[derive(Debug, Args)]
pub(crate) struct ProviderInfoArgs {
    /// Optional backend filter (`antigravity`, `codex-subscription`, or `claude-subscription`); omit to show all
    pub(crate) backend: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// Machine-readable provider capability introspection (`af lang provider-info`).
pub(crate) fn run_provider_info(args: &ProviderInfoArgs) -> i32 {
    match provider_info_inner(args) {
        Ok(()) => 0,
        Err(message) => {
            if args.json {
                println!(
                    "{}",
                    crate::error_document::document("af lang provider-info", &message, 1, None)
                );
            } else {
                eprintln!("error: {message}");
            }
            1
        }
    }
}

fn provider_info_inner(args: &ProviderInfoArgs) -> std::result::Result<(), String> {
    let filter = match args.backend.as_deref() {
        None => None,
        Some("antigravity" | "agy") => Some(ANTIGRAVITY_BACKEND),
        Some("codex-subscription" | "codex") => Some(CODEX_SUBSCRIPTION_BACKEND),
        Some("claude-subscription" | "claude") => Some(CLAUDE_SUBSCRIPTION_BACKEND),
        Some(other) => {
            return Err(format!(
                "unknown backend `{other}`; expected `antigravity`, `codex-subscription`, or `claude-subscription`"
            ));
        }
    };
    let enrolled = list_all_profiles().unwrap_or_default();
    let mut backends = Vec::new();

    if filter.is_none() || filter == Some(ANTIGRAVITY_BACKEND) {
        let profiles: Vec<Value> = enrolled
            .iter()
            .filter(|p| p.backend == ANTIGRAVITY_BACKEND)
            .map(|p| {
                json!({
                    "name": p.name,
                    "scope": if p.user_local { "local" } else { "system" },
                    "executable": p.executable,
                    "home": p.home,
                    "readonly_workspace": p.readonly_workspace,
                    "credential_ref": p.credential_ref,
                    "allowed_models": p.allowed_models,
                })
            })
            .collect();
        backends.push(json!({
            "backend": ANTIGRAVITY_BACKEND,
            "endpoint": "agy-cli",
            "host_admission_table": "execution.antigravity.<alias>",
            "profile_schema": PROFILE_SCHEMA,
            "valid_permission_grant_actions": antigravity::VALID_GRANT_ACTIONS,
            "workspace_modes": {
                "none": {
                    "afl_syntax": "read_only: true with tools omitted or []",
                    "settings_allow": [],
                    "settings_deny": ["command(*)", "read_file(*)", "write_file(*)", "mcp(*)", "read_url(*)", "execute_url(*)"],
                    "allowed_tools": [],
                },
                "readonly": {
                    "afl_syntax": "Select afl.tools/1, declare workspace_access: readonly and accepts, and choose versioned workspace operations at agent.run.",
                    "settings_allow": [],
                    "settings_deny": ["command(*)", "read_file(*)", "write_file(*)", "mcp(*)", "read_url(*)", "execute_url(*)"],
                    "allowed_tools": ["list_files", "read_file", "search"],
                    "note": "AF mediates only the workspace operations selected at the call. Filesystem mounts grant no native tool authority.",
                },
                "readwrite": {
                    "afl_syntax": "Select afl.tools/1, declare read_only: false and accepts: [exec.run@1, git.apply_patch@1], and choose both at agent.run.",
                    "requires": "host-admitted implementer configuration",
                },
            },
            "model_effort_rule": "When a model ID carries an effort suffix (e.g. `gemini-4-neon-medium`, `claude-opus-5-5-high`), `reasoning_effort` MUST match that suffix.",
            "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
            "host_admission_keys": [
                "pin_digest (optional in providers.d)",
                "repository (optional in providers.d)",
                "authority_instance_id",
                "executable",
                "executable_digest",
                "antigravity_home",
                "credential_ref",
                "model",
                "effort",
                "max_attempts",
                "max_attempt_ms",
                "max_input_tokens",
                "max_output_tokens",
                "max_stream_bytes",
                "max_result_bytes",
                "max_request_bytes",
                "result_schema (optional; derived from AFL IR when omitted)",
                "readonly_workspace (required when a call selects mediated workspace tools)",
                "max_readonly_turns (optional; 1..=32, default 8)",
                "artifact_directory (optional)",
            ],
            "enrolled_profiles": profiles,
        }));
    }

    if filter.is_none() || filter == Some(CODEX_SUBSCRIPTION_BACKEND) {
        let profiles: Vec<Value> = enrolled
            .iter()
            .filter(|p| p.backend == CODEX_SUBSCRIPTION_BACKEND)
            .map(|p| {
                json!({
                    "name": p.name,
                    "scope": if p.user_local { "local" } else { "system" },
                    "executable": p.executable,
                    "home": p.home,
                    "readonly_workspace": p.readonly_workspace,
                    "credential_ref": p.credential_ref,
                    "allowed_models": p.allowed_models,
                })
            })
            .collect();
        backends.push(json!({
            "backend": CODEX_SUBSCRIPTION_BACKEND,
            "endpoint": "codex-cli",
            "host_admission_table": "execution.codex_subscriptions.<alias> (note plural!)",
            "profile_schema": PROFILE_SCHEMA,
            "workspace_modes": {
                "none": {
                    "afl_syntax": "read_only: true with tools omitted or []",
                    "sandbox": "--sandbox read-only (empty scratch dir, features.shell_tool=false)",
                    "allowed_item_types": ["reasoning", "agent_message"],
                },
                "readonly": {
                    "afl_syntax": "Select afl.tools/1, declare workspace_access: readonly and accepts, and choose versioned workspace operations at agent.run.",
                    "sandbox": "--sandbox read-only (empty scratch dir, features.shell_tool=false)",
                    "allowed_item_types": ["reasoning", "agent_message", "tool_call"],
                    "rejected_item_types": ["command_execution", "file_read", "grep", "search", "file_change", "patch", "mcp_tool_call", "web_search"],
                    "note": "AF mediates only the workspace operations selected at the call. Filesystem mounts grant no native tool authority.",
                },
                "readwrite": {
                    "afl_syntax": "Select afl.tools/1, declare read_only: false and accepts: [exec.run@1, git.apply_patch@1], and choose both at agent.run.",
                    "requires": "host-admitted codex_implementer (or implementer) configuration",
                },
            },
            "supported_efforts": ["low", "medium", "high", "xhigh"],
            "host_admission_keys": [
                "pin_digest (optional in providers.d)",
                "repository (optional in providers.d)",
                "authority_instance_id",
                "executable",
                "executable_digest",
                "code_mode_host_digest (required for filesystem-tool calls; auto-pinned by enroll-provider)",
                "codex_home",
                "credential_ref",
                "model",
                "effort",
                "max_attempts",
                "max_attempt_ms",
                "max_input_tokens",
                "max_output_tokens",
                "max_stream_bytes",
                "max_result_bytes",
                "max_request_bytes",
                "result_schema (optional; derived from AFL IR when omitted)",
                "readonly_workspace (required when a call selects mediated workspace tools)",
                "max_readonly_turns (optional; 1..=32, default 8)",
                "artifact_directory (optional)",
                "implementer / codex_implementer (optional)",
            ],
            "enrolled_profiles": profiles,
        }));
    }

    if filter.is_none() || filter == Some(CLAUDE_SUBSCRIPTION_BACKEND) {
        let profiles: Vec<Value> = enrolled
            .iter()
            .filter(|p| p.backend == CLAUDE_SUBSCRIPTION_BACKEND)
            .map(|p| {
                json!({
                    "name": p.name,
                    "scope": if p.user_local { "local" } else { "system" },
                    "executable": p.executable,
                    "home": p.home,
                    "readonly_workspace": p.readonly_workspace,
                    "credential_ref": p.credential_ref,
                    "allowed_models": p.allowed_models,
                })
            })
            .collect();
        backends.push(json!({
            "backend": CLAUDE_SUBSCRIPTION_BACKEND,
            "endpoint": "claude-cli",
            "host_admission_table": "execution.claude_subscriptions.<alias>",
            "profile_schema": PROFILE_SCHEMA,
            "workspace_modes": {
                "none": {
                    "afl_syntax": "read_only: true with tools omitted or []",
                },
                "readonly": {
                    "afl_syntax": "Select afl.tools/1, declare workspace_access: readonly and accepts, and choose versioned workspace operations at agent.run.",
                    "note": "AF mediates only the workspace operations selected at the call. Filesystem mounts grant no native tool authority.",
                },
                "readwrite": {
                    "afl_syntax": "Select afl.tools/1, declare read_only: false and accepts: [exec.run@1, git.apply_patch@1], and choose both at agent.run.",
                    "requires": "host-admitted implementer configuration",
                },
            },
            "supported_efforts": ["low", "medium", "high", "max"],
            "host_admission_keys": [
                "pin_digest (optional in providers.d)",
                "repository (optional in providers.d)",
                "authority_instance_id",
                "executable",
                "executable_digest",
                "claude_config_dir",
                "credential_ref",
                "model",
                "effort",
                "max_attempts",
                "max_attempt_ms",
                "max_input_tokens",
                "max_output_tokens",
                "max_stream_bytes",
                "max_result_bytes",
                "max_request_bytes",
                "result_schema (optional; derived from AFL IR when omitted)",
                "readonly_workspace (required when a call selects mediated workspace tools)",
                "max_readonly_turns (optional; 1..=32, default 8)",
                "artifact_directory (optional)",
                "implementer (optional)",
            ],
            "enrolled_profiles": profiles,
        }));
    }

    let doc = json!({
        "schema": "afl/provider-info@1",
        "backends": backends,
    });
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
        );
    } else {
        for b in &backends {
            println!(
                "=== {} ({}) ===",
                b["backend"].as_str().unwrap_or("-"),
                b["endpoint"].as_str().unwrap_or("-")
            );
            println!(
                "  host table: {}",
                b["host_admission_table"].as_str().unwrap_or("-")
            );
            if let Some(actions) = b["valid_permission_grant_actions"].as_array() {
                let list: Vec<&str> = actions.iter().filter_map(Value::as_str).collect();
                println!("  agy grant actions: {}", list.join(", "));
            }
            println!(
                "  enrolled profiles: {}",
                b["enrolled_profiles"].as_array().map_or(0, Vec::len)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_toml(schema: &str, max_readonly_turns: Option<usize>) -> String {
        let mut body = format!(
            r#"schema = "{schema}"
name = "fixture-codex"
backend = "codex-subscription"
authority_instance_id = "local-codex"
executable = "/usr/bin/true"
executable_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000"
home = "/tmp/codex-home"
"#
        );
        if let Some(turns) = max_readonly_turns {
            body.push_str(&format!("max_readonly_turns = {turns}\n"));
        }
        body
    }

    #[test]
    fn profile_schema_v2_round_trip_rejects_v1_and_validates_max_readonly_turns_eagerly() {
        assert_eq!(PROFILE_SCHEMA, "af/provider-profile@2");

        // 1. Valid @2 profile with max_readonly_turns = 16 and with omitted field loads cleanly.
        let dir = tempfile::tempdir().unwrap();
        let ok_16 = dir.path().join("codex-16.toml");
        fs::write(&ok_16, profile_toml(PROFILE_SCHEMA, Some(16))).unwrap();
        fs::set_permissions(&ok_16, fs::Permissions::from_mode(0o600)).unwrap();
        let ok_default = dir.path().join("codex-default.toml");
        fs::write(&ok_default, profile_toml(PROFILE_SCHEMA, None)).unwrap();
        fs::set_permissions(&ok_default, fs::Permissions::from_mode(0o600)).unwrap();

        let loaded = load_profiles_from_dir(dir.path(), true).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].schema, "af/provider-profile@2");
        assert_eq!(loaded[0].max_readonly_turns, Some(16));
        assert_eq!(loaded[1].max_readonly_turns, None);

        // 2. Legacy @1 profile fails closed under ADR-0145.
        let v1_dir = tempfile::tempdir().unwrap();
        let v1_path = v1_dir.path().join("legacy.toml");
        fs::write(&v1_path, profile_toml("af/provider-profile@1", None)).unwrap();
        fs::set_permissions(&v1_path, fs::Permissions::from_mode(0o600)).unwrap();
        let v1_err = load_profiles_from_dir(v1_dir.path(), true).unwrap_err();
        assert!(
            v1_err.message.contains("unsupported schema")
                && v1_err.message.contains("af/provider-profile@1")
                && v1_err.message.contains("af/provider-profile@2"),
            "{}",
            v1_err.message
        );

        // 3. Out-of-range max_readonly_turns (0 and 33) fails eagerly at load time.
        for bad_turns in [0usize, 33usize, 999usize] {
            let bad_dir = tempfile::tempdir().unwrap();
            let bad_path = bad_dir.path().join("bad.toml");
            fs::write(&bad_path, profile_toml(PROFILE_SCHEMA, Some(bad_turns))).unwrap();
            fs::set_permissions(&bad_path, fs::Permissions::from_mode(0o600)).unwrap();
            let err = load_profiles_from_dir(bad_dir.path(), true).unwrap_err();
            assert!(
                err.message.contains("invalid max_readonly_turns"),
                "bad_turns={bad_turns} err={}",
                err.message
            );
        }
    }

    #[test]
    fn claude_profile_codex_helper_pinning_and_implementer_alias() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Claude subscription profile loads under af/provider-profile@2 and maps allow_user_home.
        let claude_bin = dir.path().join("claude");
        fs::write(&claude_bin, b"#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&claude_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let claude_bin = claude_bin.canonicalize().unwrap();
        let claude_digest = digest(&fs::read(&claude_bin).unwrap());
        let claude_home = dir.path().join("claude-home");
        fs::create_dir(&claude_home).unwrap();
        fs::set_permissions(&claude_home, fs::Permissions::from_mode(0o700)).unwrap();
        let claude_home = claude_home.canonicalize().unwrap();

        let profiles_dir = dir.path().join("providers.d");
        fs::create_dir(&profiles_dir).unwrap();
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let claude_prof = profiles_dir.join("claude.toml");
        fs::write(
            &claude_prof,
            format!(
                r#"schema = "{PROFILE_SCHEMA}"
name = "claude-local"
backend = "claude-subscription"
authority_instance_id = "local-claude"
executable = "{}"
executable_digest = "{claude_digest}"
home = "{}"
"#,
                claude_bin.display(),
                claude_home.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&claude_prof, fs::Permissions::from_mode(0o600)).unwrap();

        let loaded = load_profiles_from_dir(&profiles_dir, true).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].backend, CLAUDE_SUBSCRIPTION_BACKEND);
        let env_provider: crate::lang::config::Provider = toml::from_str(
            r#"backend = "claude-subscription"
endpoint = "claude-cli"
credential_ref = "claude-local"
model = "claude-opus-5-6"
reasoning_effort = "low"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"#,
        )
        .unwrap();
        let cfg = loaded[0].to_claude_subscription(&env_provider, None, true);
        assert!(cfg.allow_user_home);
        assert_eq!(cfg.claude_config_dir, claude_home);

        // 2. Codex companion helper inspection pins exact SHA-256 digest and rejects missing/symlinked helper.
        let codex_dir = dir.path().join("codex-bin");
        fs::create_dir(&codex_dir).unwrap();
        fs::set_permissions(&codex_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let codex_bin = codex_dir.join("codex");
        fs::write(&codex_bin, b"#!/bin/sh\necho codex\n").unwrap();
        fs::set_permissions(&codex_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let codex_bin = codex_bin.canonicalize().unwrap();

        let missing_err =
            codex_subscription::inspect_codex_code_mode_host(&codex_bin, false).unwrap_err();
        assert!(
            missing_err.contains("E_HELPER_BINARY_MISSING"),
            "{missing_err}"
        );

        let helper_bin = codex_dir.join("codex-code-mode-host");
        fs::write(&helper_bin, b"#!/bin/sh\necho helper\n").unwrap();
        fs::set_permissions(&helper_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let (helper_path, helper_digest) =
            codex_subscription::inspect_codex_code_mode_host(&codex_bin, false).unwrap();
        assert_eq!(helper_path, helper_bin.canonicalize().unwrap());
        codex_subscription::verify_codex_code_mode_host_for(
            &codex_bin,
            Some(&helper_digest),
            false,
        )
        .unwrap();
        let bad_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let mismatch = codex_subscription::verify_codex_code_mode_host_for(
            &codex_bin,
            Some(bad_digest),
            false,
        )
        .unwrap_err();
        assert!(
            mismatch.contains("SHA-256 digest mismatch") && mismatch.contains(&helper_digest),
            "{mismatch}"
        );

        // 3. Codex subscription config accepts unified `implementer` alias alongside `codex_implementer`.
        let artifacts = dir.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let parsed: codex_subscription::Configuration = toml::from_str(&format!(
            r#"authority_instance_id = "host-codex"
executable = "{}"
executable_digest = "{claude_digest}"
codex_home = "{}"
credential_ref = "codex-personal"
model = "gpt-6.3-astra"
effort = "medium"
max_attempts = 4
max_attempt_ms = 600000
max_input_tokens = 100000
max_output_tokens = 16000
max_stream_bytes = 1048576
max_result_bytes = 65536
implementer = {{ artifact_directory = "{}" }}
"#,
            codex_bin.display(),
            claude_home.display(),
            artifacts.display()
        ))
        .unwrap();
        assert!(parsed.codex_implementer.is_some());
    }
}
