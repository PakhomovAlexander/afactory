//! Host-admitted Antigravity (`agy`) CLI provider for AFL (read-only and implementer roles).

use std::{
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    pool::ANTIGRAVITY_BACKEND,
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::{EffectRequest, MemoryScopeKey},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    AGENT, LoadedPin, LocalGit, Result,
    codex_subscription::{bounded_subscription_attempts, exec_turn_failure_diagnostic},
    context, digest, implementer, messages, refused,
};
use crate::lang::{
    config::Provider,
    lifecycle::{execution::verify_executable_file, host, host_failure, io_failure, local_git},
};

const ZERO_TOOL_DIRECTIVE: &str = "\
[AF SYSTEM DIRECTIVE: You are running in a strict read-only zero-tool AFL turn. \
Do NOT call any tools, file readers, shell commands, web searches, MCP servers, or subagents. \
All required context and inputs are already provided below. \
Respond in ONE direct turn with ONLY a valid JSON object matching the required output schema.]";

pub(crate) const VALID_GRANT_ACTIONS: &[&str] = &[
    "read_file",
    "write_file",
    "command",
    "mcp",
    "read_url",
    "execute_url",
];

/// Check that an Antigravity model ID carrying an embedded effort suffix (such as
/// `gemini-4-neon-medium` or `claude-opus-5-5-high`) does not conflict with `--effort`.
pub(crate) fn check_model_effort_pairing(
    model: &str,
    effort: &str,
) -> std::result::Result<(), String> {
    for suffix in ["xhigh", "medium", "high", "low", "max"] {
        if model.ends_with(&format!("-{suffix}")) && effort != suffix {
            return Err(format!(
                "Antigravity model `{model}` encodes effort `{suffix}`, which conflicts with reasoning_effort `{effort}`; set reasoning_effort = \"{suffix}\" or pick the matching model variant"
            ));
        }
    }
    Ok(())
}

fn first_schema_error(validator: &jsonschema::Validator, value: &Value) -> Option<String> {
    super::format_schema_violation(validator, value)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) pin_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) repository: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(in crate::lang::lifecycle) allowed_repositories: std::collections::BTreeSet<String>,
    pub(in crate::lang::lifecycle) authority_instance_id: String,
    pub(in crate::lang::lifecycle) executable: PathBuf,
    pub(in crate::lang::lifecycle) executable_digest: String,
    pub(in crate::lang::lifecycle) antigravity_home: PathBuf,
    pub(in crate::lang::lifecycle) credential_ref: String,
    pub(in crate::lang::lifecycle) model: String,
    pub(in crate::lang::lifecycle) effort: String,
    pub(in crate::lang::lifecycle) max_attempts: usize,
    pub(in crate::lang::lifecycle) max_attempt_ms: u64,
    pub(in crate::lang::lifecycle) max_input_tokens: u64,
    pub(in crate::lang::lifecycle) max_output_tokens: u64,
    pub(in crate::lang::lifecycle) max_stream_bytes: usize,
    pub(in crate::lang::lifecycle) max_result_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) result_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) artifact_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) readonly_workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) max_readonly_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) max_request_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) implementer: Option<implementer::Configuration>,
    /// True only when instantiated from an authorized user-local `~/.config/af/providers.d` profile.
    #[serde(skip)]
    pub(in crate::lang::lifecycle) allow_user_home: bool,
}

impl Configuration {
    pub(in crate::lang::lifecycle) fn declaration(
        &self,
        id: &str,
        run: &RunContext,
        pin: &LoadedPin,
        repository: Option<&local_git::Configuration>,
    ) -> Result<OperationPin> {
        let settings = settings(id, pin)?;
        af_runner::models::check_static(
            af_runner_antigravity::PROVIDER.authority,
            &settings.model,
            Some(&settings.reasoning_effort),
        )
        .map_err(|err| {
            refused(format!(
                "invalid AFL Antigravity model `{}` or reasoning effort `{}` for provider `{id}`: {:?}",
                settings.model, settings.reasoning_effort, err.rule
            ))
        })?;
        check_model_effort_pairing(&settings.model, &settings.reasoning_effort).map_err(refused)?;
        let pin_matches = self
            .pin_digest
            .as_deref()
            .is_none_or(|pinned| pinned == run.pin_digest);
        let repo_matches = self
            .repository
            .as_deref()
            .is_none_or(|repo| repo == run.repository)
            && (self.allowed_repositories.is_empty()
                || self.allowed_repositories.contains(&run.repository));
        let cred_matches =
            self.credential_ref == "*" || self.credential_ref == settings.credential_ref;
        let mut mismatches = Vec::new();
        if pin.unsafe_local && !self.allow_user_home {
            mismatches.push("unsafe_local_without_user_profile");
        }
        if !pin_matches {
            mismatches.push("pin_digest");
        }
        if !repo_matches {
            mismatches.push("repository");
        }
        if self.model != settings.model {
            mismatches.push("model");
        }
        if self.effort != settings.reasoning_effort {
            mismatches.push("effort");
        }
        if !cred_matches {
            mismatches.push("credential_ref");
        }
        if self.authority_instance_id.is_empty() {
            mismatches.push("authority_instance_id");
        }
        if !mismatches.is_empty() {
            return Err(refused(format!(
                "AFL Antigravity route differs from the admitted Pin or scope (provider `{id}`, mismatched: {})",
                mismatches.join(", ")
            )));
        }
        if let Some(directory) = &self.artifact_directory {
            context::check_artifact_directory(directory)?;
        }
        if let Some(turns) = self.max_readonly_turns {
            super::readonly_workspace::effective_turns(Some(turns))?;
        }
        let requires_readonly_workspace = pin.program.ir().opcodes.iter().any(|op| {
            op.op == "call"
                && op.operands["harness"] == "afl-harness@1"
                && super::alias(&op.operands["args"]["provider"]) == Some(id)
                && op.operands["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
                && op.operands.get("workspace_access").and_then(Value::as_str) == Some("readonly")
        });
        if requires_readonly_workspace && self.readonly_workspace.is_none() {
            return Err(refused(format!(
                "AFL Antigravity provider `{id}` declares `workspace_access: readonly`, but no readonly_workspace is configured (pass `--workspace <DIR>` to `af lang run` or set `readonly_workspace` in host admission / providers.d)"
            )));
        }
        if let Some(limit) = self.max_request_bytes
            && !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024).contains(&limit)
        {
            return Err(refused("invalid AFL Antigravity limits"));
        }
        if !pin
            .trust
            .allows_workflow_operation(&run.workflow, &run.repository, AGENT)
            .map_err(refused)?
        {
            return Err(refused(
                "AFL Antigravity route is outside the signed workflow scope",
            ));
        }
        pin.trust
            .check_execution_operation(AGENT)
            .map_err(refused)?;
        let per_turn = self
            .max_input_tokens
            .checked_add(self.max_output_tokens)
            .ok_or_else(|| refused("invalid AFL Antigravity token ceiling"))?;
        let turns = if self.implementer.is_some() {
            implementer::TURNS
        } else if requires_readonly_workspace {
            super::readonly_workspace::effective_turns(self.max_readonly_turns)? as u64
        } else {
            1
        };
        let ceiling = per_turn
            .checked_mul(turns)
            .filter(|tokens| i64::try_from(*tokens).is_ok())
            .ok_or_else(|| refused("invalid AFL Antigravity token ceiling"))?;
        if self.max_attempt_ms == 0
            || self.max_input_tokens == 0
            || self.max_output_tokens == 0
            || !(1..=af_process::MAX_CAPTURED_STREAM_BYTES).contains(&self.max_stream_bytes)
            || !(1..=self.max_stream_bytes).contains(&self.max_result_bytes)
        {
            return Err(refused("invalid AFL Antigravity limits"));
        }
        let count = bounded_subscription_attempts(
            &pin.program.ir().opcodes,
            id,
            "AFL Antigravity",
            self.max_attempt_ms,
            self.implementer.is_some(),
        )?;
        if !(1..=self.max_attempts).contains(&count) {
            return Err(refused(format!(
                "AFL Antigravity route `{id}` requires {count} static attempt(s), which exceeds the admitted attempt count (max_attempts = {})",
                self.max_attempts
            )));
        }
        let adapter_digest = if let Some(implementer) = &self.implementer {
            implementer.admit_model(settings)?;
            let repository =
                repository.ok_or_else(|| refused("missing AFL implementer repository"))?;
            digest(
                &serde_json::to_vec(&("afl/antigravity-implementer@1", self, repository))
                    .map_err(refused)?,
            )
        } else {
            digest(&serde_json::to_vec(&("afl/antigravity@1", self)).map_err(refused)?)
        };
        Ok(OperationPin {
            adapter_digest,
            authority_instance_id: self.authority_instance_id.clone(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: ceiling,
            },
        })
    }

