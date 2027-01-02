//! Direct Kimi Code CLI prompt mode. The host owns the only network request and every tool.

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    sync::mpsc,
    time::Instant,
};

use af_connector::{
    Error, HttpsInference, InferenceContext, Invocation, Operation, node_prompt, protocol::Protocol,
};
use af_process::{ExitPolicy, SupervisedError, run_supervised_duplex_cancellable_until};
use af_runner::task::{WorkerReply, WorkerRequest};
use af_runner_kimi_cli::{Profile, Turn, command, unwrap_json_fence};
use af_telemetry::redact::{carries_auth_material, looks_like_credential};
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    reducer::{
        self,
        execution::{Allowance, Call},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{AGENT, ProviderAdapter, Route, context, refused};
use crate::lang::{
    config::{BudgetEnforcement, Provider},
    lifecycle::{
        digest, io_failure,
        local_git::{APPLY, CHECK, SourceBinding},
        open_regular,
    },
};

const BRIDGE: &str = include_str!("kimi_bridge.cjs");
const REQUEST: &[u8] = b"AF_KIMI_REQUEST ";
const BACKEND: &str = "kimi-cli";
const RESULT: &str = "@af/git@1/PatchCandidate";
const PROFILE: &str = "task";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    pub(super) binding: Route,
    profile: PathBuf,
    entrypoint: PathBuf,
    entrypoint_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modules_digest: Option<String>,
    artifact_directory: Option<PathBuf>,
}

pub(in crate::lang::lifecycle) fn protocol() -> Result<Protocol, Error> {
    Protocol::rc1(
        digest(b"afl/kimi-cli@1:stdio-request,stream-json"),
        digest(BRIDGE.as_bytes()),
    )
}

impl Configuration {
    pub(super) fn admit(
        &self,
        provider: &Provider,
        config: &super::Configuration,
    ) -> super::Result<()> {
        if self.binding.backend != BACKEND
            || !af_runner_kimi_cli::PROVIDER
                .authority
                .efforts
                .contains(&provider.reasoning_effort.as_str())
            || !matches!(
                provider.budget_enforcement,
                BudgetEnforcement::SoftPerAttempt
            )
            || config.hard_cost_cap_microusd != 0
            || config.harness.protocol != protocol().map_err(refused)?
        {
            return Err(refused(
                "AFL Kimi CLI requires its native broker, default effort and a soft per-attempt ceiling",
            ));
        }
        Ok(())
    }

    pub(super) fn verify(&self, settings: &Provider) -> super::Result<()> {
        self.verify_entrypoint()?;
        self.modules()?;
        if let Some(path) = &self.artifact_directory {
            context::check_artifact_directory(path)?;
        }
        self.profile()?
            .check_model(&settings.model)
            .map_err(refused)
    }

    fn profile(&self) -> super::Result<Profile> {
        crate::lang::lifecycle::host::require_canonical(&self.profile, "AFL Kimi CLI profile")?;
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(&self.profile.join("config.toml"))?;
        super::check_host_file(&self.profile.join("config.toml"))?;
        Profile::stage(&self.profile).map_err(io_failure)
    }

