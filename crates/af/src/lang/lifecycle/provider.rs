//! Host-registered inference harnesses using the signed connector broker.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use af_connector::protocol::InvocationMode;
use af_connector::{
    Connector, Error, HttpsInference, InferenceBinding, InferenceChallenge, InferenceContext,
    InferenceEndpoint, InferenceTransport, InferenceTransportError, Invocation,
    protocol::{
        AgentMessage, EffectClass, HostMessage, InferenceCall, InferenceMessage, InferenceRequest,
        InferenceResponse, InferenceResult, InferenceRole, InferenceUsage, read_frame, write_frame,
    },
    schema_digest,
};
use af_runner_pi::kimi;
use afl_engine::{
    approval::{RunContext, VerifiedTrust},
    pool::{RemoteDispatchRequest, WorkerCallError, WorkerCallHandler, WorkerOutcome},
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::{EffectRequest, FrameKey, MemoryScopeKey},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    LoadedPin, Result, digest, execution::ConnectorConfiguration, local_git::LocalGit, refused,
};
use crate::lang::config::{BudgetEnforcement, Provider};

pub(super) mod antigravity;
pub(super) mod claude_subscription;
mod codex;
pub(super) mod codex_subscription;
pub(super) mod context;
mod filesystem;
mod implementer;
pub(super) mod kimi_cli;
mod pi;
pub(super) mod readonly_workspace;
#[cfg(all(test, target_os = "linux"))]
pub(super) use codex::protocol as codex_protocol;
#[cfg(all(test, target_os = "linux"))]
pub(super) use pi::protocol as pi_protocol;

pub(super) const AGENT: &str = "@std/agent@1.run@1";

#[derive(Clone)]
pub(in crate::lang::lifecycle) struct LiveGrantBinding {
    pub(in crate::lang::lifecycle) grant_id: String,
    pub(in crate::lang::lifecycle) run_id: String,
    pub(in crate::lang::lifecycle) repository: String,
    pub(in crate::lang::lifecycle) provider_backend: String,
    pub(in crate::lang::lifecycle) strict_token_ceiling: bool,
}

impl LiveGrantBinding {
    pub(in crate::lang::lifecycle) fn verify_active(&self, call: &Call<'_>) -> reducer::Result<()> {
        let required_mode = readonly_workspace::required_grant_mode(
            call.read_only,
            call.workspace_access,
            call.tools,
        );
        crate::auth::verify_bound_grant_active(
            &self.grant_id,
            &self.run_id,
            std::slice::from_ref(&self.provider_backend),
            Some(&self.repository),
            required_mode,
        )
        // The owner can grant access again, so this is no verdict on the call.
        .map_err(reducer::Error::HostUnavailable)
    }
}

/// Deterministically derive a closed JSON Schema from a compiled AFL IR `result_type` value.
///
/// Maps `Type::Schema` and `Type::Record` to closed JSON objects (`additionalProperties: false`,
/// all fields required), `Type::Optional` to nullable `anyOf: [T, null]`, and scalar/domain
/// types to their JSON wire representations.
pub(super) fn json_schema_from_ir_type(ty: &Value) -> std::result::Result<Value, String> {
    let kind = ty
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "compiled IR result_type is missing `kind`".to_string())?;
    let spec = &ty["value"];
    match kind {
        "scalar" => {
            let name = spec
                .as_str()
                .ok_or_else(|| "compiled IR scalar type has non-string name".to_string())?;
            match name {
                "Bool" => Ok(serde_json::json!({"type": "boolean"})),
                "Int" | "Duration" | "Timestamp" => Ok(serde_json::json!({"type": "integer"})),
                "Text"
                | "Uri"
                | "Identifier"
                | "Principal"
                | "Digest"
                | "ArtifactRef"
                | "@af/git@1.RepoSlug"
                | "@af/git@1.Sha"
                | "@af/git@1.Branch"
                | "@std/types@1.Url"
                | "@std/types@1.Slug"
                | "@std/types@1.DateIso"
                | "@std/types@1.Email" => Ok(serde_json::json!({"type": "string"})),
                other => Err(format!(
                    "AFL IR scalar `{other}` is not representable in provider JSON Schema"
                )),
            }
        }
        "list" => {
            let item = json_schema_from_ir_type(spec)?;
            Ok(serde_json::json!({
                "type": "array",
                "items": item,
            }))
        }
        "optional" => {
            let inner = json_schema_from_ir_type(spec)?;
            Ok(serde_json::json!({
                "anyOf": [inner, {"type": "null"}]
            }))
        }
        "tuple" => {
            let items = spec
                .as_array()
                .ok_or_else(|| "compiled IR tuple type has non-array value".to_string())?;
            let prefix_items: Vec<Value> = items
                .iter()
                .map(json_schema_from_ir_type)
                .collect::<std::result::Result<_, _>>()?;
            Ok(serde_json::json!({
                "type": "array",
                "prefixItems": prefix_items,
                "minItems": prefix_items.len(),
                "maxItems": prefix_items.len(),
            }))
        }
        "record" | "schema" => {
            let fields_val = if kind == "schema" { &spec[1] } else { spec };
            let fields = fields_val
                .as_object()
                .ok_or_else(|| "compiled IR record/schema has non-object fields".to_string())?;
            let mut properties = serde_json::Map::new();
            let mut required = Vec::with_capacity(fields.len());
            for (field_name, field_ty) in fields {
                properties.insert(field_name.clone(), json_schema_from_ir_type(field_ty)?);
                required.push(Value::String(field_name.clone()));
            }
            Ok(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties,
            }))
        }
        other => Err(format!(
            "AFL IR type kind `{other}` is not representable in provider JSON Schema"
        )),
    }
}