    pub(in crate::lang::lifecycle) fn adapter<'a>(
        &self,
        id: &'a str,
        pin: &LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<Antigravity<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = match &self.result_schema {
            Some(explicit) => Some(
                jsonschema::validator_for(explicit)
                    .map_err(|_| refused("invalid AFL Antigravity result schema"))?,
            ),
            None => None,
        };
        Ok(Antigravity {
            id,
            config: self.clone(),
            local_git,
            schema,
            live_grant: None,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        if self.allow_user_home {
            verify_user_executable_file(&self.executable, &self.executable_digest)?;
            let metadata = fs::symlink_metadata(&self.antigravity_home).map_err(|error| {
                let message = format!(
                    "checking Antigravity home `{}`: {error}",
                    self.antigravity_home.display()
                );
                host_failure(error, message)
            })?;
            let expected_uid = nix::unistd::geteuid().as_raw();
            let mode = metadata.mode() & 0o7777;
            if !self.antigravity_home.is_absolute()
                || host::canonicalize(&self.antigravity_home).map_err(io_failure)?
                    != self.antigravity_home
                || !metadata.is_dir()
                || metadata.mode() & 0o077 != 0
                || metadata.uid() != expected_uid
            {
                return Err(refused(format!(
                    "AFL Antigravity requires an account-owned private Antigravity home: `{}` has uid {} and mode {:04o} (expected canonical directory owned by uid {} with mode 0700)",
                    self.antigravity_home.display(),
                    metadata.uid(),
                    mode,
                    expected_uid
                )));
            }
        } else {
            verify_executable_file(&self.executable, &self.executable_digest)?;
            crate::lang::lifecycle::host::require_private_user_dir(
                &self.antigravity_home,
                "AFL Antigravity home",
            )?;
        }
        if let Some(workspace) = &self.readonly_workspace {
            verify_readonly_workspace(workspace, self.allow_user_home)?;
        }
        if let Some(turns) = self.max_readonly_turns {
            super::readonly_workspace::effective_turns(Some(turns))?;
        }
        Ok(())
    }
}

pub(in crate::lang::lifecycle) fn verify_readonly_workspace(
    workspace: &Path,
    allow_user_home: bool,
) -> Result<()> {
    if !workspace.is_absolute() {
        return Err(refused(format!(
            "readonly_workspace `{}` must be an absolute path",
            workspace.display()
        )));
    }
    let canonical = host::canonicalize(workspace).map_err(|error| {
        let message = format!(
            "checking readonly_workspace `{}`: {error}",
            workspace.display()
        );
        host_failure(error, message)
    })?;
    if canonical != workspace {
        return Err(refused(format!(
            "readonly_workspace `{}` must be canonical (resolved to `{}`)",
            workspace.display(),
            canonical.display()
        )));
    }
    let metadata = fs::symlink_metadata(&canonical).map_err(io_failure)?;
    if !metadata.is_dir() {
        return Err(refused(format!(
            "readonly_workspace `{}` is not a directory",
            canonical.display()
        )));
    }
    if !allow_user_home {
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(&canonical)?;
        #[cfg(test)]
        if let Some(parent) = canonical.parent() {
            let parent_meta = fs::symlink_metadata(parent).map_err(refused)?;
            if parent_meta.mode() & 0o022 != 0 && parent_meta.mode() & 0o1000 == 0 {
                return Err(refused(format!(
                    "host readonly_workspace parent `{}` has mode {:04o}; must not be group/world-writable",
                    parent.display(),
                    parent_meta.mode() & 0o7777
                )));
            }
        }
        let mode = metadata.mode() & 0o7777;
        if metadata.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "host readonly_workspace `{}` has mode {:04o}; must not be group/world-writable",
                canonical.display(),
                mode
            )));
        }
        let euid = nix::unistd::geteuid().as_raw();
        if !cfg!(test) && metadata.uid() != 0 && metadata.uid() != euid {
            return Err(refused(format!(
                "host readonly_workspace `{}` is owned by uid {}, expected uid 0 or {euid}",
                canonical.display(),
                metadata.uid()
            )));
        }
    }
    Ok(())
}

pub(in crate::lang::lifecycle) fn verify_user_executable_file(
    path: &Path,
    expected_digest: &str,
) -> Result<()> {
    let not_canonical = || {
        refused(format!(
            "executable `{}` must be a canonical absolute path",
            path.display()
        ))
    };
    if !path.is_absolute() {
        return Err(not_canonical());
    }
    let canonical = host::canonicalize(path).map_err(|error| {
        let message = format!("checking executable `{}`: {error}", path.display());
        host_failure(error, message)
    })?;
    if canonical != path {
        return Err(not_canonical());
    }
    let mut file = crate::lang::lifecycle::open_regular(&canonical)?;
    if file.metadata().map_err(io_failure)?.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "executable `{}` must be a regular non-group/world-writable file",
            canonical.display()
        )));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io_failure)?;
    let actual = digest(&bytes);
    if actual != expected_digest {
        return Err(refused(format!(
            "executable `{}` digest mismatch: expected `{expected_digest}`, found `{actual}` (re-run `af worker enroll-provider` if you intentionally upgraded the CLI)",
            canonical.display()
        )));
    }
    Ok(())
}

fn settings<'a>(id: &str, pin: &'a LoadedPin) -> Result<&'a Provider> {
    pin.environment
        .provider(id)
        .filter(|p| p.backend == ANTIGRAVITY_BACKEND)
        .ok_or_else(|| refused("AFL Antigravity route is absent from the pinned environment"))
}

pub(in crate::lang::lifecycle) struct Antigravity<'a> {
    id: &'a str,
    config: Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: Option<jsonschema::Validator>,
    live_grant: Option<super::LiveGrantBinding>,
}

