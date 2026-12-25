//! Host-admitted Antigravity (`agy`) CLI provider for AFL (read-only and implementer roles).

use std::{
    fs,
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
    storage::EffectRequest,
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
    lifecycle::{execution::verify_executable_file, local_git},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    pin_digest: String,
    repository: String,
    authority_instance_id: String,
    executable: PathBuf,
    executable_digest: String,
    antigravity_home: PathBuf,
    credential_ref: String,
    model: String,
    effort: String,
    max_attempts: usize,
    max_attempt_ms: u64,
    max_input_tokens: u64,
    max_output_tokens: u64,
    max_stream_bytes: usize,
    max_result_bytes: usize,
    result_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_request_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    implementer: Option<implementer::Configuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confined_transport: Option<PathBuf>,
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
        .map_err(|_| refused("invalid AFL Antigravity model or reasoning effort"))?;
        if pin.unsafe_local
            || self.pin_digest != run.pin_digest
            || self.repository != run.repository
            || self.model != settings.model
            || self.effort != settings.reasoning_effort
            || self.credential_ref != settings.credential_ref
            || self.authority_instance_id.is_empty()
        {
            return Err(refused(
                "AFL Antigravity route differs from the admitted Pin or scope",
            ));
        }
        if let Some(directory) = &self.artifact_directory {
            context::check_artifact_directory(directory)?;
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
            self.max_attempt_ms,
            self.implementer.is_some(),
        )?;
        if !(1..=self.max_attempts).contains(&count) {
            return Err(refused(
                "AFL Antigravity route exceeds the admitted attempt count",
            ));
        }
        let adapter_digest = if let Some(implementer) = &self.implementer {
            implementer.admit_antigravity(settings)?;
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
        &'a self,
        id: &'a str,
        pin: &LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<Antigravity<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = jsonschema::validator_for(&self.result_schema)
            .map_err(|_| refused("invalid AFL Antigravity result schema"))?;
        Ok(Antigravity {
            id,
            config: self,
            local_git,
            schema,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        verify_executable_file(&self.executable, &self.executable_digest)?;
        crate::lang::lifecycle::host::require_private_user_dir(
            &self.antigravity_home,
            "AFL Antigravity home",
        )?;
        Ok(())
    }
}

fn settings<'a>(id: &str, pin: &'a LoadedPin) -> Result<&'a Provider> {
    pin.environment
        .provider(id)
        .filter(|p| p.backend == ANTIGRAVITY_BACKEND)
        .ok_or_else(|| refused("AFL Antigravity route is absent from the pinned environment"))
}

pub(in crate::lang::lifecycle) struct Antigravity<'a> {
    id: &'a str,
    config: &'a Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: jsonschema::Validator,
}

