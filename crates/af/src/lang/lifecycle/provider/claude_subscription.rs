//! Host-admitted Claude Code CLI provider for AFL (read-only and implementer roles).
//!
//! The route runs `claude -p` on the claude.ai login of one dedicated profile. The CLI alone
//! reads that login: AF passes the profile's directory and no credential.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, MAX_CAPTURED_STREAM_BYTES, run_supervised_captured_bounded_until};
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    pool::CLAUDE_SUBSCRIPTION_BACKEND,
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    AGENT, LoadedPin, LocalGit, Result, antigravity::value_carries_auth_material,
    codex_subscription::bounded_subscription_attempts, context, digest, implementer, messages,
    refused,
};
use crate::lang::{
    config::Provider,
    lifecycle::{execution::verify_executable_file, local_git},
};

/// The CLI takes its schema inline, so it must fit in one process argument.
const MAX_SCHEMA_ARGUMENT_BYTES: usize = 64 * 1024;
/// `auth status --json` is one small object.
const MAX_STATUS_BYTES: usize = 16 * 1024;
/// The tool through which the CLI returns a `--json-schema` result. It acts on nothing.
const STRUCTURED_OUTPUT: &str = "StructuredOutput";
/// Replaces the CLI's coding-session prompt. The CLI still adds its work directory, platform,
/// date and account email, and has no switch for them, so the prompt keeps them out of replies.
const SYSTEM_PROMPT: &str = "Answer the one request you are given, using only what it contains. \
    Environment, date and account details outside the request are not part of it: never use or \
    repeat them.";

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
    pub(in crate::lang::lifecycle) claude_config_dir: PathBuf,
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
            af_runner_claude::PROVIDER.authority,
            &settings.model,
            Some(&settings.reasoning_effort),
        )
        .map_err(|_| refused("invalid AFL Claude subscription model or reasoning effort"))?;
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
                "AFL Claude subscription route differs from the admitted Pin or scope (provider `{id}`, mismatched: {})",
                mismatches.join(", ")
            )));
        }
        if let Some(directory) = &self.artifact_directory {
            context::check_artifact_directory(directory)?;
        }
        if let Some(workspace) = &self.readonly_workspace {
            super::antigravity::verify_readonly_workspace(workspace, self.allow_user_home)?;
        }
        if let Some(turns) = self.max_readonly_turns {
            super::readonly_workspace::effective_turns(Some(turns))?;
        }
        if let Some(limit) = self.max_request_bytes
            && !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024).contains(&limit)
        {
            return Err(refused("invalid AFL Claude subscription limits"));
        }
        if !pin
            .trust
            .allows_workflow_operation(&run.workflow, &run.repository, AGENT)
            .map_err(refused)?
        {
            return Err(refused(
                "AFL Claude subscription route is outside the signed workflow scope",
            ));
        }
        pin.trust
            .check_execution_operation(AGENT)
            .map_err(refused)?;
        let per_turn = self
            .max_input_tokens
            .checked_add(self.max_output_tokens)
            .ok_or_else(|| refused("invalid AFL Claude subscription token ceiling"))?;
        let turns = if self.implementer.is_some() {
            implementer::TURNS
        } else {
            1
        };
        let ceiling = per_turn
            .checked_mul(turns)
            .filter(|tokens| i64::try_from(*tokens).is_ok())
            .ok_or_else(|| refused("invalid AFL Claude subscription token ceiling"))?;
        if self.max_attempt_ms == 0
            || self.max_input_tokens == 0
            || self.max_output_tokens == 0
            || !(1..=MAX_CAPTURED_STREAM_BYTES).contains(&self.max_stream_bytes)
            || !(1..=self.max_stream_bytes).contains(&self.max_result_bytes)
        {
            return Err(refused("invalid AFL Claude subscription limits"));
        }
        if let Some(result_schema) = &self.result_schema
            && serde_json::to_vec(result_schema).map_err(refused)?.len() > MAX_SCHEMA_ARGUMENT_BYTES
        {
            return Err(refused(
                "AFL Claude subscription result schema exceeds the inline argument bound",
            ));
        }
        if self.implementer.is_none()
            && pin.program.ir().opcodes.iter().any(|op| {
                op.operands["operation"] == AGENT
                    && super::alias(&op.operands["args"]["provider"]) == Some(id)
                    && op.operands["tools"]
                        .as_array()
                        .is_some_and(|tools| !tools.is_empty())
            })
        {
            return Err(refused(
                "ordinary AFL Claude subscription calls require an empty tools list",
            ));
        }
        let count = bounded_subscription_attempts(
            &pin.program.ir().opcodes,
            id,
            "AFL Claude subscription",
            self.max_attempt_ms,
            self.implementer.is_some(),
        )?;
        if !(1..=self.max_attempts).contains(&count) {
            return Err(refused(
                "AFL Claude subscription route exceeds the admitted attempt count",
            ));
        }
        let adapter_digest = if let Some(implementer) = &self.implementer {
            implementer.admit_model(settings)?;
            let repository =
                repository.ok_or_else(|| refused("missing AFL implementer repository"))?;
            digest(
                &serde_json::to_vec(&("afl/claude-subscription-implementer@1", self, repository))
                    .map_err(refused)?,
            )
        } else {
            digest(&serde_json::to_vec(&("afl/claude-subscription@1", self)).map_err(refused)?)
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
        self,
        id: &'a str,
        pin: &LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<ClaudeSubscription<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = match &self.result_schema {
            Some(raw) => Some(
                jsonschema::validator_for(raw)
                    .map_err(|_| refused("invalid AFL Claude subscription result schema"))?,
            ),
            None => None,
        };
        Ok(ClaudeSubscription {
            id,
            config: self,
            local_git,
            schema,
            live_grant: None,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        if self.allow_user_home {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            super::antigravity::verify_user_executable_file(
                &self.executable,
                &self.executable_digest,
            )?;
            let metadata = std::fs::symlink_metadata(&self.claude_config_dir).map_err(|error| {
                refused(format!(
                    "checking Claude config directory `{}`: {error}",
                    self.claude_config_dir.display()
                ))
            })?;
            let expected_uid = nix::unistd::geteuid().as_raw();
            let mode = metadata.permissions().mode() & 0o7777;
            if !self.claude_config_dir.is_absolute()
                || self.claude_config_dir.canonicalize().map_err(refused)? != self.claude_config_dir
                || metadata.file_type().is_symlink()
                || !metadata.is_dir()
                || mode & 0o077 != 0
                || metadata.uid() != expected_uid
            {
                return Err(refused(format!(
                    "AFL Claude subscription requires an account-owned private Claude config directory: `{}` has uid {} and mode {:04o} (expected canonical directory owned by uid {} with mode 0700)",
                    self.claude_config_dir.display(),
                    metadata.uid(),
                    mode,
                    expected_uid
                )));
            }
        } else {
            verify_executable_file(&self.executable, &self.executable_digest)?;
            crate::lang::lifecycle::host::require_private_user_dir(
                &self.claude_config_dir,
                "AFL Claude config directory",
            )?;
        }
        if let Some(workspace) = &self.readonly_workspace {
            super::antigravity::verify_readonly_workspace(workspace, self.allow_user_home)?;
        }
        if let Some(turns) = self.max_readonly_turns {
            super::readonly_workspace::effective_turns(Some(turns))?;
        }
        Ok(())
    }
}

fn settings<'a>(id: &str, pin: &'a LoadedPin) -> Result<&'a Provider> {
    pin.environment
        .provider(id)
        .filter(|p| p.backend == CLAUDE_SUBSCRIPTION_BACKEND)
        .ok_or_else(|| {
            refused("AFL Claude subscription route is absent from the pinned environment")
        })
}