impl Antigravity<'_> {
    pub(in crate::lang::lifecycle) fn with_live_grant(
        mut self,
        live_grant: Option<super::LiveGrantBinding>,
    ) -> Self {
        self.live_grant = live_grant;
        self
    }

    fn verify_live_grant(
        &self,
        call: &Call<'_>,
        preparation: &context::Preparation,
    ) -> reducer::Result<()> {
        if let Some(grant) = &self.live_grant {
            if grant.strict_token_ceiling {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_HARD_TOKEN_CEILING_UNSUPPORTED] provider `{}` (`agy` CLI) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                    self.id, grant.grant_id
                ))
                .into());
            }
            if call.pin.ceiling.tokens == 0 {
                return Err(afl_engine::storage::Error::Budget.into());
            }
            preparation.authority(grant.verify_active(call))?;
        }
        Ok(())
    }
    pub(in crate::lang::lifecycle) fn authorize(
        &self,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        let pin_ok = self
            .config
            .pin_digest
            .as_deref()
            .is_none_or(|p| p == run.pin_digest);
        let repo_ok = self
            .config
            .repository
            .as_deref()
            .is_none_or(|r| r == run.repository)
            && (self.config.allowed_repositories.is_empty()
                || self.config.allowed_repositories.contains(&run.repository));
        if !pin_ok
            || !repo_ok
            || call.provider != Some(self.id)
            || call.operation != AGENT
            || call.pin.kind != DispatchKind::Provider
            || call.placement.is_some()
            || call.timeout > Duration::from_millis(self.config.max_attempt_ms)
            || call
                .arguments
                .get("model")
                .is_some_and(|model| model != &self.config.model)
        {
            return Err(Error::PermitDenied.into());
        }
        super::require_mediated_tools(call)?;
        if !call.memory_bindings.iter().all(|binding| {
            binding.read_only
                && MemoryScopeKey::parse(&binding.scope_key).is_ok()
                && matches!(binding.kind.as_str(), "key_value" | "event_log")
        }) {
            return Err(Error::PermitDenied.into());
        }
        if let Some(implementer) = &self.config.implementer {
            implementer.authorize_scope_for_model(
                self.local_git,
                trust,
                run,
                call,
                &self.config.model,
            )?;
        } else {
            let tools_ok = if call.workspace_access == Some("readonly") {
                call.tools
                    .iter()
                    .all(super::readonly_workspace::is_supported_tool)
            } else {
                call.tools.is_empty()
            };
            if !call.read_only || !tools_ok {
                return Err(Error::PermitDenied.into());
            }
        }
        self.input_limit(call)?;
        Ok(())
    }

    fn input_limit(&self, call: &Call<'_>) -> reducer::Result<u64> {
        call.arguments["context"]["max_tokens"]
            .as_u64()
            .filter(|limit| (1..=self.config.max_input_tokens).contains(limit))
            .ok_or_else(|| afl_engine::storage::Error::Budget.into())
    }

    /// The bytes one call may send, which also bound the memory captured for it.
    pub(in super::super) fn call_request_limit(&self, call: &Call<'_>) -> reducer::Result<usize> {
        self.request_limit(self.input_limit(call)?)
    }

    fn request_limit(&self, input_limit: u64) -> reducer::Result<usize> {
        let token_byte_bound =
            usize::try_from(input_limit.saturating_mul(super::MAX_BYTES_PER_INPUT_TOKEN))
                .map_err(|_| Error::InvalidArguments)?;
        Ok(match self.config.max_request_bytes {
            Some(limit) => limit.min(token_byte_bound),
            None => usize::try_from(input_limit).map_err(|_| Error::InvalidArguments)?,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_cli_turn(
        &self,
        call: &Call<'_>,
        arguments: &Value,
        deadline: Instant,
        input_limit: u64,
        request_limit: usize,
        schema_override: Option<&Value>,
        preparation: &context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let config = &self.config;
        self.verify_live_grant(call, preparation)?;
        let mut prompt = messages(arguments, false)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let allow_filesystem = arguments
            .get("context")
            .and_then(|ctx| ctx.get("filesystem"))
            .is_some();
        if config.implementer.is_none()
            && !allow_filesystem
            && call.read_only
            && (call.tools.is_empty() || call.workspace_access == Some("readonly"))
        {
            prompt = format!("{ZERO_TOOL_DIRECTIVE}\n\n{prompt}");
        }
        let derived_schema = match (schema_override, &config.result_schema) {
            (Some(_), _) | (None, Some(_)) => None,
            (None, None) => Some(super::json_schema_from_ir_type(call.result_type).map_err(
                |msg| {
                    Error::AgentDiagnostic(format!(
                        "[E_SCHEMA_MISMATCH] cannot derive provider JSON Schema for `{}`: {msg}",
                        self.id
                    ))
                },
            )?),
        };
        let active_schema = schema_override
            .or(config.result_schema.as_ref())
            .or(derived_schema.as_ref())
            .ok_or(Error::InvalidDeclaration)?;
        let schema = serde_json::to_vec(active_schema)?;
        let total_request_bytes = prompt.len().saturating_add(schema.len());
        if total_request_bytes > request_limit {
            return Err(context::not_dispatched(Error::AgentDiagnostic(format!(
                "[E_PROMPT_TOO_LARGE] provider `{}` prompt+schema ({total_request_bytes} bytes) exceeded request_limit ({request_limit} bytes)",
                self.id
            ))));
        }
        if af_telemetry::redact::prompt_carries_auth_material(&prompt) {
            return Err(context::not_dispatched(Error::AgentDiagnostic(format!(
                "[E_REDACT_AUTH_MATERIAL] provider `{}` prompt matched auth-material redaction filter (content redacted)",
                self.id
            ))));
        }
        // The installed CLI owns credentials. AF never opens or copies its auth store.
        config
            .verify_installation()
            .map_err(|error| context::not_dispatched(crate::lang::lifecycle::failure(error)))?;
        let scratch = tempfile::tempdir_in(&config.antigravity_home)
            .map_err(|_| Error::ConfinementUnavailable)?;
        let home_dir = resolve_attempt_home(&config.antigravity_home, scratch.path())
            .ok_or(Error::ConfinementUnavailable)?;
        let settings_path = scratch.path().join("settings.json");
        let settings_json = if allow_filesystem {
            json!({
                "permissions": {
                    "allow": [
                        "read_file(*)",
                        "command(*)"
                    ],
                    "deny": [
                        "write_file(*)",
                        "mcp(*)",
                        "read_url(*)",
                        "execute_url(*)"
                    ]
                }
            })
        } else {
            // Provider CLI turns without explicit filesystem mounts execute with all native CLI
            // tools denied; readonly workspace inspection is mediated strictly in-process by
            // `readonly_workspace`.
            json!({
                "permissions": {
                    "allow": [],
                    "deny": [
                        "command(*)",
                        "read_file(*)",
                        "write_file(*)",
                        "mcp(*)",
                        "read_url(*)",
                        "execute_url(*)"
                    ]
                }
            })
        };
        fs::write(&settings_path, settings_json.to_string())
            .map_err(|_| Error::ConfinementUnavailable)?;
        let schema_path = scratch.path().join("schema.json");
        fs::write(&schema_path, &schema).map_err(|_| Error::ConfinementUnavailable)?;

        let mut stdin_bytes = serde_json::to_vec(&json!({
            "event": "user",
            "message": { "content": prompt }
        }))?;
        stdin_bytes.push(b'\n');

        let workspace = super::filesystem::materialize(
            arguments,
            config.artifact_directory.as_deref(),
            self.local_git.as_ref(),
            deadline,
            call.cancellation,
        )?;
        preparation.finish();
        let mut _confined_guard = None;
        let mut command = if let Some(ws) = &workspace {
            // Private per-attempt writable HOME/.gemini/antigravity-cli; NEVER mount arbitrary
            // directories recursively from antigravity_home (which could contain nested credentials).
            // Admit ONLY an explicit minimal set of verified non-symlink, non-secret top-level files.
            let ephemeral_home = scratch.path().join("confined_home");
            let ephemeral_agy = ephemeral_home.join(".gemini").join("antigravity-cli");
            fs::create_dir_all(&ephemeral_agy).map_err(|_| Error::ConfinementUnavailable)?;
            let mut ro_bind_mappings = Vec::new();
            let mut real_bearer_token = None;
            let mut host_secret_path = config.antigravity_home.clone();
            if let Ok(entries) = fs::read_dir(&config.antigravity_home) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    let lower = name_str.to_ascii_lowercase();
                    let src = entry.path();
                    if lower.contains("auth")
                        || lower.contains("token")
                        || lower.contains("cred")
                        || lower.contains("oauth")
                        || lower.contains("secret")
                        || lower.contains("key")
                    {
                        if src.is_file() {
                            host_secret_path = src.clone();
                            if real_bearer_token.is_none() {
                                real_bearer_token = fs::read_to_string(&src)
                                    .ok()
                                    .and_then(|s| {
                                        serde_json::from_str::<serde_json::Value>(&s).ok()
                                    })
                                    .and_then(|v| {
                                        v.get("access_token")
                                            .or_else(|| v.get("token"))
                                            .and_then(|t| t.as_str())
                                            .map(ToOwned::to_owned)
                                    });
                            }
                        }
                        continue;
                    }
                    // Never copy host config.toml/preferences.json into the sandbox (they may
                    // contain embedded provider credentials or auth headers); all required
                    // model/effort settings are passed explicitly on the CLI.
                }
            }
            let placeholder_token = super::filesystem::generate_attempt_broker_token()?;
            let redacted_auth_src = scratch.path().join("redacted-agy-auth.json");
            fs::write(
                &redacted_auth_src,
                serde_json::json!({
                    "access_token": placeholder_token,
                    "token": placeholder_token,
                })
                .to_string(),
            )
            .map_err(|_| Error::ConfinementUnavailable)?;
            let dst_auth = ephemeral_agy.join("auth.json");
            fs::write(&dst_auth, b"").map_err(|_| Error::ConfinementUnavailable)?;
            ro_bind_mappings.push((redacted_auth_src, dst_auth));
            let rw_binds = [ephemeral_home.as_path()];
            let placeholder_os = std::ffi::OsString::from(&placeholder_token);
            let env_vars = [
                ("HOME", ephemeral_home.as_os_str()),
                ("GEMINI_API_KEY", placeholder_os.as_os_str()),
                ("GOOGLE_API_KEY", placeholder_os.as_os_str()),
            ];
            let confinement = super::filesystem::NativeCliConfinement {
                ro_binds: &[],
                ro_bind_mappings: &ro_bind_mappings,
                rw_binds: &rw_binds,
                env_vars: &env_vars,
                allowed_egress_hosts: &[
                    "generativelanguage.googleapis.com",
                    "cloudcode-pa.googleapis.com",
                    "oauth2.googleapis.com",
                ],
                proxy_url_args: &[],
                credential_mediation: Some(super::filesystem::CredentialMediation {
                    host_secret_path: &host_secret_path,
                    placeholder_token,
                    real_bearer_token,
                    extra_upstream_headers: Vec::new(),
                    allowed_routes: &[
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::GeminiModelAction {
                                prefix: "/v1beta/models/",
                                actions: &["generateContent", "streamGenerateContent"],
                            },
                            upstream_host: "generativelanguage.googleapis.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact(
                                "/v1internal:generateContent",
                            ),
                            upstream_host: "cloudcode-pa.googleapis.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact(
                                "/v1internal:streamGenerateContent",
                            ),
                            upstream_host: "cloudcode-pa.googleapis.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact(
                                "/v1internal:loadCodeAssist",
                            ),
                            upstream_host: "cloudcode-pa.googleapis.com",
                        },
                    ],
                    max_requests: 64,
                    max_total_bytes: 32 * 1024 * 1024,
                    max_tokens: input_limit.saturating_add(config.max_output_tokens),
                }),
            };
            let confined = super::filesystem::build_native_cli_confined_command(
                &config.executable,
                ws,
                scratch.path(),
                &confinement,
                deadline,
                call.cancellation,
            )?;
            _confined_guard = Some(confined._egress_proxy);
            confined.command
        } else {
            let mut cmd = Command::new(&config.executable);
            cmd.env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &home_dir)
                .env("TMPDIR", scratch.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .current_dir(scratch.path());
            cmd
        };
        let active_schema_path = schema_path;
        let active_settings_path = settings_path;
        command
            .args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--model",
            ])
            .arg(&config.model)
            .arg("--effort")
            .arg(&config.effort)
            .arg("--json-schema")
            .arg(&active_schema_path)
            .arg("--sandbox")
            .arg("--settings")
            .arg(&active_settings_path);

        let capture = run_supervised_captured_bounded_until(
            &mut command,
            Some(stdin_bytes),
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(call.cancellation),
            config.max_stream_bytes,
        );
        let broker_usage = _confined_guard
            .as_mut()
            .map(super::filesystem::EgressAllowlistProxy::shutdown_and_usage)
            .unwrap_or_default();
        let max_attempt_tokens = input_limit.saturating_add(config.max_output_tokens);
        let transcript = Transcript::parse(&capture.stdout, &config.model, allow_filesystem);
        remove_transcripts(
            &config.antigravity_home,
            transcript.conversation_id.as_deref(),
        );

        let usage = transcript.usage.and_then(|(input, output)| {
            Some(Allowance {
                cost_microusd: 0,
                tokens: input.checked_add(output)?,
            })
        });
        let clean_turn = capture.status.as_ref().is_ok_and(|exit| exit.success())
            && !capture.truncation.is_truncated()
            && !transcript.invalid
            && transcript.init_seen
            && transcript.model_verified
            && transcript.completed;
        let confirmed_usage = if broker_usage.unknown_usage {
            // Preserve any verified cumulative spend from earlier forwarded requests while
            // returning E_TOKEN_USAGE_UNKNOWN so afl-engine records provider_failure_usage
            // and retains the unresolved Attempt reservation as the accounting floor.
            (broker_usage.total_tokens > 0).then_some(Allowance {
                cost_microusd: 0,
                tokens: broker_usage.total_tokens,
            })
        } else {
            match (
                (!capture.truncation.is_truncated() && !transcript.usage_ambiguous)
                    .then_some(usage)
                    .flatten(),
                broker_usage.total_tokens,
            ) {
                (Some(u), b) => Some(Allowance {
                    cost_microusd: 0,
                    tokens: u.tokens.max(b),
                }),
                (None, b) if b > 0 => Some(Allowance {
                    cost_microusd: 0,
                    tokens: b,
                }),
                (None, _) => None,
            }
        };
        let result: reducer::Result<Value> = (|| {
            if let Some(ws) = &workspace {
                ws.verify_integrity()?;
            }
            if broker_usage.budget_exceeded || broker_usage.total_tokens > max_attempt_tokens {
                return Err(Error::AgentDiagnostic(
                    "E_TOKEN_CEILING_EXCEEDED: mediated Antigravity broker usage exceeded the reserved Attempt ceiling"
                        .into(),
                )
                .into());
            }
            if broker_usage.unknown_usage {
                return Err(Error::AgentDiagnostic(
                    "E_TOKEN_USAGE_UNKNOWN: mediated Antigravity broker could not verify provider token usage for every forwarded request"
                        .into(),
                )
                .into());
            }
            if let Some(tool) = &transcript.disallowed_tool {
                return Err(Error::AgentDiagnostic(format!(
                    "E_DISALLOWED_TOOL: Antigravity attempted disallowed tool `{tool}` during confined filesystem execution"
                ))
                .into());
            }
            if !clean_turn
                && !transcript.init_seen
                && !transcript.completed
                && transcript.reply.is_none()
                && transcript.usage.is_none()
                && let Some(diagnostic) = exec_turn_failure_diagnostic(
                    "Antigravity",
                    &capture.status,
                    &capture.stderr,
                    None,
                )
            {
                return Err(Error::AgentDiagnostic(diagnostic).into());
            }
            if capture.truncation.is_truncated() {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_TRUNCATED] provider `{}` stream output exceeded max_stream_bytes ({})",
                    self.id, config.max_stream_bytes
                ))
                .into());
            }
            if let Some((step_idx, msg)) = &transcript.permission_denied {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_CLI_PERMISSION_DENIED] provider `{}` step {step_idx}: {msg}",
                    self.id
                ))
                .into());
            }
            if let Some((step_idx, tool)) = &transcript.attempted_tool {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_READONLY_TOOL_ATTEMPT] provider `{}` step {step_idx} attempted tool `{tool}` during a read-only zero-tool turn",
                    self.id
                ))
                .into());
            }
            if !capture.status.as_ref().is_ok_and(|exit| exit.success()) {
                let code_desc = match &capture.status {
                    Ok(status) => format!("exit status {status}"),
                    Err(err) => format!("spawn/wait error: {err:?}"),
                };
                let detail = transcript
                    .provider_error
                    .as_deref()
                    .map(str::to_owned)
                    .or_else(|| super::sanitize_cli_stderr(&capture.stderr))
                    .unwrap_or_else(|| "no stderr output".into());
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` (`agy`) failed ({code_desc}): {detail}",
                    self.id
                ))
                .into());
            }
            if !transcript.init_seen {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_MODEL_MISMATCH] provider `{}` (`agy`) produced no `init` event",
                    self.id
                ))
                .into());
            }
            if !transcript.model_verified {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_MODEL_MISMATCH] provider `{}` expected model `{}`, got `{}`",
                    self.id,
                    config.model,
                    transcript.actual_model.as_deref().unwrap_or("<missing>")
                ))
                .into());
            }
            if let Some(provider_err) = &transcript.provider_error {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` returned error: {provider_err}",
                    self.id
                ))
                .into());
            }
            if !clean_turn {
                let reason = transcript
                    .invalid_reason
                    .as_deref()
                    .unwrap_or("incomplete or malformed stream-json transcript");
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` failed: {reason}",
                    self.id
                ))
                .into());
            }
            if let Some((input, output)) = transcript.usage
                && (input > input_limit
                    || input > config.max_input_tokens
                    || output > config.max_output_tokens
                    || usage.is_none())
            {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_TOKEN_CEILING_EXCEEDED] provider `{}` observed usage (input={input}, output={output}) exceeded ceiling (input_limit={input_limit}, max_input_tokens={}, max_output_tokens={})",
                    self.id, config.max_input_tokens, config.max_output_tokens
                ))
                .into());
            }
            let reply = transcript.reply.ok_or_else(|| {
                Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` returned empty response",
                    self.id
                ))
            })?;
            if reply.len() > config.max_result_bytes {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_RESULT_TOO_LARGE] provider `{}` result ({} bytes) exceeded max_result_bytes ({})",
                    self.id,
                    reply.len(),
                    config.max_result_bytes
                ))
                .into());
            }
            let reply_json = strip_markdown_json_fence(&reply);
            let value: Value = serde_json::from_str(reply_json).map_err(|err| {
                Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` output is not valid JSON: {err}",
                    self.id
                ))
            })?;
            if af_telemetry::redact::carries_auth_material(reply.as_bytes())
                || af_telemetry::redact::looks_like_credential(&reply)
                || value_carries_auth_material(&value)
            {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_REDACT_AUTH_MATERIAL] provider `{}` output matched auth-material redaction filter (content redacted)",
                    self.id
                ))
                .into());
            }
            let schema_err = match (schema_override, &self.schema) {
                (Some(override_schema), _) => {
                    let validator = jsonschema::validator_for(override_schema)
                        .map_err(|_| Error::InvalidDeclaration)?;
                    first_schema_error(&validator, &value)
                }
                (None, Some(validator)) => first_schema_error(validator, &value),
                (None, None) => {
                    let validator = jsonschema::validator_for(active_schema)
                        .map_err(|_| Error::InvalidDeclaration)?;
                    first_schema_error(&validator, &value)
                }
            };
            if let Some(detail) = schema_err {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` output violated result_schema ({detail})",
                    self.id
                ))
                .into());
            }
            let normalized = if schema_override.is_none() {
                let wire_format = if derived_schema.is_some() {
                    super::OptionalWireFormat::BareNullable
                } else {
                    super::OptionalWireFormat::Configured
                };
                let normalized =
                    super::normalize_optional_fields(call.result_type, value, wire_format)
                        .map_err(|detail| {
                            Error::AgentDiagnostic(format!(
                                "[E_SCHEMA_MISMATCH] provider `{}` output violated result_schema ({detail})",
                                self.id
                            ))
                        })?;
                let normalized_len = serde_json::to_vec(&normalized)
                    .map_err(|_| Error::InvalidResult)?
                    .len();
                if normalized_len > config.max_result_bytes {
                    return Err(Error::AgentDiagnostic(format!(
                        "[E_RESULT_TOO_LARGE] provider `{}` normalized result ({normalized_len} bytes) exceeded max_result_bytes ({})",
                        self.id, config.max_result_bytes
                    ))
                    .into());
                }
                normalized
            } else {
                value
            };
            Ok(normalized)
        })();
        super::with_observed_usage(result, confirmed_usage)
    }
}

