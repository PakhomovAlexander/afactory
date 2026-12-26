//! Host-admitted, read-only Codex CLI using its own ChatGPT authentication.

use std::{
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, SupervisedError, run_supervised_captured_bounded_until};
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    pool::CODEX_SUBSCRIPTION_BACKEND,
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::{EffectRequest, MemoryScopeKey},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    AGENT, LoadedPin, LocalGit, Result, alias, context, digest, implementer, messages, refused,
};
use crate::lang::{
    config::Provider,
    lifecycle::{
        execution::verify_executable_file,
        local_git::{self, APPLY, CHECK},
    },
};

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
    pub(in crate::lang::lifecycle) codex_home: PathBuf,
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
    pub(in crate::lang::lifecycle) max_request_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) codex_implementer: Option<implementer::Configuration>,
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
            af_runner_codex::PROVIDER.authority,
            &settings.model,
            Some(&settings.reasoning_effort),
        )
        .map_err(|_| refused("invalid AFL Codex subscription model or reasoning effort"))?;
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
                "AFL Codex subscription differs from the admitted Pin or scope (provider `{id}`, mismatched: {})",
                mismatches.join(", ")
            )));
        }
        if let Some(directory) = &self.artifact_directory {
            context::check_artifact_directory(directory)?;
        }
        let requires_readonly_workspace = pin.program.ir().opcodes.iter().any(|op| {
            op.op == "call"
                && op.operands["harness"] == "afl-harness@1"
                && super::alias(&op.operands["args"]["provider"]) == Some(id)
                && op.operands.get("workspace_access").and_then(Value::as_str) == Some("readonly")
        });
        if requires_readonly_workspace && self.readonly_workspace.is_none() {
            return Err(refused(format!(
                "AFL Codex subscription provider `{id}` declares `workspace_access: readonly`, but no readonly_workspace is configured (pass `--workspace <DIR>` to `af lang run` or set `readonly_workspace` in host admission / providers.d)"
            )));
        }
        if let Some(limit) = self.max_request_bytes
            && !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024).contains(&limit)
        {
            return Err(refused("invalid AFL Codex subscription limits"));
        }
        if !pin
            .trust
            .allows_workflow_operation(&run.workflow, &run.repository, AGENT)
            .map_err(refused)?
        {
            return Err(refused(
                "AFL Codex subscription is outside the signed workflow scope",
            ));
        }
        pin.trust
            .check_execution_operation(AGENT)
            .map_err(refused)?;
        let per_turn = self
            .max_input_tokens
            .checked_add(self.max_output_tokens)
            .ok_or_else(|| refused("invalid AFL Codex subscription token ceiling"))?;
        let turns = if self.codex_implementer.is_some() {
            implementer::TURNS
        } else if requires_readonly_workspace {
            super::readonly_workspace::TURNS
        } else {
            1
        };
        let ceiling = per_turn
            .checked_mul(turns)
            .filter(|tokens| i64::try_from(*tokens).is_ok())
            .ok_or_else(|| refused("invalid AFL Codex subscription token ceiling"))?;
        if self.max_attempt_ms == 0
            || self.max_input_tokens == 0
            || self.max_output_tokens == 0
            || !(1..=af_process::MAX_CAPTURED_STREAM_BYTES).contains(&self.max_stream_bytes)
            || !(1..=self.max_stream_bytes).contains(&self.max_result_bytes)
        {
            return Err(refused("invalid AFL Codex subscription limits"));
        }
        let count = bounded_subscription_attempts(
            &pin.program.ir().opcodes,
            id,
            self.max_attempt_ms,
            self.codex_implementer.is_some(),
        )?;
        if !(1..=self.max_attempts).contains(&count) {
            return Err(refused(format!(
                "AFL Codex subscription `{id}` requires {count} static attempt(s), which exceeds the admitted attempt count (max_attempts = {})",
                self.max_attempts
            )));
        }
        let adapter_digest = if let Some(implementer) = &self.codex_implementer {
            implementer.admit_subscription(id, settings)?;
            let repository =
                repository.ok_or_else(|| refused("missing AFL implementer repository"))?;
            digest(
                &serde_json::to_vec(&("afl/codex-subscription-implementer@1", self, repository))
                    .map_err(refused)?,
            )
        } else {
            digest(&serde_json::to_vec(&("afl/codex-subscription@1", self)).map_err(refused)?)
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
    ) -> Result<Subscription<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = match &self.result_schema {
            Some(explicit) => Some(
                jsonschema::validator_for(explicit)
                    .map_err(|_| refused("invalid AFL Codex subscription result schema"))?,
            ),
            None => None,
        };
        Ok(Subscription {
            id,
            config: self.clone(),
            local_git,
            schema,
            live_grant: None,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        if self.allow_user_home {
            super::antigravity::verify_user_executable_file(
                &self.executable,
                &self.executable_digest,
            )?;
            check_shebang_resolvable(&self.executable)?;
            let metadata = fs::symlink_metadata(&self.codex_home).map_err(|error| {
                refused(format!(
                    "checking Codex home `{}`: {error}",
                    self.codex_home.display()
                ))
            })?;
            let expected_uid = nix::unistd::geteuid().as_raw();
            let mode = metadata.mode() & 0o7777;
            if !self.codex_home.is_absolute()
                || self.codex_home.canonicalize().map_err(refused)? != self.codex_home
                || !metadata.is_dir()
                || metadata.mode() & 0o077 != 0
                || metadata.uid() != expected_uid
            {
                return Err(refused(format!(
                    "AFL Codex subscription requires an account-owned private Codex home: `{}` has uid {} and mode {:04o} (expected canonical directory owned by uid {} with mode 0700)",
                    self.codex_home.display(),
                    metadata.uid(),
                    mode,
                    expected_uid
                )));
            }
        } else {
            verify_executable_file(&self.executable, &self.executable_digest)?;
            check_shebang_resolvable(&self.executable)?;
            crate::lang::lifecycle::host::require_private_user_dir(
                &self.codex_home,
                "AFL Codex subscription home",
            )?;
        }
        if let Some(workspace) = &self.readonly_workspace {
            super::antigravity::verify_readonly_workspace(workspace, self.allow_user_home)?;
        }
        Ok(())
    }
}