    fn verify_entrypoint(&self) -> super::Result<()> {
        use std::os::unix::fs::MetadataExt;

        crate::lang::lifecycle::host::require_canonical(
            &self.entrypoint,
            "AFL Kimi CLI Node entrypoint",
        )?;
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(&self.entrypoint)?;
        let file = open_regular(&self.entrypoint)?;
        let metadata = file.metadata().map_err(io_failure)?;
        if !cfg!(test) && metadata.uid() != 0 {
            return Err(refused(format!(
                "AFL Kimi CLI entrypoint must be host-controlled: '{}' is owned by uid {}, expected uid 0",
                self.entrypoint.display(),
                metadata.uid()
            )));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "AFL Kimi CLI entrypoint must be host-controlled: '{}' has mode {:04o} (group/world writable)",
                self.entrypoint.display(),
                metadata.mode() & 0o7777
            )));
        }
        let (_, actual) = bounded_digest(file, 64 * 1024 * 1024)?;
        if actual != self.entrypoint_digest {
            return Err(refused(
                "AFL Kimi CLI entrypoint digest differs from the execution profile",
            ));
        }
        Ok(())
    }

    fn modules(&self) -> super::Result<Option<PathBuf>> {
        let Some(expected) = &self.modules_digest else {
            return Ok(None);
        };
        let modules = self.entrypoint.with_file_name("node_modules");
        let mut files = Vec::new();
        let mut budget = ModuleBudget {
            entries: 4096,
            bytes: 64 * 1024 * 1024,
        };
        budget.read(&modules, &modules, &mut files)?;
        files.sort();
        if digest(&serde_json::to_vec(&files).map_err(refused)?) != *expected {
            return Err(refused(
                "AFL Kimi CLI module bundle digest differs from the execution profile",
            ));
        }
        Ok(Some(modules))
    }

    pub(super) fn dispatch(
        &self,
        adapter: &ProviderAdapter<'_>,
        call: &Call<'_>,
        mut arguments: Value,
        deadline: Instant,
        preparation: &context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let config = adapter.config;
        let patch = (!call.read_only)
            .then(|| source_binding(call))
            .transpose()?;
        let derived_schema = if config.harness.result_schema.is_none() {
            Some(read_only_schema(call.result_type)?)
        } else {
            None
        };
        let operation = Operation::new(
            config.harness.operation.clone(),
            derived_schema
                .as_ref()
                .or(config.harness.result_schema.as_ref())
                .ok_or(Error::InvalidDeclaration)?,
        )?;
        let repository = adapter.local_git;
        if let Some(binding) = &patch {
            let source = repository.ok_or(Error::PermitDenied)?.implementer_source(
                SourceBinding { ..*binding },
                config.max_request_bytes,
                deadline,
                call,
            )?;
            arguments["context"]["mounts"] = json!({});
            context::prepare(
                self.artifact_directory.as_deref(),
                &mut arguments,
                config.max_request_bytes,
                repository.as_ref(),
            )?;
            let include = arguments["context"]["include"]
                .as_array_mut()
                .ok_or(Error::InvalidArguments)?;
            include.push(json!(format!(
                "Editable source and cumulative diff: {source}"
            )));
            include.push(json!("Return a single incremental unified diff in patch. The broker applies it to the supplied tree and runs the declared task check on the resulting tree."));
        } else {
            context::prepare(
                self.artifact_directory.as_deref(),
                &mut arguments,
                config.max_request_bytes,
                repository.as_ref(),
            )?;
        }

        adapter.materialize_memory_context(call, &mut arguments)?;
        let max_output_tokens = adapter.output_tokens(call)?;
        arguments["max_output_tokens"] = json!(max_output_tokens);
        operation
            .validate_arguments(&arguments)
            .map_err(context::not_dispatched)?;
        let schema = if patch.is_some() {
            json!({"type":"object", "additionalProperties":false, "required":["patch"],
                "properties":{"patch":{"type":"string","minLength":1}}})
        } else {
            read_only_schema(call.result_type).map_err(context::not_dispatched)?
        };
        let mut instructions = super::messages(&arguments, false)
            .map_err(context::not_dispatched)?
            .into_iter()
            .map(|message| message.content)
            .collect::<Vec<_>>()
            .join("\n\n");
        instructions.push_str("\nReturn exactly one payload on the result port.");
        let request = WorkerRequest::new(
            &instructions,
            Default::default(),
            vec![],
            [("result".into(), schema.clone())].into(),
        );
        let prompt = serde_json::to_string(&request)?;
        let input_limit = arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or_else(|| context::not_dispatched(Error::InvalidArguments))?;

        config
            .harness
            .verify_executable()
            .and_then(|()| self.verify_entrypoint())
            .map_err(|error| context::not_dispatched(crate::lang::lifecycle::failure(error)))?;
        let private = tempfile::Builder::new()
            .prefix("af-kimi-afl-")
            .tempdir()
            .map_err(|_| Error::ConfinementUnavailable)?;
        let staged = self
            .profile()
            .map_err(|error| context::not_dispatched(crate::lang::lifecycle::failure(error)))?
            .stage_for_broker(
                &adapter.settings.model,
                &adapter.settings.endpoint,
                private.path(),
            )
            // The error does not say whether the host or the profile failed.
            .map_err(reducer::Error::HostUnavailable)?;
        let cli = command("kimi", &prompt, Some(&staged.alias))
            .and_then(|command| command.resolve().map_err(|error| error.to_string()))
            .map_err(|_| context::not_dispatched(Error::InvalidArguments))?;
        let arguments = bind_prompt(arguments, &cli, config.max_request_bytes, input_limit)
            .map_err(context::not_dispatched)?;
        fs::write(private.path().join("bridge.cjs"), BRIDGE)
            .map_err(|_| Error::ConfinementUnavailable)?;
        let runtime = &config.harness.executable;
        let modules = self
            .modules()
            .map_err(|error| context::not_dispatched(crate::lang::lifecycle::failure(error)))?;
        let mut command = node_prompt(
            runtime,
            &self.entrypoint,
            modules.as_deref(),
            private.path(),
            &cli,
        )?;
        let port = if config.endpoint.port == 443 {
            String::new()
        } else {
            format!(":{}", config.endpoint.port)
        };
        let endpoint = format!(
            "https://{}{port}{}",
            config.endpoint.hostname, config.endpoint.path
        );
        command.env("AF_KIMI_ENDPOINT", &endpoint).env(
            "AF_KIMI_REQUEST_LIMIT",
            config.max_request_bytes.to_string(),
        );
        let mut https = HttpsInference::new(
            adapter.id.into(),
            config.endpoint.clone(),
            config.environment_digest.clone(),
            staged.bearer.clone(),
        )
        // Only the credential was read just now, and the operator can still correct it.
        .map_err(|error| {
            reducer::Error::HostUnavailable(format!(
                "the Kimi profile credential is unusable: {error}"
            ))
        })?;
        let permit = adapter.inference_permit(&arguments, deadline, max_output_tokens)?;
        let invocation = Invocation {
            operation: AGENT,
            arguments,
            mounts: vec![],
            resource: Some(adapter.id),
            permit: None,
            timeout: deadline.saturating_duration_since(Instant::now()),
            cancellation: call.cancellation,
        };
        let mut capture = Capture::default();
        preparation.finish();
        let execution = permit.native(&invocation, runtime, |scope| {
            run(&mut command, scope, &mut capture, &self.binding, |request| {
                let body = admitted_body(&request, &endpoint, &staged.upstream_model, input_limit, scope)?;
                if body.contains(&staged.bearer)
                    || request.headers.values().any(|value| value.contains(&staged.bearer))
                {
                    return Err(Error::PermitDenied);
                }
                let headers = request.headers.iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())).collect::<Vec<_>>();
                #[cfg(test)]
                let bytes = if let Some(socket) = &config.fixture_socket {
                    super::FixtureTransport::post(socket, scope, &body)
                } else {
                    https.post_kimi_cli(scope, &body, &headers)
                };
                #[cfg(not(test))]
                let bytes = https.post_kimi_cli(scope, &body, &headers);
                let bytes = bytes.map_err(|_| Error::AgentDiagnostic(
                    "Kimi provider request failed. Verify the pinned route and refresh the admitted CLI login if needed.".into()
                ))?;
                if carries_auth_material(&bytes) || String::from_utf8_lossy(&bytes).contains(&staged.bearer) {
                    return Err(Error::InvalidResult);
                }
                String::from_utf8(bytes).map_err(|_| Error::InvalidResult)
            })
        });

        let Capture { turn, observed } = capture;
        let model_matches = turn
            .reported_model
            .as_ref()
            .is_none_or(|model| model == &staged.upstream_model || model == &staged.alias);
        // The broker already pinned the request model. CLI model metadata can reject
        // the result without invalidating usage observed after the relay.
        let usage = observed.as_ref().map(|(_, allowance)| *allowance);
        let result = (|| {
            let (output, success) = execution?;
            if !success {
                return Err(Error::AgentFailed.into());
            }
            if !model_matches
                || turn.auth_rejected
                || turn.malformed
                || turn.tool_events
                || carries_auth_material(&output)
                || String::from_utf8_lossy(&output).contains(&staged.bearer)
                || observed.as_ref().is_some_and(|(usage, _)| {
                    usage.prompt_tokens > input_limit
                        || usage.completion_tokens > u64::from(max_output_tokens)
                })
            {
                return Err(Error::InvalidResult.into());
            }
            let value = reply(&turn, &schema, &staged.bearer)?;
            let value = if let Some(binding) = patch {
                let diff = value["patch"].as_str().ok_or(Error::InvalidResult)?;
                let repo = repository.ok_or(Error::PermitDenied)?;
                let (tree, patch_ref) =
                    repo.implementer_patch(binding.tree, diff.as_bytes(), deadline, call)?;
                // The workflow owns the pass/fail decision. The broker runs only the declared check.
                repo.check(&tree, PROFILE, deadline, call)?;
                let candidate = json!({"patch_ref": patch_ref});
                operation.validate_result(&candidate)?;
                candidate
            } else {
                // Validate the wire payload against the effective operation schema and byte bound
                // BEFORE converting Optional<T> into AFL's {"some": T} internal representation.
                operation.validate_result(&value)?;
                let normalized = super::normalize_optional_fields(
                    call.result_type,
                    value,
                    super::OptionalWireFormat::BareNullable,
                )
                .map_err(|_| Error::InvalidResult)?;
                if serde_json::to_vec(&normalized)
                    .map_err(|_| Error::InvalidResult)?
                    .len()
                    > config.harness.operation.max_result_bytes
                {
                    return Err(Error::InvalidResult.into());
                }
                normalized
            };
            Ok(value)
        })();
        super::with_observed_usage(result, usage)
    }
}