impl Adapter for Antigravity<'_> {
    fn uses_token_only_budget(&self) -> bool {
        true
    }

    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        self.dispatch_with_usage(call, effect)
            .map(|(value, _)| value)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        _effect: &EffectRequest,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        context::prepare_then_run(call.cancellation, |preparation| {
            super::require_mediated_tools(call)?;
            let deadline = Instant::now()
                .checked_add(call.timeout)
                .ok_or(reducer::Error::Deadline)?;
            let input_limit = self.input_limit(call)?;
            let request_limit = self.request_limit(input_limit)?;
            if let Some(implementer) = &self.config.implementer {
                let repository = self.local_git.ok_or(Error::InvalidDeclaration)?;
                return implementer.dispatch_turns(
                    repository,
                    call,
                    call.arguments.clone(),
                    deadline,
                    request_limit,
                    |arguments, schema| {
                        self.run_cli_turn(
                            call,
                            &arguments,
                            deadline,
                            input_limit,
                            request_limit,
                            schema,
                            preparation,
                        )
                    },
                );
            }
            let mut arguments = call.arguments.clone();
            context::prepare_for_subscription(
                self.id,
                self.config.artifact_directory.as_deref(),
                &mut arguments,
                request_limit,
                self.local_git.as_ref(),
            )?;
            context::append_captured_memory_snapshots_for_subscription(
                self.id,
                &mut arguments,
                &call.memory_bindings,
                &call.memory_snapshots,
                request_limit,
            )?;
            match call.workspace_access {
                Some("readonly") if !call.tools.is_empty() => {
                    if arguments
                        .get("context")
                        .and_then(|ctx| ctx.get("filesystem"))
                        .is_some()
                    {
                        return Err(Error::InvalidDeclaration.into());
                    }
                    let readonly_ws = self
                        .config
                        .readonly_workspace
                        .as_deref()
                        .ok_or(Error::InvalidDeclaration)?;
                    let derived_schema = match &self.config.result_schema {
                    Some(_) => None,
                    None => Some(super::json_schema_from_ir_type(call.result_type).map_err(
                        |msg| {
                            Error::AgentDiagnostic(format!(
                                "[E_SCHEMA_MISMATCH] cannot derive provider JSON Schema for `{}`: {msg}",
                                self.id
                            ))
                        },
                    )?),
                };
                    let result_schema = self
                        .config
                        .result_schema
                        .as_ref()
                        .or(derived_schema.as_ref())
                        .ok_or(Error::InvalidDeclaration)?;
                    let optional_wire_format = if derived_schema.is_some() {
                        super::OptionalWireFormat::BareNullable
                    } else {
                        super::OptionalWireFormat::Configured
                    };
                    let per_turn_ceiling = self
                        .config
                        .max_input_tokens
                        .checked_add(self.config.max_output_tokens)
                        .ok_or(afl_engine::storage::Error::Budget)?;
                    let max_turns = super::readonly_workspace::effective_turns(
                        self.config.max_readonly_turns,
                    )
                    .map_err(|_| Error::InvalidDeclaration)?;
                    verify_readonly_workspace(readonly_ws, self.config.allow_user_home)
                        .map_err(crate::lang::lifecycle::failure)?;
                    super::readonly_workspace::dispatch_turns_with_limit(
                        readonly_ws,
                        call,
                        arguments,
                        result_schema,
                        optional_wire_format,
                        deadline,
                        request_limit,
                        per_turn_ceiling,
                        max_turns,
                        || self.verify_live_grant(call, preparation),
                        |turn_args, schema| {
                            self.run_cli_turn(
                                call,
                                &turn_args,
                                deadline,
                                input_limit,
                                request_limit,
                                schema,
                                preparation,
                            )
                        },
                    )
                }
                None | Some("none" | "readonly") => self.run_cli_turn(
                    call,
                    &arguments,
                    deadline,
                    input_limit,
                    request_limit,
                    None,
                    preparation,
                ),
                Some(_) => Err(Error::InvalidDeclaration.into()),
            }
        })
    }
}