/// Normalize provider JSON outputs into `afl-engine` bindable representation for `Optional<T>`.
///
/// Providers naturally return `null` or bare `T` for nullable JSON Schema fields, whereas
/// `afl-engine` represents `Optional<T>` as `null` or `{"some": T}`.
pub(super) fn normalize_optional_fields(ty: &Value, value: Value) -> Value {
    let Some(kind) = ty.get("kind").and_then(Value::as_str) else {
        return value;
    };
    let spec = &ty["value"];
    match kind {
        "optional" => {
            if value.is_null() {
                Value::Null
            } else if let Some(obj) = value.as_object()
                && obj.len() == 1
                && obj.contains_key("some")
            {
                let inner = obj.get("some").cloned().unwrap_or(Value::Null);
                serde_json::json!({"some": normalize_optional_fields(spec, inner)})
            } else {
                serde_json::json!({"some": normalize_optional_fields(spec, value)})
            }
        }
        "list" => match value {
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| normalize_optional_fields(spec, item))
                    .collect(),
            ),
            other => other,
        },
        "tuple" => match (spec.as_array(), value) {
            (Some(types), Value::Array(items)) => Value::Array(
                types
                    .iter()
                    .zip(items)
                    .map(|(item_ty, item)| normalize_optional_fields(item_ty, item))
                    .collect(),
            ),
            (_, other) => other,
        },
        "record" | "schema" => {
            let fields_val = if kind == "schema" { &spec[1] } else { spec };
            let Some(fields) = fields_val.as_object() else {
                return value;
            };
            match value {
                Value::Object(mut obj) => {
                    for (field_name, field_ty) in fields {
                        if let Some(field_val) = obj.remove(field_name) {
                            obj.insert(
                                field_name.clone(),
                                normalize_optional_fields(field_ty, field_val),
                            );
                        }
                    }
                    Value::Object(obj)
                }
                other => other,
            }
        }
        _ => value,
    }
}

pub(super) fn alias(arg: &Value) -> Option<&str> {
    arg["expression"]["ref"].as_str()?.strip_prefix("env.")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configuration {
    harness: ConnectorConfiguration,
    environment_digest: String,
    endpoint: InferenceEndpoint,
    credential_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bearer_file: Option<PathBuf>,
    minisign_secret_key: PathBuf,
    minisign_public_key: String,
    max_request_bytes: usize,
    max_response_bytes: usize,
    max_output_tokens: u32,
    // The independently admitted route must enforce this per-request price.
    #[serde(default, skip_serializing_if = "is_zero")]
    hard_cost_cap_microusd: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_artifact_directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_implementer: Option<implementer::Configuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pi: Option<pi::Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kimi_cli: Option<kimi_cli::Configuration>,
    #[cfg(test)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture_socket: Option<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) pricing: Pricing,
}

/// Host-admitted microdollars per million tokens.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pricing {
    pub(super) input: u64,
    pub(super) cached_input: u64,
    pub(super) output: u64,
}

impl Pricing {
    pub(super) fn valid(&self) -> bool {
        self.input > 0 && self.output > 0 && self.cached_input <= self.input
    }

    pub(super) fn maximum(&self, input: u64, output: u64) -> Option<u64> {
        self.charge(input, 0, output)
    }

    pub(super) fn charge(&self, input: u64, cached_input: u64, output: u64) -> Option<u64> {
        let tokens = [
            (input.checked_sub(cached_input)?, self.input),
            (cached_input, self.cached_input),
            (output, self.output),
        ];
        let total = tokens.into_iter().try_fold(0u128, |sum, (count, rate)| {
            sum.checked_add(u128::from(count) * u128::from(rate))
        })?;
        u64::try_from(total.div_ceil(1_000_000)).ok()
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Configuration {
    fn has_declared_context(&self, arguments: &Value) -> bool {
        self.model_route().is_some()
            && (arguments.get("role").is_some_and(Value::is_string)
                || arguments.get("input").is_some()
                || arguments["context"]["mounts"]
                    .as_object()
                    .is_some_and(|mounts| !mounts.is_empty()))
    }

    fn model_route(&self) -> Option<&Route> {
        self.codex
            .as_ref()
            .or(self.pi.as_ref().map(|pi| &pi.binding))
            .or(self.kimi_cli.as_ref().map(|cli| &cli.binding))
    }

    pub(super) fn applies(&self, repository: &str) -> bool {
        self.harness.repositories.contains(repository)
    }

    pub(super) fn declaration(
        &self,
        id: &str,
        pin: &LoadedPin,
        repository: Option<&super::local_git::Configuration>,
    ) -> Result<OperationPin> {
        let provider = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        let concrete = match (
            &self.codex,
            &self.pi,
            &self.kimi_cli,
            provider.backend.as_str(),
        ) {
            (Some(route), None, None, "codex-personal")
                if route.backend == provider.backend
                    && self.harness.protocol == codex::protocol().map_err(refused)? =>
            {
                Some((route, "/responses"))
            }
            (None, Some(route), None, "pi-personal")
                if route.binding.backend == kimi::BACKEND
                    && kimi::supports(&route.binding.model, &route.binding.effort)
                    && self.harness.protocol == pi::protocol().map_err(refused)?
                    && matches!(
                        provider.budget_enforcement,
                        BudgetEnforcement::SoftPerAttempt
                    ) =>
            {
                Some((&route.binding, "/chat/completions"))
            }
            (None, None, Some(cli), "kimi-cli") => {
                cli.admit(provider, self)?;
                Some((&cli.binding, "/chat/completions"))
            }
            (None, None, None, "afl-https-inference") => None,
            _ => {
                return Err(refused(
                    "AFL provider transport unavailable: the pinned backend has no signed inference broker route",
                ));
            }
        };
        let endpoint = &self.endpoint;
        let port = if endpoint.port == 443 {
            String::new()
        } else {
            format!(":{}", endpoint.port)
        };
        let route = format!("https://{}{port}{}", endpoint.hostname, endpoint.path);
        let expected_route = concrete.map_or_else(
            || provider.endpoint.clone(),
            |(_, suffix)| format!("{}{suffix}", provider.endpoint.trim_end_matches('/')),
        );
        let hard = matches!(provider.budget_enforcement, BudgetEnforcement::Hard);
        let cost = (provider.max_attempt_cost_usd.get_ref() * 1_000_000.0).ceil();
        let mismatch = match () {
            () if self.codex_artifact_directory.is_some() && self.codex.is_none() => {
                "codex_artifact_directory"
            }
            () if self.codex_implementer.is_some() && self.codex.is_none() => "codex_implementer",
            () if self.bearer_file.is_none() != self.kimi_cli.is_some() => "bearer_file",
            () if self.harness.operation.name != AGENT => "harness.operation.name",
            () if self.harness.operation.effect_class != EffectClass::Inference => {
                "harness.operation.effect_class"
            }
            () if self.harness.authority_instance_id.is_empty() => "harness.authority_instance_id",
            () if expected_route != route => "endpoint route",
            () if concrete.is_none() && !hard => "budget_enforcement",
            () if concrete.is_some_and(|(route, _)| route.model != provider.model) => "model",
            () if concrete.is_some_and(|(route, _)| route.effort != provider.reasoning_effort) => {
                "effort"
            }
            () if concrete.is_some_and(|(route, _)| !route.pricing.valid()) => "pricing",
            () if self.pi.is_some() && self.hard_cost_cap_microusd != 0 => "hard_cost_cap_microusd",
            () if self.pi.is_some() && self.max_output_tokens > kimi::MAX_OUTPUT_TOKENS => {
                "max_output_tokens"
            }
            () if provider.credential_ref != self.credential_ref => "credential_ref",
            () if pin.pin.environment_digest != self.environment_digest => "environment_digest",
            () if cost >= i64::MAX as f64 => "max_attempt_cost_usd",
            () if (hard && self.hard_cost_cap_microusd == 0)
                || self.hard_cost_cap_microusd > cost as u64 =>
            {
                "hard_cost_cap_microusd"
            }
            () if self.harness.ceiling.cost_microusd != cost as u64 => {
                "harness.ceiling.cost_microusd"
            }
            () if self.harness.ceiling.tokens == 0 => "harness.ceiling.tokens",
            () if self.max_output_tokens == 0 => "max_output_tokens",
            () if !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024)
                .contains(&self.max_request_bytes) =>
            {
                "max_request_bytes"
            }
            () if !(1..=(af_connector::protocol::MAX_FRAME_BYTES - 1024) / 4)
                .contains(&self.max_response_bytes) =>
            {
                "max_response_bytes"
            }
            () => "",
        };
        if !mismatch.is_empty() {
            return Err(refused(format!(
                "AFL provider route or ceiling differs from the pinned environment: {mismatch}"
            )));
        }
        let bytes = if self.kimi_cli.is_some() {
            serde_json::to_vec(&("afl/kimi-cli@1", self, repository)).map_err(refused)?
        } else if let Some(implementer) = &self.codex_implementer {
            implementer.admit(id, provider, self)?;
            let repository =
                repository.ok_or_else(|| refused("missing AFL implementer repository"))?;
            serde_json::to_vec(&("afl/codex-implementer@1", self, repository)).map_err(refused)?
        } else {
            serde_json::to_vec(self).map_err(refused)?
        };
        Ok(OperationPin {
            adapter_digest: digest(&bytes),
            authority_instance_id: self.harness.authority_instance_id.clone(),
            kind: DispatchKind::Provider,
            ceiling: self.harness.ceiling,
        })
    }

    pub(super) fn worker_handler<'a>(
        &'a self,
        id: &'a str,
        pin: &'a LoadedPin,
    ) -> Result<(OperationPin, impl WorkerCallHandler + 'a)> {
        let declaration = self.declaration(id, pin, None)?;
        let adapter = self.adapter(id, pin, None)?;
        Ok((
            declaration.clone(),
            ProviderWorkerHandler {
                adapter,
                declaration,
            },
        ))
    }