fn bind_prompt(
    arguments: Value,
    cli: &[String],
    max_request_bytes: usize,
    input_limit: u64,
) -> Result<Value, Error> {
    let [flag, prompt, ..] = cli else {
        return Err(Error::InvalidArguments);
    };
    // One byte per token is the conservative input bound used by the native relay.
    if flag != "-p" || prompt.len() > max_request_bytes || prompt.len() as u64 > input_limit {
        return Err(Error::InvalidArguments);
    }
    // The permit signs the validated operation arguments and the digest of the very argv
    // string passed to Node, after the runner has added the typed-reply instructions.
    Ok(json!({
        "arguments": arguments,
        "prompt_digest": digest(prompt.as_bytes()),
        "input_token_limit": input_limit,
    }))
}

struct ModuleBudget {
    entries: usize,
    bytes: u64,
}

impl ModuleBudget {
    fn read(
        &mut self,
        root: &std::path::Path,
        directory: &std::path::Path,
        files: &mut Vec<(PathBuf, String)>,
    ) -> super::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let metadata = fs::symlink_metadata(directory).map_err(io_failure)?;
        let host_owned = |metadata: &fs::Metadata| {
            metadata.mode() & 0o022 == 0 && (cfg!(test) || metadata.uid() == 0)
        };
        if !metadata.is_dir()
            || !host_owned(&metadata)
            || directory
                .strip_prefix(root)
                .map_err(refused)?
                .components()
                .count()
                > 16
        {
            return Err(refused(
                "AFL Kimi CLI modules must be host-controlled directories and regular files",
            ));
        }
        for child in fs::read_dir(directory).map_err(io_failure)? {
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or_else(|| refused("Kimi CLI module count exceeds its bound"))?;
            let path = child.map_err(io_failure)?.path();
            let metadata = fs::symlink_metadata(&path).map_err(io_failure)?;
            if metadata.is_dir() {
                self.read(root, &path, files)?;
                continue;
            }
            if !metadata.is_file() || !host_owned(&metadata) {
                return Err(refused(
                    "AFL Kimi CLI modules must be host-controlled directories and regular files",
                ));
            }
            let (bytes, digest) = bounded_digest(open_regular(&path)?, self.bytes)?;
            self.bytes -= bytes;
            let relative = path.strip_prefix(root).map_err(refused)?.to_owned();
            files.push((relative, digest));
        }
        Ok(())
    }
}