impl Antigravity<'_> {
    pub(in crate::lang::lifecycle) fn authorize(
        &self,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        if run.pin_digest != self.config.pin_digest
            || run.repository != self.config.repository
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
        input_limit: u64,
        request_limit: usize,
        schema_override: Option<&Value>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let config = self.config;
        let raw_prompt = messages(arguments, false)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let prompt = if config.implementer.is_none() {
            format!(
                "All required context and source files are already included in this prompt. Tools and filesystem access are disabled for this turn; do not invoke any tool. Respond directly with a single JSON object matching the required output schema.\n\n{raw_prompt}"
            )
        } else {
            raw_prompt
        };
        let active_schema = schema_override.unwrap_or(&config.result_schema);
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
        let scratch = tempfile::tempdir_in(&config.antigravity_home)
            .map_err(|_| Error::ConfinementUnavailable)?;
        let home_dir = resolve_attempt_home(&config.antigravity_home, scratch.path())
            .ok_or(Error::ConfinementUnavailable)?;
        let settings_path = scratch.path().join("settings.json");
        let allow_filesystem = arguments
            .get("context")
            .and_then(|ctx| ctx.get("filesystem"))
            .is_some();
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
        if let Some(ws) = &workspace {
            let host_deny_settings_path = scratch.path().join("host-deny-settings.json");
            let host_deny_settings = json!({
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
            });
            fs::write(&host_deny_settings_path, host_deny_settings.to_string())
                .map_err(|_| Error::ConfinementUnavailable)?;
            let target_schema = schema_override.unwrap_or(&config.result_schema);
            let max_req = request_limit.min(af_connector::protocol::MAX_FRAME_BYTES - 1024);
            let mut turn_idx = 0_usize;
            let outcome = super::confined_transport::run_confined_with_host_transport(
                "antigravity",
                config.confined_transport.as_deref(),
                ws,
                &prompt,
                target_schema,
                max_req,
                input_limit,
                config.max_output_tokens,
                config.max_output_tokens,
                config.max_stream_bytes,
                deadline,
                call.cancellation,
                |turn_prompt, turn_schema, remaining_input, remaining_output| {
                    turn_idx += 1;
                    let turn_schema_path =
                        scratch.path().join(format!("turn-schema-{turn_idx}.json"));
                    let turn_schema_bytes = serde_json::to_vec(turn_schema).map_err(|_| {
                        super::confined_transport::HostTurnError::from(Error::InvalidDeclaration)
                    })?;
                    fs::write(&turn_schema_path, &turn_schema_bytes).map_err(|_| {
                        super::confined_transport::HostTurnError::from(
                            Error::ConfinementUnavailable,
                        )
                    })?;
                    let mut turn_stdin = serde_json::to_vec(&json!({
                        "event": "user",
                        "message": { "content": turn_prompt }
                    }))
                    .map_err(|_| {
                        super::confined_transport::HostTurnError::from(Error::InvalidDeclaration)
                    })?;
                    turn_stdin.push(b'\n');

                    let mut host_cmd = Command::new(&config.executable);
                    host_cmd
                        .env_clear()
                        .env("PATH", "/usr/bin:/bin")
                        .env("HOME", &home_dir)
                        .env("TMPDIR", scratch.path())
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_ATTR_NOSYSTEM", "1")
                        .current_dir(scratch.path())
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
                        .arg(&turn_schema_path)
                        .arg("--sandbox")
                        .arg("--settings")
                        .arg(&host_deny_settings_path);

                    let capture = run_supervised_captured_bounded_until(
                        &mut host_cmd,
                        Some(turn_stdin),
                        deadline,
                        ExitPolicy::KillProcessGroup,
                        Some(call.cancellation),
                        config.max_stream_bytes,
                    );
                    let transcript = Transcript::parse(&capture.stdout, &config.model, false);
                    remove_transcripts(
                        &config.antigravity_home,
                        transcript.conversation_id.as_deref(),
                    );
                    let clean_turn = capture.status.as_ref().is_ok_and(|exit| exit.success())
                        && !capture.truncation.is_truncated()
                        && !transcript.invalid
                        && transcript.init_seen
                        && transcript.model_verified
                        && transcript.completed;
                    let confirmed_turn_usage = (!capture.truncation.is_truncated()
                        && !transcript.usage_ambiguous)
                        .then_some(transcript.usage)
                        .flatten();
                    if !clean_turn {
                        let error = if let Some(diagnostic) = exec_turn_failure_diagnostic(
                            "Antigravity",
                            &capture.status,
                            &capture.stderr,
                            None,
                        ) {
                            Error::AgentDiagnostic(diagnostic)
                        } else {
                            Error::InvalidResult
                        };
                        return Err(super::confined_transport::HostTurnError {
                            error,
                            observed_usage: confirmed_turn_usage,
                        });
                    }
                    let (input_tokens, output_tokens) =
                        transcript
                            .usage
                            .ok_or(super::confined_transport::HostTurnError {
                                error: Error::InvalidResult,
                                observed_usage: None,
                            })?;
                    if input_tokens > remaining_input || output_tokens > remaining_output {
                        return Err(super::confined_transport::HostTurnError {
                            error: Error::InvalidResult,
                            observed_usage: Some((input_tokens, output_tokens)),
                        });
                    }
                    let reply =
                        transcript
                            .reply
                            .ok_or(super::confined_transport::HostTurnError {
                                error: Error::InvalidResult,
                                observed_usage: Some((input_tokens, output_tokens)),
                            })?;
                    let reply_json = strip_markdown_json_fence(&reply).to_string();
                    Ok(super::confined_transport::HostTurnResult {
                        reply: reply_json,
                        input_tokens,
                        output_tokens,
                    })
                },
            );
            let result = (|| {
                let exec = outcome.result?;
                if exec.reply.len() > config.max_result_bytes {
                    return Err(Error::InvalidResult.into());
                }
                let reply_json = strip_markdown_json_fence(&exec.reply);
                let value: Value =
                    serde_json::from_str(reply_json).map_err(|_| Error::InvalidResult)?;
                if af_telemetry::redact::carries_auth_material(exec.reply.as_bytes())
                    || value_carries_auth_material(&value)
                {
                    return Err(Error::InvalidResult.into());
                }
                let valid = match schema_override {
                    Some(override_schema) => jsonschema::validator_for(override_schema)
                        .map_err(|_| Error::InvalidDeclaration)?
                        .is_valid(&value),
                    None => self.schema.is_valid(&value),
                };
                if !valid {
                    return Err(Error::InvalidResult.into());
                }
                Ok(value)
            })();
            return super::with_observed_usage(result, outcome.observed_usage);
        }
        let mut command = Command::new(&config.executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home_dir)
            .env("TMPDIR", scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .current_dir(scratch.path());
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
        let transcript = Transcript::parse(&capture.stdout, &config.model, allow_filesystem);
        if let Some(ws) = &workspace {
            ws.verify_integrity()?;
        }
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
        let confirmed_usage = (!capture.truncation.is_truncated() && !transcript.usage_ambiguous)
            .then_some(usage)
            .flatten();
        let result = (|| {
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
            if !clean_turn
                || transcript.usage.is_some_and(|(input, output)| {
                    input > config.max_input_tokens
                        || output > config.max_output_tokens
                        || usage.is_none()
                })
            {
                return Err(Error::InvalidResult.into());
            }
            let reply = transcript.reply.ok_or(Error::InvalidResult)?;
            if reply.len() > config.max_result_bytes {
                return Err(Error::InvalidResult.into());
            }
            let reply_json = strip_markdown_json_fence(&reply);
            let value: Value =
                serde_json::from_str(reply_json).map_err(|_| Error::InvalidResult)?;
            if af_telemetry::redact::carries_auth_material(reply.as_bytes())
                || value_carries_auth_material(&value)
            {
                return Err(Error::InvalidResult.into());
            }
            let valid = match schema_override {
                Some(override_schema) => jsonschema::validator_for(override_schema)
                    .map_err(|_| Error::InvalidDeclaration)?
                    .is_valid(&value),
                None => self.schema.is_valid(&value),
            };
            if !valid {
                return Err(Error::InvalidResult.into());
            }
            Ok(value)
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
                    )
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
        self.run_cli_turn(call, &arguments, deadline, input_limit, request_limit, None)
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

fn value_carries_auth_material(value: &Value) -> bool {
    match value {
        Value::String(text) => af_telemetry::redact::carries_auth_material(text.as_bytes()),
        Value::Array(items) => items.iter().any(value_carries_auth_material),
        Value::Object(map) => map.iter().any(|(key, item)| {
            af_telemetry::redact::carries_auth_material(key.as_bytes())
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
    completed: bool,
    invalid: bool,
    usage_ambiguous: bool,
    conversation_id: Option<String>,
    usage: Option<(u64, u64)>,
    reply: Option<String>,
}

impl Transcript {
    fn parse(stdout: &[u8], expected_model: &str, allow_filesystem: bool) -> Self {
        let mut turn = Self::default();
        let mut pending_tool_steps = std::collections::BTreeSet::new();
        for line in stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                turn.invalid = true;
                turn.usage_ambiguous = true;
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
                        }
                        _ => {
                            turn.invalid = true;
                        }
                    }
                }
                Some("step_update") if !turn.completed => {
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
                            match (step_index, state, denied) {
                                (Some(idx), Some("ACTIVE"), _) => {
                                    pending_tool_steps.insert(idx);
                                }
                                (Some(idx), Some("ERROR"), true) => {
                                    pending_tool_steps.remove(&idx);
                                }
                                _ => {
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
                    let has_error = result
                        .get("error")
                        .is_some_and(|err| !err.is_null() && err.as_str() != Some(""));
                    if !status_ok || has_error {
                        turn.invalid = true;
                        continue;
                    }
                    if let Some(structured) = result
                        .get("structured_output")
                        .filter(|value| !value.is_null())
                    {
                        match serde_json::to_string(structured) {
                            Ok(json_text) => turn.reply = Some(json_text),
                            Err(_) => turn.invalid = true,
                        }
                    } else if let Some(response) = result
                        .get("response")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                    {
                        turn.reply = Some(response.to_owned());
                    } else {
                        turn.invalid = true;
                    }
                    if turn.usage.is_none() {
                        turn.invalid = true;
                    }
                }
                Some("result") => {
                    turn.invalid = true;
                    turn.usage_ambiguous = true;
                    turn.usage = None;
                }
                _ => {
                    turn.invalid = true;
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
}