    pub(super) fn adapter<'a>(
        &'a self,
        id: &'a str,
        pin: &'a LoadedPin,
        local_git: Option<LocalGit<'a>>,
    ) -> Result<ProviderAdapter<'a>> {
        let settings = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        if self.codex.is_some() || self.pi.is_some() {
            #[cfg(not(test))]
            self.harness.verify_running_af()?;
        }
        if let Some(route) = &self.pi {
            route.check_artifact_directory()?;
        }
        if let Some(directory) = &self.codex_artifact_directory {
            context::check_artifact_directory(directory)?;
        }
        let connector = self.harness.connector()?;
        check_host_file(&self.minisign_secret_key)?;

        let key_bytes = zeroize::Zeroizing::new(super::read_text(&self.minisign_secret_key)?);
        let key = minisign::SecretKeyBox::from_string(&key_bytes)
            .map_err(|_| refused(Error::PermitDenied))?;
        let signer = minisign::SecretKey::from_unencrypted_box(key)
            .map_err(|_| refused(Error::PermitDenied))?;
        let trusted_key = minisign::PublicKeyBox::from_string(&self.minisign_public_key)
            .and_then(minisign::PublicKeyBox::into_public_key)
            .map_err(|_| refused(Error::PermitDenied))?;
        if minisign::PublicKey::from_secret_key(&signer)
            .map_err(|_| refused(Error::PermitDenied))?
            != trusted_key
        {
            return Err(refused(Error::PermitDenied));
        }
        let bearer = match &self.bearer_file {
            Some(path) => {
                check_host_file(path)?;
                super::read_text(path)?.trim_end().to_owned()
            }
            None => String::new(),
        };
        let adapter = ProviderAdapter {
            id,
            config: self,
            settings,
            local_git,
            connector,
            bearer,
            signer,
        };
        if let Some(cli) = &self.kimi_cli {
            cli.verify(settings)?;
        } else {
            drop(adapter.https().map_err(refused)?);
        }
        Ok(adapter)
    }
}

fn check_host_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    super::host::require_canonical(path, "AFL provider authority file")?;
    #[cfg(not(test))]
    super::host::check_root_directories(path)?;
    let metadata = super::open_regular(path)?
        .metadata()
        .map_err(super::io_failure)?;
    if !cfg!(test) && metadata.uid() != 0 {
        return Err(refused(format!(
            "AFL provider authority requires host-controlled private files: '{}' is owned by uid {}, expected uid 0",
            path.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o027 != 0 {
        return Err(refused(format!(
            "AFL provider authority requires host-controlled private files: '{}' has mode {:04o} (group writable or world accessible)",
            path.display(),
            metadata.mode() & 0o7777
        )));
    }
    Ok(())
}

pub(super) struct ProviderAdapter<'a> {
    id: &'a str,
    config: &'a Configuration,
    settings: &'a Provider,
    local_git: Option<LocalGit<'a>>,
    connector: Connector,
    bearer: String,
    signer: minisign::SecretKey,
}

struct ProviderWorkerHandler<'a> {
    adapter: ProviderAdapter<'a>,
    declaration: OperationPin,
}

impl WorkerCallHandler for ProviderWorkerHandler<'_> {
    fn execute(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, None)
    }

    fn reconcile(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> std::result::Result<Option<WorkerOutcome>, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Reconcile, None)
            .map(Some)
    }

    fn execute_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, Some(fence))
    }

    fn reconcile_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> std::result::Result<Option<WorkerOutcome>, WorkerCallError> {
        self.invoke(
            request,
            cancellation,
            InvocationMode::Reconcile,
            Some(fence),
        )
        .map(Some)
    }
}