fn bounded_digest(file: fs::File, limit: u64) -> super::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut reader = file.take(limit + 1);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer).map_err(io_failure)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    if reader.limit() == 0 {
        return Err(refused("Kimi CLI installation exceeds its byte bound"));
    }
    Ok((
        limit + 1 - reader.limit(),
        format!("sha256:{}", af_contracts::hex::encode(&hash.finalize())),
    ))
}

pub(super) fn authorize(
    adapter: &ProviderAdapter<'_>,
    trust: &VerifiedTrust,
    run: &RunContext,
    call: &Call<'_>,
) -> reducer::Result<()> {
    if call.read_only && call.tools.is_empty() {
        return Ok(());
    }
    if call.read_only
        || call.tools.len() != 2
        || call.result_type["kind"] != "schema"
        || call.result_type["value"][0] != RESULT
        || !adapter
            .local_git
            .is_some_and(|git| git.admits_task_profile())
    {
        return Err(Error::PermitDenied.into());
    }
    source_binding(call)?;
    for tool in [APPLY, CHECK] {
        if !call.tools.iter().any(|name| name == tool)
            || !trust.allows_workflow_operation(&run.workflow, &run.repository, tool)?
        {
            return Err(Error::PermitDenied.into());
        }
        trust.check_execution_operation(tool)?;
    }
    Ok(())
}

fn source_binding<'a>(call: &'a Call<'_>) -> Result<SourceBinding<'a>, Error> {
    let input = call.arguments["input"]
        .as_object()
        .filter(|input| input.len() == 3)
        .ok_or(Error::InvalidArguments)?;
    let mounts = call.arguments["context"]["mounts"]
        .as_object()
        .filter(|mounts| mounts.len() == 2)
        .ok_or(Error::InvalidArguments)?;
    let field = |name| {
        input
            .get(name)
            .and_then(Value::as_str)
            .ok_or(Error::InvalidArguments)
    };
    let tree = field("base_tree_ref")?;
    if mounts.get("source_tree").and_then(Value::as_str) != Some(tree) {
        return Err(Error::InvalidArguments);
    }
    Ok(SourceBinding {
        tree,
        base: field("base_sha")?,
        prior: field("prior_sha")?,
        diff: mounts
            .get("prior_diff")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidArguments)?,
    })
}

