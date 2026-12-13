//! Host-registered inference harnesses using the signed connector broker.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Instant,
};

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
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    LoadedPin, Result, digest, execution::ConnectorConfiguration, local_git::LocalGit, refused,
};
use crate::lang::config::{BudgetEnforcement, Provider};

mod codex;
mod context;
mod implementer;
pub(super) mod kimi_cli;
mod pi;
#[cfg(all(test, target_os = "linux"))]
pub(super) use codex::protocol as codex_protocol;
#[cfg(all(test, target_os = "linux"))]
pub(super) use pi::protocol as pi_protocol;

const AGENT: &str = "@std/agent@1.run@1";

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
        if ((self.codex_artifact_directory.is_some() || self.codex_implementer.is_some())
            && self.codex.is_none())
            || self.bearer_file.is_none() != self.kimi_cli.is_some()
            || self.harness.operation.name != AGENT
            || self.harness.operation.effect_class != EffectClass::Inference
            || self.harness.authority_instance_id.is_empty()
            || expected_route != route
            || (concrete.is_none() && !hard)
            || concrete.is_some_and(|(route, _)| {
                route.model != provider.model
                    || route.effort != provider.reasoning_effort
                    || !route.pricing.valid()
            })
            || (self.pi.is_some()
                && (self.hard_cost_cap_microusd != 0
                    || self.max_output_tokens > kimi::MAX_OUTPUT_TOKENS))
            || provider.credential_ref != self.credential_ref
            || pin.pin.environment_digest != self.environment_digest
            || cost >= i64::MAX as f64
            || (hard && self.hard_cost_cap_microusd == 0)
            || self.hard_cost_cap_microusd > cost as u64
            || self.harness.ceiling.cost_microusd != cost as u64
            || self.harness.ceiling.tokens == 0
            || self.max_output_tokens == 0
            || !(1..=af_connector::protocol::MAX_FRAME_BYTES - 1024)
                .contains(&self.max_request_bytes)
            || !(1..=(af_connector::protocol::MAX_FRAME_BYTES - 1024) / 4)
                .contains(&self.max_response_bytes)
        {
            return Err(refused(
                "AFL provider route or ceiling differs from the pinned environment",
            ));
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

    if !path.is_absolute() || std::fs::canonicalize(path).map_err(refused)? != path {
        return Err(refused(
            "AFL provider authority requires canonical file paths",
        ));
    }
    #[cfg(not(test))]
    super::host::check_root_directories(path)?;
    let metadata = super::open_regular(path)?.metadata().map_err(refused)?;
    if metadata.mode() & 0o027 != 0 || (!cfg!(test) && metadata.uid() != 0) {
        return Err(refused(
            "AFL provider authority requires host-controlled private files",
        ));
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

impl ProviderAdapter<'_> {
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
                self.config.has_declared_context(call.arguments),
            )?;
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
        _effect: &EffectRequest,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let start = Instant::now();
        let mut arguments = call.arguments.clone();
        arguments["model"] = Value::String(self.settings.model.clone());
        let deadline = start
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        if self.config.model_route().is_some() {
            arguments["effort"] = Value::String(self.settings.reasoning_effort.clone());
        }
        if let Some(implementer) = &self.config.codex_implementer {
            return implementer.dispatch(self, call, arguments, deadline);
        }
        if let Some(cli) = &self.config.kimi_cli {
            return cli.dispatch(self, call, arguments, deadline);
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
        self.turn(call, arguments, deadline, output, None)
    }
}