impl ProviderWorkerHandler<'_> {
    fn invoke(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        mode: InvocationMode,
        fence: Option<&af_connector::WorkerFence>,
    ) -> std::result::Result<WorkerOutcome, WorkerCallError> {
        let adapter = &self.adapter;
        if !request.read_only
            || !request.tools.is_empty()
            || request.ceiling != Some(self.declaration.ceiling.into())
            || request.arguments["model"].as_str() != Some(adapter.settings.model.as_str())
        {
            return Err("request outside host provider scope".into());
        }
        let frame = FrameKey::new(&request.frame).map_err(|error| error.to_string())?;
        let timeout = Duration::from_millis(request.timeout_ms);
        let call = Call {
            frame: &frame,
            operation: AGENT,
            arguments: &request.arguments,
            provider: Some(adapter.id),
            pin: &self.declaration,
            timeout,
            tools: &[],
            memory_bindings: vec![],
            memory_snapshots: vec![],
            read_only: true,
            result_type: &adapter.config.harness.result_schema,
            cancellation,
            placement: None,
            pool_target: None,
            local_launch_lock: None,
            workspace_access: None,
        };
        let output = adapter
            .output_tokens(&call)
            .map_err(|error| error.to_string())?;
        if let Some(route) = adapter.config.model_route() {
            if call.arguments["effort"].as_str() != Some(adapter.settings.reasoning_effort.as_str())
                || call.arguments["max_output_tokens"].as_u64() != Some(u64::from(output))
            {
                return Err("request differs from host provider limits".into());
            }
            adapter
                .check_price(route, &call, output)
                .map_err(|error| error.to_string())?;
        }
        let identity = request.invocation_identity()?;
        adapter
            .turn_with_transport(
                &call,
                request.arguments.clone(),
                Instant::now() + timeout,
                output,
                None,
                adapter
                    .https()
                    .and_then(|transport| transport.with_invocation(identity, mode))
                    .map_err(|error| error.to_string())?,
                fence,
                &context::Preparation::new(),
            )
            .map(|(value, usage)| (value, usage.map(Into::into)))
            .map_err(|error| match error {
                reducer::Error::ObservedProviderUsage { source, usage } => {
                    WorkerCallError::observed_usage(source.to_string(), usage.into())
                }
                other => WorkerCallError::from(other.to_string()),
            })
    }
}

/// Refusal of a remote placement for an adapter that only runs locally.
pub(super) const LOCAL_ONLY: &str = "this AFL provider cannot run on a remote worker pool";