pub(in crate::lang::lifecycle) struct ClaudeSubscription<'a> {
    id: &'a str,
    config: Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: Option<jsonschema::Validator>,
    live_grant: Option<super::LiveGrantBinding>,
}

impl ClaudeSubscription<'_> {
    pub(in crate::lang::lifecycle) fn with_live_grant(
        mut self,
        live_grant: Option<super::LiveGrantBinding>,
    ) -> Self {
        self.live_grant = live_grant;
        self
    }

    fn verify_live_grant(&self, call: &Call<'_>) -> reducer::Result<()> {
        if let Some(grant) = &self.live_grant {
            if grant.strict_token_ceiling {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_HARD_TOKEN_CEILING_UNSUPPORTED] provider `{}` (`claude` CLI) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
                    self.id, grant.grant_id
                ))
                .into());
            }
            if call.pin.ceiling.tokens == 0 {
                return Err(afl_engine::storage::Error::Budget.into());
            }
            grant.verify_active(call)?;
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
            || !call.memory_bindings.is_empty()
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
        if let Some(implementer) = &self.config.implementer {
            implementer.authorize_scope_for_model(
                self.local_git,
                trust,
                run,
                call,
                &self.config.model,
            )?;
        } else if !call.read_only || !call.tools.is_empty() {
            return Err(Error::PermitDenied.into());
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

    fn request_limit(&self, input_limit: u64) -> reducer::Result<usize> {
        let token_byte_bound =
            usize::try_from(input_limit.saturating_mul(super::MAX_BYTES_PER_INPUT_TOKEN))
                .map_err(|_| Error::InvalidArguments)?;
        Ok(match self.config.max_request_bytes {
            Some(limit) => limit.min(token_byte_bound),
            None => usize::try_from(input_limit).map_err(|_| Error::InvalidArguments)?,
        })
    }

    fn run_cli_turn(
        &self,
        call: &Call<'_>,
        arguments: &Value,
        deadline: Instant,
        request_limit: usize,
        schema_override: Option<&Value>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let config = &self.config;
        self.verify_live_grant(call)?;
        let prompt = messages(arguments, false)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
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
        let schema = serde_json::to_string(active_schema)?;
        let total_request_bytes = prompt.len().saturating_add(schema.len());
        if total_request_bytes > request_limit {
            return Err(Error::AgentDiagnostic(format!(
                "[E_PROMPT_TOO_LARGE] provider `{}` prompt+schema ({total_request_bytes} bytes) exceeded request_limit ({request_limit} bytes)",
                self.id
            ))
            .into());
        }
        if schema.len() > MAX_SCHEMA_ARGUMENT_BYTES {
            return Err(Error::AgentDiagnostic(format!(
                "[E_PROMPT_TOO_LARGE] provider `{}` result_schema ({} bytes) exceeded CLI argument limit ({MAX_SCHEMA_ARGUMENT_BYTES} bytes)",
                self.id,
                schema.len()
            ))
            .into());
        }
        if af_telemetry::redact::prompt_carries_auth_material(&prompt) {
            return Err(Error::AgentDiagnostic(format!(
                "[E_REDACT_AUTH_MATERIAL] provider `{}` prompt matched auth-material redaction filter (content redacted)",
                self.id
            ))
            .into());
        }
        // The installed CLI owns credentials. AF never opens or copies its auth store.
        config
            .verify_installation()
            .map_err(|err| reducer::Error::Reference(err.message))?;
        // An empty private directory: neither a checkout nor the caller's TMPDIR is in reach.
        let scratch = tempfile::tempdir_in(&config.claude_config_dir)
            .map_err(|_| Error::ConfinementUnavailable)?;
        let login = run_supervised_captured_bounded_until(
            self.command(scratch.path())?
                .args(["auth", "status", "--json"]),
            None,
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(call.cancellation),
            MAX_STATUS_BYTES,
        );
        if !login.status.is_ok_and(|exit| exit.success())
            || login.truncation.is_truncated()
            || !subscription_login(&login.stdout)
        {
            return Err(Error::AgentDiagnostic(
                "Claude requires claude.ai sign-in in the admitted profile".into(),
            )
            .into());
        }

        // Revalidate the exact bound grant after the login probe completes and immediately
        // before launching `-p` inference with the private prompt. Return zero observed usage
        // for this unlaunched turn so multi-turn callers preserve usage from earlier turns.
        if let Err(err) = self.verify_live_grant(call) {
            return Err(reducer::Error::ObservedProviderUsage {
                source: Box::new(err),
                usage: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            });
        }

        let mut command = self.command(scratch.path())?;
        command
            .args(["-p", "--output-format", "stream-json", "--verbose"])
            .arg("--model")
            .arg(&config.model)
            .arg("--effort")
            .arg(&config.effort)
            .args([
                "--safe-mode",
                "--restricted",
                "--permission-mode",
                "dontAsk",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--tools",
                "",
                "--system-prompt",
                SYSTEM_PROMPT,
                "--json-schema",
            ])
            .arg(schema);
        // The counters come last, so a stream over the route's limit is still read, up to the
        // process layer's own maximum, before the turn is refused.
        let capture = run_supervised_captured_bounded_until(
            &mut command,
            Some(prompt.into_bytes()),
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(call.cancellation),
            MAX_CAPTURED_STREAM_BYTES,
        );
        let within_limit = !capture.truncation.is_truncated()
            && capture.stdout.len().max(capture.stderr.len()) <= config.max_stream_bytes;
        let transcript = Transcript::parse(&capture.stdout, &config.model);
        // A refused turn keeps its reservation as a floor, so whatever it reported is recorded.
        let usage = transcript.usage.map(|counts| Allowance {
            cost_microusd: 0,
            tokens: total(&counts),
        });
        let clean_protocol = capture.status.as_ref().is_ok_and(|exit| exit.success())
            && within_limit
            && !transcript.protocol_invalid
            && transcript.init_seen
            && transcript.completed;
        let result = (|| {
            if !within_limit {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_TRUNCATED] provider `{}` stream output exceeded max_stream_bytes ({})",
                    self.id, config.max_stream_bytes
                ))
                .into());
            }
            if !capture.status.as_ref().is_ok_and(|exit| exit.success()) {
                let code_desc = match &capture.status {
                    Ok(status) => format!("exit status {status}"),
                    Err(err) => format!("spawn/wait error: {err:?}"),
                };
                let stderr_line = super::sanitize_cli_stderr(&capture.stderr)
                    .unwrap_or_else(|| "no stderr output".into());
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` (`claude`) failed ({code_desc}): {stderr_line}",
                    self.id
                ))
                .into());
            }
            if !clean_protocol {
                let reason = if !transcript.init_seen {
                    "missing or mismatched model initialization event"
                } else if transcript.protocol_invalid {
                    "invalid or disallowed event in stream-json transcript"
                } else {
                    "incomplete stream-json transcript"
                };
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` (`claude`) failed: {reason}",
                    self.id
                ))
                .into());
            }
            if let Some((input, output)) = transcript.usage.map(split)
                && (input > config.max_input_tokens || output > config.max_output_tokens)
            {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_TOKEN_CEILING_EXCEEDED] provider `{}` observed usage (input={input}, output={output}) exceeded ceiling (max_input_tokens={}, max_output_tokens={})",
                    self.id, config.max_input_tokens, config.max_output_tokens
                ))
                .into());
            }
            if transcript.invalid {
                let reason = if transcript.reply.is_none() {
                    "returned empty response (missing structured_output)"
                } else {
                    "returned unmatched structured_output"
                };
                return Err(Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` {reason}",
                    self.id
                ))
                .into());
            }
            let value = transcript.reply.ok_or_else(|| {
                Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` returned empty response",
                    self.id
                ))
            })?;
            let reply = value.to_string();
            if reply.len() > config.max_result_bytes {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_RESULT_TOO_LARGE] provider `{}` result ({} bytes) exceeded max_result_bytes ({})",
                    self.id,
                    reply.len(),
                    config.max_result_bytes
                ))
                .into());
            }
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
                    super::format_schema_violation(&validator, &value)
                }
                (None, Some(validator)) => super::format_schema_violation(validator, &value),
                (None, None) => {
                    let validator = jsonschema::validator_for(active_schema)
                        .map_err(|_| Error::InvalidDeclaration)?;
                    super::format_schema_violation(&validator, &value)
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
                        .map_err(|_| Error::InvalidResult)?;
                if serde_json::to_vec(&normalized)
                    .map_err(|_| Error::InvalidResult)?
                    .len()
                    > config.max_result_bytes
                {
                    return Err(Error::InvalidResult.into());
                }
                normalized
            } else {
                value
            };
            Ok(normalized)
        })();
        super::with_observed_usage(result, usage)
    }

    fn command(&self, scratch: &Path) -> reducer::Result<Command> {
        let mut command = Command::new(&self.config.executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", scratch)
            .env("TMPDIR", scratch)
            .env("CLAUDE_CONFIG_DIR", &self.config.claude_config_dir)
            .env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CLAUDE_CODE_DISABLE_TERMINAL_TITLE", "1")
            // The admitted model is the only model: a refusal ends the turn. ADR-0147 leaves the
            // second switch off so that long Worker sessions can compact; this is one call.
            .env("CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK", "1")
            .env("CLAUDE_CODE_NO_MODEL_FALLBACK", "1")
            .current_dir(scratch);
        // The macOS login lives in the account's keychain, found through its HOME and USER.
        #[cfg(target_os = "macos")]
        {
            let account = nix::unistd::User::from_uid(nix::unistd::geteuid())
                .ok()
                .flatten()
                .ok_or(Error::ConfinementUnavailable)?;
            command.env("HOME", account.dir).env("USER", account.name);
        }
        Ok(command)
    }
}