fn resolve_attempt_home(antigravity_home: &Path, scratch: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if antigravity_home.file_name().and_then(|n| n.to_str()) == Some("antigravity-cli")
        && let Some(gemini_dir) = antigravity_home.parent()
        && gemini_dir.file_name().and_then(|n| n.to_str()) == Some(".gemini")
        && let Some(parent_home) = gemini_dir.parent()
    {
        return Some(parent_home.to_path_buf());
    }
    let home_dir = scratch.join("home");
    let gemini_dir = home_dir.join(".gemini");
    fs::create_dir_all(&gemini_dir).ok()?;
    std::os::unix::fs::symlink(antigravity_home, gemini_dir.join("antigravity-cli")).ok()?;
    let config_subdir = antigravity_home.join("config");
    if config_subdir.is_dir() {
        let _ = std::os::unix::fs::symlink(&config_subdir, gemini_dir.join("config"));
    }
    Some(home_dir)
}

fn is_safe_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn value_carries_auth_material(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            af_telemetry::redact::carries_auth_material(text.as_bytes())
                || af_telemetry::redact::looks_like_credential(text)
        }
        Value::Array(items) => items.iter().any(value_carries_auth_material),
        Value::Object(map) => map.iter().any(|(key, item)| {
            af_telemetry::redact::carries_auth_material(key.as_bytes())
                || af_telemetry::redact::looks_like_credential(key)
                || value_carries_auth_material(item)
        }),
        _ => false,
    }
}

fn remove_transcripts(antigravity_home: &Path, conversation_id: Option<&str>) {
    let Some(id) = conversation_id.filter(|id| is_safe_conversation_id(id)) else {
        return;
    };
    let pb = antigravity_home
        .join("conversations")
        .join(format!("{id}.pb"));
    if pb.is_file() {
        let _ = fs::remove_file(&pb);
    }
    let brain = antigravity_home.join("brain").join(id);
    if brain.is_dir() {
        let _ = fs::remove_dir_all(&brain);
    }
}

#[derive(Default)]
struct Transcript {
    init_seen: bool,
    model_verified: bool,
    actual_model: Option<String>,
    attempted_tool: Option<(usize, String)>,
    permission_denied: Option<(usize, String)>,
    provider_error: Option<String>,
    invalid_reason: Option<String>,
    completed: bool,
    invalid: bool,
    usage_ambiguous: bool,
    disallowed_tool: Option<String>,
    conversation_id: Option<String>,
    usage: Option<(u64, u64)>,
    reply: Option<String>,
}

