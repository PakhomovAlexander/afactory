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
    pub(in crate::lang::lifecycle) max_readonly_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) max_request_bytes: Option<usize>,
    #[serde(
        default,
        alias = "implementer",
        skip_serializing_if = "Option::is_none"
    )]
    pub(in crate::lang::lifecycle) codex_implementer: Option<implementer::Configuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::lang::lifecycle) code_mode_host_digest: Option<String>,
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
            super::readonly_workspace::effective_turns(self.max_readonly_turns)? as u64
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
            "AFL Codex subscription",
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
        if let Some(turns) = self.max_readonly_turns {
            super::readonly_workspace::effective_turns(Some(turns))?;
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
                    "[E_HARD_TOKEN_CEILING_UNSUPPORTED] provider `{}` (`codex` CLI) cannot enforce a hard pre-inference token ceiling for finite-budget grant `{}`; authorize an unlimited grant (`af auth grant --tokens unlimited` or `af auth yolo --enable`) or use an HTTPS inference provider with hard budget enforcement",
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
        super::require_mediated_tools(call)?;
        if !call.memory_bindings.iter().all(|binding| {
            binding.read_only
                && MemoryScopeKey::parse(&binding.scope_key).is_ok()
                && matches!(binding.kind.as_str(), "key_value" | "event_log")
        }) {
            return Err(Error::PermitDenied.into());
        }
        if let Some(implementer) = &self.config.codex_implementer {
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
        let total_request_bytes = prompt.len().saturating_add(schema.len());
        if total_request_bytes > request_limit {
            return Err(Error::AgentDiagnostic(format!(
                "[E_PROMPT_TOO_LARGE] provider `{}` prompt+schema ({total_request_bytes} bytes) exceeded request_limit ({request_limit} bytes)",
                self.id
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
        // Use the enrolled profile's private filesystem location, independent of a
        // caller's TMPDIR or a candidate checkout's project configuration.
        let scratch =
            tempfile::tempdir_in(&config.codex_home).map_err(|_| Error::ConfinementUnavailable)?;
        let schema_path = scratch.path().join("schema.json");
        fs::write(&schema_path, &schema).map_err(|_| Error::ConfinementUnavailable)?;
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

        // Revalidate the exact bound grant after the login probe completes and before
        // materializing workspaces, extracting host auth, or launching inference.
        if let Err(err) = self.verify_live_grant(call) {
            return Err(reducer::Error::ObservedProviderUsage {
                source: Box::new(err),
                usage: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            });
        }

        let allow_filesystem = arguments
            .get("context")
            .and_then(|ctx| ctx.get("filesystem"))
            .is_some();
        if allow_filesystem {
            verify_codex_code_mode_host_for(
                &config.executable,
                config.code_mode_host_digest.as_deref(),
                !config.allow_user_home,
            )
            .map(|_| ())
            .map_err(Error::AgentDiagnostic)?;
        }
        let workspace = super::filesystem::materialize(
            arguments,
            config.artifact_directory.as_deref(),
            self.local_git.as_ref(),
            deadline,
            call.cancellation,
        )?;
        let mut _confined_guard = None;
        let mut command = if let Some(ws) = &workspace {
            // Private per-attempt writable CODEX_HOME; real host auth.json is NEVER mounted
            // into the sandbox. Host-side AF extracts the real bearer token in host memory and
            // mounts only a non-secret redacted placeholder auth.json read-only inside bwrap.
            let attempt_codex_home = scratch.path().join("codex_home");
            fs::create_dir_all(&attempt_codex_home).map_err(|_| Error::ConfinementUnavailable)?;
            let mut ro_bind_mappings = Vec::new();
            let host_auth_path = config.codex_home.join("auth.json");
            let (real_bearer_token, account_id) = extract_codex_chatgpt_auth(&host_auth_path)?;
            let extra_upstream_headers = vec![super::filesystem::ScopedUpstreamHeader {
                upstream_host: "chatgpt.com".to_owned(),
                name: "chatgpt-account-id".to_owned(),
                value: account_id,
            }];
            let placeholder_token = super::filesystem::generate_attempt_broker_token()?;
            let placeholder_id_token = placeholder_id_token_jwt();
            let redacted_auth_src = scratch.path().join("redacted-codex-auth.json");
            fs::write(
                &redacted_auth_src,
                serde_json::json!({
                    "tokens": {
                        "access_token": placeholder_token,
                        "refresh_token": "",
                        "id_token": placeholder_id_token,
                        "account_id": "00000000-0000-0000-0000-000000000000"
                    },
                    "OPENAI_API_KEY": serde_json::Value::Null
                })
                .to_string(),
            )
            .map_err(|_| Error::ConfinementUnavailable)?;
            let dst_auth = attempt_codex_home.join("auth.json");
            fs::write(&dst_auth, b"").map_err(|_| Error::ConfinementUnavailable)?;
            ro_bind_mappings.push((redacted_auth_src, dst_auth));
            // Never copy host config.toml into the sandbox (it may contain provider HTTP auth
            // headers or API keys); all required model/effort settings are passed on the CLI.
            let helper_path = config
                .executable
                .parent()
                .map(|p| p.join("codex-code-mode-host"))
                .filter(|p| {
                    fs::symlink_metadata(p)
                        .map(|m| m.file_type().is_file())
                        .unwrap_or(false)
                });
            let mut ro_binds: Vec<&Path> = Vec::new();
            if let Some(helper) = helper_path.as_deref() {
                ro_binds.push(helper);
            }
            let rw_binds = [attempt_codex_home.as_path()];
            let placeholder_os = std::ffi::OsString::from(&placeholder_token);
            let env_vars = [
                ("HOME", scratch.path().as_os_str()),
                ("CODEX_HOME", attempt_codex_home.as_os_str()),
                ("AF_MEDIATED_TOKEN", placeholder_os.as_os_str()),
            ];
            let confinement = super::filesystem::NativeCliConfinement {
                ro_binds: &ro_binds,
                ro_bind_mappings: &ro_bind_mappings,
                rw_binds: &rw_binds,
                env_vars: &env_vars,
                allowed_egress_hosts: &["api.openai.com", "chatgpt.com", "auth.openai.com"],
                proxy_url_args: &[(
                    "-c",
                    "model_providers.af_broker.base_url=\"{proxy_url}/backend-api/codex\"",
                )],
                credential_mediation: Some(super::filesystem::CredentialMediation {
                    host_secret_path: &host_auth_path,
                    placeholder_token,
                    real_bearer_token: Some(real_bearer_token),
                    extra_upstream_headers,
                    allowed_routes: &[
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact(
                                "/backend-api/codex/responses",
                            ),
                            upstream_host: "chatgpt.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact("/v1/responses"),
                            upstream_host: "api.openai.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "POST",
                            path: super::filesystem::MediatedPathMatch::Exact(
                                "/v1/chat/completions",
                            ),
                            upstream_host: "api.openai.com",
                        },
                        super::filesystem::MediatedRoute {
                            method: "GET",
                            path: super::filesystem::MediatedPathMatch::Exact("/v1/models"),
                            upstream_host: "api.openai.com",
                        },
                    ],
                    max_requests: 64,
                    max_total_bytes: 32 * 1024 * 1024,
                    max_tokens: input_limit.saturating_add(config.max_output_tokens),
                }),
            };
            let mut confined = super::filesystem::build_native_cli_confined_command(
                &config.executable,
                ws,
                scratch.path(),
                &confinement,
                deadline,
                call.cancellation,
            )?;
            confined.command.args([
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "-c",
                "forced_login_method=\"chatgpt\"",
                "-c",
                "model_provider=\"af_broker\"",
                "-c",
                "model_providers.af_broker.name=\"AF\"",
                "-c",
                "model_providers.af_broker.wire_api=\"responses\"",
                "-c",
                "model_providers.af_broker.env_key=\"AF_MEDIATED_TOKEN\"",
                "-c",
                "model_providers.af_broker.requires_openai_auth=false",
            ]);
            _confined_guard = Some(confined._egress_proxy);
            confined.command
        } else {
            self.command(scratch.path())
        };
        let active_schema_path = schema_path;
        if !allow_filesystem {
            command.args(["-c", "model_provider=\"openai\""]);
        }
        command
            .args([
                "--ask-for-approval",
                "never",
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
                if allow_filesystem {
                    "features.shell_tool=true"
                } else {
                    "features.shell_tool=false"
                },
                "-c",
                "features.shell_snapshot=false",
                "-c",
                "features.unified_exec=false",
                "-c",
                "features.unified_exec_tty=false",
                "-c",
                "features.hooks=false",
                "-c",
                "features.apps=false",
                "-c",
                "features.multi_agent=false",
                "-c",
                "features.view_image=false",
                "-c",
                if allow_filesystem {
                    "features.code_mode=true"
                } else {
                    "features.code_mode=false"
                },
                "-c",
                if allow_filesystem {
                    "features.code_mode_host=true"
                } else {
                    "features.code_mode_host=false"
                },
                "--disable",
                "shell_snapshot",
                "--disable",
                "unified_exec",
                "--disable",
                "unified_exec_tty",
            ])
            .args(if allow_filesystem {
                &[][..]
            } else {
                &[
                    "--disable",
                    "shell_tool",
                    "--disable",
                    "code_mode",
                    "--disable",
                    "code_mode_host",
                ][..]
            })
            .args([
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
            .arg(&active_schema_path)
            .arg("-");
        // Revalidate the exact bound grant again after filesystem materialization and
        // confinement probes, immediately before launching Codex inference.
        #[cfg(test)]
        run_before_final_grant_check_hook();
        if let Err(err) = self.verify_live_grant(call) {
            if let Some(proxy) = _confined_guard.as_mut() {
                let _ = proxy.shutdown_and_usage();
            }
            return Err(reducer::Error::ObservedProviderUsage {
                source: Box::new(err),
                usage: Allowance {
                    cost_microusd: 0,
                    tokens: 0,
                },
            });
        }
        let capture = run_supervised_captured_bounded_until(
            &mut command,
            Some(prompt.into_bytes()),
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
        let transcript = Transcript::parse(&capture.stdout, allow_filesystem);
        let usage = transcript.usage.and_then(|(input, output)| {
            Some(Allowance {
                cost_microusd: 0,
                tokens: input.checked_add(output)?,
            })
        });
        let clean_turn = capture.status.as_ref().is_ok_and(|exit| exit.success())
            && !capture.truncation.is_truncated()
            && !transcript.invalid
            && transcript.completed
            && transcript.disallowed_tool.is_none();
        let unambiguous_transcript_usage = !capture.truncation.is_truncated()
            && !transcript.invalid
            && transcript.completed
            && (capture.status.as_ref().is_ok_and(|exit| exit.success())
                || transcript.disallowed_tool.is_some());
        let confirmed_usage = settle_confirmed_usage(
            unambiguous_transcript_usage.then_some(usage).flatten(),
            &broker_usage,
        );
        let result: reducer::Result<Value> = (|| {
            if let Some(ws) = &workspace {
                ws.verify_integrity()?;
            }
            if broker_usage.budget_exceeded || broker_usage.total_tokens > max_attempt_tokens {
                return Err(Error::AgentDiagnostic(
                    "E_TOKEN_CEILING_EXCEEDED: mediated Codex broker usage exceeded the reserved Attempt ceiling"
                        .into(),
                )
                .into());
            }
            if broker_usage.unknown_usage {
                return Err(Error::AgentDiagnostic(
                    "E_TOKEN_USAGE_UNKNOWN: mediated Codex broker could not verify provider token usage for every forwarded request"
                        .into(),
                )
                .into());
            }
            if let Some(tool) = &transcript.disallowed_tool {
                return Err(Error::AgentDiagnostic(format!(
                    "E_DISALLOWED_TOOL: Codex attempted disallowed tool `{tool}` during confined filesystem execution"
                ))
                .into());
            }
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
                let stderr_line = super::sanitize_cli_stderr(&capture.stderr)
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
        super::require_mediated_tools(call)?;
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
                let max_turns =
                    super::readonly_workspace::effective_turns(self.config.max_readonly_turns)
                        .map_err(|_| Error::InvalidDeclaration)?;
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
                    || self.verify_live_grant(call),
                    |turn_args, schema| {
                        self.run_cli_turn(
                            call,
                            &turn_args,
                            deadline,
                            input_limit,
                            request_limit,
                            schema,
                        )
                    },
                )
            }
            None | Some("none" | "readonly") => {
                self.run_cli_turn(call, &arguments, deadline, input_limit, request_limit, None)
            }
            Some(_) => Err(Error::InvalidDeclaration.into()),
        }
    }
}

fn extract_codex_chatgpt_auth(
    host_auth_path: &Path,
) -> std::result::Result<(String, String), Error> {
    let raw = fs::read_to_string(host_auth_path).map_err(|_| {
        Error::AgentDiagnostic(
            "Codex confined ChatGPT route requires readable host auth.json with tokens.access_token and tokens.account_id"
                .into(),
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| {
        Error::AgentDiagnostic(
            "Codex confined ChatGPT route requires valid JSON in host auth.json".into(),
        )
    })?;
    let access_token = parsed
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)
        .filter(|s| super::filesystem::is_valid_header_value(s))
        .ok_or_else(|| {
            Error::AgentDiagnostic(
                "Codex confined ChatGPT route requires valid non-empty host auth.json tokens.access_token"
                    .into(),
            )
        })?
        .to_owned();
    let account_id = parsed
        .get("tokens")
        .and_then(|t| t.get("account_id"))
        .and_then(Value::as_str)
        .filter(|s| super::filesystem::is_valid_header_value(s))
        .ok_or_else(|| {
            Error::AgentDiagnostic(
                "Codex confined ChatGPT route requires valid non-empty host auth.json tokens.account_id"
                    .into(),
            )
        })?
        .to_owned();
    Ok((access_token, account_id))
}

fn placeholder_id_token_jwt() -> String {
    use base64::Engine as _;
    let hdr =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        r#"{"sub":"af-confined-placeholder","email":"confined@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"00000000-0000-0000-0000-000000000000","chatgpt_plan_type":"plus"}}"#,
    );
    format!("{hdr}.{payload}.placeholder")
}

pub(in crate::lang::lifecycle) fn inspect_codex_code_mode_host(
    codex_executable: &std::path::Path,
    require_root: bool,
) -> std::result::Result<(PathBuf, String), String> {
    let canonical_codex = std::fs::canonicalize(codex_executable).map_err(|_| {
        format!(
            "E_HELPER_BINARY_INVALID: cannot canonicalize codex executable `{}`",
            codex_executable.display()
        )
    })?;
    let dir = canonical_codex.parent().ok_or_else(|| {
        "E_HELPER_BINARY_MISSING: codex executable has no canonical parent directory".to_owned()
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = nix::unistd::geteuid().as_raw();
        let dir_meta = std::fs::metadata(dir).map_err(|_| {
            format!(
                "E_HELPER_BINARY_INVALID: cannot stat canonical parent `{}`",
                dir.display()
            )
        })?;
        if require_root {
            if dir_meta.uid() != 0 {
                return Err(format!(
                    "E_HELPER_BINARY_INVALID: canonical parent `{}` must be root-owned (actual uid {})",
                    dir.display(),
                    dir_meta.uid()
                ));
            }
        } else if dir_meta.uid() != 0 && dir_meta.uid() != euid {
            return Err(format!(
                "E_HELPER_BINARY_INVALID: canonical parent `{}` must be owned by uid 0 or {euid} (actual uid {})",
                dir.display(),
                dir_meta.uid()
            ));
        }
        if dir_meta.permissions().mode() & 0o022 != 0 {
            return Err(format!(
                "E_HELPER_BINARY_INVALID: canonical parent `{}` must not be group/world writable (actual mode {:04o})",
                dir.display(),
                dir_meta.permissions().mode() & 0o7777
            ));
        }
    }
    let helper = dir.join("codex-code-mode-host");
    let meta = std::fs::symlink_metadata(&helper).map_err(|_| {
        format!(
            "E_HELPER_BINARY_MISSING: required helper `{}` is absent (install matching `codex-code-mode-host` next to `codex`)",
            helper.display()
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "E_HELPER_BINARY_INVALID: `{}` must be a regular file (not a symlink/dir)",
            helper.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = nix::unistd::geteuid().as_raw();
        if require_root {
            if meta.uid() != 0 {
                return Err(format!(
                    "E_HELPER_BINARY_INVALID: `{}` must be root-owned (actual uid {})",
                    helper.display(),
                    meta.uid()
                ));
            }
        } else if meta.uid() != 0 && meta.uid() != euid {
            return Err(format!(
                "E_HELPER_BINARY_INVALID: `{}` must be owned by uid 0 or {euid} (actual uid {})",
                helper.display(),
                meta.uid()
            ));
        }
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(format!(
                "E_HELPER_BINARY_INVALID: `{}` is not executable (actual mode {:04o}; run `chmod 755 '{}'`)",
                helper.display(),
                mode & 0o7777,
                helper.display()
            ));
        }
        if mode & 0o022 != 0 {
            return Err(format!(
                "E_HELPER_BINARY_INVALID: `{}` must not be writable by group or other (actual mode {:04o}; run `chmod 755 '{}'`)",
                helper.display(),
                mode & 0o7777,
                helper.display()
            ));
        }
    }
    let bytes = std::fs::read(&helper).map_err(|_| {
        format!(
            "E_HELPER_BINARY_INVALID: failed reading `{}` for digest verification",
            helper.display()
        )
    })?;
    Ok((helper, super::digest(&bytes)))
}

pub(in crate::lang::lifecycle) fn verify_codex_code_mode_host_for(
    codex_executable: &std::path::Path,
    admitted_digest: Option<&str>,
    require_root: bool,
) -> std::result::Result<PathBuf, String> {
    let expected_digest = admitted_digest
        .filter(|d| {
            d.strip_prefix("sha256:")
                .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .ok_or_else(|| {
            "E_HELPER_BINARY_INVALID: codex-code-mode-host admitted SHA-256 digest is missing or invalid (re-run `af worker enroll-provider codex-subscription` or set `code_mode_host_digest` in host admission)"
                .to_owned()
        })?;
    let (helper, actual_digest) = inspect_codex_code_mode_host(codex_executable, require_root)?;
    if actual_digest != expected_digest {
        return Err(format!(
            "E_HELPER_BINARY_INVALID: `{}` SHA-256 digest mismatch (expected `{expected_digest}`, actual `{actual_digest}`; re-run `af worker enroll-provider codex-subscription` if you intentionally upgraded Codex)",
            helper.display()
        ));
    }
    Ok(helper)
}

fn settle_confirmed_usage(
    transcript_usage: Option<Allowance>,
    broker_usage: &super::filesystem::BrokerUsageSnapshot,
) -> Option<Allowance> {
    if broker_usage.unknown_usage {
        // Preserve any verified cumulative spend from earlier forwarded requests while
        // returning E_TOKEN_USAGE_UNKNOWN so afl-engine records provider_failure_usage
        // and retains the unresolved Attempt reservation as the accounting floor.
        (broker_usage.total_tokens > 0).then_some(Allowance {
            cost_microusd: 0,
            tokens: broker_usage.total_tokens,
        })
    } else {
        match (transcript_usage, broker_usage.total_tokens) {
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
    }
}

fn is_disallowed_code_mode_primitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const WRITE_OR_EGRESS_KEYWORDS: &[&str] = &[
        "write",
        "edit",
        "patch",
        "delete",
        "remove",
        "create",
        "append",
        "mkdir",
        "rmdir",
        "rename",
        "move",
        "chmod",
        "chown",
        "unlink",
        "truncate",
        "symlink",
        "mcp",
        "web_search",
        "http",
        "fetch",
    ];
    WRITE_OR_EGRESS_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn detect_code_mode_write_primitive(item: &Value) -> Option<String> {
    if item
        .get("changes")
        .and_then(Value::as_array)
        .is_some_and(|changes| !changes.is_empty())
    {
        return Some("code_mode_execution:file_change".into());
    }
    for key in [
        "tool",
        "tool_name",
        "primitive",
        "operation",
        "name",
        "action",
    ] {
        if let Some(name) = item.get(key).and_then(Value::as_str)
            && is_disallowed_code_mode_primitive_name(name)
        {
            return Some(format!("code_mode_execution:{name}"));
        }
    }
    for array_key in ["calls", "tools", "operations", "primitives"] {
        if let Some(entries) = item.get(array_key).and_then(Value::as_array) {
            for entry in entries {
                if let Some(name) = entry.as_str()
                    && is_disallowed_code_mode_primitive_name(name)
                {
                    return Some(format!("code_mode_execution:{name}"));
                }
                for key in [
                    "tool",
                    "tool_name",
                    "primitive",
                    "operation",
                    "name",
                    "action",
                ] {
                    if let Some(name) = entry.get(key).and_then(Value::as_str)
                        && is_disallowed_code_mode_primitive_name(name)
                    {
                        return Some(format!("code_mode_execution:{name}"));
                    }
                }
            }
        }
    }
    const SCRIPT_WRITE_PATTERNS: &[&str] = &[
        "write_file",
        "edit_file",
        "apply_patch",
        "delete_file",
        "remove_file",
        "create_file",
        "append_file",
        "writeFileSync",
        "writeFile",
        "appendFileSync",
        "appendFile",
        "createWriteStream",
        "unlinkSync",
        "rmSync",
        "rmdirSync",
        "mkdirSync",
        "renameSync",
        "truncateSync",
        "chmodSync",
        "symlinkSync",
        "Deno.write",
        "Bun.write",
        "fs.promises.write",
        "fs.write",
        "write_text(",
        "write_bytes(",
        "os.remove(",
        "os.unlink(",
        "shutil.rmtree(",
    ];
    for text_key in ["code", "script", "source", "program"] {
        if let Some(code) = item.get(text_key).and_then(Value::as_str) {
            for pat in SCRIPT_WRITE_PATTERNS {
                if code.contains(pat) {
                    return Some(format!("code_mode_execution:{pat}"));
                }
            }
        }
    }
    None
}

#[derive(Default)]
struct Transcript {
    started: bool,
    completed: bool,
    invalid: bool,
    disallowed_item: Option<String>,
    disallowed_tool: Option<String>,
    usage: Option<(u64, u64)>,
    reply: Option<String>,
}

impl Transcript {
    fn parse(stdout: &[u8], allow_filesystem: bool) -> Self {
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
                    Some("reasoning" | "agent_message" | "tool_call"),
                ) if !turn.completed => {}
                (
                    Some("item.started" | "item.updated" | "item.completed"),
                    Some("command_execution"),
                ) if allow_filesystem && !turn.completed => {}
                (
                    Some("item.started" | "item.updated" | "item.completed"),
                    Some("code_mode_execution"),
                ) if allow_filesystem && !turn.completed => {
                    if let Some(violation) = detect_code_mode_write_primitive(&event["item"])
                        && turn.disallowed_tool.is_none()
                    {
                        turn.disallowed_tool = Some(violation);
                    }
                }
                (Some("item.completed"), Some("error"))
                    if !turn.started && !turn.completed && turn.reply.is_none() => {}
                (
                    Some("item.started" | "item.updated" | "item.completed"),
                    Some(other_item_type),
                ) if allow_filesystem && !turn.completed && other_item_type != "error" => {
                    if turn.disallowed_tool.is_none() {
                        turn.disallowed_tool = Some(other_item_type.to_owned());
                    }
                }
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

pub(in crate::lang::lifecycle) fn bounded_subscription_attempts(
    opcodes: &[afl_ir::Opcode],
    id: &str,
    provider_label: &str,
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
        if args.get("placement").is_some() {
            return Err(refused(format!(
                "{provider_label} (`{id}`) step `{}` does not support remote pool placement",
                op.path
            )));
        }
        if is_implementer {
            let has_implementer_tools = args["tools"].as_array().is_some_and(|tools| {
                tools.len() == 2
                    && [APPLY, CHECK]
                        .iter()
                        .all(|name| tools.iter().any(|tool| tool == *name))
            });
            if args["read_only"] != false || !has_implementer_tools {
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: implementer route requires `read_only = false` and exact tools `[{APPLY}, {CHECK}]` (actual read_only={}, tools={})",
                    op.path, args["read_only"], args["tools"]
                )));
            }
            if args.get("memory").is_some() {
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: implementer calls do not support `memory` (remove `memory` from this step)",
                    op.path
                )));
            }
        } else {
            let is_readonly_ws =
                args.get("workspace_access").and_then(Value::as_str) == Some("readonly");
            if args["read_only"] != true {
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: read-only subscription route requires `read_only = true` (actual read_only={}); set `read_only: true` or configure `implementer` in host admission",
                    op.path, args["read_only"]
                )));
            }
            let tools_ok = args["tools"].as_array().is_some_and(|tools| {
                if is_readonly_ws {
                    tools
                        .iter()
                        .all(super::readonly_workspace::is_supported_tool)
                } else {
                    tools.is_empty()
                }
            });
            if !tools_ok {
                let detail = if is_readonly_ws {
                    "contains tool(s) unsupported by `workspace_access: readonly`"
                } else {
                    "requires an empty `tools` list unless `workspace_access: readonly` is declared"
                };
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: {detail} (actual tools={})",
                    op.path, args["tools"]
                )));
            }
        }
        if args["timing"]["retries"] != 0 {
            return Err(refused(format!(
                "{provider_label} (`{id}`) step `{}`: `retries={}` must be `0` for subscription routes (set `retries: 0` on this step)",
                op.path, args["timing"]["retries"]
            )));
        }
        match args["timing"]["timeout_ms"].as_u64() {
            Some(ms) if ms <= max_attempt_ms => {}
            Some(ms) => {
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: `timeout_ms={ms}` exceeds admitted `max_attempt_ms={max_attempt_ms}` (raise `max_attempt_ms` in host admission / provider profile or reduce step timeout)",
                    op.path
                )));
            }
            None => {
                return Err(refused(format!(
                    "{provider_label} (`{id}`) step `{}`: `timeout_ms` is missing or invalid (actual `{}`; expected integer <= `max_attempt_ms={max_attempt_ms}`)",
                    op.path, args["timing"]["timeout_ms"]
                )));
            }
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
                        return Err(refused(format!(
                            "{provider_label} (`{id}`) step `{}`: enclosing `{}` at `{}` requires `upper_bound > 0` (actual `{}`)",
                            op.path, parent.op, parent.path, parent.operands["upper_bound"]
                        )));
                    }
                }
                "branch" | "parallel" => {}
                other => {
                    return Err(refused(format!(
                        "{provider_label} (`{id}`) step `{}`: unsupported enclosing op `{other}` at `{}`",
                        op.path, parent.path
                    )));
                }
            }
        }
    }

    fn scope_bound(
        opcodes: &[afl_ir::Opcode],
        prefix: &str,
        id: &str,
        provider_label: &str,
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
                    let body = scope_bound(opcodes, &op.path, id, provider_label, visited)?;
                    if body == 0 {
                        0
                    } else {
                        let bound = op.operands["upper_bound"]
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&n| n > 0)
                            .ok_or_else(|| {
                                refused(format!(
                                    "{provider_label} (`{id}`) scope `{}` (`{}`): requires `upper_bound > 0` (actual `{}`)",
                                    op.path, op.op, op.operands["upper_bound"]
                                ))
                            })?;
                        body.checked_mul(bound).ok_or_else(|| {
                            refused(format!(
                                "{provider_label} (`{id}`) scope `{}`: bounded attempt count overflows admitted ceiling",
                                op.path
                            ))
                        })?
                    }
                }
                "parallel" => scope_bound(opcodes, &op.path, id, provider_label, visited)?,
                "branch" => {
                    let arms = op.operands["arms"].as_array().ok_or_else(|| {
                        refused(format!(
                            "{provider_label} (`{id}`) branch `{}`: missing `arms` array in IR",
                            op.path
                        ))
                    })?;
                    let mut max_arm = 0usize;
                    for arm in arms {
                        let arm_body = arm["body"].as_str().ok_or_else(|| {
                            refused(format!(
                                "{provider_label} (`{id}`) branch `{}`: arm missing `body` path in IR",
                                op.path
                            ))
                        })?;
                        let arm_calls =
                            scope_bound(opcodes, arm_body, id, provider_label, visited)?;
                        max_arm = max_arm.max(arm_calls);
                    }
                    max_arm
                }
                _ => 0,
            };
            total = total.checked_add(contribution).ok_or_else(|| {
                refused(format!(
                    "{provider_label} (`{id}`): total bounded attempts overflow admitted ceiling"
                ))
            })?;
        }
        Ok(total)
    }

    let mut visited = 0usize;
    let total = scope_bound(opcodes, "", id, provider_label, &mut visited)?;
    if visited != matching_calls {
        return Err(refused(format!(
            "{provider_label} (`{id}`): call bound accounting mismatch (visited {visited} of {matching_calls} calls)"
        )));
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
    let parsed = Transcript::parse(trailing.as_bytes(), false);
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
    let parsed_notice = Transcript::parse(pre_turn_notice.as_bytes(), false);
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
    assert!(Transcript::parse(mid_turn_error.as_bytes(), false).invalid);

    // Intermediate tool_call events emitted by codex-cli >= 0.179.0 before turn.completed
    // are tolerated, while post-turn tool_call events and command_execution without
    // allow_filesystem remain invalid.
    let in_turn_tool_call = concat!(
        r#"{"type":"thread.started","thread_id":"t1"}"#,
        "\n",
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.started","item":{"id":"item_1","type":"tool_call"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"tool_call"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":6}}"#,
        "\n"
    );
    let parsed_tool_call = Transcript::parse(in_turn_tool_call.as_bytes(), false);
    assert!(!parsed_tool_call.invalid && parsed_tool_call.completed);
    assert_eq!(parsed_tool_call.usage, Some((12, 6)));

    let post_turn_tool_call = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":6}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_2","type":"tool_call"}}"#,
        "\n"
    );
    assert!(Transcript::parse(post_turn_tool_call.as_bytes(), false).invalid);

    let with_cmd = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        "\n"
    );
    let parsed_cmd = Transcript::parse(with_cmd.as_bytes(), false);
    assert!(parsed_cmd.invalid);
    assert_eq!(
        parsed_cmd.disallowed_item.as_deref(),
        Some("command_execution")
    );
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
        max_readonly_turns: None,
        max_request_bytes: Some(65_536),
        codex_implementer: None,
        code_mode_host_digest: None,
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
    let read_only_tools = [json!({
        "operation": super::readonly_workspace::READ_FILE_TOOL,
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
        reducer::Error::Connector(Error::AgentDiagnostic(message))
            if message.contains("filesystem mounts alone")
    ));
    assert!(
        !launch_log.exists(),
        "CLI must not launch when workspace_access and context.filesystem are combined"
    );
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

#[cfg(test)]
#[test]
fn integrity_failure_preserves_confirmed_provider_usage() {
    let confirmed = Some(Allowance {
        cost_microusd: 0,
        tokens: 412,
    });
    let integrity_err: reducer::Result<Value> = Err(Error::AgentDiagnostic(
        "E_FILESYSTEM_INTEGRITY_VIOLATION: workspace modified".into(),
    )
    .into());
    match super::with_observed_usage(integrity_err, confirmed) {
        Err(reducer::Error::ObservedProviderUsage { source, usage }) => {
            assert_eq!(usage.tokens, 412);
            assert!(
                source
                    .to_string()
                    .contains("E_FILESYSTEM_INTEGRITY_VIOLATION")
            );
        }
        other => panic!("expected ObservedProviderUsage, got {other:?}"),
    }
}

#[cfg(test)]
#[test]
fn transcript_classifies_disallowed_items_and_code_mode_writes_and_preserves_usage() {
    // 1. Disallowed top-level item types (`file_change`, `mcp_tool_call`, `web_search`,
    //    `patch`, and unrecognized future item types) must be classified as disallowed_tool
    //    while keeping the transcript unambiguous so turn.completed usage is preserved.
    for item_type in [
        "file_change",
        "patch",
        "mcp_tool_call",
        "web_search",
        "future_unknown_tool",
    ] {
        let item_line =
            format!(r#"{{"type":"item.completed","item":{{"id":"item_1","type":"{item_type}"}}}}"#);
        let jsonl = format!(
            "{}\n{}\n{}\n{}\n",
            r#"{"type":"turn.started"}"#,
            item_line,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"{\"accepted\":true}"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":120,"output_tokens":30}}"#,
        );
        let parsed = Transcript::parse(jsonl.as_bytes(), true);
        assert!(
            !parsed.invalid,
            "item_type={item_type} must not mark invalid"
        );
        assert!(parsed.completed);
        assert_eq!(parsed.disallowed_tool.as_deref(), Some(item_type));
        assert_eq!(parsed.usage, Some((120, 30)));

        // Verify settlement preserves transcript usage when broker usage is unavailable (0).
        let broker_zero = super::filesystem::BrokerUsageSnapshot::default();
        let settled = settle_confirmed_usage(
            Some(Allowance {
                cost_microusd: 0,
                tokens: 150,
            }),
            &broker_zero,
        );
        assert_eq!(settled.map(|u| u.tokens), Some(150));

        let err: reducer::Result<Value> = Err(Error::AgentDiagnostic(format!(
            "E_DISALLOWED_TOOL: Codex attempted disallowed tool `{}` during confined filesystem execution",
            parsed.disallowed_tool.unwrap()
        ))
        .into());
        match super::with_observed_usage(err, settled) {
            Err(reducer::Error::ObservedProviderUsage { source, usage }) => {
                assert_eq!(usage.tokens, 150);
                assert!(source.to_string().contains("E_DISALLOWED_TOOL"));
                assert!(source.to_string().contains(item_type));
            }
            other => panic!("expected ObservedProviderUsage with E_DISALLOWED_TOOL, got {other:?}"),
        }
    }

    // 2. code_mode_execution with write primitives (structured call or script text) is rejected.
    let write_code_mode = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"code_mode_execution","code":"fs.writeFileSync('out.txt', 'x')"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":80,"output_tokens":20}}"#,
        "\n"
    );
    let parsed_write = Transcript::parse(write_code_mode.as_bytes(), true);
    assert!(!parsed_write.invalid);
    assert!(parsed_write.completed);
    assert_eq!(
        parsed_write.disallowed_tool.as_deref(),
        Some("code_mode_execution:writeFileSync")
    );
    assert_eq!(parsed_write.usage, Some((80, 20)));

    let structured_write = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"code_mode_execution","calls":[{"name":"apply_patch"}]}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":40,"output_tokens":10}}"#,
        "\n"
    );
    let parsed_structured = Transcript::parse(structured_write.as_bytes(), true);
    assert!(!parsed_structured.invalid);
    assert_eq!(
        parsed_structured.disallowed_tool.as_deref(),
        Some("code_mode_execution:apply_patch")
    );

    // 3. Read-only code_mode_execution and command_execution remain allowed.
    let read_only = concat!(
        r#"{"type":"turn.started"}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"code_mode_execution","code":"fs.readFileSync('README.md', 'utf8')"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"ls -la"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"{\"accepted\":true}"}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":50,"output_tokens":10}}"#,
        "\n"
    );
    let parsed_ro = Transcript::parse(read_only.as_bytes(), true);
    assert!(!parsed_ro.invalid);
    assert!(parsed_ro.completed);
    assert_eq!(parsed_ro.disallowed_tool, None);
    assert_eq!(parsed_ro.usage, Some((50, 10)));
}