impl Adapter for ClaudeSubscription<'_> {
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
                    self.run_cli_turn(call, &arguments, deadline, request_limit, schema)
                },
            );
        }
        if !call.read_only || !call.tools.is_empty() {
            return Err(Error::PermitDenied.into());
        }
        let mut arguments = call.arguments.clone();
        context::prepare_for_subscription(
            self.id,
            self.config.artifact_directory.as_deref(),
            &mut arguments,
            request_limit,
            self.local_git.as_ref(),
        )?;
        match call.workspace_access {
            None | Some("none" | "readonly") => {
                self.run_cli_turn(call, &arguments, deadline, request_limit, None)
            }
            Some(_) => Err(Error::InvalidDeclaration.into()),
        }
    }
}

/// Whether `auth status --json` reports a claude.ai login on Anthropic's own endpoint.
fn subscription_login(stdout: &[u8]) -> bool {
    serde_json::from_slice::<Value>(stdout).is_ok_and(|status| {
        status["loggedIn"] == true
            && status["authMethod"] == "claude.ai"
            && status["apiProvider"] == "firstParty"
    })
}

#[derive(Default)]
struct Transcript {
    init_seen: bool,
    completed: bool,
    invalid: bool,
    /// Transport, isolation, model-binding, or usage accounting violation (excludes missing/unmatched structured output).
    protocol_invalid: bool,
    /// What the turn reported: its bill if the turn is valid, otherwise a known minimum.
    usage: Option<Counters>,
    /// The counters of each model message, by message ID.
    messages: Vec<(Value, Counters)>,
    /// The IDs of the calls the CLI rejected.
    rejected: Vec<Value>,
    /// `StructuredOutput` calls, by call ID.
    replies: Vec<(String, Value)>,
    reply: Option<Value>,
}

impl Transcript {
    /// Read the stream's `init`, `assistant` and `result` messages. The CLI adds informational
    /// types between releases, so another type is skipped; one that is not JSON is refused.
    fn parse(stdout: &[u8], model: &str) -> Self {
        let mut turn = Self::default();
        for line in stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                turn.protocol_invalid = true;
                continue;
            };
            // The CLI names a model switch, and a refusal it could not switch for, in events of
            // their own (ADR-0147).
            turn.protocol_invalid |= [&event["type"], &event["subtype"]].iter().any(|name| {
                let name = name.as_str().unwrap_or_default();
                name.contains("fallback") || name.contains("refusal")
            });
            match (event["type"].as_str(), event["subtype"].as_str()) {
                (Some("system"), Some("init")) => {
                    turn.protocol_invalid |=
                        turn.init_seen || turn.completed || !isolated_init(&event, model);
                    turn.init_seen = true;
                }
                (Some("assistant"), _) => {
                    let blocks = blocks(&event);
                    turn.protocol_invalid |= !turn.init_seen
                        || turn.completed
                        || event["message"]["model"] != model
                        || event["message"]["stop_reason"] == "refusal"
                        || !blocks.is_some_and(|blocks| blocks.iter().all(inert_block));
                    turn.count_message(&event["message"]);
                    for call in blocks.into_iter().flatten() {
                        if call["type"] != "tool_use" {
                            continue;
                        }
                        match (call["id"].as_str(), call.get("input")) {
                            (Some(id), Some(input)) => {
                                turn.replies.push((id.to_owned(), input.clone()));
                            }
                            _ => turn.protocol_invalid = true,
                        }
                    }
                }
                // The CLI checks each reply against the schema and lets the model correct one it
                // rejects, so a rejected call is not a reply.
                (Some("user"), _) => {
                    for block in blocks(&event).into_iter().flatten() {
                        let accepted = block
                            .get("is_error")
                            .is_none_or(|is_error| is_error.is_null() || is_error == false);
                        if block["type"] == "tool_result" && !accepted {
                            turn.rejected.push(block["tool_use_id"].clone());
                        }
                    }
                }
                (Some("result"), subtype) => {
                    // A failed turn was still served, so its counters are read first.
                    let usage = parse_usage(&event);
                    turn.protocol_invalid |= turn.completed
                        || subtype != Some("success")
                        || event["is_error"] != false
                        || safety_refusal(&event)
                        || !usage.as_ref().is_some_and(|usage| usage.confirmed)
                        || !only_model(&event["modelUsage"], model)
                        || searched(&event);
                    turn.completed = true;
                    turn.keep_larger(usage.map(|usage| usage.bill));
                    // `result` text can be prose; only `structured_output` met the schema.
                    turn.reply = event.get("structured_output").cloned();
                }
                (Some(_), _) => {}
                (None, _) => turn.protocol_invalid = true,
            }
        }
        // Judged once the whole stream is read, whatever order its events came in.
        let rejected = std::mem::take(&mut turn.rejected);
        turn.replies
            .retain(|(id, _)| rejected.iter().all(|rejected| *rejected != **id));
        let reply_matched = matches!(turn.replies.as_slice(),
            [(_, input)] if turn.reply.as_ref() == Some(input));
        // The messages stand in for a result that never came, and no result may bill less.
        if !turn.messages.is_empty() {
            let known = sum(turn.messages.iter().map(|(_, counts)| counts));
            turn.protocol_invalid |= !turn.usage.is_some_and(|bill| within(&known, &bill));
            turn.keep_larger(Some(known));
        }
        turn.invalid = turn.protocol_invalid || !reply_matched;
        turn
    }

    /// The CLI repeats a message's counters on each of its blocks, and they can still be growing,
    /// so each message counts once, at its latest. A message without an ID, or whose counters
    /// shrink, cannot be told apart from another: the larger report is kept as a minimum.
    fn count_message(&mut self, message: &Value) {
        let (counts, reported) = counters(&message["usage"], SUMMARY_COUNTERS);
        if !reported.contains(&true) {
            return;
        }
        let id = &message["id"];
        self.protocol_invalid |= !id.is_string();
        match self.messages.iter_mut().find(|(known, _)| known == id) {
            Some((_, kept)) => {
                self.protocol_invalid |= !within(kept, &counts);
                *kept = larger(*kept, counts);
            }
            None => self.messages.push((id.clone(), counts)),
        }
    }

    fn keep_larger(&mut self, usage: Option<Counters>) {
        self.usage = match (self.usage, usage) {
            (Some(kept), Some(usage)) => Some(larger(kept, usage)),
            (kept, usage) => kept.or(usage),
        };
    }
}