impl ProviderAdapter<'_> {
    /// These adapters start a program on this machine; a remote worker cannot run them.
    pub(super) fn local_only(&self) -> bool {
        self.config.codex_implementer.is_some() || self.config.kimi_cli.is_some()
    }

    pub(super) fn max_request_bytes(&self) -> usize {
        self.config.max_request_bytes
    }

    pub(super) fn authorize(
        &self,
        trust: &VerifiedTrust,
        run: &RunContext,
        call: &Call<'_>,
    ) -> reducer::Result<()> {
        if call.operation != AGENT
            || call.provider != Some(self.id)
            || call.pin.kind != DispatchKind::Provider
            || !self.config.applies(&run.repository)
            || call
                .arguments
                .get("model")
                .is_some_and(|model| model.as_str() != Some(self.settings.model.as_str()))
        {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        if let Some(implementer) = &self.config.codex_implementer {
            return implementer.authorize(self, trust, run, call);
        }
        if !call.memory_bindings.iter().all(|binding| {
            binding.read_only
                && MemoryScopeKey::parse(&binding.scope_key).is_ok()
                && matches!(binding.kind.as_str(), "key_value" | "event_log")
        }) {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        if self.config.kimi_cli.is_some() {
            kimi_cli::authorize(self, trust, run, call)?;
        } else if !call.read_only
            || !call.tools.is_empty()
            || !call.arguments["context"]["mounts"]
                .as_object()
                .is_some_and(|mounts| mounts.is_empty() || self.config.model_route().is_some())
        {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        let output = self.output_tokens(call)?;
        if let Some(route) = self.config.model_route() {
            messages(
                call.arguments,
                self.config.has_declared_context(call.arguments)
                    || !call.memory_bindings.is_empty(),
            )?;
            self.check_price(route, call, output)?;
        }
        Ok(())
    }

    fn check_price(&self, route: &Route, call: &Call<'_>, output: u32) -> reducer::Result<()> {
        let input = call.arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or(afl_engine::storage::Error::Budget)?;
        let maximum = route.pricing.maximum(input, u64::from(output));
        let ceiling = if matches!(self.settings.budget_enforcement, BudgetEnforcement::Hard) {
            self.config.hard_cost_cap_microusd
        } else {
            call.pin.ceiling.cost_microusd
        };
        if maximum.is_none_or(|amount| amount > ceiling) {
            return Err(afl_engine::storage::Error::Budget.into());
        }
        Ok(())
    }

    fn output_tokens(&self, call: &Call<'_>) -> reducer::Result<u32> {
        let remaining = call.arguments["context"]["max_tokens"]
            .as_u64()
            .and_then(|tokens| call.pin.ceiling.tokens.checked_sub(tokens))
            .filter(|remaining| *remaining > 0)
            .ok_or(afl_engine::storage::Error::Budget)?;
        Ok(remaining.min(u64::from(self.config.max_output_tokens)) as u32)
    }

    fn https(&self) -> std::result::Result<HttpsInference, Error> {
        HttpsInference::new(
            self.id.into(),
            self.config.endpoint.clone(),
            self.config.environment_digest.clone(),
            self.bearer.clone(),
        )
    }
}

impl Adapter for ProviderAdapter<'_> {
    fn dispatch(&self, call: &Call<'_>, effect: &EffectRequest) -> reducer::Result<Value> {
        self.dispatch_with_usage(call, effect)
            .map(|(value, _)| value)
    }

    fn dispatch_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        context::prepare_then_run(call.cancellation, |preparation| {
            let start = Instant::now();
            let mut arguments = call.arguments.clone();
            arguments["model"] = Value::String(self.settings.model.clone());
            let deadline = start
                .checked_add(call.timeout)
                .ok_or(reducer::Error::Deadline)?;
            if self.config.model_route().is_some() {
                arguments["effort"] = Value::String(self.settings.reasoning_effort.clone());
            }
            if let Some(target) = call.pool_target.as_ref()
                && target.dispatch_mode == afl_engine::pool::PoolDispatchMode::Remote
            {
                if self.local_only() {
                    return Err(reducer::Error::Invalid(LOCAL_ONLY));
                }
                if let Some(route) = &self.config.pi {
                    route.prepare_context(
                        &mut arguments,
                        self.config.max_request_bytes,
                        self.local_git.as_ref(),
                    )?;
                } else if self.config.has_declared_context(call.arguments) {
                    context::prepare(
                        self.config.codex_artifact_directory.as_deref(),
                        &mut arguments,
                        self.config.max_request_bytes,
                        self.local_git.as_ref(),
                    )?;
                }
                self.materialize_memory_context(call, &mut arguments)?;
                let output = self.output_tokens(call)?;
                if self.config.model_route().is_some() {
                    arguments["max_output_tokens"] = Value::from(output);
                }
                self.preflight(call, &arguments, &self.config.harness.result_schema, 1)?;
                self.connector.validate_arguments(AGENT, &arguments)?;
                self.connector.check_call_size(AGENT, &arguments)?;
                preparation.finish();
                let (value, usage) = afl_engine::pool::dispatch_remote_pool_call_with_usage(
                    target,
                    call,
                    effect,
                    Some(arguments),
                )?;
                return Ok((value, usage.map(Into::into)));
            }
            if let Some(implementer) = &self.config.codex_implementer {
                return implementer.dispatch(self, call, arguments, deadline, preparation);
            }
            if let Some(cli) = &self.config.kimi_cli {
                return cli.dispatch(self, call, arguments, deadline, preparation);
            }
            if let Some(route) = &self.config.pi {
                route.prepare_context(
                    &mut arguments,
                    self.config.max_request_bytes,
                    self.local_git.as_ref(),
                )?;
            } else if self.config.has_declared_context(call.arguments) {
                context::prepare(
                    self.config.codex_artifact_directory.as_deref(),
                    &mut arguments,
                    self.config.max_request_bytes,
                    self.local_git.as_ref(),
                )?;
            }
            let output = self.output_tokens(call)?;
            if self.config.model_route().is_some() {
                arguments["max_output_tokens"] = Value::from(output);
            }
            self.turn(call, arguments, deadline, output, None, preparation)
        })
    }

    fn reconcile(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<reducer::execution::Observation> {
        self.reconcile_with_usage(call, effect).map(|(obs, _)| obs)
    }

    fn reconcile_with_usage(
        &self,
        call: &Call<'_>,
        effect: &EffectRequest,
    ) -> reducer::Result<(reducer::execution::Observation, Option<Allowance>)> {
        if let Some(target) = call.pool_target.as_ref()
            && target.dispatch_mode == afl_engine::pool::PoolDispatchMode::Remote
        {
            return match afl_engine::pool::reconcile_remote_pool_call(target, call, effect)? {
                Some((value, usage)) => Ok((
                    reducer::execution::Observation::Completed(value),
                    usage.map(Into::into),
                )),
                None => Ok((reducer::execution::Observation::Unknown, None)),
            };
        }
        Ok((reducer::execution::Observation::Unknown, None))
    }
}

impl ProviderAdapter<'_> {
    pub(super) fn materialize_memory_context(
        &self,
        call: &Call<'_>,
        arguments: &mut Value,
    ) -> reducer::Result<()> {
        context::append_captured_memory_snapshots(
            arguments,
            &call.memory_bindings,
            &call.memory_snapshots,
            self.config.max_request_bytes,
        )?;
        Ok(())
    }

    fn inference_permit(
        &self,
        arguments: &Value,
        deadline: Instant,
        max_output_tokens: u32,
    ) -> reducer::Result<af_connector::InferencePermit> {
        let deadline_unix_ms = super::now()
            .ok()
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| {
                let left = deadline.checked_duration_since(Instant::now())?.as_millis();
                ms.checked_add(u64::try_from(left).ok().filter(|left| *left > 0)?)
            })
            .ok_or(reducer::Error::Deadline)?;
        // The permit reports a passed deadline as a denial.
        let denied = |error| {
            let passed = super::now().map_or(true, |ms| {
                u64::try_from(ms).map_or(true, |ms| ms >= deadline_unix_ms)
            });
            if passed {
                reducer::Error::Deadline
            } else {
                reducer::Error::from(error)
            }
        };
        let challenge = InferenceChallenge::new(InferenceBinding {
            operation: AGENT.into(),
            resource: self.id.into(),
            arguments_digest: schema_digest(arguments)?,
            harness_digest: self.config.harness.executable_digest.clone(),
            provider: self.id.into(),
            endpoint: self.config.endpoint.clone(),
            environment_digest: self.config.environment_digest.clone(),
            model: self.settings.model.clone(),
            effort: self.settings.reasoning_effort.clone(),
            max_request_bytes: self.config.max_request_bytes,
            max_response_bytes: self.config.max_response_bytes,
            max_output_tokens,
            deadline_unix_ms,
            attempts: 1,
        })
        .map_err(denied)?;
        let grant = challenge.grant().clone();
        let signature = minisign::sign(
            None,
            &self.signer,
            grant.signing_bytes()?.as_slice(),
            None,
            None,
        )
        .map_err(|_| Error::PermitDenied)?;
        challenge
            .authorize(
                &grant,
                &signature.into_string(),
                &self.config.minisign_public_key,
            )
            .map_err(denied)
    }

    fn turn(
        &self,
        call: &Call<'_>,
        arguments: Value,
        deadline: Instant,
        max_output_tokens: u32,
        result_schema: Option<&Value>,
        preparation: &context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let https = self.https()?;
        call.with_local_worker_fence_usage(|fence| {
            self.turn_with_transport(
                call,
                arguments,
                deadline,
                max_output_tokens,
                result_schema,
                https,
                fence,
                preparation,
            )
        })
    }

    fn hard_cost_cap(&self) -> Option<u64> {
        matches!(self.settings.budget_enforcement, BudgetEnforcement::Hard)
            .then_some(self.config.hard_cost_cap_microusd)
    }

    /// Prove before a local or remote dispatch that the prompt fits the limits of this call.
    /// Returns the input limit and the exact model request of a route that has one.
    fn preflight(
        &self,
        call: &Call<'_>,
        arguments: &Value,
        schema: &Value,
        turns: u64,
    ) -> reducer::Result<Option<(u64, String)>> {
        let Some(route) = self.config.model_route() else {
            return Ok(None);
        };
        let input_limit = arguments["context"]["max_tokens"]
            .as_u64()
            .ok_or(afl_engine::storage::Error::Budget)?;
        let request = inference_request(arguments).map_err(context::not_dispatched)?;
        let body = bounded_model_body(
            &request,
            schema,
            self.config.pi.is_some(),
            self.config.max_request_bytes,
            input_limit,
        )
        .map_err(context::not_dispatched)?;
        // Prove before dispatch that even the conservative 1-byte-per-token
        // upper bound (body.len()) fits within the attempt's authorized
        // token and cost ceilings (including the route's hard cost cap when
        // hard enforcement is configured), so provider spend cannot exceed
        // reserved or hard-capped limits on high-entropy inputs.
        check_worst_case_budget(
            &route.pricing,
            body.len() as u64,
            input_limit,
            u64::from(request.max_output_tokens),
            turns,
            call.pin.ceiling,
            self.hard_cost_cap(),
        )
        // The limits of one call are pinned, so no resume can make this prompt fit.
        .map_err(|_| context::not_dispatched(Error::InvalidArguments))?;
        Ok(Some((input_limit, body)))
    }

    #[allow(clippy::too_many_arguments)]
    fn turn_with_transport(
        &self,
        call: &Call<'_>,
        mut arguments: Value,
        deadline: Instant,
        max_output_tokens: u32,
        result_schema: Option<&Value>,
        mut https: HttpsInference,
        fence: Option<&af_connector::WorkerFence>,
        preparation: &context::Preparation,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        self.materialize_memory_context(call, &mut arguments)?;
        let schema = result_schema.unwrap_or(&self.config.harness.result_schema);
        let turns = if self.config.codex_implementer.is_some() {
            implementer::TURNS
        } else {
            1u64
        };
        let hard_cap = self.hard_cost_cap();
        let preflight = self.preflight(call, &arguments, schema, turns)?;
        let harness = &self.config.harness;
        let scoped_connector = harness
            .verify_executable()
            .and_then(|()| {
                result_schema
                    .map(|schema| harness.connector_with_result(schema))
                    .transpose()
            })
            .map_err(|error| context::not_dispatched(super::failure(error)))?;
        let connector = scoped_connector.as_ref().unwrap_or(&self.connector);
        connector.validate_arguments(AGENT, &arguments)?;
        connector.check_call_size(AGENT, &arguments)?;
        let permit = self.inference_permit(&arguments, deadline, max_output_tokens)?;
        let invocation = Invocation {
            operation: AGENT,
            arguments,
            mounts: vec![],
            resource: Some(self.id),
            permit: None,
            timeout: deadline.saturating_duration_since(Instant::now()),
            cancellation: call.cancellation,
        };
        preparation.finish();
        if let Some((route, (input_limit, expected_body))) =
            self.config.model_route().zip(preflight)
        {
            let mut transport = ModelTransport {
                adapter: self,
                https,
                pricing: &route.pricing,
                schema,
                input_limit,
                turns,
                ceiling: call.pin.ceiling,
                hard_cost_cap_microusd: hard_cap,
                expected_body,
                usage: None,
            };
            let result = scoped_connector
                .as_ref()
                .unwrap_or(&self.connector)
                .invoke_inference_fenced(invocation, vec![], permit, &mut transport, fence);
            return with_observed_usage(result.map_err(Into::into), transport.usage);
        }
        #[cfg(test)]
        if let Some(socket) = &self.config.fixture_socket {
            let value = self.connector.invoke_inference_fenced(
                invocation,
                vec![],
                permit,
                &mut FixtureTransport {
                    path: socket,
                    https: &https,
                },
                fence,
            )?;
            return Ok((value, None));
        }
        let value = self.connector.invoke_inference_fenced(
            invocation,
            vec![],
            permit,
            &mut https,
            fence,
        )?;
        Ok((value, None))
    }
}