fn read_only_schema(result_type: &Value) -> Result<Value, Error> {
    if !matches!(
        result_type.get("kind").and_then(Value::as_str),
        Some("schema" | "record")
    ) {
        return Err(Error::InvalidResult);
    }
    super::json_schema_from_ir_type(result_type).map_err(|_| Error::InvalidResult)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeRequest {
    url: String,
    body: String,
    headers: std::collections::BTreeMap<String, String>,
}

fn admitted_body(
    request: &NativeRequest,
    endpoint: &str,
    upstream: &str,
    input_limit: u64,
    scope: InferenceContext<'_>,
) -> Result<String, Error> {
    if request.url != endpoint
        || !scope.is_active()
        || request.body.len() > scope.binding.max_request_bytes
        || request.body.len() as u64 > input_limit
        || request.headers.iter().any(|(name, value)| {
            !matches!(
                name.as_str(),
                "user-agent" | "x-msh-platform" | "x-msh-version" | "x-msh-device-id"
            ) || !(1..=256).contains(&value.len())
                || !value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        })
    {
        return Err(Error::PermitDenied);
    }
    let mut body: Value =
        serde_json::from_str(&request.body).map_err(|_| Error::InvalidArguments)?;
    let fields = body.as_object_mut().ok_or(Error::InvalidArguments)?;
    if fields.get("model").and_then(Value::as_str) != Some(upstream)
        || fields.get("stream") != Some(&Value::Bool(true))
        || fields
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        || fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "model"
                    | "stream"
                    | "messages"
                    | "stream_options"
                    | "max_tokens"
                    | "max_completion_tokens"
                    | "thinking"
                    | "reasoning_effort"
                    | "temperature"
                    | "top_p"
                    | "tools"
                    | "tool_choice"
            )
        })
        || fields
            .get("tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || fields
            .get("tool_choice")
            .is_some_and(|choice| choice != "none")
        || fields["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|message| {
                !matches!(
                    message["role"].as_str(),
                    Some("system" | "developer" | "user")
                ) || message.get("tools").is_some()
                    || message.get("tool_calls").is_some()
                    || !text_content(&message["content"])
            })
    {
        return Err(Error::PermitDenied);
    }
    let requested = ["max_tokens", "max_completion_tokens"]
        .iter()
        .filter_map(|field| fields.remove(*field))
        .try_fold(
            u64::from(scope.binding.max_output_tokens),
            |limit, value| {
                value
                    .as_u64()
                    .filter(|tokens| *tokens > 0)
                    .map(|tokens| tokens.min(limit))
            },
        )
        .ok_or(Error::InvalidArguments)?;
    fields.insert("max_completion_tokens".into(), json!(requested));
    let body = body.to_string();
    if body.len() > scope.binding.max_request_bytes || body.len() as u64 > input_limit {
        return Err(Error::InvalidArguments);
    }
    Ok(body)
}

fn text_content(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                part.as_object().is_some_and(|object| object.len() == 2)
                    && part["type"] == "text"
                    && part["text"].is_string()
            })
        })
}

fn run(
    command: &mut std::process::Command,
    scope: InferenceContext<'_>,
    capture: &mut Capture,
    route: &Route,
    relay: impl FnOnce(NativeRequest) -> Result<String, Error> + Send,
) -> Result<(Vec<u8>, bool), Error> {
    let (send, receive) = mpsc::channel();
    let execution = run_supervised_duplex_cancellable_until(
        command,
        scope.deadline,
        ExitPolicy::KillProcessGroup,
        scope.cancellation,
        move |stdin| -> std::io::Result<()> {
            if let Ok(response) = receive.recv() {
                serde_json::to_writer(&mut *stdin, &response)?;
                stdin.write_all(b"\n")?;
            }
            Ok(())
        },
        move |stdout| {
            let mut reader = BufReader::new(stdout);
            let mut send = Some(send);
            let mut relay = Some(relay);
            let mut output = Vec::new();
            let mut line = Vec::new();
            // Each native byte can require at most six bytes of JSON string escaping.
            let limit =
                (scope.binding.max_request_bytes * 6 + 4096).max(scope.binding.max_response_bytes);
            loop {
                line.clear();
                if (&mut reader)
                    .take(limit as u64 + 1)
                    .read_until(b'\n', &mut line)
                    .map_err(|_| Error::Frame)?
                    == 0
                {
                    break;
                }
                if line.len() > limit || !line.ends_with(b"\n") {
                    return Err(Error::Frame);
                }
                if let Some(request) = line.strip_prefix(REQUEST) {
                    let relay = relay.take().ok_or(Error::PermitDenied)?;
                    let request = serde_json::from_slice(request).map_err(|_| Error::Frame)?;
                    let result = relay(request)?;
                    send.take()
                        .ok_or(Error::PermitDenied)?
                        .send(result)
                        .map_err(|_| Error::Frame)?;
                } else {
                    // The line is complete and individually bounded even if it crosses
                    // the aggregate limit. Capture its counters before rejecting stdout.
                    capture.push_line(&line, send.is_none(), route);
                    if output.len() + line.len() > scope.binding.max_response_bytes {
                        return Err(Error::Frame);
                    }
                    output.extend_from_slice(&line);
                }
            }
            if relay.is_some() {
                return Err(Error::PermitDenied);
            }
            Ok(output)
        },
    )
    .map_err(|error| match error {
        SupervisedError::Spawn(_) => Error::ConfinementUnavailable,
        SupervisedError::Cancelled => Error::Cancelled,
        SupervisedError::TimedOut { .. } => Error::TimedOut,
        _ => Error::AgentFailed,
    })?;
    // A launcher refusal can occur after successful spawn. Keep child diagnostics private.
    let success = execution.status.success();
    if !success
        && matches!(&execution.output, Err(error) if !matches!(error, Error::AgentDiagnostic(_)))
    {
        return Err(Error::AgentFailed);
    }
    let output = execution.output?;
    execution.input.map_err(|_| Error::Frame)?;
    Ok((output, success))
}