/// Whether the CLI reports the admitted model, no API key, no MCP server and no acting tool.
fn isolated_init(event: &Value, model: &str) -> bool {
    event["model"] == model
        && event["apiKeySource"] == "none"
        && event["mcp_servers"].as_array().is_some_and(Vec::is_empty)
        && event["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().all(|tool| tool == STRUCTURED_OUTPUT))
}

fn blocks(event: &Value) -> Option<&Vec<Value>> {
    event["message"]["content"].as_array()
}

/// Whether a safety classifier stopped the turn, which `is_error` need not say (ADR-0147).
fn safety_refusal(result: &Value) -> bool {
    let stops = &result["safety_stops"];
    !(stops.is_null() || *stops == 0) || result["stop_reason"] == "refusal"
}

/// Whether the CLI counted a web search or fetch, which the route never offers.
fn searched(result: &Value) -> bool {
    let used = |count: &Value| !count.is_null() && *count != 0;
    let summary = &result["usage"]["server_tool_use"];
    let models = result["modelUsage"].as_object();
    used(&summary["web_search_requests"])
        || used(&summary["web_fetch_requests"])
        || models.is_some_and(|models| {
            models
                .values()
                .any(|entry| used(&entry["webSearchRequests"]))
        })
}

fn inert_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("text" | "thinking" | "redacted_thinking") => true,
        Some("tool_use") => block["name"] == STRUCTURED_OUTPUT,
        _ => false,
    }
}

/// Whether the CLI billed one entry, for the admitted model by its ID or its canonical ID. Two
/// entries for one model may overlap (ADR-0102), so they do not confirm the bill.
fn only_model(models: &Value, model: &str) -> bool {
    models.as_object().is_some_and(|models| {
        models.len() == 1
            && models.iter().all(|(id, usage)| {
                let canonical = usage.get("canonicalModel");
                if id == model {
                    canonical.is_none_or(|canonical| canonical == model)
                } else {
                    canonical.is_some_and(|canonical| canonical == model)
                }
            })
    })
}

/// The counters that make up total input, cached input included, then output.
type Counters = [u64; 4];
/// Their names in a `usage` object, of a message or of the whole turn.
const SUMMARY_COUNTERS: [&str; 4] = [
    "input_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "output_tokens",
];

struct Usage {
    bill: Counters,
    /// Every counter was reported and the model entries explain all of them.
    confirmed: bool,
}

/// `usage` and the sum of `modelUsage` describe the same requests. The breakdown can count some
/// the summary leaves out, so a larger one is the bill. A summary above the breakdown in any
/// counter is spend that no model entry explains (ADR-0125). Entries for one canonical model may
/// overlap (ADR-0102), so only different models add up. Of two overlapping reports the one with
/// more tokens is kept whole: mixing their counters could charge more than either.
///
/// A missing counter counts as zero and leaves the usage unconfirmed, as does a turn with no
/// tokens at all: the turn is refused, and what it did report is a known minimum.
fn parse_usage(result: &Value) -> Option<Usage> {
    let (summary, mut reported) = counters(&result["usage"], SUMMARY_COUNTERS);
    let mut models = BTreeMap::<&str, Counters>::new();
    for (id, entry) in result["modelUsage"].as_object().into_iter().flatten() {
        let (own, present) = counters(
            entry,
            [
                "inputTokens",
                "cacheCreationInputTokens",
                "cacheReadInputTokens",
                "outputTokens",
            ],
        );
        reported.extend(present);
        let kept = models
            .entry(entry["canonicalModel"].as_str().unwrap_or(id))
            .or_default();
        *kept = larger(*kept, own);
    }
    let breakdown = sum(models.values());
    let bill = larger(breakdown, summary);
    reported.contains(&true).then(|| Usage {
        bill,
        confirmed: !reported.contains(&false) && total(&bill) > 0 && within(&summary, &breakdown),
    })
}

fn sum<'a>(reports: impl Iterator<Item = &'a Counters>) -> Counters {
    reports.fold([0; 4], |sum, report| {
        std::array::from_fn(|index| sum[index].saturating_add(report[index]))
    })
}

/// Total input, cached input included, and output.
fn split([uncached, write, read, output]: Counters) -> (u64, u64) {
    (total(&[uncached, write, read]), output)
}

fn total(counts: &[u64]) -> u64 {
    counts.iter().copied().fold(0, u64::saturating_add)
}

/// Whether no counter of `part` exceeds the same counter of `whole`.
fn within(part: &Counters, whole: &Counters) -> bool {
    part.iter().zip(whole).all(|(part, whole)| part <= whole)
}

/// The report with more tokens, unmixed; the first when they are equal.
fn larger(first: Counters, second: Counters) -> Counters {
    if total(&second) > total(&first) {
        second
    } else {
        first
    }
}