impl ProviderAdapter<'_> {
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
                ms.checked_add(
                    u64::try_from(deadline.checked_duration_since(Instant::now())?.as_millis())
                        .ok()?,
                )
            })
            .ok_or(reducer::Error::Deadline)?;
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
        })?;
        let grant = challenge.grant().clone();
        let signature = minisign::sign(
            None,
            &self.signer,
            grant.signing_bytes()?.as_slice(),
            None,
            None,
        )
        .map_err(|_| Error::PermitDenied)?;
        Ok(challenge.authorize(
            &grant,
            &signature.into_string(),
            &self.config.minisign_public_key,
        )?)
    }

    fn turn(
        &self,
        call: &Call<'_>,
        arguments: Value,
        deadline: Instant,
        max_output_tokens: u32,
        result_schema: Option<&Value>,
    ) -> reducer::Result<(Value, Option<Allowance>)> {
        let scoped_connector = result_schema
            .map(|schema| self.config.harness.connector_with_result(schema))
            .transpose()
            .map_err(|error| reducer::Error::Reference(error.message))?;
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
        let mut https = self.https()?;
        if let Some(route) = self.config.model_route() {
            let mut transport = ModelTransport {
                adapter: self,
                https,
                pricing: &route.pricing,
                schema: result_schema.unwrap_or(&self.config.harness.result_schema),
                input_limit: call.arguments["context"]["max_tokens"]
                    .as_u64()
                    .ok_or(afl_engine::storage::Error::Budget)?,
                usage: None,
            };
            let value = scoped_connector
                .as_ref()
                .unwrap_or(&self.connector)
                .invoke_inference(invocation, vec![], permit, &mut transport)?;
            return Ok((value, transport.usage));
        }
        #[cfg(test)]
        if let Some(socket) = &self.config.fixture_socket {
            let value = self.connector.invoke_inference(
                invocation,
                vec![],
                permit,
                &mut FixtureTransport(socket.clone()),
            )?;
            return Ok((value, None));
        }
        let value = self
            .connector
            .invoke_inference(invocation, vec![], permit, &mut https)?;
        Ok((value, None))
    }
}

struct ModelTransport<'a> {
    adapter: &'a ProviderAdapter<'a>,
    https: HttpsInference,
    pricing: &'a Pricing,
    schema: &'a Value,
    input_limit: u64,
    usage: Option<Allowance>,
}

impl InferenceTransport for ModelTransport<'_> {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> std::result::Result<InferenceResponse, InferenceTransportError> {
        let pi = self.adapter.config.pi.is_some();
        let schema = self.schema;
        let body = if pi {
            kimi::request(
                &request.effort,
                request.max_output_tokens,
                request
                    .messages
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<serde_json::Result<_>>()
                    .map_err(|_| InferenceTransportError)?,
                schema,
            )
        } else {
            codex::body(request, schema)
        };
        let body = serde_json::to_string(&body).map_err(|_| InferenceTransportError)?;
        if body.len() > context.binding.max_request_bytes {
            return Err(InferenceTransportError);
        }
        // The request and parser are the same for production HTTPS and the disposable fixture.
        #[cfg(test)]
        let bytes = if let Some(socket) = &self.adapter.config.fixture_socket {
            FixtureTransport::post(socket, context, &body)?
        } else {
            self.https.post_json(context, &body)?
        };
        #[cfg(not(test))]
        let bytes = self.https.post_json(context, &body)?;
        if pi {
            // Screen the public value, including escapes decoded by the native parser.
            if !context.is_active() {
                return Err(InferenceTransportError);
            }
            let (value, usage) = kimi::completed(&bytes).ok_or(InferenceTransportError)?;
            if value.to_string().contains(&self.adapter.bearer)
                || usage.prompt_tokens > self.input_limit
                || usage.completion_tokens > u64::from(request.max_output_tokens)
            {
                return Err(InferenceTransportError);
            }
            self.usage = Some(pi::allowance(&usage, self.pricing).ok_or(InferenceTransportError)?);
            return Ok(pi::broker_response(&value, &usage));
        }
        let response = codex::completed(&bytes)?;
        let usage: codex::Usage = serde_json::from_value(response["usage"].clone())
            .map_err(|_| InferenceTransportError)?;
        if !context.is_active()
            || response["service_tier"] != "default"
            || response["model"] != request.model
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
        self.usage = Some(
            usage
                .allowance(self.pricing)
                .ok_or(InferenceTransportError)?,
        );
        Ok(codex::broker_response(&value, &usage))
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
    let string = |key: &str| {
        call.arguments[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(Error::InvalidDeclaration)
    };
    let messages = messages(&call.arguments, false)?;
    let request = InferenceRequest {
        model: string("model")?,
        effort: string("effort")?,
        messages,
        max_output_tokens: call.arguments["max_output_tokens"]
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .ok_or(Error::InvalidDeclaration)?,
    };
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
struct FixtureTransport(PathBuf);

#[cfg(test)]
impl InferenceTransport for FixtureTransport {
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
            bytes: Self::post(&self.0, context, &body)?,
            usage: af_connector::protocol::InferenceUsage::Unknown {},
        })
    }
}

#[cfg(test)]
impl FixtureTransport {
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