fn sensitive(bytes: &[u8], bearer: &str) -> bool {
    carries_auth_material(bytes)
        || String::from_utf8_lossy(bytes).contains(bearer)
        || String::from_utf8_lossy(bytes)
            .lines()
            .any(looks_like_credential)
}

fn reply(turn: &Turn, schema: &Value, bearer: &str) -> Result<Value, Error> {
    let text = turn.reply.as_deref().ok_or(Error::InvalidResult)?;
    let mut reply: WorkerReply =
        serde_json::from_str(unwrap_json_fence(text)).map_err(|_| Error::InvalidResult)?;
    if reply.schema != "af.worker-reply/1" || reply.outputs.len() != 1 {
        return Err(Error::InvalidResult);
    }
    let mut result = reply.outputs.remove("result").ok_or(Error::InvalidResult)?;
    if result.len() != 1 {
        return Err(Error::InvalidResult);
    }
    let value = result.pop().ok_or(Error::InvalidResult)?;
    if sensitive(value.to_string().as_bytes(), bearer)
        || !jsonschema::validator_for(schema)
            .map_err(|_| Error::InvalidDeclaration)?
            .is_valid(&value)
    {
        return Err(Error::InvalidResult);
    }
    Ok(value)
}

#[derive(Default)]
struct Capture {
    turn: Turn,
    observed: Option<(Usage, Allowance)>,
}

impl Capture {
    fn push_line(&mut self, line: &[u8], relayed: bool, route: &Route) {
        self.turn.push_line(line);
        let frame = self.turn.usage_frames.pop();
        // The response sender is consumed only after the broker has relayed inference.
        if !relayed {
            return;
        }
        let Some(usage) = frame.and_then(|frame| serde_json::from_value::<Usage>(frame).ok())
        else {
            return;
        };
        let Ok(allowance) = usage.allowance(route) else {
            self.turn.malformed = true;
            return;
        };
        // One inference produces one charge. Keep the first valid tuple. Identical
        // repeats are harmless and conflicting tuples invalidate the result.
        if let Some((first, _)) = &self.observed {
            self.turn.malformed |= *first != usage;
        } else {
            self.observed = Some((usage, allowance));
        }
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Usage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_cache_hit_tokens: u64,
}

impl Usage {
    fn allowance(&self, route: &Route) -> Result<Allowance, Error> {
        Ok(Allowance {
            tokens: self
                .prompt_tokens
                .checked_add(self.completion_tokens)
                .ok_or(Error::InvalidResult)?,
            cost_microusd: route
                .pricing
                .charge(
                    self.prompt_tokens,
                    self.prompt_cache_hit_tokens,
                    self.completion_tokens,
                )
                .ok_or(Error::InvalidResult)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::Duration,
    };

    fn fixture_route() -> Route {
        Route {
            backend: BACKEND.into(),
            model: "fixture".into(),
            effort: "default".into(),
            pricing: super::super::Pricing {
                input: 2_000_000,
                cached_input: 1_000_000,
                output: 5_000_000,
            },
        }
    }

    fn fixture_binding() -> af_connector::InferenceBinding {
        af_connector::InferenceBinding {
            operation: AGENT.into(),
            resource: "kimi_cli".into(),
            arguments_digest: digest(b"args"),
            harness_digest: digest(b"node"),
            provider: "kimi_cli".into(),
            endpoint: af_connector::InferenceEndpoint {
                hostname: "fixture.invalid".into(),
                address: "127.0.0.1".parse().unwrap(),
                port: 443,
                path: "/chat/completions".into(),
            },
            environment_digest: digest(b"env"),
            model: "fixture".into(),
            effort: "default".into(),
            max_response_bytes: 1024,
            max_request_bytes: 1024,
            max_output_tokens: 80,
            deadline_unix_ms: 1,
            attempts: 1,
        }
    }

    #[test]
    fn signed_prompt_ceiling_includes_typed_reply_instructions() {
        let request = WorkerRequest::new(
            "Read the captured memory.",
            Default::default(),
            vec![],
            [("result".into(), json!({"type":"object"}))].into(),
        );
        let request = serde_json::to_string(&request).unwrap();
        let cli = command("kimi", &request, Some("fixture"))
            .unwrap()
            .resolve()
            .unwrap();
        let prompt = &cli[1];
        assert!(prompt.ends_with(&request));
        assert!(prompt.len() > request.len());
        let bytes = prompt.len();
        let tokens = bytes as u64;
        assert!(bind_prompt(json!({}), &cli, bytes - 1, tokens).is_err());
        assert!(bind_prompt(json!({}), &cli, bytes, tokens - 1).is_err());
        let arguments = json!({"context":{"max_tokens":tokens}});
        let signed = bind_prompt(arguments.clone(), &cli, bytes, tokens).unwrap();
        assert_eq!(signed["prompt_digest"], digest(prompt.as_bytes()));
        assert_eq!(signed["input_token_limit"], tokens);
        assert_eq!(signed["arguments"], arguments);
    }

    #[test]
    fn failed_stdout_keeps_usage_from_complete_frames() {
        let binding = fixture_binding();
        let route = fixture_route();
        let usage = r#"printf '%s\n' '{"role":"usage","prompt_tokens":12,"completion_tokens":8,"prompt_cache_hit_tokens":2}'"#;
        let invalid = r#"printf '%s\n' '{"role":"usage","prompt_tokens":12,"unknown":2}'"#;
        for (frames, tail, expected) in [
            (
                format!("{usage}\n{invalid}"),
                r#"printf '%s' '{"role":'"#,
                Error::Frame,
            ),
            (format!("printf '%1000s\\n' ''\n{usage}"), "", Error::Frame),
            (usage.into(), "printf '%1024s\\n' ''", Error::Frame),
            (
                format!("{usage}\n{invalid}"),
                "exec sleep 60",
                Error::Cancelled,
            ),
            (
                format!("{usage}\n{invalid}"),
                "exec sleep 60",
                Error::TimedOut,
            ),
        ] {
            let cancel = matches!(expected, Error::Cancelled);
            let cancellation = AtomicBool::new(false);
            let private = tempfile::tempdir().unwrap();
            let ready = private.path().join("ready");
            let scope = InferenceContext {
                binding: &binding,
                deadline: Instant::now()
                    + Duration::from_secs(if matches!(expected, Error::TimedOut) {
                        2
                    } else {
                        5
                    }),
                cancellation: &cancellation,
            };
            let mut child = Command::new("/bin/sh");
            child
                .arg("-c")
                .arg(format!(
                    r#"printf '%s\n' 'AF_KIMI_REQUEST {{"url":"fixture","body":"{{}}","headers":{{}}}}'
read -r response || exit 1
{frames}
: > "$1"
{tail}"#,
                ))
                .arg("kimi-fixture")
                .arg(&ready);
            let mut capture = Capture::default();
            let result = thread::scope(|threads| {
                if cancel {
                    threads.spawn(|| {
                        while !ready.exists() && Instant::now() < scope.deadline {
                            thread::sleep(Duration::from_millis(5));
                        }
                        assert!(ready.exists());
                        cancellation.store(true, Ordering::Release);
                    });
                }
                run(&mut child, scope, &mut capture, &route, |_| {
                    Ok(String::new())
                })
            });
            let error = result.unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error:?}"
            );
            let (usage, allowance) = capture.observed.unwrap();
            assert_eq!(
                (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.prompt_cache_hit_tokens
                ),
                (12, 8, 2),
            );
            assert_eq!(
                allowance,
                Allowance {
                    tokens: 20,
                    cost_microusd: 62
                }
            );
        }
    }

