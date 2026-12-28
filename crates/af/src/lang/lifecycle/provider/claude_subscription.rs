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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::lang::lifecycle) struct Configuration {
    pin_digest: String,
    repository: String,
    authority_instance_id: String,
    executable: PathBuf,
    executable_digest: String,
    claude_config_dir: PathBuf,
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
        if pin.unsafe_local
            || self.pin_digest != run.pin_digest
            || self.repository != run.repository
            || self.model != settings.model
            || self.effort != settings.reasoning_effort
            || self.credential_ref != settings.credential_ref
            || self.authority_instance_id.is_empty()
        {
            return Err(refused(
                "AFL Claude subscription route differs from the admitted Pin or scope",
            ));
        }
        if let Some(directory) = &self.artifact_directory {
            context::check_artifact_directory(directory)?;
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
        if serde_json::to_vec(&self.result_schema)
            .map_err(refused)?
            .len()
            > MAX_SCHEMA_ARGUMENT_BYTES
        {
            return Err(refused(
                "AFL Claude subscription result schema exceeds the inline argument bound",
            ));
        }
        let count = bounded_subscription_attempts(
            &pin.program.ir().opcodes,
            id,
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
        &'a self,
        id: &'a str,
        pin: &LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<ClaudeSubscription<'a>> {
        settings(id, pin)?;
        self.verify_installation()?;
        let schema = jsonschema::validator_for(&self.result_schema)
            .map_err(|_| refused("invalid AFL Claude subscription result schema"))?;
        Ok(ClaudeSubscription {
            id,
            config: self,
            local_git,
            schema,
        })
    }

    fn verify_installation(&self) -> Result<()> {
        verify_executable_file(&self.executable, &self.executable_digest)?;
        crate::lang::lifecycle::host::require_private_user_dir(
            &self.claude_config_dir,
            "AFL Claude config directory",
        )?;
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
    config: &'a Configuration,
    local_git: Option<LocalGit<'a>>,
    schema: jsonschema::Validator,
}

impl ClaudeSubscription<'_> {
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
        request_limit: usize,
        schema_override: Option<&Value>,
        preparation: &context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let config = self.config;
        let prompt = messages(arguments, false)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let schema = serde_json::to_string(schema_override.unwrap_or(&config.result_schema))?;
        if prompt.len().saturating_add(schema.len()) > request_limit
            || schema.len() > MAX_SCHEMA_ARGUMENT_BYTES
            || af_telemetry::redact::prompt_carries_auth_material(&prompt)
        {
            return Err(context::not_dispatched(Error::InvalidArguments));
        }
        // The installed CLI owns credentials. AF never opens or copies its auth store.
        config
            .verify_installation()
            .map_err(|error| context::not_dispatched(crate::lang::lifecycle::failure(error)))?;
        // An empty private directory: neither a checkout nor the caller's TMPDIR is in reach.
        let scratch = tempfile::tempdir_in(&config.claude_config_dir)
            .map_err(|_| Error::ConfinementUnavailable)?;
        preparation.finish();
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
        let clean_turn = capture.status.is_ok_and(|exit| exit.success())
            && within_limit
            && !transcript.invalid
            && transcript.init_seen
            && transcript.completed;
        let result = (|| {
            if !clean_turn
                || transcript.usage.map(split).is_some_and(|(input, output)| {
                    input > config.max_input_tokens || output > config.max_output_tokens
                })
            {
                return Err(Error::InvalidResult.into());
            }
            let value = transcript.reply.ok_or(Error::InvalidResult)?;
            let reply = value.to_string();
            if reply.len() > config.max_result_bytes {
                return Err(Error::InvalidResult.into());
            }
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
        context::prepare_then_run(call.cancellation, |preparation| {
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
                            request_limit,
                            schema,
                            preparation,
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
            self.run_cli_turn(call, &arguments, deadline, request_limit, None, preparation)
        })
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
                turn.invalid = true;
                continue;
            };
            // The CLI names a model switch, and a refusal it could not switch for, in events of
            // their own (ADR-0147).
            turn.invalid |= [&event["type"], &event["subtype"]].iter().any(|name| {
                let name = name.as_str().unwrap_or_default();
                name.contains("fallback") || name.contains("refusal")
            });
            match (event["type"].as_str(), event["subtype"].as_str()) {
                (Some("system"), Some("init")) => {
                    turn.invalid |=
                        turn.init_seen || turn.completed || !isolated_init(&event, model);
                    turn.init_seen = true;
                }
                (Some("assistant"), _) => {
                    let blocks = blocks(&event);
                    turn.invalid |= !turn.init_seen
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
                            _ => turn.invalid = true,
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
                    turn.invalid |= turn.completed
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
                (None, _) => turn.invalid = true,
            }
        }
        // Judged once the whole stream is read, whatever order its events came in.
        let rejected = std::mem::take(&mut turn.rejected);
        turn.replies
            .retain(|(id, _)| rejected.iter().all(|rejected| *rejected != **id));
        turn.invalid |= !matches!(turn.replies.as_slice(),
            [(_, input)] if turn.reply.as_ref() == Some(input));
        // The messages stand in for a result that never came, and no result may bill less.
        if !turn.messages.is_empty() {
            let known = sum(turn.messages.iter().map(|(_, counts)| counts));
            turn.invalid |= !turn.usage.is_some_and(|bill| within(&known, &bill));
            turn.keep_larger(Some(known));
        }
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
        self.invalid |= !id.is_string();
        match self.messages.iter_mut().find(|(known, _)| known == id) {
            Some((_, kept)) => {
                self.invalid |= !within(kept, &counts);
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
}