impl Transcript {
    fn parse(stdout: &[u8], expected_model: &str, allow_filesystem: bool) -> Self {
        let mut turn = Self::default();
        let mut step_counter = 0usize;
        let mut pending_tool_steps = std::collections::BTreeSet::new();
        for line in stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                turn.invalid = true;
                turn.usage_ambiguous = true;
                turn.invalid_reason
                    .get_or_insert_with(|| "non-JSON line in stream-json stdout".into());
                continue;
            };
            if let Some(id) = event.get("conversation_id").and_then(Value::as_str)
                && !id.is_empty()
            {
                turn.conversation_id = Some(id.to_owned());
            }
            match event.get("event").and_then(Value::as_str) {
                Some("init") if !turn.init_seen && !turn.completed => {
                    turn.init_seen = true;
                    match event
                        .get("init")
                        .and_then(|init| init.get("model"))
                        .and_then(Value::as_str)
                    {
                        Some(model) if !model.is_empty() && model == expected_model => {
                            turn.model_verified = true;
                            turn.actual_model = Some(model.to_owned());
                        }
                        other => {
                            turn.actual_model = other.map(str::to_owned);
                            turn.invalid = true;
                        }
                    }
                }
                Some("step_update") if !turn.completed => {
                    step_counter += 1;
                    if let Some(step) = event.get("step_update")
                        && (step.get("tool_call").is_some_and(|v| !v.is_null())
                            || step.get("tool_name").is_some_and(|v| !v.is_null()))
                    {
                        let tool_name =
                            step.get("tool_name").and_then(Value::as_str).or_else(|| {
                                step.get("tool_call")
                                    .and_then(|tc| tc.get("name"))
                                    .and_then(Value::as_str)
                            });
                        let permitted = allow_filesystem
                            && matches!(tool_name, Some("read_file" | "run_command" | "finish"));
                        if !permitted {
                            let step_index = step.get("step_index").and_then(Value::as_u64);
                            let state = step.get("state").and_then(Value::as_str);
                            let denied = state == Some("ERROR")
                                && step
                                    .pointer("/tool_info/error/message")
                                    .and_then(Value::as_str)
                                    .is_some_and(|msg| msg.contains("Permission denied"));
                            if allow_filesystem {
                                if turn.disallowed_tool.is_none() {
                                    turn.disallowed_tool =
                                        Some(tool_name.unwrap_or("unknown").to_owned());
                                }
                                turn.invalid = true;
                            }
                            match (step_index, state, denied) {
                                (Some(idx), Some("ACTIVE"), _) => {
                                    pending_tool_steps.insert(idx);
                                }
                                (Some(idx), Some("ERROR"), true) => {
                                    pending_tool_steps.remove(&idx);
                                }
                                _ => {
                                    if !allow_filesystem {
                                        if let Some(err_str) = step
                                            .get("tool_info")
                                            .and_then(|ti| ti.get("error"))
                                            .and_then(Value::as_str)
                                            .filter(|s| {
                                                s.to_ascii_lowercase().contains("permission denied")
                                            })
                                        {
                                            turn.permission_denied.get_or_insert_with(|| {
                                                (
                                                    step_counter,
                                                    af_telemetry::redact::bounded_cli_line(err_str),
                                                )
                                            });
                                        }
                                        turn.attempted_tool.get_or_insert_with(|| {
                                            (
                                                step_counter,
                                                tool_name.unwrap_or("<unknown_tool>").to_owned(),
                                            )
                                        });
                                    }
                                    turn.invalid = true;
                                }
                            }
                        }
                    }
                }
                Some("result") if !turn.completed => {
                    turn.completed = true;
                    let Some(result) = event.get("result").filter(|v| v.is_object()) else {
                        turn.invalid = true;
                        turn.usage_ambiguous = true;
                        turn.invalid_reason
                            .get_or_insert_with(|| "malformed `result` event".into());
                        continue;
                    };
                    if let Some(id) = result.get("conversation_id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        turn.conversation_id = Some(id.to_owned());
                    }
                    // Always parse trustworthy usage even on failed turns so spend is accounted.
                    turn.usage = parse_usage(result.get("usage"));
                    let status_ok = result.get("status").and_then(Value::as_str) == Some("SUCCESS");
                    let error_text = result
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let has_error = result
                        .get("error")
                        .is_some_and(|err| !err.is_null() && err.as_str() != Some(""));
                    if !status_ok || has_error {
                        let summary = error_text.unwrap_or("result status was not SUCCESS");
                        let safe =
                            if af_telemetry::redact::carries_auth_material(summary.as_bytes()) {
                                "<redacted provider error>".to_string()
                            } else {
                                summary.chars().take(240).collect()
                            };
                        turn.provider_error = Some(safe);
                        turn.invalid = true;
                        continue;
                    }
                    if let Some(structured) = result
                        .get("structured_output")
                        .filter(|value| !value.is_null())
                    {
                        match serde_json::to_string(structured) {
                            Ok(json_text) => turn.reply = Some(json_text),
                            Err(_) => {
                                turn.invalid = true;
                                turn.invalid_reason.get_or_insert_with(|| {
                                    "failed to serialize structured_output".into()
                                });
                            }
                        }
                    } else if let Some(response) = result
                        .get("response")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                    {
                        turn.reply = Some(response.to_owned());
                    } else {
                        turn.invalid = true;
                        turn.invalid_reason.get_or_insert_with(|| {
                            "result contained neither structured_output nor response".into()
                        });
                    }
                    if turn.usage.is_none() {
                        turn.invalid = true;
                        turn.invalid_reason
                            .get_or_insert_with(|| "result omitted token usage".into());
                    }
                }
                Some("result") => {
                    turn.invalid = true;
                    turn.usage_ambiguous = true;
                    turn.usage = None;
                    turn.invalid_reason
                        .get_or_insert_with(|| "duplicate `result` event".into());
                }
                other => {
                    turn.invalid = true;
                    turn.invalid_reason.get_or_insert_with(|| {
                        format!(
                            "unexpected stream-json event `{}`",
                            other.unwrap_or("<none>")
                        )
                    });
                }
            }
        }
        if !turn.init_seen || !turn.model_verified || !pending_tool_steps.is_empty() {
            turn.invalid = true;
        }
        turn
    }
}

fn strip_markdown_json_fence(reply: &str) -> &str {
    let trimmed = reply.trim();
    if let Some(rest) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        && let Some(body) = rest.strip_suffix("```")
    {
        return body.trim();
    }
    trimmed
}