    #[test]
    fn usage_before_inference_is_ignored_on_refusal_and_after_relay() {
        let binding = fixture_binding();
        let route = fixture_route();
        let cancellation = AtomicBool::new(false);
        let request = r#"{"url":"fixture","body":"{}","headers":{}}"#;
        for (request, accepted) in [("", false), (request, false), (request, true)] {
            let scope = InferenceContext {
                binding: &binding,
                deadline: Instant::now() + Duration::from_secs(5),
                cancellation: &cancellation,
            };
            let mut child = Command::new("/bin/sh");
            child.arg("-c").arg(
                r#"printf '%s\n' '{"role":"usage","prompt_tokens":9,"completion_tokens":1,"prompt_cache_hit_tokens":0}'
if [ -n "$1" ]; then
    printf 'AF_KIMI_REQUEST %s\n' "$1"
    if read -r response; then
        printf '%s\n' '{"role":"usage","prompt_tokens":12,"completion_tokens":8,"prompt_cache_hit_tokens":2}'
    fi
fi"#,
            ).arg("kimi-fixture").arg(request);
            let mut capture = Capture::default();
            let result = run(&mut child, scope, &mut capture, &route, |_| {
                if accepted {
                    Ok(String::new())
                } else {
                    Err(Error::PermitDenied)
                }
            });
            if accepted {
                assert!(result.unwrap().1);
                assert_eq!(capture.observed.unwrap().1.tokens, 20);
            } else {
                assert!(matches!(result, Err(Error::PermitDenied)));
                assert!(capture.observed.is_none());
            }
        }
    }