fn settings<'a>(id: &str, pin: &'a LoadedPin) -> Result<&'a Provider> {
    pin.environment
        .provider(id)
        .filter(|p| p.backend == CODEX_SUBSCRIPTION_BACKEND)
        .ok_or_else(|| refused("AFL Codex subscription is absent from the pinned environment"))
}

pub(in crate::lang::lifecycle) struct Subscription<'a> {
    id: &'a str,
    config: Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: Option<jsonschema::Validator>,
    live_grant: Option<super::LiveGrantBinding>,
}

impl Subscription<'_> {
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
                    "[E_HARD_TOKEN_CEILING_UNSUPPORTED] provider `{}` (`codex` CLI) cannot enforce a hard pre-inference token ceiling for strict-budget grant `{}`; omit `--strict-budget` for soft per-attempt enforcement, use `--tokens unlimited` / `af auth yolo --enable`, or use an HTTPS inference provider with hard budget enforcement",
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
            || call.placement.is_some()
            || call.timeout > Duration::from_millis(self.config.max_attempt_ms)
            || call
                .arguments
                .get("model")
                .is_some_and(|model| model != &self.config.model)
        {
            return Err(Error::PermitDenied.into());
        }
        if !call.memory_bindings.iter().all(|binding| {
            binding.read_only
                && MemoryScopeKey::parse(&binding.scope_key).is_ok()
                && matches!(binding.kind.as_str(), "key_value" | "event_log")
        }) {
            return Err(Error::PermitDenied.into());
        }
        if let Some(implementer) = &self.config.codex_implementer {
            implementer.authorize_scope(self.local_git, trust, run, call)?;
        } else {
            let tools_ok = if call.workspace_access == Some("readonly") {
                call.tools.iter().all(|tool| {
                    tool.as_str()
                        .is_some_and(super::readonly_workspace::is_supported_tool)
                })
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
        let schema = serde_json::to_vec(active_schema)?;
        if prompt.len().saturating_add(schema.len()) > request_limit
            || af_telemetry::redact::carries_auth_material(prompt.as_bytes())
        {
            return Err(Error::InvalidArguments.into());
        }
        // The installed CLI owns credentials. AF never opens or copies its auth store.
        config
            .verify_installation()
            .map_err(|err| reducer::Error::Reference(err.message))?;
        // Use the enrolled profile's private filesystem location, independent of a
        // caller's TMPDIR or a candidate checkout's project configuration.
        let scratch =
            tempfile::tempdir_in(&config.codex_home).map_err(|_| Error::ConfinementUnavailable)?;
        let schema_path = scratch.path().join("schema.json");
        fs::write(&schema_path, schema).map_err(|_| Error::ConfinementUnavailable)?;
        let login = run_supervised_captured_bounded_until(
            self.command(scratch.path()).args(["login", "status"]),
            None,
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(call.cancellation),
            1024,
        );
        if let Some(diagnostic) = exec_failure_diagnostic(
            "Codex",
            "login status",
            &login.status,
            &login.stderr,
            Some(NATIVE_CODEX_HINT),
        ) {
            return Err(Error::AgentDiagnostic(diagnostic).into());
        }
        if login.truncation.is_truncated() {
            return Err(Error::AgentDiagnostic(
                "Codex login status output exceeded the capture limit".into(),
            )
            .into());
        }
        if !login.status.is_ok_and(|exit| exit.success())
            || ![&login.stdout, &login.stderr].iter().any(|bytes| {
                std::str::from_utf8(bytes)
                    .is_ok_and(|text| text.trim() == "Logged in using ChatGPT")
            })
        {
            return Err(Error::AgentDiagnostic(
                "Codex requires ChatGPT sign-in in the admitted profile".into(),
            )
            .into());
        }

        let mut command = self.command(scratch.path());
        command.args([
            "--ask-for-approval",
            "never",
            "-c",
            "model_provider=\"openai\"",
            "-c",
            "web_search=\"disabled\"",
            "-c",
            "mcp_servers={}",
            "-c",
            "plugins={}",
            "-c",
            "project_doc_max_bytes=0",
            "-c",
            "analytics.enabled=false",
            "-c",
            "otel.exporter=\"none\"",
            "-c",
            "otel.metrics_exporter=\"none\"",
            "-c",
            "otel.trace_exporter=\"none\"",
            "-c",
            "features.goals=false",
            "-c",
            "features.memories=false",
            "-c",
            "features.shell_snapshot=false",
            "-c",
            "features.hooks=false",
            "-c",
            "features.apps=false",
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.view_image=false",
        ]);
        // Provider CLI turns always execute with shell and code-mode tools disabled; readonly
        // workspace inspection is mediated strictly in-process by `readonly_workspace`.
        command.args([
            "-c",
            "features.shell_tool=false",
            "-c",
            "features.code_mode=false",
            "-c",
            "features.code_mode_host=false",
        ]);
        command.args([
            "exec",
            "--json",
            "--ephemeral",
            "--ignore-user-config",
            "--ignore-rules",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--model",
        ]);
        command
            .arg(&config.model)
            .arg("-c")
            .arg(format!("model_reasoning_effort={:?}", config.effort));
        command.arg("--output-schema").arg(schema_path).arg("-");
        let capture = run_supervised_captured_bounded_until(
            &mut command,
            Some(prompt.into_bytes()),
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(call.cancellation),
            config.max_stream_bytes,
        );
        let transcript = Transcript::parse(&capture.stdout);
        let usage = transcript.usage.and_then(|(input, output)| {
            Some(Allowance {
                cost_microusd: 0,
                tokens: input.checked_add(output)?,
            })
        });
        let clean_turn = capture.status.as_ref().is_ok_and(|exit| exit.success())
            && !capture.truncation.is_truncated()
            && !transcript.invalid
            && transcript.completed;
        let confirmed_usage = clean_turn.then_some(usage).flatten();
        let result: reducer::Result<Value> = (|| {
            if !clean_turn
                && !transcript.completed
                && transcript.reply.is_none()
                && transcript.usage.is_none()
                && let Some(diagnostic) = exec_turn_failure_diagnostic(
                    "Codex",
                    &capture.status,
                    &capture.stderr,
                    Some(NATIVE_CODEX_HINT),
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
            if !capture.status.as_ref().is_ok_and(|exit| exit.success()) {
                let code_desc = match &capture.status {
                    Ok(status) => format!("exit status {status}"),
                    Err(err) => format!("spawn/wait error: {err:?}"),
                };
                let stderr_line = String::from_utf8_lossy(&capture.stderr)
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| {
                        if af_telemetry::redact::carries_auth_material(l.as_bytes()) {
                            "<stderr omitted: matched auth-material filter>".to_string()
                        } else {
                            l.chars().take(240).collect()
                        }
                    })
                    .unwrap_or_else(|| "no stderr output".into());
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` (`codex`) failed ({code_desc}): {stderr_line}",
                    self.id
                ))
                .into());
            }
            if let Some(disallowed) = &transcript.disallowed_item {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_DISALLOWED_TOOL] provider `{}` (`codex`) emitted disallowed item `{disallowed}`",
                    self.id
                ))
                .into());
            }
            if !clean_turn {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_PROVIDER_CLI_EXIT] provider `{}` (`codex`) returned an incomplete or malformed JSON event stream",
                    self.id
                ))
                .into());
            }
            if let Some((input, output)) = transcript.usage
                && (input > config.max_input_tokens
                    || output > config.max_output_tokens
                    || usage.is_none())
            {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_TOKEN_CEILING_EXCEEDED] provider `{}` observed usage (input={input}, output={output}) exceeded ceiling (max_input_tokens={}, max_output_tokens={})",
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
            if af_telemetry::redact::carries_auth_material(reply.as_bytes())
                || af_telemetry::redact::looks_like_credential(&reply)
            {
                return Err(Error::AgentDiagnostic(format!(
                    "[E_REDACT_AUTH_MATERIAL] provider `{}` output matched auth-material redaction filter (content redacted)",
                    self.id
                ))
                .into());
            }
            let value: Value = serde_json::from_str(&reply).map_err(|err| {
                Error::AgentDiagnostic(format!(
                    "[E_SCHEMA_MISMATCH] provider `{}` output is not valid JSON: {err}",
                    self.id
                ))
            })?;
            let schema_err = match (schema_override, &self.schema) {
                (Some(override_schema), _) => {
                    let validator = jsonschema::validator_for(override_schema)
                        .map_err(|_| Error::InvalidDeclaration)?;
                    validator.iter_errors(&value).next().map(|err| {
                        let path = err.instance_path().to_string();
                        let label = if path.is_empty() {
                            "<root>"
                        } else {
                            path.as_str()
                        };
                        format!(
                            "at `{label}`: {}",
                            err.to_string().chars().take(200).collect::<String>()
                        )
                    })
                }
                (None, Some(validator)) => validator.iter_errors(&value).next().map(|err| {
                    let path = err.instance_path().to_string();
                    let label = if path.is_empty() {
                        "<root>"
                    } else {
                        path.as_str()
                    };
                    format!(
                        "at `{label}`: {}",
                        err.to_string().chars().take(200).collect::<String>()
                    )
                }),
                (None, None) => {
                    let validator = jsonschema::validator_for(active_schema)
                        .map_err(|_| Error::InvalidDeclaration)?;
                    validator.iter_errors(&value).next().map(|err| {
                        let path = err.instance_path().to_string();
                        let label = if path.is_empty() {
                            "<root>"
                        } else {
                            path.as_str()
                        };
                        format!(
                            "at `{label}`: {}",
                            err.to_string().chars().take(200).collect::<String>()
                        )
                    })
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
                super::normalize_optional_fields(call.result_type, value)
            } else {
                value
            };
            Ok(normalized)
        })();
        super::with_observed_usage(result, confirmed_usage)
    }

    fn command(&self, scratch: &std::path::Path) -> Command {
        let mut command = Command::new(&self.config.executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", scratch)
            .env("TMPDIR", scratch)
            .env("CODEX_HOME", &self.config.codex_home)
            .current_dir(scratch);
        command.args([
            "-c",
            "cli_auth_credentials_store=\"file\"",
            "-c",
            "forced_login_method=\"chatgpt\"",
        ]);
        command
    }
}

impl Adapter for Subscription<'_> {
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
        let deadline = Instant::now()
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        let input_limit = self.input_limit(call)?;
        let request_limit = self.request_limit(input_limit)?;
        if let Some(implementer) = &self.config.codex_implementer {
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
        let mut arguments = call.arguments.clone();
        context::prepare(
            self.config.artifact_directory.as_deref(),
            &mut arguments,
            request_limit,
            self.local_git.as_ref(),
        )?;
        context::append_captured_memory_snapshots(
            &mut arguments,
            &call.memory_bindings,
            &call.memory_snapshots,
            request_limit,
        )?;
        match call.workspace_access {
            Some("readonly") => {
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
                let per_turn_ceiling = self
                    .config
                    .max_input_tokens
                    .checked_add(self.config.max_output_tokens)
                    .ok_or(afl_engine::storage::Error::Budget)?;
                super::readonly_workspace::dispatch_turns(
                    readonly_ws,
                    call,
                    arguments,
                    result_schema,
                    deadline,
                    request_limit,
                    per_turn_ceiling,
                    || self.verify_live_grant(call),
                    |turn_args, schema| {
                        self.run_cli_turn(call, &turn_args, deadline, request_limit, schema)
                    },
                )
            }
            None | Some("none") => {
                self.run_cli_turn(call, &arguments, deadline, request_limit, None)
            }
            Some(_) => Err(Error::InvalidDeclaration.into()),
        }
    }
}

#[derive(Default)]
struct Transcript {
    started: bool,
    completed: bool,
    invalid: bool,
    disallowed_item: Option<String>,
    usage: Option<(u64, u64)>,
    reply: Option<String>,
}

impl Transcript {
    fn parse(stdout: &[u8]) -> Self {
        let mut turn = Self::default();
        for line in stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                turn.invalid = true;
                continue;
            };
            match (event["type"].as_str(), event["item"]["type"].as_str()) {
                (Some("turn.completed"), _) if !turn.completed => {
                    turn.completed = true;
                    turn.usage = event["usage"]["input_tokens"]
                        .as_u64()
                        .zip(event["usage"]["output_tokens"].as_u64());
                    turn.invalid |= event.get("usage").is_some() && turn.usage.is_none();
                }
                (Some("turn.completed"), _) => {
                    turn.invalid = true;
                    turn.usage = None;
                }
                (Some("item.completed"), Some("agent_message")) if !turn.completed => {
                    turn.reply = event["item"]["text"].as_str().map(str::to_owned);
                }
                (
                    Some("item.started" | "item.updated" | "item.completed"),
                    Some("reasoning" | "agent_message"),
                ) if !turn.completed => {}
                (Some("item.completed"), Some("error"))
                    if !turn.started && !turn.completed && turn.reply.is_none() => {}
                (Some("thread.started"), _) if !turn.started && !turn.completed => {}
                (Some("turn.started"), _) if !turn.started && !turn.completed => {
                    turn.started = true;
                }
                (ev_type, item_type) => {
                    if let Some(it) = item_type {
                        turn.disallowed_item.get_or_insert_with(|| it.to_owned());
                    } else if let Some(ev) = ev_type {
                        turn.disallowed_item.get_or_insert_with(|| ev.to_owned());
                    }
                    turn.invalid = true;
                }
            }
        }
        turn
    }
}

pub(super) fn bounded_subscription_attempts(
    opcodes: &[afl_ir::Opcode],
    id: &str,
    max_attempt_ms: u64,
    is_implementer: bool,
) -> Result<usize> {
    let mut matching_calls = 0usize;
    for op in opcodes {
        let args = &op.operands;
        if args["harness"] != "afl-harness@1" || alias(&args["args"]["provider"]) != Some(id) {
            continue;
        }
        matching_calls += 1;
        let scope_ok = if is_implementer {
            args["read_only"] == false
                && args["tools"].as_array().is_some_and(|tools| {
                    tools.len() == 2
                        && [APPLY, CHECK]
                            .iter()
                            .all(|name| tools.iter().any(|tool| tool == *name))
                })
        } else {
            let is_readonly_ws =
                args.get("workspace_access").and_then(Value::as_str) == Some("readonly");
            args["read_only"] == true
                && args["tools"].as_array().is_some_and(|tools| {
                    if is_readonly_ws {
                        tools.iter().all(|tool| {
                            tool.as_str()
                                .is_some_and(super::readonly_workspace::is_supported_tool)
                        })
                    } else {
                        tools.is_empty()
                    }
                })
        };
        if !scope_ok
            || (is_implementer && args.get("memory").is_some())
            || args.get("placement").is_some()
            || args["timing"]["retries"] != 0
            || args["timing"]["timeout_ms"]
                .as_u64()
                .is_none_or(|ms| ms > max_attempt_ms)
        {
            return Err(refused(
                "AFL Codex subscription requires bounded read-only calls",
            ));
        }
        for parent in opcodes {
            if !op
                .path
                .strip_prefix(&parent.path)
                .is_some_and(|tail| tail.starts_with('/'))
            {
                continue;
            }
            match parent.op.as_str() {
                "for_each" | "for" | "revise" => {
                    if parent.operands["upper_bound"]
                        .as_u64()
                        .is_none_or(|bound| bound == 0)
                    {
                        return Err(refused(
                            "AFL Codex subscription requires bounded read-only calls",
                        ));
                    }
                }
                "branch" | "parallel" => {}
                _ => {
                    return Err(refused(
                        "AFL Codex subscription requires bounded read-only calls",
                    ));
                }
            }
        }
    }

    fn scope_bound(
        opcodes: &[afl_ir::Opcode],
        prefix: &str,
        id: &str,
        visited: &mut usize,
    ) -> Result<usize> {
        let mut total = 0usize;
        for op in opcodes {
            let direct = if prefix.is_empty() {
                !op.path.contains('/')
            } else {
                op.path
                    .strip_prefix(prefix)
                    .and_then(|tail| tail.strip_prefix('/'))
                    .is_some_and(|tail| !tail.contains('/'))
            };
            if !direct {
                continue;
            }
            let contribution = match op.op.as_str() {
                "call"
                    if op.operands["harness"] == "afl-harness@1"
                        && alias(&op.operands["args"]["provider"]) == Some(id) =>
                {
                    *visited += 1;
                    1usize
                }
                "for_each" | "for" | "revise" => {
                    let body = scope_bound(opcodes, &op.path, id, visited)?;
                    if body == 0 {
                        0
                    } else {
                        let bound = op.operands["upper_bound"]
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .ok_or_else(|| {
                                refused("AFL Codex subscription requires bounded read-only calls")
                            })?;
                        body.checked_mul(bound).ok_or_else(|| {
                            refused("AFL Codex subscription exceeds the admitted attempt count")
                        })?
                    }
                }
                "parallel" => scope_bound(opcodes, &op.path, id, visited)?,
                "branch" => {
                    let arms = op.operands["arms"].as_array().ok_or_else(|| {
                        refused("AFL Codex subscription requires bounded read-only calls")
                    })?;
                    let mut max_arm = 0usize;
                    for arm in arms {
                        let arm_body = arm["body"].as_str().ok_or_else(|| {
                            refused("AFL Codex subscription requires bounded read-only calls")
                        })?;
                        let arm_calls = scope_bound(opcodes, arm_body, id, visited)?;
                        max_arm = max_arm.max(arm_calls);
                    }
                    max_arm
                }
                _ => 0,
            };
            total = total.checked_add(contribution).ok_or_else(|| {
                refused("AFL Codex subscription exceeds the admitted attempt count")
            })?;
        }
        Ok(total)
    }

    let mut visited = 0usize;
    let total = scope_bound(opcodes, "", id, &mut visited)?;
    if visited != matching_calls {
        return Err(refused(
            "AFL Codex subscription requires bounded read-only calls",
        ));
    }
    Ok(total)
}

const NATIVE_CODEX_HINT: &str = "If `executable` is a Node/npm wrapper (`#!/usr/bin/env node`), point host admission at the native `codex` binary.";
const KNOWN_INTERPRETERS: &[&str] = &[
    "node", "python", "python3", "sh", "bash", "zsh", "ruby", "perl", "bun", "deno", "tsx", "npx",
    "codex", "agy",
];

fn known_interpreter(token: &str) -> Option<&'static str> {
    KNOWN_INTERPRETERS
        .iter()
        .copied()
        .find(|&name| name == token)
}

fn check_shebang_resolvable(executable: &Path) -> Result<()> {
    let mut file = crate::lang::lifecycle::open_regular(executable)?;
    let mut header = [0u8; 128];
    let len = file.read(&mut header).map_err(refused)?;
    let bytes = &header[..len];
    let Some(rest) = bytes.strip_prefix(b"#!") else {
        return Ok(());
    };
    let line_end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
    let shebang = std::str::from_utf8(&rest[..line_end])
        .unwrap_or("")
        .trim_end_matches('\r')
        .trim();
    let mut tokens = shebang.split_whitespace();
    let Some(interpreter) = tokens.next() else {
        return Ok(());
    };
    if !matches!(interpreter, "/usr/bin/env" | "/bin/env") {
        return Ok(());
    }
    // Only precheck the unambiguous single-argument `#!/usr/bin/env <cmd>` form; leave
    // option-bearing forms (such as `-S -u VAR sh`) to runtime execution diagnostics.
    let Some(cmd) = tokens.next() else {
        return Ok(());
    };
    if cmd.starts_with('-') || cmd.contains('=') || cmd.contains('/') || tokens.next().is_some() {
        return Ok(());
    }
    let resolvable = ["/usr/bin", "/bin"].iter().any(|dir| {
        fs::metadata(Path::new(dir).join(cmd))
            .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
    });
    if !resolvable {
        let safe_cmd = match known_interpreter(cmd) {
            Some(known) => format!("`{known}`"),
            None => "the requested interpreter".to_owned(),
        };
        return Err(refused(format!(
            "AFL Codex subscription executable '{}' uses a `/usr/bin/env` shebang, but {safe_cmd} is not available under restricted PATH=/usr/bin:/bin. {NATIVE_CODEX_HINT}",
            executable.display(),
        )));
    }
    Ok(())
}

fn safe_exec_stderr_reason(stderr: &[u8]) -> Option<String> {
    if stderr.is_empty() || af_telemetry::redact::carries_auth_material(stderr) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr);
    if text
        .lines()
        .any(af_telemetry::redact::looks_like_credential)
    {
        return None;
    }
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    if let Some(rest) = line.strip_prefix("env:") {
        let rest = rest.trim();
        if let Some((raw_cmd, detail)) = rest.split_once(':') {
            let cmd = raw_cmd.trim().trim_matches(|c| matches!(c, '\'' | '"'));
            let detail = detail.trim();
            if detail.eq_ignore_ascii_case("No such file or directory") {
                return Some(match known_interpreter(cmd) {
                    Some(known) => format!("missing interpreter `{known}`"),
                    None => "missing interpreter".into(),
                });
            }
            if detail.eq_ignore_ascii_case("Permission denied") {
                return Some(match known_interpreter(cmd) {
                    Some(known) => {
                        format!("interpreter `{known}` is not executable (permission denied)")
                    }
                    None => "interpreter is not executable (permission denied)".into(),
                });
            }
        }
    }
    if line.ends_with(": command not found") || line.ends_with(": not found") {
        return Some("command or interpreter not found".into());
    }
    if line.contains("bad interpreter") {
        return Some("bad script interpreter".into());
    }
    if line == "Permission denied" || line.ends_with(": Permission denied") {
        return Some("permission denied".into());
    }
    if line == "Exec format error" || line.ends_with(": Exec format error") {
        return Some("exec format error".into());
    }
    if line == "No such file or directory" || line.ends_with(": No such file or directory") {
        return Some("no such file or directory".into());
    }
    None
}

fn format_exec_exit_diagnostic(
    provider: &str,
    step: &str,
    code: i32,
    stderr: &[u8],
    hint: Option<&str>,
) -> String {
    let mut message = format!(
        "{provider} {step} failed to execute under restricted PATH=/usr/bin:/bin (exit {code})"
    );
    if let Some(reason) = safe_exec_stderr_reason(stderr) {
        message.push_str(": ");
        message.push_str(&reason);
    }
    if let Some(hint) = hint {
        message.push_str(". ");
        message.push_str(hint);
    }
    message
}

fn exec_failure_diagnostic(
    provider: &str,
    step: &str,
    status: &std::result::Result<ExitStatus, SupervisedError>,
    stderr: &[u8],
    hint: Option<&str>,
) -> Option<String> {
    match status {
        Err(SupervisedError::TimedOut { .. }) => Some(format!("{provider} {step} timed out")),
        Err(SupervisedError::Cancelled) => Some(format!("{provider} {step} was cancelled")),
        Err(SupervisedError::Spawn(err)) => Some(format!(
            "{provider} executable failed to start during {step}: {}",
            crate::terminal_text(&err.to_string())
        )),
        Err(err) => Some(format!(
            "{provider} {step} supervision failed: {}",
            crate::terminal_text(&err.to_string())
        )),
        Ok(exit) => match exit.code() {
            Some(code @ (126 | 127)) => Some(format_exec_exit_diagnostic(
                provider, step, code, stderr, hint,
            )),
            _ => None,
        },
    }
}

pub(super) fn exec_turn_failure_diagnostic(
    provider: &str,
    status: &std::result::Result<ExitStatus, SupervisedError>,
    stderr: &[u8],
    hint: Option<&str>,
) -> Option<String> {
    match status {
        Err(SupervisedError::Spawn(err)) => Some(format!(
            "{provider} executable failed to start: {}",
            crate::terminal_text(&err.to_string())
        )),
        Ok(exit) => match exit.code() {
            Some(code @ (126 | 127)) => Some(format_exec_exit_diagnostic(
                provider, "turn", code, stderr, hint,
            )),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn transcript_rejects_item_events_after_turn_completed() {
    let trailing = concat!(
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        "\n",
        r#"{"type":"item.updated","item":{"type":"reasoning","text":"trailing"}}"#,
        "\n"
    );
    let parsed = Transcript::parse(trailing.as_bytes());
    assert!(parsed.invalid);

    // Pre-turn startup diagnostics (e.g. disabled code-mode host) before turn.started are allowed,
    // while errors emitted after turn.started remain invalid.
    let pre_turn_notice = concat!(
        r#"{"type":"thread.started","thread_id":"t1"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Code Mode is unavailable"}}"#,
        "\n",
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        "\n"
    );
    let parsed_notice = Transcript::parse(pre_turn_notice.as_bytes());
    assert!(!parsed_notice.invalid && parsed_notice.completed);
    assert_eq!(parsed_notice.usage, Some((10, 5)));

    let mid_turn_error = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"turn failed"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        "\n"
    );
    assert!(Transcript::parse(mid_turn_error.as_bytes()).invalid);

    // Generic tool_call and command_execution items must always fail closed.
    for item_type in ["tool_call", "command_execution"] {
        let with_tool = format!(
            "{{\"type\":\"turn.started\"}}\n{{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_1\",\"type\":\"{item_type}\"}}}}\n{{\"type\":\"item.completed\",\"item\":{{\"id\":\"item_2\",\"type\":\"agent_message\",\"text\":\"{{\\\"accepted\\\":true}}\"}}}}\n{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}\n"
        );
        let parsed_tool = Transcript::parse(with_tool.as_bytes());
        assert!(parsed_tool.invalid);
        assert_eq!(parsed_tool.disallowed_item.as_deref(), Some(item_type));
    }
}

#[cfg(test)]
#[test]
fn codex_subscription_refuses_token_budgeted_grant_before_launch_and_enforces_readonly_tools_and_overbudget()
 {
    use afl_engine::storage::FrameKey;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("note.txt"), "hello-codex").unwrap();

    let launch_log = dir.path().join("launches.log");
    let fake_codex = dir.path().join("fake-codex");
    let mode_file = dir.path().join("mode.txt");
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"login\" ]; then\n    echo \"Logged in using ChatGPT\"\n    exit 0\n  fi\ndone\necho launched >> {}\nmode=$(cat {})\nif [ \"$mode\" = \"overbudget\" ]; then\n  printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"t1\"}}'\n  printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n  printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"summary\\\":\\\"ok\\\"}}\"}}}}'\n  printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":50,\"output_tokens\":999}}}}'\n  exit 0\nfi\nif [ \"$mode\" = \"inspect_list\" ]; then\n  printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"t2\"}}'\n  printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n  printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"action\\\":\\\"inspect\\\",\\\"tool\\\":\\\"list_files\\\",\\\"path\\\":null,\\\"pattern\\\":null,\\\"result\\\":null}}\"}}}}'\n  printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}'\n  exit 0\nfi\nif [ \"$mode\" = \"inspect_read_then_finish\" ]; then\n  count=$(wc -l < {})\n  printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"t3\"}}'\n  printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n  if [ \"$count\" -eq 1 ]; then\n    printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"action\\\":\\\"inspect\\\",\\\"tool\\\":\\\"read_file\\\",\\\"path\\\":\\\"note.txt\\\",\\\"pattern\\\":null,\\\"result\\\":null}}\"}}}}'\n  else\n    printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"action\\\":\\\"finish\\\",\\\"tool\\\":null,\\\"path\\\":null,\\\"pattern\\\":null,\\\"result\\\":{{\\\"summary\\\":\\\"read ok\\\"}}}}\"}}}}'\n  fi\n  printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":10}}}}'\n  exit 0\nfi\n",
        launch_log.display(),
        mode_file.display(),
        launch_log.display(),
    );
    fs::write(&fake_codex, &script).unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let exe_digest = digest(&fs::read(&fake_codex).unwrap());

    let config = Configuration {
        pin_digest: None,
        repository: None,
        allowed_repositories: Default::default(),
        authority_instance_id: "codex-test".into(),
        executable: fs::canonicalize(&fake_codex).unwrap(),
        executable_digest: exe_digest,
        codex_home: fs::canonicalize(&codex_home).unwrap(),
        credential_ref: "*".into(),
        model: "gpt-5.4".into(),
        effort: "medium".into(),
        max_attempts: 4,
        max_attempt_ms: 30_000,
        max_input_tokens: 2000,
        max_output_tokens: 100,
        max_stream_bytes: 65_536,
        max_result_bytes: 16_384,
        result_schema: None,
        artifact_directory: None,
        readonly_workspace: Some(fs::canonicalize(&ws).unwrap()),
        max_request_bytes: Some(65_536),
        codex_implementer: None,
        allow_user_home: true,
    };

    let frame = FrameKey::new("fk1:codex").unwrap();
    let args = json!({"context": {"max_tokens": 2000, "include": ["inspect"], "mounts": {}}});
    let result_type =
        json!({"kind": "record", "value": {"summary": {"kind": "scalar", "value": "Text"}}});
    let pin = OperationPin {
        adapter_digest: "sha256:test".into(),
        authority_instance_id: "codex-test".into(),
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
    let budgeted_adapter = Subscription {
        id: "codex",
        config: config.clone(),
        local_git: None,
        schema: None,
        live_grant: Some(super::LiveGrantBinding {
            grant_id: "grant-finite".into(),
            run_id: "run-1".into(),
            repository: "local/dev".into(),
            provider_backend: CODEX_SUBSCRIPTION_BACKEND.into(),
            strict_token_ceiling: true,
        }),
    };
    let empty_tools: Vec<Value> = Vec::new();
    let plain_call = Call {
        frame: &frame,
        operation: AGENT,
        provider: Some("codex"),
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
    assert!(
        !launch_log.exists(),
        "CLI must not launch for token-budgeted grant"
    );

    // 2. Over-budget response on non-budgeted turn is rejected with observed usage preserved.
    let adapter = Subscription {
        id: "codex",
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
        other => panic!("expected ObservedProviderUsage(E_TOKEN_CEILING_EXCEEDED), got {other:?}"),
    }

    // 3. Readonly workspace tool allowlist: only read_file permitted -> list_files denied, read_file allowed.
    let read_only_tools = vec![Value::String(
        super::readonly_workspace::READ_FILE_TOOL.to_owned(),
    )];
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
}

#[cfg(test)]
#[test]
fn shebang_precheck_skips_ambiguous_env_option_forms() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("env-opts");
    fs::write(&script, "#!/usr/bin/env -S -u SOME_VARIABLE sh\nexit 0\n").unwrap();
    assert!(check_shebang_resolvable(&script).is_ok());

    let missing = dir.path().join("env-missing");
    fs::write(&missing, "#!/usr/bin/env nonexistent_afl_interp_999\n").unwrap();
    assert!(check_shebang_resolvable(&missing).is_err());
}