fn parse_usage(value: Option<&Value>) -> Option<(u64, u64)> {
    let usage = value?.as_object()?;
    let input = usage.get("input_tokens")?.as_u64()?;
    let output = usage.get("output_tokens")?.as_u64()?;
    let thinking = match usage.get("thinking_tokens") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64()?,
    };
    let total = match usage.get("total_tokens") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64()?,
    };
    let base = input.checked_add(output)?;
    let extra_thinking = if total >= base.saturating_add(thinking) {
        thinking
    } else {
        0
    };
    let total_output = output.checked_add(extra_thinking)?;
    Some((input, total_output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_parses_structured_output_and_usage() {
        let stream = concat!(
            r#"{"event":"init","conversation_id":"conv-1","init":{"model":"gemini-4-neon-high"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step":1}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":120,"output_tokens":30,"thinking_tokens":10,"total_tokens":160}}}"#,
            "\n"
        );
        let parsed = Transcript::parse(stream.as_bytes(), "gemini-4-neon-high", false);
        assert!(!parsed.invalid && parsed.completed);
        assert_eq!(parsed.conversation_id.as_deref(), Some("conv-1"));
        assert_eq!(parsed.usage, Some((120, 40)));
        assert_eq!(parsed.reply.as_deref(), Some(r#"{"accepted":true}"#));
    }

    #[test]
    fn transcript_rejects_model_substitution_and_trailing_events() {
        let substituted = concat!(
            r#"{"event":"init","conversation_id":"conv-2","init":{"model":"gemini-4-neon-low"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n"
        );
        assert!(Transcript::parse(substituted.as_bytes(), "gemini-4-neon-high", false).invalid);

        let trailing = concat!(
            r#"{"event":"init","conversation_id":"conv-3","init":{"model":"gemini-4-neon-high"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step":2}}"#,
            "\n"
        );
        let parsed_trailing = Transcript::parse(trailing.as_bytes(), "gemini-4-neon-high", false);
        assert!(parsed_trailing.invalid);
        assert_eq!(parsed_trailing.usage, Some((10, 5)));

        // Missing init, missing model, and empty model must all be rejected.
        let missing_init = r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#;
        assert!(Transcript::parse(missing_init.as_bytes(), "gemini-4-neon-high", false).invalid);

        let missing_model = concat!(
            r#"{"event":"init","conversation_id":"conv-4","init":{}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n"
        );
        assert!(Transcript::parse(missing_model.as_bytes(), "gemini-4-neon-high", false).invalid);

        let empty_model = concat!(
            r#"{"event":"init","conversation_id":"conv-5","init":{"model":""}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n"
        );
        assert!(Transcript::parse(empty_model.as_bytes(), "gemini-4-neon-high", false).invalid);

        // Failed result with valid nonzero usage must retain reported usage for accounting.
        let failed_with_usage = concat!(
            r#"{"event":"init","conversation_id":"conv-6","init":{"model":"gemini-4-neon-high"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"ERROR","error":"quota exceeded","usage":{"input_tokens":42,"output_tokens":8,"total_tokens":50}}}"#,
            "\n"
        );
        let parsed_failed =
            Transcript::parse(failed_with_usage.as_bytes(), "gemini-4-neon-high", false);
        assert!(parsed_failed.invalid);
        assert!(!parsed_failed.usage_ambiguous);
        assert_eq!(parsed_failed.usage, Some((42, 8)));

        // Any native CLI tool call (including run_command / read_file) is always rejected.
        let cli_tool = concat!(
            r#"{"event":"init","conversation_id":"conv-7","init":{"model":"gemini-4-neon-high"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"tool_name":"run_command"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"accepted":true},"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n"
        );
        let parsed_tool = Transcript::parse(cli_tool.as_bytes(), "gemini-4-neon-high", false);
        assert!(parsed_tool.invalid);
        assert_eq!(
            parsed_tool.attempted_tool.as_ref().map(|(_, n)| n.as_str()),
            Some("run_command")
        );
    }

    #[test]
    fn antigravity_refuses_token_budgeted_grant_before_launch_and_enforces_readonly_tools_and_overbudget()
     {
        use afl_engine::storage::FrameKey;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let agy_home = dir.path().join("agy-home");
        fs::create_dir_all(&agy_home).unwrap();
        fs::set_permissions(&agy_home, fs::Permissions::from_mode(0o700)).unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("note.txt"), "hello-agy").unwrap();

        let launch_log = dir.path().join("launches.log");
        let fake_agy = dir.path().join("fake-agy");
        let mode_file = dir.path().join("mode.txt");
        let script = format!(
            "#!/bin/sh\necho launched >> {}\nmode=$(cat {})\nif [ \"$mode\" = \"overbudget\" ]; then\n  printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"c1\",\"init\":{{\"model\":\"gemini-4-neon-high\"}}}}'\n  printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"structured_output\":{{\"summary\":\"ok\"}},\"usage\":{{\"input_tokens\":50,\"output_tokens\":999}}}}}}'\n  exit 0\nfi\nif [ \"$mode\" = \"inspect_list\" ]; then\n  printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"c2\",\"init\":{{\"model\":\"gemini-4-neon-high\"}}}}'\n  printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"structured_output\":{{\"action\":\"inspect\",\"tool\":\"list_files\",\"path\":null,\"pattern\":null,\"result\":null}},\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}}}'\n  exit 0\nfi\nif [ \"$mode\" = \"inspect_read_then_finish\" ]; then\n  count=$(wc -l < {})\n  printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"c3\",\"init\":{{\"model\":\"gemini-4-neon-high\"}}}}'\n  if [ \"$count\" -eq 1 ]; then\n    printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"structured_output\":{{\"action\":\"inspect\",\"tool\":\"read_file\",\"path\":\"note.txt\",\"pattern\":null,\"result\":null}},\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}}}'\n  else\n    printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"status\":\"SUCCESS\",\"structured_output\":{{\"action\":\"finish\",\"tool\":null,\"path\":null,\"pattern\":null,\"result\":{{\"summary\":\"read ok\"}}}},\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}}}'\n  fi\n  exit 0\nfi\n",
            launch_log.display(),
            mode_file.display(),
            launch_log.display(),
        );
        fs::write(&fake_agy, &script).unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();
        let exe_digest = digest(&fs::read(&fake_agy).unwrap());

        let config = Configuration {
            pin_digest: None,
            repository: None,
            allowed_repositories: Default::default(),
            authority_instance_id: "agy-test".into(),
            executable: fs::canonicalize(&fake_agy).unwrap(),
            executable_digest: exe_digest,
            antigravity_home: fs::canonicalize(&agy_home).unwrap(),
            credential_ref: "*".into(),
            model: "gemini-4-neon-high".into(),
            effort: "high".into(),
            max_attempts: 4,
            max_attempt_ms: 30_000,
            max_input_tokens: 2000,
            max_output_tokens: 100,
            max_stream_bytes: 65_536,
            max_result_bytes: 16_384,
            result_schema: None,
            artifact_directory: None,
            readonly_workspace: Some(fs::canonicalize(&ws).unwrap()),
            max_readonly_turns: None,
            max_request_bytes: Some(65_536),
            implementer: None,
            allow_user_home: true,
        };

        let frame = FrameKey::new("fk1:agy").unwrap();
        let args = json!({"context": {"max_tokens": 2000, "include": ["inspect"], "mounts": {}}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let pin = OperationPin {
            adapter_digest: "sha256:test".into(),
            authority_instance_id: "agy-test".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 20_000,
            },
        };
        let cancel = AtomicBool::new(false);
        let effect = EffectRequest {
            key: afl_engine::storage::EffectKey {
                authority_instance_id: "a1".into(),
                effect_id: "e1".into(),
            },
            run_id: "run-1".into(),
            frame: frame.clone(),
            idempotency_key: "k1".into(),
            consumer: afl_engine::storage::ConsumerBinding {
                op_id: AGENT.into(),
                args_jcs: b"{}".to_vec(),
            },
        };

        // 1. Finite token-budgeted grant must be refused before launching CLI.
        fs::write(&mode_file, "overbudget").unwrap();
        let budgeted_adapter = Antigravity {
            id: "agy",
            config: config.clone(),
            local_git: None,
            schema: None,
            live_grant: Some(super::super::LiveGrantBinding {
                grant_id: "grant-finite".into(),
                run_id: "run-1".into(),
                repository: "local/dev".into(),
                provider_backend: ANTIGRAVITY_BACKEND.into(),
                strict_token_ceiling: true,
            }),
        };
        let empty_tools: Vec<Value> = Vec::new();
        let plain_call = Call {
            frame: &frame,
            operation: AGENT,
            provider: Some("agy"),
            arguments: &args,
            result_type: &result_type,
            read_only: true,
            tools: &empty_tools,
            workspace_access: None,
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            timeout: Duration::from_secs(10),
            pin: &pin,
            cancellation: &cancel,
        };
        let err = budgeted_adapter
            .dispatch_with_usage(&plain_call, &effect)
            .unwrap_err();
        assert!(err.to_string().contains("E_HARD_TOKEN_CEILING_UNSUPPORTED"));
        assert!(matches!(err, reducer::Error::NotDispatched(_)), "{err:?}");
        assert!(
            !launch_log.exists(),
            "CLI must not launch for token-budgeted grant"
        );

        // An inactive grant is no verdict on the call, because the owner can grant access again.
        let ungranted_adapter = Antigravity {
            id: "agy",
            config: config.clone(),
            local_git: None,
            schema: None,
            live_grant: Some(super::super::LiveGrantBinding {
                grant_id: "grant-ended".into(),
                run_id: "run-1".into(),
                repository: "local/dev".into(),
                provider_backend: ANTIGRAVITY_BACKEND.into(),
                strict_token_ceiling: false,
            }),
        };
        let err = ungranted_adapter
            .dispatch_with_usage(&plain_call, &effect)
            .unwrap_err();
        assert!(matches!(err, reducer::Error::HostUnavailable(_)), "{err:?}");
        assert!(!launch_log.exists());

        // 2. Over-budget response on non-budgeted turn is rejected with observed usage preserved.
        let adapter = Antigravity {
            id: "agy",
            config,
            local_git: None,
            schema: None,
            live_grant: None,
        };
        let err = adapter
            .dispatch_with_usage(&plain_call, &effect)
            .unwrap_err();
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(source.to_string().contains("E_TOKEN_CEILING_EXCEEDED"));
                assert_eq!(usage.tokens, 1049);
            }
            other => {
                panic!("expected ObservedProviderUsage(E_TOKEN_CEILING_EXCEEDED), got {other:?}")
            }
        }

        // 3. Readonly workspace tool allowlist: only read_file permitted -> list_files denied, read_file allowed.
        let read_only_tools = [json!({
            "operation": super::super::readonly_workspace::READ_FILE_TOOL,
            "path": "note.txt",
        })];
        let ws_call = Call {
            tools: &read_only_tools,
            workspace_access: Some("readonly"),
            ..plain_call
        };
        fs::write(&mode_file, "inspect_list").unwrap();
        let denied = adapter.dispatch_with_usage(&ws_call, &effect).unwrap_err();
        assert!(matches!(
            denied,
            reducer::Error::ObservedProviderUsage { ref source, .. }
                if matches!(**source, reducer::Error::Connector(Error::PermitDenied)) || source.to_string().contains("E_SCHEMA_MISMATCH")
        ));

        let _ = fs::remove_file(&launch_log);
        fs::write(&mode_file, "inspect_read_then_finish").unwrap();
        let (val, usage) = adapter.dispatch_with_usage(&ws_call, &effect).unwrap();
        assert_eq!(val, json!({"summary": "read ok"}));
        assert_eq!(usage.unwrap().tokens, 40);

        // Combining workspace_access: readonly with context.filesystem must fail closed before launch.
        let _ = fs::remove_file(&launch_log);
        let fs_args = json!({
            "context": {
                "max_tokens": 2000,
                "include": ["inspect"],
                "mounts": {},
                "filesystem": {"entries": {}}
            }
        });
        let mixed_call = Call {
            arguments: &fs_args,
            ..ws_call
        };
        let mixed_err = adapter
            .dispatch_with_usage(&mixed_call, &effect)
            .unwrap_err();
        assert!(matches!(
            mixed_err,
            reducer::Error::NotDispatched(source)
                if matches!(
                    &*source,
                    reducer::Error::Connector(Error::AgentDiagnostic(message))
                        if message.contains("filesystem mounts alone")
                )
        ));
        assert!(
            !launch_log.exists(),
            "CLI must not launch when workspace_access and context.filesystem are combined"
        );
    }

    #[test]
    fn transcript_allows_permission_denied_tool_attempts_and_rejects_executed_tools() {
        let denied_then_ok = concat!(
            r#"{"event":"init","conversation_id":"conv-7","init":{"model":"gemini-4-neon-low"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ERROR","step_type":"tool","tool_name":"read_file","tool_info":{"error":{"type":"TOOL_ERROR","message":"permission check failed: Permission denied for read_file."}}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"ok"},"usage":{"input_tokens":100,"output_tokens":20}}}"#,
            "\n"
        );
        let parsed = Transcript::parse(denied_then_ok.as_bytes(), "gemini-4-neon-low", false);
        assert!(!parsed.invalid);
        assert_eq!(
            parsed.reply.as_deref(),
            Some(r#"{"blockers":0,"summary":"ok"}"#)
        );

        let executed_tool = concat!(
            r#"{"event":"init","conversation_id":"conv-8","init":{"model":"gemini-4-neon-low"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"ok"},"usage":{"input_tokens":100,"output_tokens":20}}}"#,
            "\n"
        );
        assert!(Transcript::parse(executed_tool.as_bytes(), "gemini-4-neon-low", false).invalid);

        assert_eq!(
            strip_markdown_json_fence("```json\n{\"blockers\":0,\"summary\":\"ok\"}\n```"),
            "{\"blockers\":0,\"summary\":\"ok\"}"
        );
    }

    #[test]
    fn integrity_failure_preserves_confirmed_provider_usage() {
        let confirmed = Some(Allowance {
            cost_microusd: 0,
            tokens: 519,
        });
        let integrity_err: reducer::Result<Value> = Err(Error::AgentDiagnostic(
            "E_FILESYSTEM_INTEGRITY_VIOLATION: workspace modified".into(),
        )
        .into());
        match super::super::with_observed_usage(integrity_err, confirmed) {
            Err(reducer::Error::ObservedProviderUsage { source, usage }) => {
                assert_eq!(usage.tokens, 519);
                assert!(
                    source
                        .to_string()
                        .contains("E_FILESYSTEM_INTEGRITY_VIOLATION")
                );
            }
            other => panic!("expected ObservedProviderUsage, got {other:?}"),
        }
    }

    #[test]
    fn disallowed_tool_denied_by_cli_still_fails_with_e_disallowed_tool_and_preserves_usage() {
        let denied_write_then_ok = concat!(
            r#"{"event":"init","conversation_id":"conv-fs-1","init":{"model":"gemini-4-neon-low"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ERROR","step_type":"tool","tool_name":"write_file","tool_info":{"error":{"type":"TOOL_ERROR","message":"permission check failed: Permission denied for write_file."}}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"blockers":0,"summary":"ok"},"usage":{"input_tokens":100,"output_tokens":20}}}"#,
            "\n"
        );
        let parsed = Transcript::parse(denied_write_then_ok.as_bytes(), "gemini-4-neon-low", true);
        assert!(parsed.invalid);
        assert_eq!(parsed.disallowed_tool.as_deref(), Some("write_file"));
        assert_eq!(parsed.usage, Some((100, 20)));
        let confirmed = parsed.usage.map(|(i, o)| Allowance {
            cost_microusd: 0,
            tokens: i + o,
        });
        let err: reducer::Result<Value> = Err(Error::AgentDiagnostic(format!(
            "E_DISALLOWED_TOOL: Antigravity attempted disallowed tool `{}` during confined filesystem execution",
            parsed.disallowed_tool.unwrap()
        ))
        .into());
        match super::super::with_observed_usage(err, confirmed) {
            Err(reducer::Error::ObservedProviderUsage { source, usage }) => {
                assert_eq!(usage.tokens, 120);
                assert!(source.to_string().contains("E_DISALLOWED_TOOL"));
            }
            other => panic!("expected ObservedProviderUsage, got {other:?}"),
        }
    }

    #[test]
    fn antigravity_readonly_near_limit_inspect_and_oversized_mount_return_e_prompt_too_large() {
        use afl_engine::storage::FrameKey;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let agy_home = dir.path().join("agy-home");
        fs::create_dir_all(&agy_home).unwrap();
        fs::set_permissions(&agy_home, fs::Permissions::from_mode(0o700)).unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("note.txt"), "hello-agy").unwrap();
        let artifacts = dir.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();

        let fake_agy = dir.path().join("fake-agy");
        let script = "#!/bin/sh\nset -eu\ncat >/dev/null\nprintf '%s\\n' '{\"event\":\"init\",\"conversation_id\":\"c1\",\"init\":{\"model\":\"gemini-4-neon-high\"}}'\nprintf '%s\\n' '{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"structured_output\":{\"action\":\"inspect\",\"tool\":\"read_file\",\"path\":\"note.txt\",\"pattern\":null,\"result\":null},\"usage\":{\"input_tokens\":25,\"output_tokens\":15}}}'\n";
        fs::write(&fake_agy, script).unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();
        let exe_digest = digest(script.as_bytes());

        let result_type = json!({
            "kind": "record",
            "value": {"summary": {"kind": "scalar", "value": "Text"}}
        });
        let config = Configuration {
            pin_digest: None,
            repository: None,
            allowed_repositories: Default::default(),
            authority_instance_id: "agy-test".into(),
            executable: fs::canonicalize(&fake_agy).unwrap(),
            executable_digest: exe_digest,
            antigravity_home: fs::canonicalize(&agy_home).unwrap(),
            credential_ref: "*".into(),
            model: "gemini-4-neon-high".into(),
            effort: "high".into(),
            max_attempts: 4,
            max_attempt_ms: 30_000,
            max_input_tokens: 2000,
            max_output_tokens: 200,
            max_stream_bytes: 65_536,
            max_result_bytes: 16_384,
            result_schema: None,
            artifact_directory: Some(fs::canonicalize(&artifacts).unwrap()),
            readonly_workspace: Some(fs::canonicalize(&ws).unwrap()),
            max_readonly_turns: None,
            max_request_bytes: Some(2550),
            implementer: None,
            allow_user_home: true,
        };
        let adapter = Antigravity {
            id: "agy_ro",
            config,
            local_git: None,
            schema: None,
            live_grant: None,
        };
        let frame = FrameKey::new("fk1:agy-ro").unwrap();
        let pin = OperationPin {
            adapter_digest: "sha256:test".into(),
            authority_instance_id: "agy-test".into(),
            kind: DispatchKind::Provider,
            ceiling: Allowance {
                cost_microusd: 0,
                tokens: 20_000,
            },
        };
        let cancel = AtomicBool::new(false);
        let tools = vec![
            json!({"operation": super::super::readonly_workspace::READ_FILE_TOOL, "path": "note.txt"}),
        ];
        let effect = EffectRequest {
            key: afl_engine::storage::EffectKey {
                authority_instance_id: "a1".into(),
                effect_id: "e1".into(),
            },
            run_id: "run-1".into(),
            frame: frame.clone(),
            idempotency_key: "k1".into(),
            consumer: afl_engine::storage::ConsumerBinding {
                op_id: AGENT.into(),
                args_jcs: b"{}".to_vec(),
            },
        };

        // 1. Near-limit readonly inspection overflow returns E_PROMPT_TOO_LARGE from
        // readonly_workspace::dispatch_turns and preserves prior-turn usage.
        // Using newlines keeps the raw turn-1 prompt under request_limit while the JSON-escaped
        // arguments + schema exceed request_limit as soon as the inspect result is appended.
        let filler = "\n".repeat(700);
        let ro_args = json!({
            "context": {"max_tokens": 1000, "include": [filler], "mounts": {}}
        });
        let ro_call = Call {
            frame: &frame,
            operation: AGENT,
            provider: Some("agy_ro"),
            arguments: &ro_args,
            result_type: &result_type,
            read_only: true,
            tools: &tools,
            workspace_access: Some("readonly"),
            memory_bindings: Vec::new(),
            memory_snapshots: Vec::new(),
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            timeout: Duration::from_secs(10),
            pin: &pin,
            cancellation: &cancel,
        };
        let err = adapter.dispatch_with_usage(&ro_call, &effect).unwrap_err();
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert_eq!(usage.tokens, 40, "prior-turn usage must be retained");
                assert!(
                    source.to_string().contains("E_PROMPT_TOO_LARGE")
                        && source.to_string().contains("readonly inspection"),
                    "expected readonly_workspace E_PROMPT_TOO_LARGE, got: {source}"
                );
            }
            other => {
                panic!("expected ObservedProviderUsage with E_PROMPT_TOO_LARGE, got: {other:?}")
            }
        }

        // 2. Oversized mounted artifact returns E_PROMPT_TOO_LARGE instead of MountUnavailable.
        let oversized = vec![b'z'; 3000];
        let oversized_digest = digest(&oversized);
        fs::write(
            artifacts.join(oversized_digest.strip_prefix("sha256:").unwrap()),
            &oversized,
        )
        .unwrap();
        let mount_args = json!({
            "context": {
                "max_tokens": 1000,
                "include": ["check"],
                "mounts": {
                    "big": format!("artifact:{oversized_digest}@text/plain:{}", oversized.len())
                }
            }
        });
        let mount_call = Call {
            arguments: &mount_args,
            tools: &[],
            workspace_access: None,
            ..ro_call
        };
        let mount_err = adapter
            .dispatch_with_usage(&mount_call, &effect)
            .unwrap_err();
        assert!(
            mount_err.to_string().contains("E_PROMPT_TOO_LARGE"),
            "expected E_PROMPT_TOO_LARGE for oversized Antigravity mount: {mount_err}"
        );
    }
}