    #[test]
    fn native_egress_binds_url_model_text_and_output_limit() {
        let binding = fixture_binding();
        let cancel = AtomicBool::new(false);
        let scope = InferenceContext {
            binding: &binding,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: &cancel,
        };
        let url = "https://fixture.invalid/chat/completions";
        let original = json!({
             "model":"upstream","stream":true,"messages":[{"role":"user","content":"hello"}],
             "max_completion_tokens":200
        });
        let admit = |body: &Value| {
            admitted_body(
                &NativeRequest {
                    url: url.into(),
                    body: body.to_string(),
                    headers: Default::default(),
                },
                url,
                "upstream",
                1024,
                scope,
            )
        };
        let clamped: Value = serde_json::from_str(&admit(&original).unwrap()).unwrap();
        assert_eq!(clamped["messages"], original["messages"]);
        assert_eq!(clamped["max_completion_tokens"], 80);

        let mut wrong = original.clone();
        wrong["model"] = json!("other");
        assert!(admit(&wrong).is_err());
        let mut tools = original.clone();
        tools["tools"] = json!([{"type":"function"}]);
        assert!(admit(&tools).is_err());
        let mut media = original;
        media["messages"][0]["content"] =
            json!([{"type":"image_url","image_url":{"url":"https://other.invalid"}}]);
        assert!(admit(&media).is_err());
    }

    #[test]
    fn typed_native_reply_repairs_one_fence_and_preserves_unknown_usage() {
        let schema = json!({"type":"object", "required":["blockers"], "properties":{"blockers":{"type":"integer"}}});
        let envelope = json!({"schema":"af.worker-reply/1","outputs":{"result":[{"blockers":0}]}});
        let frame = json!({"role":"assistant", "content":format!("\x60\x60\x60json\n{envelope}\n\x60\x60\x60")});
        let turn = Turn::parse(frame.to_string().as_bytes());
        let value = reply(&turn, &schema, "admitted-secret").unwrap();
        assert_eq!(value, json!({"blockers":0}));
        assert!(turn.usage_frames.is_empty());

        let wrong_port = json!({"role":"assistant", "content":
            r#"{"schema":"af.worker-reply/1","outputs":{"extra":[{"blockers":0}]}}"#});
        assert!(
            reply(
                &Turn::parse(wrong_port.to_string().as_bytes()),
                &schema,
                "admitted-secret"
            )
            .is_err()
        );
    }

    #[test]
    fn native_reply_decodes_standalone_usage_without_accepting_unknown_fields() {
        let schema = json!({"type":"object"});
        let envelope = json!({"schema":"af.worker-reply/1","outputs":{"result":[{}]}});
        let assistant = json!({"role":"assistant", "content":envelope.to_string()});
        let usage = json!({"prompt_tokens":12,"completion_tokens":8,"prompt_cache_hit_tokens":2});
        for (mut frame, known) in [
            (json!({"role":"usage"}), true),
            (json!({"role":"meta", "type":"turn.usage"}), true),
            (json!({"role":"usage", "unknown":0}), false),
        ] {
            frame
                .as_object_mut()
                .unwrap()
                .extend(usage.as_object().unwrap().clone());
            let mut capture = Capture::default();
            let route = fixture_route();
            capture.push_line(assistant.to_string().as_bytes(), true, &route);
            capture.push_line(frame.to_string().as_bytes(), true, &route);
            reply(&capture.turn, &schema, "admitted-secret").unwrap();
            let observed = capture.observed;
            assert_eq!(
                observed.map(|(usage, _)| (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.prompt_cache_hit_tokens
                )),
                known.then_some((12, 8, 2)),
            );
        }
    }

    #[test]
    fn repeated_usage_settles_once_and_conflicting_counters_reject_the_result() {
        let route = fixture_route();
        let mut capture = Capture::default();
        let first = br#"{"role":"usage","prompt_tokens":12,"completion_tokens":8,"prompt_cache_hit_tokens":2}"#;
        capture.push_line(first, true, &route);
        capture.push_line(first, true, &route);
        assert_eq!(capture.observed.as_ref().unwrap().1.tokens, 20);
        assert!(!capture.turn.malformed);

        let conflicting = br#"{"role":"usage","prompt_tokens":13,"completion_tokens":8,"prompt_cache_hit_tokens":2}"#;
        capture.push_line(conflicting, true, &route);
        assert!(capture.turn.malformed);
        assert_eq!(capture.observed.unwrap().1.tokens, 20);
    }

    #[test]
    fn read_only_schema_derives_complex_custom_schemas_from_ir() {
        let ir_schema = json!({
            "kind": "schema",
            "value": [
                "local/ResearchSummary",
                {
                    "findings": {"kind": "list", "value": {"kind": "scalar", "value": "Text"}},
                    "confidence": {"kind": "optional", "value": {"kind": "scalar", "value": "Int"}},
                    "meta": {
                        "kind": "record",
                        "value": {
                            "approved": {"kind": "scalar", "value": "Bool"}
                        }
                    }
                }
            ]
        });
        let derived = read_only_schema(&ir_schema).expect("complex custom schema must derive");
        assert_eq!(derived["type"], "object");
        assert_eq!(derived["additionalProperties"], false);
        assert_eq!(derived["properties"]["findings"]["type"], "array");
        assert_eq!(derived["properties"]["findings"]["items"]["type"], "string");
        assert!(derived["properties"]["confidence"]["anyOf"].is_array());
        assert_eq!(
            derived["properties"]["meta"]["properties"]["approved"]["type"],
            "boolean"
        );
    }
}