fn with_observed_usage(
    result: reducer::Result<Value>,
    usage: Option<Allowance>,
) -> reducer::Result<(Value, Option<Allowance>)> {
    match (result, usage) {
        (Ok(value), usage) => Ok((value, usage)),
        (Err(source), Some(usage)) => Err(reducer::Error::ObservedProviderUsage {
            source: Box::new(source),
            usage,
        }),
        (Err(source), None) => Err(source),
    }
}

struct ModelTransport<'a> {
    adapter: &'a ProviderAdapter<'a>,
    https: HttpsInference,
    pricing: &'a Pricing,
    schema: &'a Value,
    input_limit: u64,
    turns: u64,
    ceiling: Allowance,
    hard_cost_cap_microusd: Option<u64>,
    expected_body: String,
    usage: Option<Allowance>,
}

impl InferenceTransport for ModelTransport<'_> {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> std::result::Result<InferenceResponse, InferenceTransportError> {
        let pi = self.adapter.config.pi.is_some();
        let body = bounded_model_body(
            request,
            self.schema,
            pi,
            context.binding.max_request_bytes,
            self.input_limit,
        )
        .map_err(|_| InferenceTransportError)?;
        // Bind the dispatched wire body to the exact preflight-authorized body and
        // re-verify the 1-byte/token worst-case budget against the kernel-owned
        // attempt ceiling and hard cap before any HTTPS egress.
        if body != self.expected_body {
            return Err(InferenceTransportError);
        }
        check_worst_case_budget(
            self.pricing,
            body.len() as u64,
            self.input_limit,
            u64::from(request.max_output_tokens),
            self.turns,
            self.ceiling,
            self.hard_cost_cap_microusd,
        )
        .map_err(|_| InferenceTransportError)?;
        // The request and parser are the same for production HTTPS and the disposable fixture.
        #[cfg(test)]
        let bytes = if let Some(socket) = &self.adapter.config.fixture_socket {
            FixtureTransport {
                path: socket,
                https: &self.https,
            }
            .exchange(context, &body)?
        } else {
            self.https.post_json(context, &body)?
        };
        #[cfg(not(test))]
        let bytes =
            self.https
                .post_json_stream(context, &body, af_connector::MAX_STREAM_RESPONSE_BYTES)?;
        if pi {
            // Screen the public value, including escapes decoded by the native parser.
            let (value, usage) =
                kimi::completed_with_usage(&bytes).ok_or(InferenceTransportError)?;
            self.usage = Some(pi::allowance(&usage, self.pricing).ok_or(InferenceTransportError)?);
            let value = value.ok_or(InferenceTransportError)?;
            if !context.is_active()
                || value.to_string().contains(&self.adapter.bearer)
                || usage.prompt_tokens > self.input_limit
                || usage.completion_tokens > u64::from(request.max_output_tokens)
            {
                return Err(InferenceTransportError);
            }
            let response = pi::broker_response(&value, &usage);
            if response.bytes.len() > context.binding.max_response_bytes {
                return Err(InferenceTransportError);
            }
            return Ok(response);
        }
        let response = codex::terminal(&bytes)?;
        let usage: codex::Usage = serde_json::from_value(response["usage"].clone())
            .map_err(|_| InferenceTransportError)?;
        if response["service_tier"] == "default" && response["model"] == request.model {
            self.usage = usage.allowance(self.pricing);
        }
        if !context.is_active()
            || self.usage.is_none()
            || response["status"] != "completed"
            || serde_json::to_string(&response)
                .map_err(|_| InferenceTransportError)?
                .contains(&self.adapter.bearer)
            || usage.input_tokens > self.input_limit
            || usage.output_tokens > u64::from(request.max_output_tokens)
        {
            return Err(InferenceTransportError);
        }
        let value = codex::result(&response).ok_or(InferenceTransportError)?;
        if value.to_string().contains(&self.adapter.bearer) {
            return Err(InferenceTransportError);
        }
        let response = codex::broker_response(&value, &usage);
        if response.bytes.len() > context.binding.max_response_bytes {
            return Err(InferenceTransportError);
        }
        Ok(response)
    }
}

