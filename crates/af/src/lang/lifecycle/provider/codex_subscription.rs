//! Host-admitted, read-only Codex CLI using its own ChatGPT authentication.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use af_connector::Error;
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use afl_engine::{
    approval::RunContext,
    pool::CODEX_SUBSCRIPTION_BACKEND,
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AGENT, LoadedPin, LocalGit, Result, alias, context, digest, messages, refused};
use crate::lang::{config::Provider, lifecycle::execution::verify_executable_file};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    pin_digest: String,
    repository: String,
    authority_instance_id: String,
    executable: PathBuf,
    executable_digest: String,
    codex_home: PathBuf,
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
}

impl Configuration {
    pub(in crate::lang::lifecycle) fn declaration(
        &self,
        id: &str,
        run: &RunContext,
        pin: &LoadedPin,
    ) -> Result<OperationPin> {
        let settings = settings(id, pin)?;
        af_runner::models::check_static(
            af_runner_codex::PROVIDER.authority,
            &settings.model,
            Some(&settings.reasoning_effort),
        )
        .map_err(|_| refused("invalid AFL Codex subscription model or reasoning effort"))?;
        if pin.unsafe_local
            || self.pin_digest != run.pin_digest
            || self.repository != run.repository
            || self.model != settings.model
            || self.effort != settings.reasoning_effort
            || self.credential_ref != settings.credential_ref
            || self.authority_instance_id.is_empty()
        {
            return Err(refused(
                "AFL Codex subscription differs from the admitted Pin or scope",
            ));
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
        let ceiling = self
            .max_input_tokens
            .checked_add(self.max_output_tokens)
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
        let count =
            bounded_subscription_attempts(&pin.program.ir().opcodes, id, self.max_attempt_ms)?;
        if !(1..=self.max_attempts).contains(&count) {
            return Err(refused(
                "AFL Codex subscription exceeds the admitted attempt count",
            ));
        }
        Ok(OperationPin {
            adapter_digest: digest(
                &serde_json::to_vec(&("afl/codex-subscription@1", self)).map_err(refused)?,
            ),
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
    ) -> Result<Subscription<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = jsonschema::validator_for(&self.result_schema)
            .map_err(|_| refused("invalid AFL Codex subscription result schema"))?;
        Ok(Subscription {
            id,
            config: self,
            local_git,
            schema,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        verify_executable_file(&self.executable, &self.executable_digest)?;
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(&self.codex_home)?;
        let metadata = fs::symlink_metadata(&self.codex_home).map_err(refused)?;
        if !self.codex_home.is_absolute()
            || self.codex_home.canonicalize().map_err(refused)? != self.codex_home
            || !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(refused(
                "AFL Codex subscription requires an account-owned private Codex home",
            ));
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
    config: &'a Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: jsonschema::Validator,
}

impl Subscription<'_> {
    pub(in crate::lang::lifecycle) fn authorize(
        &self,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        if run.pin_digest != self.config.pin_digest
            || run.repository != self.config.repository
            || call.provider != Some(self.id)
            || call.operation != AGENT
            || call.pin.kind != DispatchKind::Provider
            || !call.read_only
            || !call.tools.is_empty()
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
        self.input_limit(call)?;
        Ok(())
    }

    fn input_limit(&self, call: &Call<'_>) -> reducer::Result<u64> {
        call.arguments["context"]["max_tokens"]
            .as_u64()
            .filter(|limit| (1..=self.config.max_input_tokens).contains(limit))
            .ok_or_else(|| afl_engine::storage::Error::Budget.into())
    }

    fn command(&self, scratch: &std::path::Path) -> Command {
        let mut command = Command::new(&self.config.executable);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", scratch)
            .env("TMPDIR", scratch)
            .env("CODEX_HOME", &self.config.codex_home)
            .current_dir(scratch)
            .args([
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
        let config = self.config;
        let input_limit = self.input_limit(call)?;
        let input_bytes = usize::try_from(input_limit).map_err(|_| Error::InvalidArguments)?;
        let mut arguments = call.arguments.clone();
        context::prepare(None, &mut arguments, input_bytes, self.local_git.as_ref())?;
        let prompt = messages(&arguments, false)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let schema = serde_json::to_vec(&config.result_schema)?;
        if prompt.len().saturating_add(schema.len()) > input_bytes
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
        if !login.status.is_ok_and(|exit| exit.success())
            || login.truncation.is_truncated()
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
        command
            .args([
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
                "features.shell_tool=false",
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
                "exec",
                "--json",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--model",
            ])
            .arg(&config.model)
            .arg("-c")
            .arg(format!("model_reasoning_effort={:?}", config.effort))
            .arg("--output-schema")
            .arg(schema_path)
            .arg("-");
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
        let clean_turn = capture.status.is_ok_and(|exit| exit.success())
            && !capture.truncation.is_truncated()
            && !transcript.invalid
            && transcript.completed;
        let confirmed_usage = clean_turn.then_some(usage).flatten();
        let result = (|| {
            if !clean_turn
                || transcript.usage.is_some_and(|(input, output)| {
                    input > input_limit || output > config.max_output_tokens || usage.is_none()
                })
            {
                return Err(Error::InvalidResult.into());
            }
            let reply = transcript.reply.ok_or(Error::InvalidResult)?;
            if reply.len() > config.max_result_bytes
                || af_telemetry::redact::carries_auth_material(reply.as_bytes())
            {
                return Err(Error::InvalidResult.into());
            }
            let value = serde_json::from_str(&reply).map_err(|_| Error::InvalidResult)?;
            if !self.schema.is_valid(&value) {
                return Err(Error::InvalidResult.into());
            }
            Ok(value)
        })();
        super::with_observed_usage(result, confirmed_usage)
    }
}

#[derive(Default)]
struct Transcript {
    completed: bool,
    invalid: bool,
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
                ) => {}
                (Some("thread.started" | "turn.started"), _) if !turn.completed => {}
                _ => turn.invalid = true,
            }
        }
        turn
    }
}

fn bounded_subscription_attempts(
    opcodes: &[afl_ir::Opcode],
    id: &str,
    max_attempt_ms: u64,
) -> Result<usize> {
    let mut matching_calls = 0usize;
    for op in opcodes {
        let args = &op.operands;
        if args["harness"] != "afl-harness@1" || alias(&args["args"]["provider"]) != Some(id) {
            continue;
        }
        matching_calls += 1;
        if args["read_only"] != true
            || args["tools"]
                .as_array()
                .is_none_or(|tools| !tools.is_empty())
            || args.get("memory").is_some()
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