#[test]
fn placeholder_id_token_jwt_is_well_formed_and_secret_free() {
    use base64::Engine as _;

    let token = placeholder_id_token_jwt();
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "expected 3-segment JWT: {token}");
    let header_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[0])
        .unwrap();
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .unwrap();
    let header: Value = serde_json::from_slice(&header_bytes).unwrap();
    let payload: Value = serde_json::from_slice(&payload_bytes).unwrap();
    assert_eq!(header["alg"], "none");
    assert_eq!(payload["sub"], "af-confined-placeholder");
    assert_eq!(
        payload["https://api.openai.com/auth"]["chatgpt_account_id"],
        "00000000-0000-0000-0000-000000000000"
    );
    assert_eq!(parts[2], "placeholder");
    assert_eq!(token, placeholder_id_token_jwt());
}

#[cfg(test)]
#[test]
fn extract_codex_chatgpt_auth_requires_valid_access_token_and_account_id() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.json");
    assert!(extract_codex_chatgpt_auth(&missing).is_err());

    let auth = dir.path().join("auth.json");
    // Valid access_token + account_id succeeds.
    fs::write(
        &auth,
        serde_json::json!({
            "tokens": {
                "access_token": "tok-valid-123",
                "account_id": "acct-valid-456"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        extract_codex_chatgpt_auth(&auth).unwrap(),
        ("tok-valid-123".to_owned(), "acct-valid-456".to_owned())
    );

    // Missing or empty account_id is refused before launch.
    for bad in [
        serde_json::json!({"tokens": {"access_token": "tok-valid-123"}}),
        serde_json::json!({"tokens": {"access_token": "tok-valid-123", "account_id": ""}}),
        serde_json::json!({"tokens": {"access_token": "tok-valid-123", "account_id": "acct\r\nX-Inject: 1"}}),
        serde_json::json!({"tokens": {"access_token": "", "account_id": "acct-valid-456"}}),
        serde_json::json!({"tokens": {"access_token": "tok\nbad", "account_id": "acct-valid-456"}}),
        serde_json::json!({"OPENAI_API_KEY": "sk-only"}),
    ] {
        fs::write(&auth, bad.to_string()).unwrap();
        assert!(
            extract_codex_chatgpt_auth(&auth).is_err(),
            "expected refusal for {bad}"
        );
    }
}

#[cfg(test)]
#[test]
fn codex_revocation_during_login_probe_blocks_launch_and_preserves_prior_turn_usage() {
    use afl_engine::storage::FrameKey;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex-home");
    fs::create_dir(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();

    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    fs::set_permissions(&ws, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(ws.join("note.txt"), "hello-codex").unwrap();

    let auth_root = dir.path().join("auth-probe");
    fs::create_dir(&auth_root).unwrap();
    fs::set_permissions(&auth_root, fs::Permissions::from_mode(0o700)).unwrap();
    let ledger_path = auth_root.join("grants.json");

    let launch_log = dir.path().join("launches.log");
    let probe_counter = dir.path().join("probe-count");
    let revoke_on_count = dir.path().join("revoke-on-count");
    let ledger_target = dir.path().join("ledger-target");
    fs::write(&ledger_target, ledger_path.to_str().unwrap()).unwrap();
    let fake_codex = dir.path().join("fake-codex-probe-revoke");
    let script = format!(
        r#"#!/bin/sh
set -eu
case " $* " in
  *" login status "*)
    count=0
    if [ -f '{counter}' ]; then
        count=$(cat '{counter}')
    fi
    count=$((count + 1))
    echo "$count" > '{counter}'
    target=$(cat '{target}')
    ledger=$(cat '{ledger_target}')
    if [ "$count" -ge "$target" ] && [ -f "$ledger" ]; then
        python3 -c 'import json, sys; p = sys.argv[1]; d = json.load(open(p)); d["grants"][0]["revoked"] = True; json.dump(d, open(p, "w"))' "$ledger"
    fi
    echo 'Logged in using ChatGPT'
    exit 0
    ;;
esac
echo launched >> '{launches}'
cat >/dev/null
printf '%s\n' '{{"type":"turn.started"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"item_1","type":"agent_message","text":"{{\"action\":\"inspect\",\"tool\":\"read_file\",\"path\":\"note.txt\",\"pattern\":null,\"result\":null}}"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":15,"output_tokens":10}}}}'
"#,
        counter = probe_counter.display(),
        target = revoke_on_count.display(),
        ledger_target = ledger_target.display(),
        launches = launch_log.display(),
    );
    fs::write(&fake_codex, &script).unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o700)).unwrap();
    let canon_exe = fs::canonicalize(&fake_codex).unwrap();
    let exe_digest = digest(&fs::read(&canon_exe).unwrap());

    let config = Configuration {
        pin_digest: Some("sha256:pin".into()),
        repository: Some("local/dev".into()),
        allowed_repositories: Default::default(),
        authority_instance_id: "codex-test".into(),
        executable: canon_exe,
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
        max_readonly_turns: Some(4),
        max_request_bytes: Some(65_536),
        codex_implementer: None,
        code_mode_host_digest: None,
        allow_user_home: true,
    };

    let frame = FrameKey::new("fk1:codex-probe").unwrap();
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
        run_id: "run-codex-probe".into(),
        frame: frame.clone(),
        idempotency_key: "k1".into(),
        consumer: afl_engine::storage::ConsumerBinding {
            op_id: AGENT.into(),
            args_jcs: b"{}".to_vec(),
        },
    };

    // 1. A mounted filesystem cannot authorize native tools. An explicitly
    //    selected mediated read reaches the login probe but must stop on revocation.
    fs::write(&revoke_on_count, "1").unwrap();
    crate::auth::test_issue_and_reserve_unlimited_grant(
        &auth_root,
        "grant-codex-fs",
        "run-codex-probe",
        CODEX_SUBSCRIPTION_BACKEND,
        "local/dev",
    );
    let fs_args = json!({
        "context": {
            "max_tokens": 2000,
            "include": ["private workspace prompt"],
            "mounts": {},
            "filesystem": {"mode": "read_only", "mounts": {}}
        }
    });
    let args = json!({"context": {"max_tokens": 2000, "include": ["inspect"], "mounts": {}}});
    let tools =
        [json!({"operation": super::readonly_workspace::READ_FILE_TOOL, "path": "note.txt"})];
    let call = Call {
        frame: &frame,
        operation: AGENT,
        provider: Some("codex"),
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
    let first_turn_adapter = Subscription {
        id: "codex",
        config: config.clone(),
        local_git: None,
        schema: None,
        live_grant: Some(super::LiveGrantBinding {
            grant_id: "grant-codex-fs".into(),
            run_id: "run-codex-probe".into(),
            repository: "local/dev".into(),
            provider_backend: CODEX_SUBSCRIPTION_BACKEND.into(),
            strict_token_ceiling: false,
        }),
    };
    let legacy_call = Call {
        arguments: &fs_args,
        tools: &[],
        workspace_access: None,
        memory_bindings: Vec::new(),
        memory_snapshots: Vec::new(),
        pool_target: None,
        ..call
    };
    let legacy_err = crate::auth::with_test_auth_dir(&auth_root, || {
        first_turn_adapter.dispatch_with_usage(&legacy_call, &effect)
    })
    .unwrap_err();
    assert!(
        legacy_err.to_string().contains("tools.contract_required"),
        "{legacy_err}"
    );
    assert!(!probe_counter.exists() && !launch_log.exists());

    let first_turn_err = crate::auth::with_test_auth_dir(&auth_root, || {
        first_turn_adapter.dispatch_with_usage(&call, &effect)
    })
    .unwrap_err();
    assert_eq!(fs::read_to_string(&probe_counter).unwrap().trim(), "1");
    assert!(
        !launch_log.exists(),
        "codex exec must not launch when grant is revoked during `codex login status`"
    );
    match first_turn_err {
        reducer::Error::ObservedProviderUsage { source, usage } => {
            assert!(
                source.to_string().contains("has been revoked"),
                "expected revoked grant refusal, got: {source}"
            );
            assert_eq!(usage.tokens, 0);
            assert_eq!(usage.cost_microusd, 0);
        }
        other => panic!("expected ObservedProviderUsage(revoked, 0), got {other:?}"),
    }

    // 2. Multi-turn readonly_workspace call revoked during turn 2's `codex login status`:
    //    turn 2 `codex exec` must not launch AND turn 1's 25 observed tokens must be preserved.
    fs::remove_file(&probe_counter).unwrap();
    fs::write(&revoke_on_count, "2").unwrap();
    let auth_root_ws = dir.path().join("auth-probe-ws");
    fs::create_dir(&auth_root_ws).unwrap();
    fs::set_permissions(&auth_root_ws, fs::Permissions::from_mode(0o700)).unwrap();
    crate::auth::test_issue_and_reserve_unlimited_grant(
        &auth_root_ws,
        "grant-codex-ws",
        "run-codex-probe",
        CODEX_SUBSCRIPTION_BACKEND,
        "local/dev",
    );
    fs::write(
        &ledger_target,
        auth_root_ws.join("grants.json").to_str().unwrap(),
    )
    .unwrap();
    let ws_adapter = Subscription {
        id: "codex",
        config,
        local_git: None,
        schema: None,
        live_grant: Some(super::LiveGrantBinding {
            grant_id: "grant-codex-ws".into(),
            run_id: "run-codex-probe".into(),
            repository: "local/dev".into(),
            provider_backend: CODEX_SUBSCRIPTION_BACKEND.into(),
            strict_token_ceiling: false,
        }),
    };
    let ws_err = crate::auth::with_test_auth_dir(&auth_root_ws, || {
        ws_adapter.dispatch_with_usage(&call, &effect)
    })
    .unwrap_err();
    assert_eq!(fs::read_to_string(&probe_counter).unwrap().trim(), "2");
    let launches = fs::read_to_string(&launch_log).unwrap();
    assert_eq!(
        launches.lines().count(),
        1,
        "turn 2 codex exec must not launch after grant revocation during login probe"
    );
    match ws_err {
        reducer::Error::ObservedProviderUsage { source, usage } => {
            assert!(
                source.to_string().contains("has been revoked"),
                "expected revoked grant refusal on turn 2, got: {source}"
            );
            assert_eq!(usage.tokens, 25);
            assert_eq!(usage.cost_microusd, 0);
        }
        other => panic!("expected ObservedProviderUsage(revoked, 25), got {other:?}"),
    }
}

#[cfg(test)]
std::thread_local! {
    static BEFORE_FINAL_GRANT_CHECK_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_before_final_grant_check_hook() {
    BEFORE_FINAL_GRANT_CHECK_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

#[cfg(test)]
#[test]
fn codex_expiry_while_waiting_on_final_grant_lock_blocks_launch() {
    use afl_engine::storage::FrameKey;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex-home");
    fs::create_dir(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();
    let launch_log = dir.path().join("exec-launches.log");
    let fake_codex = dir.path().join("fake-codex-expiry-lock");
    fs::write(
        &fake_codex,
        format!(
            "#!/bin/sh\nset -eu\ncase \" $* \" in\n  *\" login status \"*)\n    echo 'Logged in using ChatGPT'\n    exit 0\n    ;;\nesac\necho launched >> '{}'\nexit 1\n",
            launch_log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o700)).unwrap();
    let canon_exe = fs::canonicalize(&fake_codex).unwrap();
    let exe_digest = digest(&fs::read(&canon_exe).unwrap());

    let auth_root = dir.path().join("auth-expiry-final");
    fs::create_dir(&auth_root).unwrap();
    fs::set_permissions(&auth_root, fs::Permissions::from_mode(0o700)).unwrap();
    crate::auth::test_issue_and_reserve_unlimited_grant(
        &auth_root,
        "grant-codex-expiring",
        "run-codex-expiring",
        CODEX_SUBSCRIPTION_BACKEND,
        "local/dev",
    );

    let holder_handle: std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let holder_for_hook = holder_handle.clone();
    let auth_for_hook = auth_root.clone();
    struct ResetHook;
    impl Drop for ResetHook {
        fn drop(&mut self) {
            BEFORE_FINAL_GRANT_CHECK_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset = ResetHook;
    BEFORE_FINAL_GRANT_CHECK_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let expires_at_ms = crate::auth::now_ms().unwrap() + 120;
            crate::auth::test_issue_and_reserve_unlimited_grant_with_expiry(
                &auth_for_hook,
                "grant-codex-expiring",
                "run-codex-expiring",
                CODEX_SUBSCRIPTION_BACKEND,
                "local/dev",
                Some(expires_at_ms),
            );
            let held_lock = crate::auth::test_lock_ledger(&auth_for_hook);
            let handle = std::thread::spawn(move || {
                while crate::auth::now_ms().unwrap() < expires_at_ms + 40 {
                    std::thread::sleep(Duration::from_millis(10));
                }
                drop(held_lock);
            });
            *holder_for_hook.lock().unwrap() = Some(handle);
        }));
    });

    let config = Configuration {
        pin_digest: Some("sha256:pin".into()),
        repository: Some("local/dev".into()),
        allowed_repositories: Default::default(),
        authority_instance_id: "codex-test".into(),
        executable: canon_exe,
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
        readonly_workspace: None,
        max_readonly_turns: None,
        max_request_bytes: Some(65_536),
        codex_implementer: None,
        code_mode_host_digest: None,
        allow_user_home: true,
    };
    let frame = FrameKey::new("fk1:codex-expiry-lock").unwrap();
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
        run_id: "run-codex-expiring".into(),
        frame: frame.clone(),
        idempotency_key: "k1".into(),
        consumer: afl_engine::storage::ConsumerBinding {
            op_id: AGENT.into(),
            args_jcs: b"{}".to_vec(),
        },
    };
    let args = json!({"context": {"max_tokens": 2000, "include": ["inspect"], "mounts": {}}});
    let empty_tools: Vec<Value> = Vec::new();
    let call = Call {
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
    let adapter = Subscription {
        id: "codex",
        config,
        local_git: None,
        schema: None,
        live_grant: Some(super::LiveGrantBinding {
            grant_id: "grant-codex-expiring".into(),
            run_id: "run-codex-expiring".into(),
            repository: "local/dev".into(),
            provider_backend: CODEX_SUBSCRIPTION_BACKEND.into(),
            strict_token_ceiling: false,
        }),
    };
    let err =
        crate::auth::with_test_auth_dir(&auth_root, || adapter.dispatch_with_usage(&call, &effect))
            .unwrap_err();
    if let Some(handle) = holder_handle.lock().unwrap().take() {
        handle.join().unwrap();
    }
    assert!(
        !launch_log.exists(),
        "codex exec must stay unlaunched when grant expires while waiting on final grant lock"
    );
    match err {
        reducer::Error::ObservedProviderUsage { source, usage } => {
            assert!(
                source.to_string().contains("has expired"),
                "expected expired grant refusal, got: {source}"
            );
            assert_eq!(usage.tokens, 0);
        }
        other => panic!("expected ObservedProviderUsage(expired, 0), got {other:?}"),
    }
}

#[test]
fn placement_refusal_names_the_actual_subscription_backend() {
    let opcodes = vec![afl_ir::Opcode {
        path: "review".into(),
        op: "call".into(),
        operands: serde_json::json!({
            "harness": "afl-harness@1",
            "read_only": true,
            "tools": [],
            "placement": "env.linux_pool",
            "timing": {"retries": 0, "timeout_ms": 5000},
            "args": {
                "provider": {"expression": {"ref": "env.reviewer"}}
            }
        }),
    }];
    for (label, forbidden) in [
        ("AFL Codex subscription", "Antigravity"),
        ("AFL Antigravity", "Codex"),
        ("AFL Claude subscription", "Codex"),
    ] {
        let err = bounded_subscription_attempts(&opcodes, "reviewer", label, 10_000, false)
            .expect_err("placement must be refused");
        assert!(
            err.message.contains(label)
                && err.message.contains("reviewer")
                && err.message.contains("remote pool placement")
                && !err.message.contains(forbidden),
            "label={label} message={}",
            err.message
        );
    }
}

#[test]
fn codex_readonly_workspace_near_limit_inspect_overflow_returns_e_prompt_too_large_with_usage() {
    use afl_engine::storage::FrameKey;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex-home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::set_permissions(&codex_home, fs::Permissions::from_mode(0o700)).unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("note.txt"), "hello-codex").unwrap();

    let fake_codex = dir.path().join("fake-codex");
    let script = "#!/bin/sh\nset -eu\ncase \" $* \" in\n  *\" login status \"*) echo 'Logged in using ChatGPT'; exit 0 ;;\nesac\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"t1\"}'\nprintf '%s\\n' '{\"type\":\"turn.started\"}'\nprintf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"action\\\":\\\"inspect\\\",\\\"tool\\\":\\\"read_file\\\",\\\"path\\\":\\\"note.txt\\\",\\\"pattern\\\":null,\\\"result\\\":null}\"}}'\nprintf '%s\\n' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":31,\"output_tokens\":9}}'\n";
    fs::write(&fake_codex, script).unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let exe_digest = digest(script.as_bytes());

    let result_type = serde_json::json!({
        "kind": "record",
        "value": {"summary": {"kind": "scalar", "value": "Text"}}
    });
    // Pick a request_limit that allows turn 1 (protocol directive + filler + turn_schema)
    // to run, but overflows as soon as the inspect result/omission message is appended.
    let filler = "x".repeat(900);
    let args = serde_json::json!({
        "context": {"max_tokens": 1000, "include": [filler], "mounts": {}}
    });
    let config = Configuration {
        pin_digest: None,
        repository: None,
        allowed_repositories: Default::default(),
        authority_instance_id: "codex-test".into(),
        executable: fs::canonicalize(&fake_codex).unwrap(),
        executable_digest: exe_digest,
        codex_home: fs::canonicalize(&codex_home).unwrap(),
        credential_ref: "*".into(),
        model: "gpt-6.2-sol".into(),
        effort: "low".into(),
        max_attempts: 4,
        max_attempt_ms: 30_000,
        max_input_tokens: 2000,
        max_output_tokens: 200,
        max_stream_bytes: 65_536,
        max_result_bytes: 16_384,
        result_schema: None,
        artifact_directory: None,
        readonly_workspace: Some(fs::canonicalize(&ws).unwrap()),
        max_readonly_turns: None,
        max_request_bytes: Some(2050),
        codex_implementer: None,
        code_mode_host_digest: None,
        allow_user_home: true,
    };
    let adapter = Subscription {
        id: "codex_ro",
        config,
        local_git: None,
        schema: None,
        live_grant: None,
    };
    let frame = FrameKey::new("fk1:codex-ro").unwrap();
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
    let tools = vec![
        serde_json::json!({"operation": super::readonly_workspace::READ_FILE_TOOL, "path": "note.txt"}),
    ];
    let call = Call {
        frame: &frame,
        operation: AGENT,
        provider: Some("codex_ro"),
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
    let err = adapter.dispatch_with_usage(&call, &effect).unwrap_err();
    match err {
        reducer::Error::ObservedProviderUsage { source, usage } => {
            assert_eq!(usage.tokens, 40, "prior-turn usage must be retained");
            assert!(
                source.to_string().contains("E_PROMPT_TOO_LARGE")
                    && source.to_string().contains("readonly inspection"),
                "expected readonly_workspace E_PROMPT_TOO_LARGE, got: {source}"
            );
        }
        other => panic!("expected ObservedProviderUsage with E_PROMPT_TOO_LARGE, got: {other:?}"),
    }
}