pub(crate) fn inference_harness(
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> std::result::Result<(), Error> {
    let HostMessage::Hello(hello) = read_frame(input)? else {
        return Err(Error::ProtocolMismatch);
    };
    let pi = hello.protocol == pi::protocol()?;
    let protocol = if pi {
        pi::protocol()?
    } else {
        codex::protocol()?
    };
    write_frame(output, &AgentMessage::Hello(hello.accept(&protocol)?))?;
    let HostMessage::Call(call) = read_frame(input)? else {
        return Err(Error::Frame);
    };
    let [permit] = call.permits.as_slice() else {
        return Err(Error::PermitDenied);
    };
    if call.operation != AGENT || !call.mounts.is_empty() {
        return Err(Error::InvalidDeclaration);
    }
    let request = inference_request(&call.arguments)?;
    if pi && !kimi::supports(&request.model, &request.effort) {
        return Err(Error::InvalidDeclaration);
    }
    write_frame(
        output,
        &AgentMessage::Inference(InferenceCall {
            permit: permit.clone(),
            request,
        }),
    )?;
    let HostMessage::InferenceResult(InferenceResult::Ok { response }) = read_frame(input)? else {
        return Err(Error::AgentFailed);
    };
    let value = if pi {
        if !matches!(response.usage, InferenceUsage::Observed { .. }) {
            return Err(Error::InvalidResult);
        }
        serde_json::from_slice(&response.bytes).map_err(|_| Error::InvalidResult)?
    } else {
        codex::completed(&response.bytes)
            .ok()
            .as_ref()
            .and_then(codex::result)
            .ok_or(Error::InvalidResult)?
    };
    write_frame(output, &AgentMessage::Result(value))
}

fn inference_request(arguments: &Value) -> std::result::Result<InferenceRequest, Error> {
    let string = |key: &str| {
        arguments[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::InvalidDeclaration)
    };
    let messages = messages(arguments, false)?;
    Ok(InferenceRequest {
        model: string("model")?,
        effort: string("effort")?,
        messages,
        max_output_tokens: arguments["max_output_tokens"]
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .ok_or(Error::InvalidDeclaration)?,
    })
}

fn check_worst_case_budget(
    pricing: &Pricing,
    body_bytes: u64,
    input_limit: u64,
    output_tokens: u64,
    turns: u64,
    ceiling: Allowance,
    hard_cost_cap_microusd: Option<u64>,
) -> reducer::Result<()> {
    let worst_case_input = body_bytes.max(input_limit);
    let worst_case_tokens = worst_case_input
        .checked_add(output_tokens)
        .and_then(|tokens| tokens.checked_mul(turns))
        .ok_or(afl_engine::storage::Error::Budget)?;
    let worst_case_cost = pricing
        .maximum(worst_case_input, output_tokens)
        .and_then(|cost| cost.checked_mul(turns))
        .ok_or(afl_engine::storage::Error::Budget)?;
    let effective_cost_ceiling =
        hard_cost_cap_microusd.map_or(ceiling.cost_microusd, |cap| ceiling.cost_microusd.min(cap));
    if worst_case_tokens > ceiling.tokens || worst_case_cost > effective_cost_ceiling {
        return Err(afl_engine::storage::Error::Budget.into());
    }
    Ok(())
}

pub(super) const MAX_BYTES_PER_INPUT_TOKEN: u64 = 4;

// Pre-flight check on serialized UTF-8 bytes before sending. The provider-reported
// usage.input_tokens / usage.prompt_tokens is still strictly enforced against
// input_limit after the response completes.
fn bounded_model_body(
    request: &InferenceRequest,
    schema: &Value,
    pi: bool,
    byte_limit: usize,
    input_limit: u64,
) -> reducer::Result<String> {
    let body = if pi {
        kimi::request(
            &request.effort,
            request.max_output_tokens,
            request
                .messages
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<_>>()?,
            schema,
        )
    } else {
        codex::body(request, schema)
    };
    let body = serde_json::to_string(&body)?;
    if body.len() > byte_limit
        || body.len() as u64 > input_limit.saturating_mul(MAX_BYTES_PER_INPUT_TOKEN)
    {
        return Err(Error::InvalidArguments.into());
    }
    Ok(body)
}

#[cfg(test)]
#[test]
fn shared_model_request_checks_both_limits_after_rendering_memory() {
    use afl_engine::reducer::execution::{
        AgentMemoryBinding, AgentMemorySnapshot, memory_snapshot_digest,
    };
    use serde_json::json;

    let mut arguments = json!({
        "model": "fixture", "effort": "low", "max_output_tokens": 20,
        "context": { "include": [] }
    });
    assert!(inference_request(&arguments).is_err());
    let scope_key = MemoryScopeKey::for_run("fixture")
        .unwrap()
        .as_str()
        .to_owned();
    let binding = AgentMemoryBinding {
        name: "notes".into(),
        scope_key,
        kind: "key_value".into(),
        min_trust: "TaskOutput".into(),
        read_only: true,
    };
    let entries = vec![json!({"key": "note", "value": "Ω".repeat(512)})];
    let snapshot = AgentMemorySnapshot {
        digest: memory_snapshot_digest(
            &binding.name,
            &binding.scope_key,
            &binding.kind,
            &binding.min_trust,
            true,
            &entries,
        )
        .unwrap(),
        name: binding.name.clone(),
        scope_key: binding.scope_key.clone(),
        kind: binding.kind.clone(),
        min_trust: binding.min_trust.clone(),
        read_only: true,
        entries,
    };
    context::append_captured_memory_snapshots(&mut arguments, &[binding], &[snapshot], 4096)
        .unwrap();
    let request = inference_request(&arguments).unwrap();
    let schema = json!({"type": "object", "additionalProperties": false});
    for pi in [false, true] {
        let body = bounded_model_body(&request, &schema, pi, 4096, 4096).unwrap();
        assert!(body.contains("Read-only memory notes"));
        let min_tokens = (body.len() as u64).div_ceil(MAX_BYTES_PER_INPUT_TOKEN);
        assert!(bounded_model_body(&request, &schema, pi, body.len(), min_tokens).is_ok());
        assert!(bounded_model_body(&request, &schema, pi, body.len() - 1, 4096).is_err());
        assert!(bounded_model_body(&request, &schema, pi, 4096, min_tokens - 1).is_err());
    }
    // Realistic multi-file source prompt (> 64 KiB bytes, < 64k tokens) fits within 64k max_tokens.
    let large_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 4096,
        "context": { "include": ["x".repeat(180_000)] }
    });
    let large_req = inference_request(&large_args).unwrap();
    assert!(bounded_model_body(&large_req, &schema, false, 262_144, 64_000).is_ok());
    assert!(bounded_model_body(&large_req, &schema, false, 262_144, 40_000).is_err());

    // Hard-cap enforcement: declared input_limit (1000) fits hard_cost_cap (3000 microusd),
    // and body_bytes (2500) fits the attempt ceiling (10000 microusd), but the byte-based
    // worst-case cost (5100 microusd) exceeds hard_cost_cap and must be refused before dispatch.
    let pricing = Pricing {
        input: 2_000_000,
        cached_input: 500_000,
        output: 5_000_000,
    };
    let attempt_ceiling = Allowance {
        cost_microusd: 10_000,
        tokens: 10_000,
    };
    assert!(
        check_worst_case_budget(&pricing, 1_000, 1_000, 20, 1, attempt_ceiling, Some(3_000))
            .is_ok()
    );
    assert!(
        check_worst_case_budget(&pricing, 2_500, 1_000, 20, 1, attempt_ceiling, Some(3_000))
            .is_err()
    );
    assert!(check_worst_case_budget(&pricing, 2_500, 1_000, 20, 1, attempt_ceiling, None).is_ok());

    // Harness-submitted larger message: preflight body fits 1100-token ceiling, while
    // a substituted 2000-byte body passes the 4x byte bound for 1000 tokens but exceeds
    // the 1100-token worst-case ceiling and must be refused before dispatch.
    let tight_ceiling = Allowance {
        cost_microusd: 10_000,
        tokens: 1_100,
    };
    let preflight_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 100,
        "context": { "include": ["a".repeat(200)] }
    });
    let preflight_req = inference_request(&preflight_args).unwrap();
    let preflight_body = bounded_model_body(&preflight_req, &schema, false, 4096, 1_000).unwrap();
    assert!(
        check_worst_case_budget(
            &pricing,
            preflight_body.len() as u64,
            1_000,
            100,
            1,
            tight_ceiling,
            None,
        )
        .is_ok()
    );
    let larger_args = json!({
        "model": "gpt-6.2-sol", "effort": "medium", "max_output_tokens": 100,
        "context": { "include": ["a".repeat(2_000)] }
    });
    let larger_req = inference_request(&larger_args).unwrap();
    let larger_body = bounded_model_body(&larger_req, &schema, false, 4096, 1_000).unwrap();
    assert_ne!(larger_body, preflight_body);
    assert!(
        check_worst_case_budget(
            &pricing,
            larger_body.len() as u64,
            1_000,
            100,
            1,
            tight_ceiling,
            None,
        )
        .is_err()
    );
}