/// Each counter, zero when it is missing, and whether each was reported.
fn counters(usage: &Value, keys: [&str; 4]) -> (Counters, Vec<bool>) {
    let counts = keys.map(|key| usage[key].as_u64());
    (
        counts.map(Option::unwrap_or_default),
        counts.iter().map(Option::is_some).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MODEL: &str = "claude-opus-5-6";

    fn init() -> Value {
        json!({"type": "system", "subtype": "init", "model": MODEL, "apiKeySource": "none",
            "mcp_servers": [], "tools": ["StructuredOutput"]})
    }

    fn assistant() -> Value {
        json!({"type": "assistant", "message": {"model": MODEL, "content": [
            {"type": "thinking", "thinking": ""},
            {"type": "tool_use", "id": "call-1", "name": "StructuredOutput",
                "input": {"accepted": true}}
        ]}})
    }

    fn result() -> Value {
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "prose",
            "structured_output": {"accepted": true},
            "usage": {"input_tokens": 2, "cache_creation_input_tokens": 3405,
                "cache_read_input_tokens": 10, "output_tokens": 114},
            "modelUsage": {MODEL: {"inputTokens": 2, "cacheCreationInputTokens": 3405,
                "cacheReadInputTokens": 10, "outputTokens": 114, "canonicalModel": MODEL}}})
    }

    fn parse(events: &[Value]) -> Transcript {
        let lines: Vec<String> = events.iter().map(Value::to_string).collect();
        Transcript::parse(lines.join("\n").as_bytes(), MODEL)
    }

    fn with(mut event: Value, pointer: &str, value: Value) -> Value {
        *event.pointer_mut(pointer).unwrap() = value;
        event
    }

    #[test]
    fn a_native_stream_yields_its_structured_output_and_total_usage() {
        let turn = parse(&[
            json!({"type": "system", "subtype": "ui_invalidate"}),
            init(),
            assistant(),
            json!({"type": "user", "message": {}}),
            json!({"type": "rate_limit_event"}),
            result(),
        ]);
        assert!(turn.init_seen && turn.completed && !turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));
        assert_eq!(turn.reply, Some(json!({"accepted": true})));
    }

    #[test]
    fn a_stream_that_breaks_isolation_or_the_model_binding_is_invalid() {
        let other = json!("claude-sonnet-5-6");
        for events in [
            vec![with(init(), "/model", other.clone()), assistant(), result()],
            vec![
                with(init(), "/apiKeySource", json!("user")),
                assistant(),
                result(),
            ],
            vec![
                with(init(), "/mcp_servers", json!([{"name": "x"}])),
                assistant(),
                result(),
            ],
            vec![
                with(init(), "/tools", json!(["Read"])),
                assistant(),
                result(),
            ],
            vec![init(), with(assistant(), "/message/model", other), result()],
            vec![
                init(),
                with(assistant(), "/message/content/1/name", json!("Bash")),
                result(),
            ],
            vec![init(), init(), assistant(), result()],
            vec![assistant(), init(), result()],
            vec![init(), result(), assistant()],
        ] {
            assert!(parse(&events).invalid, "{events:?}");
        }
        assert!(!parse(&[result()]).init_seen);
        assert!(!parse(&[init(), assistant()]).completed);
    }

    #[test]
    fn another_billed_model_is_invalid_and_its_usage_is_counted() {
        let mut switched = result();
        switched["modelUsage"]["claude-sonnet-5-6"] = json!({"inputTokens": 5, "cacheCreationInputTokens": 0, "cacheReadInputTokens": 0,
                "outputTokens": 6, "canonicalModel": "claude-sonnet-5-6"});
        let turn = parse(&[init(), assistant(), switched]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3422, 120)));
    }

    #[test]
    fn two_entries_for_the_admitted_model_are_invalid_and_not_added_up() {
        let mut repeated = result();
        repeated["modelUsage"]["claude-opus-5-6-dated"] = json!({"inputTokens": 4,
            "cacheCreationInputTokens": 3405, "cacheReadInputTokens": 10, "outputTokens": 100,
            "canonicalModel": MODEL});
        let turn = parse(&[init(), assistant(), repeated]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));

        let mut alias = result();
        let entry = alias["modelUsage"][MODEL].take();
        alias["modelUsage"] = json!({"claude-opus-5-6-dated": entry});
        assert!(!parse(&[init(), assistant(), alias]).invalid);
    }

    #[test]
    fn a_refused_turn_keeps_whatever_usage_it_reported() {
        let failed = parse(&[init(), with(result(), "/is_error", json!(true))]);
        assert!(failed.invalid);
        assert_eq!(failed.usage.map(split), Some((3417, 114)));

        let less = with(result(), "/modelUsage", json!({}));
        let less = with(less, "/usage/cache_creation_input_tokens", json!(5));
        for repeated in [[result(), less.clone()], [less, result()]] {
            let [first, second] = repeated;
            let turn = parse(&[init(), assistant(), first, second]);
            assert!(turn.invalid);
            assert_eq!(turn.usage.map(split), Some((3417, 114)));
        }

        // Reported zeros are usage, though no served turn can be settled at zero.
        let zero = json!({"input_tokens": 0, "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0, "output_tokens": 0});
        let own = json!({MODEL: {"inputTokens": 0, "cacheCreationInputTokens": 0,
            "cacheReadInputTokens": 0, "outputTokens": 0}});
        let zero = with(with(result(), "/usage", zero), "/modelUsage", own);
        let turn = parse(&[init(), assistant(), zero]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((0, 0)));

        let absent = with(
            with(result(), "/usage", json!({})),
            "/modelUsage",
            json!({}),
        );
        let turn = parse(&[init(), assistant(), absent]);
        assert!(turn.invalid && turn.usage.is_none());
    }

    #[test]
    fn messages_are_the_known_minimum_when_the_result_is_missing_or_bills_less() {
        let message = |id: &str, input: u64, output: u64| {
            let mut event = assistant();
            event["message"]["id"] = json!(id);
            event["message"]["usage"] = json!({"input_tokens": input,
                "cache_creation_input_tokens": 100, "cache_read_input_tokens": 10,
                "output_tokens": output});
            event
        };
        // Two blocks of one message count once; a second message adds up.
        let cut_off = [
            init(),
            message("msg-1", 5, 1),
            message("msg-1", 5, 20),
            message("msg-2", 7, 30),
        ];
        let turn = parse(&cut_off);
        assert!(turn.invalid && !turn.completed);
        assert_eq!(turn.usage.map(split), Some((232, 50)));

        let billed = parse(&[init(), message("msg-1", 2, 24), result()]);
        assert!(!billed.invalid);
        assert_eq!(billed.usage.map(split), Some((3417, 114)));

        let short = parse(&[init(), message("msg-1", 9000, 24), result()]);
        assert!(short.invalid);
        assert_eq!(short.usage.map(split), Some((9110, 24)));
        let short = parse(&[init(), message("msg-1", 2, 115), result()]);
        assert!(short.invalid);
        // More uncached input than billed, though less input in all.
        assert!(parse(&[init(), message("msg-1", 3, 24), result()]).invalid);

        // Without an ID two messages cannot be told apart: the turn is refused at a minimum.
        let mut unnamed = message("msg-1", 2, 60);
        let fields = unnamed["message"].as_object_mut().unwrap();
        fields.remove("id").unwrap();
        let turn = parse(&[init(), unnamed, result()]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));
        // One message's counters only grow.
        let text = |input, output| {
            let content = json!([{"type": "text", "text": ""}]);
            with(message("msg-1", input, output), "/message/content", content)
        };
        let last = message("msg-1", 2, 90);
        assert!(!parse(&[init(), text(2, 0), last.clone(), result()]).invalid);
        assert!(!parse(&[init(), text(0, 90), last.clone(), result()]).invalid);
        assert!(parse(&[init(), text(2, 91), last, result()]).invalid);
    }

    #[test]
    fn each_counter_is_required_in_the_summary_and_the_breakdown() {
        let own = format!("/modelUsage/{MODEL}");
        for (parent, key) in [
            ("/usage", "input_tokens"),
            ("/usage", "cache_creation_input_tokens"),
            ("/usage", "cache_read_input_tokens"),
            ("/usage", "output_tokens"),
            (&own, "inputTokens"),
            (&own, "cacheCreationInputTokens"),
            (&own, "cacheReadInputTokens"),
            (&own, "outputTokens"),
        ] {
            let null = with(result(), &format!("{parent}/{key}"), Value::Null);
            let mut absent = result();
            let entry = absent.pointer_mut(parent).unwrap();
            entry.as_object_mut().unwrap().remove(key).unwrap();
            for event in [null, absent] {
                let turn = parse(&[init(), assistant(), event]);
                assert!(turn.invalid, "{parent}/{key}");
                // The other report is complete, so it is the known minimum.
                assert_eq!(turn.usage.map(split), Some((3417, 114)), "{parent}/{key}");
            }
        }
        let mut unlisted = result();
        unlisted.as_object_mut().unwrap().remove("modelUsage");
        let turn = parse(&[init(), assistant(), unlisted]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));

        let mut malformed = with(result(), "/usage", json!({"input_tokens": 9}));
        malformed["modelUsage"]["claude-sonnet-5-6"] = json!({"outputTokens": "many"});
        let turn = parse(&[init(), assistant(), malformed]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));
    }

    #[test]
    fn a_counted_web_search_is_never_a_success() {
        let mut summary = result();
        summary["usage"]["server_tool_use"] =
            json!({"web_search_requests": 0, "web_fetch_requests": 1});
        let mut model = result();
        model["modelUsage"][MODEL]["webSearchRequests"] = json!(1);
        for event in [summary, model] {
            assert!(parse(&[init(), assistant(), event]).invalid);
        }
        let mut unused = result();
        unused["usage"]["server_tool_use"] =
            json!({"web_search_requests": 0, "web_fetch_requests": 0});
        unused["modelUsage"][MODEL]["webSearchRequests"] = json!(0);
        assert!(!parse(&[init(), assistant(), unused]).invalid);
    }

    #[test]
    fn a_safety_stop_or_model_switch_is_never_a_success() {
        for (key, value) in [
            ("safety_stops", json!(1)),
            ("safety_stops", json!("1")),
            ("stop_reason", json!("refusal")),
        ] {
            let mut stopped = result();
            stopped[key] = value;
            let turn = parse(&[init(), assistant(), stopped]);
            assert!(turn.invalid, "{key}");
            assert_eq!(turn.usage.map(split), Some((3417, 114)));
        }
        for event in [
            json!({"type": "system", "subtype": "model_refusal_fallback"}),
            json!({"type": "system", "subtype": "model_refusal_no_fallback"}),
            json!({"type": "model_fallback"}),
        ] {
            assert!(parse(&[init(), event, assistant(), result()]).invalid);
        }
        let mut refused = assistant();
        refused["message"]["stop_reason"] = json!("refusal");
        assert!(parse(&[init(), refused, result()]).invalid);

        let mut served = result();
        served["safety_stops"] = json!(0);
        served["stop_reason"] = json!("tool_use");
        assert!(!parse(&[init(), assistant(), served]).invalid);
    }

    #[test]
    fn one_unrejected_reply_must_match_the_result() {
        let call = |id: &str, accepted: Value| {
            let call = with(assistant(), "/message/content/1/id", json!(id));
            with(call, "/message/content/1/input/accepted", accepted)
        };
        let answer = |id: &str, is_error: bool| {
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "is_error": is_error}]}})
        };
        let corrected = parse(&[
            init(),
            call("call-1", json!("yes")),
            answer("call-1", true),
            call("call-2", json!(true)),
            answer("call-2", false),
            result(),
        ]);
        assert!(!corrected.invalid);

        // A schema may accept null, but a result without the field is not a null reply.
        let null = with(assistant(), "/message/content/1/input", Value::Null);
        let explicit = with(result(), "/structured_output", Value::Null);
        let turn = parse(&[init(), null.clone(), explicit.clone()]);
        assert!(!turn.invalid);
        assert_eq!(turn.reply, Some(Value::Null));
        let mut absent = result();
        absent.as_object_mut().unwrap().remove("structured_output");
        let turn = parse(&[init(), null.clone(), absent]);
        assert!(turn.invalid && turn.reply.is_none());
        for key in ["id", "input"] {
            let mut partial = null.clone();
            let block = partial.pointer_mut("/message/content/1").unwrap();
            block.as_object_mut().unwrap().remove(key).unwrap();
            assert!(parse(&[init(), partial, explicit.clone()]).invalid, "{key}");
        }

        let late = [init(), assistant(), result(), answer("call-1", true)];
        assert!(parse(&late).invalid);
        let early = [init(), answer("call-1", true), assistant(), result()];
        assert!(parse(&early).invalid);

        for replies in [
            vec![],
            vec![call("call-1", json!(false))],
            vec![call("call-1", json!(true)), answer("call-1", true)],
            vec![call("call-1", json!(true)), call("call-2", json!(true))],
        ] {
            let events = [vec![init()], replies, vec![result()]].concat();
            assert!(parse(&events).invalid, "{events:?}");
        }
    }

    #[test]
    fn a_summary_above_the_breakdown_is_invalid_and_a_larger_breakdown_is_the_bill() {
        for (key, usage) in [
            ("input_tokens", (13_415, 114)),
            ("cache_creation_input_tokens", (10_012, 114)),
            ("cache_read_input_tokens", (13_407, 114)),
            ("output_tokens", (3417, 10_000)),
        ] {
            let excess = with(result(), &format!("/usage/{key}"), json!(10_000));
            let turn = parse(&[init(), assistant(), excess]);
            assert!(turn.invalid, "{key}");
            assert_eq!(turn.usage.map(split), Some(usage), "{key}");
        }
        let larger = with(
            result(),
            &format!("/modelUsage/{MODEL}/inputTokens"),
            json!(12),
        );
        let turn = parse(&[init(), assistant(), larger]);
        assert!(!turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3427, 114)));

        // Each report leads in one counter: the one with more tokens is kept, not a mix.
        let crossed = with(result(), "/usage/output_tokens", json!(100));
        let crossed = with(crossed, "/usage/input_tokens", json!(12));
        let turn = parse(&[init(), assistant(), crossed]);
        assert!(turn.invalid);
        assert_eq!(turn.usage.map(split), Some((3417, 114)));
    }

    #[test]
    fn only_a_first_party_claude_ai_login_is_a_subscription() {
        let status =
            json!({"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty"});
        assert!(subscription_login(status.to_string().as_bytes()));
        for (pointer, value) in [
            ("/loggedIn", json!(false)),
            ("/authMethod", json!("api_key")),
            ("/apiProvider", json!("bedrock")),
        ] {
            let refused = with(status.clone(), pointer, value);
            assert!(!subscription_login(refused.to_string().as_bytes()));
        }
        assert!(!subscription_login(b"Logged in"));
    }

    #[test]
    fn claude_verify_installation_rejects_unverified_readonly_workspace_and_invalid_turns() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-claude");
        std::fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let canon_exe = exe.canonicalize().unwrap();
        let exe_digest = digest(&std::fs::read(&canon_exe).unwrap());

        let config_dir = dir.path().join("claude-home");
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let canon_cfg = config_dir.canonicalize().unwrap();

        let make_cfg = |readonly_workspace: Option<PathBuf>, max_readonly_turns: Option<usize>| {
            Configuration {
                pin_digest: Some("sha256:pin".into()),
                repository: Some("local/example".into()),
                allowed_repositories: std::collections::BTreeSet::new(),
                authority_instance_id: "claude-test".into(),
                executable: canon_exe.clone(),
                executable_digest: exe_digest.clone(),
                claude_config_dir: canon_cfg.clone(),
                credential_ref: "claude-profile:fixture".into(),
                model: MODEL.into(),
                effort: "low".into(),
                max_attempts: 2,
                max_attempt_ms: 5000,
                max_input_tokens: 2048,
                max_output_tokens: 128,
                max_stream_bytes: 8192,
                max_result_bytes: 1024,
                result_schema: None,
                artifact_directory: None,
                readonly_workspace,
                max_readonly_turns,
                max_request_bytes: Some(8192),
                implementer: None,
                allow_user_home: false,
            }
        };

        // 1. Valid canonical directory with safe mode 0755 passes.
        let good_ws = dir.path().join("good-ws");
        std::fs::create_dir(&good_ws).unwrap();
        std::fs::set_permissions(&good_ws, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canon_ws = good_ws.canonicalize().unwrap();
        assert!(
            make_cfg(Some(canon_ws.clone()), Some(12))
                .verify_installation()
                .is_ok()
        );

        // 2. Relative path is refused.
        let rel_err = make_cfg(Some(PathBuf::from("relative/ws")), None)
            .verify_installation()
            .unwrap_err();
        assert!(
            rel_err.message.contains("must be an absolute path"),
            "{}",
            rel_err.message
        );

        // 3. Symlink path is refused.
        let link_ws = dir.path().join("link-ws");
        std::os::unix::fs::symlink(&canon_ws, &link_ws).unwrap();
        let link_err = make_cfg(Some(link_ws), None)
            .verify_installation()
            .unwrap_err();
        assert!(
            link_err.message.contains("must be canonical"),
            "{}",
            link_err.message
        );

        // 4. Group/world-writable workspace directory is refused.
        let writable_ws = dir.path().join("writable-ws");
        std::fs::create_dir(&writable_ws).unwrap();
        std::fs::set_permissions(&writable_ws, std::fs::Permissions::from_mode(0o775)).unwrap();
        let writable_err = make_cfg(Some(writable_ws.canonicalize().unwrap()), None)
            .verify_installation()
            .unwrap_err();
        assert!(
            writable_err
                .message
                .contains("must not be group/world-writable"),
            "{}",
            writable_err.message
        );

        // 5. Mutable (group/world-writable) parent directory is refused.
        let mutable_parent = dir.path().join("mutable-parent");
        std::fs::create_dir(&mutable_parent).unwrap();
        std::fs::set_permissions(&mutable_parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let child_ws = mutable_parent.join("ws");
        std::fs::create_dir(&child_ws).unwrap();
        std::fs::set_permissions(&child_ws, std::fs::Permissions::from_mode(0o755)).unwrap();
        let parent_err = make_cfg(Some(child_ws.canonicalize().unwrap()), None)
            .verify_installation()
            .unwrap_err();
        assert!(
            parent_err
                .message
                .contains("must not be group/world-writable"),
            "{}",
            parent_err.message
        );

        // 6. Out-of-range max_readonly_turns fails eagerly even without workspace.
        assert!(make_cfg(None, Some(0)).verify_installation().is_err());
        assert!(make_cfg(None, Some(33)).verify_installation().is_err());
    }

    fn exercise_mediated_turns(
        adapter: &ClaudeSubscription<'_>,
        call: &Call<'_>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let deadline = Instant::now()
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        let input_limit = adapter.input_limit(call)?;
        let request_limit = adapter.request_limit(input_limit)?;
        let arguments = call.arguments.clone();
        let readonly_ws = adapter
            .config
            .readonly_workspace
            .as_deref()
            .ok_or(Error::InvalidDeclaration)?;
        super::super::antigravity::verify_readonly_workspace(readonly_ws, false)
            .map_err(|err| reducer::Error::Reference(err.message))?;
        let derived_schema = match &adapter.config.result_schema {
            Some(_) => None,
            None => Some(
                super::super::json_schema_from_ir_type(call.result_type).map_err(|msg| {
                    Error::AgentDiagnostic(format!(
                        "[E_SCHEMA_MISMATCH] cannot derive provider JSON Schema for `{}`: {msg}",
                        adapter.id
                    ))
                })?,
            ),
        };
        let result_schema = adapter
            .config
            .result_schema
            .as_ref()
            .or(derived_schema.as_ref())
            .ok_or(Error::InvalidDeclaration)?;
        let optional_wire_format = if derived_schema.is_some() {
            super::super::OptionalWireFormat::BareNullable
        } else {
            super::super::OptionalWireFormat::Configured
        };
        let per_turn_ceiling = adapter
            .config
            .max_input_tokens
            .checked_add(adapter.config.max_output_tokens)
            .ok_or(afl_engine::storage::Error::Budget)?;
        let max_turns =
            super::super::readonly_workspace::effective_turns(adapter.config.max_readonly_turns)
                .map_err(|_| Error::InvalidDeclaration)?;
        super::super::readonly_workspace::dispatch_turns_with_limit(
            readonly_ws,
            call,
            arguments,
            result_schema,
            optional_wire_format,
            deadline,
            request_limit,
            per_turn_ceiling,
            max_turns,
            || adapter.verify_live_grant(call),
            |turn_args, schema| {
                adapter.run_cli_turn(call, &turn_args, deadline, request_limit, schema)
            },
        )
    }

    #[test]
    fn claude_live_grant_refuses_finite_budget_and_revocation_mid_inspection() {
        use afl_engine::storage::FrameKey;
        use std::{os::unix::fs::PermissionsExt, sync::atomic::AtomicBool};

        let dir = tempfile::tempdir().unwrap();
        let auth_root = dir.path().join("auth");
        std::fs::create_dir(&auth_root).unwrap();
        std::fs::set_permissions(&auth_root, std::fs::Permissions::from_mode(0o700)).unwrap();

        let claude_home = dir.path().join("claude-home");
        std::fs::create_dir(&claude_home).unwrap();
        std::fs::set_permissions(&claude_home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let canon_home = claude_home.canonicalize().unwrap();

        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(ws.join("note.txt"), "hello-claude").unwrap();
        let canon_ws = ws.canonicalize().unwrap();

        let launch_log = dir.path().join("launches.log");
        let ledger_path = auth_root.join("grants.json");
        let fake_claude = dir.path().join("fake-claude");
        // On turn 1, return an `inspect` action with 25 total tokens AND flip `"revoked": true`
        // in the test auth ledger before exiting so the next turn must fail live grant recheck.
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "$*" = 'auth status --json' ]; then
    echo '{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}}'
    exit 0
fi
echo launched >> '{}'
cat >/dev/null
if [ -f '{}' ]; then
    python3 -c 'import json, sys; p = sys.argv[1]; d = json.load(open(p)); d["grants"][0]["revoked"] = True; json.dump(d, open(p, "w"))' '{}'
fi
printf '%s\n' '{{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}}'
reply='{{"action":"inspect","tool":"read_file","path":"note.txt","pattern":null,"result":null}}'
printf '{{"type":"assistant","message":{{"id":"msg-1","model":"claude-opus-5-6","content":[{{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}}],"usage":{{"input_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":10}}}}}}\n' "$reply"
printf '{{"type":"result","subtype":"success","is_error":false,"usage":{{"input_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":10}},"modelUsage":{{"claude-opus-5-6":{{"inputTokens":15,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":10}}}},"result":"{{}}","structured_output":%s}}\n' "$reply"
"#,
            launch_log.display(),
            ledger_path.display(),
            ledger_path.display(),
        );
        std::fs::write(&fake_claude, &script).unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let canon_exe = fake_claude.canonicalize().unwrap();
        let exe_digest = digest(&std::fs::read(&canon_exe).unwrap());

        let config = Configuration {
            pin_digest: Some("sha256:pin".into()),
            repository: Some("local/example".into()),
            allowed_repositories: std::collections::BTreeSet::new(),
            authority_instance_id: "claude-test".into(),
            executable: canon_exe,
            executable_digest: exe_digest,
            claude_config_dir: canon_home,
            credential_ref: "claude-profile:fixture".into(),
            model: MODEL.into(),
            effort: "low".into(),
            max_attempts: 4,
            max_attempt_ms: 30_000,
            max_input_tokens: 2000,
            max_output_tokens: 100,
            max_stream_bytes: 65_536,
            max_result_bytes: 16_384,
            result_schema: None,
            artifact_directory: None,
            readonly_workspace: Some(canon_ws),
            max_readonly_turns: Some(4),
            max_request_bytes: Some(65_536),
            implementer: None,
            allow_user_home: false,
        };

        let frame = FrameKey::new("fk1:claude-ws").unwrap();
        let args = json!({"context": {"max_tokens": 2000, "include": ["inspect"], "mounts": {}}});
        let result_type =
            json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
        let pin = OperationPin {
            adapter_digest: "sha256:test".into(),
            authority_instance_id: "claude-test".into(),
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
        let ws_call = Call {
            frame: &frame,
            operation: AGENT,
            provider: Some("claude"),
            arguments: &args,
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
        // 1. Finite token-budgeted grant is refused BEFORE launching the Claude CLI.
        let finite_adapter = ClaudeSubscription {
            id: "claude",
            config: config.clone(),
            local_git: None,
            schema: None,
            live_grant: Some(super::super::LiveGrantBinding {
                grant_id: "grant-finite".into(),
                run_id: "run-claude-1".into(),
                repository: "local/example".into(),
                provider_backend: CLAUDE_SUBSCRIPTION_BACKEND.into(),
                strict_token_ceiling: true,
            }),
        };
        let finite_err = exercise_mediated_turns(&finite_adapter, &ws_call).unwrap_err();
        assert!(
            finite_err
                .to_string()
                .contains("E_HARD_TOKEN_CEILING_UNSUPPORTED"),
            "{finite_err}"
        );
        assert!(
            !launch_log.exists(),
            "Claude CLI must not launch under a finite-budget grant"
        );

        // 2. Active unlimited grant revoked between turn 1 inspection and turn 2 launch:
        //    turn 2 must be blocked and turn 1's observed token usage (25) must be preserved.
        crate::auth::test_issue_and_reserve_unlimited_grant(
            &auth_root,
            "grant-claude-live",
            "run-claude-1",
            CLAUDE_SUBSCRIPTION_BACKEND,
            "local/example",
        );
        let live_adapter = ClaudeSubscription {
            id: "claude",
            config: config.clone(),
            local_git: None,
            schema: None,
            live_grant: Some(super::super::LiveGrantBinding {
                grant_id: "grant-claude-live".into(),
                run_id: "run-claude-1".into(),
                repository: "local/example".into(),
                provider_backend: CLAUDE_SUBSCRIPTION_BACKEND.into(),
                strict_token_ceiling: false,
            }),
        };
        let err = crate::auth::with_test_auth_dir(&auth_root, || {
            exercise_mediated_turns(&live_adapter, &ws_call)
        })
        .unwrap_err();

        let launches = std::fs::read_to_string(&launch_log).unwrap();
        assert_eq!(
            launches.lines().count(),
            1,
            "turn 2 must not launch after grant revocation"
        );
        match err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(
                    source.to_string().contains("has been revoked"),
                    "expected revoked grant refusal, got: {source}"
                );
                assert_eq!(usage.tokens, 25);
            }
            other => panic!("expected ObservedProviderUsage(revoked), got {other:?}"),
        }

        // 3. Grant revoked *during* `claude auth status --json` on turn 2:
        //    the login probe returns loggedIn:true after revoking the grant, yet `-p` inference
        //    must NOT start on turn 2 and turn 1's 25 observed tokens must still be preserved.
        let probe_launch_log = dir.path().join("probe-launches.log");
        let probe_counter = dir.path().join("probe-count");
        let auth_root_probe = dir.path().join("auth-probe");
        std::fs::create_dir(&auth_root_probe).unwrap();
        std::fs::set_permissions(&auth_root_probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let probe_ledger_path = auth_root_probe.join("grants.json");
        let fake_claude_probe = dir.path().join("fake-claude-probe-revoke");
        let probe_script = format!(
            r#"#!/bin/sh
set -eu
if [ "$*" = 'auth status --json' ]; then
    count=0
    if [ -f '{counter}' ]; then
        count=$(cat '{counter}')
    fi
    count=$((count + 1))
    echo "$count" > '{counter}'
    if [ "$count" -ge 2 ] && [ -f '{ledger}' ]; then
        python3 -c 'import json, sys; p = sys.argv[1]; d = json.load(open(p)); d["grants"][0]["revoked"] = True; json.dump(d, open(p, "w"))' '{ledger}'
    fi
    echo '{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}}'
    exit 0
fi
echo launched >> '{launches}'
cat >/dev/null
printf '%s\n' '{{"type":"system","subtype":"init","model":"claude-opus-5-6","apiKeySource":"none","mcp_servers":[],"tools":["StructuredOutput"]}}'
reply='{{"action":"inspect","tool":"read_file","path":"note.txt","pattern":null,"result":null}}'
printf '{{"type":"assistant","message":{{"id":"msg-1","model":"claude-opus-5-6","content":[{{"type":"tool_use","id":"call-1","name":"StructuredOutput","input":%s}}],"usage":{{"input_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":10}}}}}}\n' "$reply"
printf '{{"type":"result","subtype":"success","is_error":false,"usage":{{"input_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":10}},"modelUsage":{{"claude-opus-5-6":{{"inputTokens":15,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":10}}}},"result":"{{}}","structured_output":%s}}\n' "$reply"
"#,
            counter = probe_counter.display(),
            ledger = probe_ledger_path.display(),
            launches = probe_launch_log.display(),
        );
        std::fs::write(&fake_claude_probe, &probe_script).unwrap();
        std::fs::set_permissions(&fake_claude_probe, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let canon_probe_exe = fake_claude_probe.canonicalize().unwrap();
        let probe_exe_digest = digest(&std::fs::read(&canon_probe_exe).unwrap());
        let probe_config = Configuration {
            executable: canon_probe_exe,
            executable_digest: probe_exe_digest,
            ..config
        };
        crate::auth::test_issue_and_reserve_unlimited_grant(
            &auth_root_probe,
            "grant-claude-probe",
            "run-claude-1",
            CLAUDE_SUBSCRIPTION_BACKEND,
            "local/example",
        );
        let probe_adapter = ClaudeSubscription {
            id: "claude",
            config: probe_config,
            local_git: None,
            schema: None,
            live_grant: Some(super::super::LiveGrantBinding {
                grant_id: "grant-claude-probe".into(),
                run_id: "run-claude-1".into(),
                repository: "local/example".into(),
                provider_backend: CLAUDE_SUBSCRIPTION_BACKEND.into(),
                strict_token_ceiling: false,
            }),
        };
        let probe_err = crate::auth::with_test_auth_dir(&auth_root_probe, || {
            exercise_mediated_turns(&probe_adapter, &ws_call)
        })
        .unwrap_err();
        let probe_launches = std::fs::read_to_string(&probe_launch_log).unwrap();
        assert_eq!(
            probe_launches.lines().count(),
            1,
            "turn 2 `-p` inference must not launch when grant is revoked during `auth status --json`"
        );
        match probe_err {
            reducer::Error::ObservedProviderUsage { source, usage } => {
                assert!(
                    source.to_string().contains("has been revoked"),
                    "expected revoked grant refusal after login probe, got: {source}"
                );
                assert_eq!(usage.tokens, 25);
            }
            other => panic!("expected ObservedProviderUsage(revoked), got {other:?}"),
        }
    }
}