fn messages(
    arguments: &Value,
    allow_empty: bool,
) -> std::result::Result<Vec<InferenceMessage>, Error> {
    arguments["context"]["include"]
        .as_array()
        .filter(|values| allow_empty || !values.is_empty())
        .ok_or(Error::InvalidDeclaration)?
        .iter()
        .map(|value| {
            Ok(InferenceMessage {
                role: InferenceRole::User,
                content: value.as_str().ok_or(Error::InvalidDeclaration)?.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
struct FixtureTransport<'a> {
    path: &'a Path,
    https: &'a HttpsInference,
}

#[cfg(test)]
impl InferenceTransport for FixtureTransport<'_> {
    fn infer(
        &mut self,
        context: af_connector::InferenceContext<'_>,
        request: &af_connector::protocol::InferenceRequest,
    ) -> std::result::Result<
        af_connector::protocol::InferenceResponse,
        af_connector::InferenceTransportError,
    > {
        let body = serde_json::to_string(request).map_err(|_| InferenceTransportError)?;
        Ok(InferenceResponse {
            bytes: self.exchange(context, &body)?,
            usage: af_connector::protocol::InferenceUsage::Unknown {},
        })
    }
}

#[cfg(test)]
impl FixtureTransport<'_> {
    fn exchange(
        &self,
        context: InferenceContext<'_>,
        body: &str,
    ) -> std::result::Result<Vec<u8>, InferenceTransportError> {
        let Some((identity, mode)) = self.https.invocation() else {
            return Self::post(self.path, context, body);
        };
        let request = match mode {
            InvocationMode::Execute => {
                serde_json::json!({"method":"POST", "identity":identity, "body":body})
            }
            InvocationMode::Reconcile => serde_json::json!({"method":"GET", "identity":identity}),
        };
        let bytes = Self::post(self.path, context, &request.to_string())?;
        match mode {
            InvocationMode::Execute => Ok(bytes),
            InvocationMode::Reconcile => af_connector::recovered_response(&bytes, identity),
        }
    }

    fn post(
        path: &Path,
        context: InferenceContext<'_>,
        body: &str,
    ) -> std::result::Result<Vec<u8>, InferenceTransportError> {
        use std::{
            io::{self, Read, Write},
            net::Shutdown,
            os::unix::net::UnixStream,
        };

        if !context.is_active() || !context.binding.endpoint.address.is_loopback() {
            return Err(InferenceTransportError);
        }
        let mut socket = UnixStream::connect(path).map_err(|_| InferenceTransportError)?;
        let remaining = Some(context.deadline.saturating_duration_since(Instant::now()));
        socket
            .set_write_timeout(remaining)
            .map_err(|_| InferenceTransportError)?;
        socket
            .set_read_timeout(Some(std::time::Duration::from_millis(50)))
            .map_err(|_| InferenceTransportError)?;
        socket
            .write_all(body.as_bytes())
            .map_err(|_| InferenceTransportError)?;
        socket
            .shutdown(Shutdown::Write)
            .map_err(|_| InferenceTransportError)?;
        let limit = context.binding.max_response_bytes;
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        while context.is_active() && bytes.len() <= limit {
            match socket.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return Err(InferenceTransportError),
            }
        }
        if bytes.len() > limit || !context.is_active() {
            return Err(InferenceTransportError);
        }
        Ok(bytes)
    }
}
