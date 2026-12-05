//! A host-registered one-shot inference harness using the signed connector broker.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use af_connector::{
    Connector, Error, HttpsInference, InferenceBinding, InferenceChallenge, InferenceContext,
    InferenceEndpoint, InferenceTransport, InferenceTransportError, Invocation,
    protocol::{EffectClass, InferenceRequest, InferenceResponse, InferenceUsage},
    schema_digest,
};
use afl_engine::{
    approval::RunContext,
    reducer::{
        self,
        execution::{Adapter, Allowance, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{LoadedPin, Result, digest, execution::ConnectorConfiguration, refused};
use crate::lang::config::{BudgetEnforcement, Provider};

mod codex;
pub(crate) use codex::harness as codex_harness;
#[cfg(test)]
pub(super) use codex::protocol as codex_protocol;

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
    bearer_file: PathBuf,
    minisign_secret_key: PathBuf,
    minisign_public_key: String,
    max_request_bytes: usize,
    max_response_bytes: usize,
    max_output_tokens: u32,
    // The independently admitted route must enforce this per-request price.
    #[serde(default, skip_serializing_if = "is_zero")]
    hard_cost_cap_microusd: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<codex::Route>,
    #[cfg(test)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture_socket: Option<PathBuf>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Configuration {
    pub(super) fn applies(&self, repository: &str) -> bool {
        self.harness.repositories.contains(repository)
    }

    pub(super) fn declaration(&self, id: &str, pin: &LoadedPin) -> Result<OperationPin> {
        let provider = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        let codex = self.codex.as_ref();
        if match codex {
            None => provider.backend != "afl-https-inference",
            Some(route) => {
                route.backend != provider.backend
                    || route.backend != "codex-personal"
                    || route.model != provider.model
                    || route.effort != provider.reasoning_effort
                    || !route.pricing.valid()
                    || self.harness.protocol != codex::protocol().map_err(refused)?
            }
        } {
            return Err(refused(
                "AFL provider transport unavailable: the pinned backend has no signed inference broker route",
            ));
        }
        let endpoint = &self.endpoint;
        let port = if endpoint.port == 443 {
            String::new()
        } else {
            format!(":{}", endpoint.port)
        };
        let route = format!("https://{}{port}{}", endpoint.hostname, endpoint.path);
        let expected_route = if codex.is_some() {
            format!("{}/responses", provider.endpoint.trim_end_matches('/'))
        } else {
            provider.endpoint.clone()
        };
        let hard = matches!(provider.budget_enforcement, BudgetEnforcement::Hard);
        let cost = (provider.max_attempt_cost_usd.get_ref() * 1_000_000.0).ceil();
        if self.harness.operation.name != AGENT
            || self.harness.operation.effect_class != EffectClass::Inference
            || self.harness.authority_instance_id.is_empty()
            || expected_route != route
            || (codex.is_none() && !hard)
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
        Ok(OperationPin {
            adapter_digest: digest(&serde_json::to_vec(self).map_err(refused)?),
            authority_instance_id: self.harness.authority_instance_id.clone(),
            kind: DispatchKind::Provider,
            ceiling: self.harness.ceiling,
        })
    }

    pub(super) fn adapter<'a>(
        &'a self,
        id: &'a str,
        pin: &'a LoadedPin,
    ) -> Result<ProviderAdapter<'a>> {
        let settings = pin
            .environment
            .provider(id)
            .ok_or_else(|| refused("AFL provider is absent from the pinned environment"))?;
        if self.codex.is_some() {
            #[cfg(not(test))]
            self.harness.verify_running_af()?;
        }
        let connector = self.harness.connector()?;
        check_host_file(&self.minisign_secret_key)?;
        check_host_file(&self.bearer_file)?;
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
        let bearer = super::read_text(&self.bearer_file)?.trim_end().to_owned();
        let adapter = ProviderAdapter {
            id,
            config: self,
            settings,
            connector,
            bearer,
            signer,
        };
        drop(adapter.https().map_err(refused)?);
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
    connector: Connector,
    bearer: String,
    signer: minisign::SecretKey,
}

impl ProviderAdapter<'_> {
    pub(super) fn authorize(&self, run: &RunContext, call: &Call<'_>) -> reducer::Result<()> {
        if call.operation != AGENT
            || call.provider != Some(self.id)
            || call.pin.kind != DispatchKind::Provider
            || !self.config.applies(&run.repository)
            || !call.read_only
            || !call.tools.is_empty()
            || !call.arguments["context"]["mounts"]
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
            || call
                .arguments
                .get("model")
                .is_some_and(|model| model.as_str() != Some(self.settings.model.as_str()))
        {
            return Err(reducer::Error::Invalid("AFL provider invocation scope"));
        }
        let output = self.output_tokens(call)?;
        if let Some(codex) = &self.config.codex {
            codex::messages(call.arguments)?;
            let input = call.arguments["context"]["max_tokens"]
                .as_u64()
                .ok_or(afl_engine::storage::Error::Budget)?;
            let maximum = codex.pricing.maximum(input, u64::from(output));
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
        let mut arguments = call.arguments.clone();
        arguments["model"] = Value::String(self.settings.model.clone());
        let max_output_tokens = self.output_tokens(call)?;
        if self.config.codex.is_some() {
            arguments["effort"] = Value::String(self.settings.reasoning_effort.clone());
            arguments["max_output_tokens"] = Value::from(max_output_tokens);
        }
        let start = Instant::now();
        let deadline = start
            .checked_add(call.timeout)
            .ok_or(reducer::Error::Deadline)?;
        let deadline_unix_ms = super::now()
            .ok()
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| ms.checked_add(u64::try_from(call.timeout.as_millis()).ok()?))
            .ok_or(reducer::Error::Deadline)?;
        let challenge = InferenceChallenge::new(InferenceBinding {
            operation: AGENT.into(),
            resource: self.id.into(),
            arguments_digest: schema_digest(&arguments)?,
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
        let permit = challenge.authorize(
            &grant,
            &signature.into_string(),
            &self.config.minisign_public_key,
        )?;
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
        if let Some(route) = &self.config.codex {
            let mut transport = CodexTransport {
                adapter: self,
                https,
                pricing: &route.pricing,
                input_limit: call.arguments["context"]["max_tokens"]
                    .as_u64()
                    .ok_or(afl_engine::storage::Error::Budget)?,
                usage: None,
            };
            let value =
                self.connector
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

struct CodexTransport<'a> {
    adapter: &'a ProviderAdapter<'a>,
    https: HttpsInference,
    pricing: &'a codex::Pricing,
    input_limit: u64,
    usage: Option<Allowance>,
}

impl InferenceTransport for CodexTransport<'_> {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> std::result::Result<InferenceResponse, InferenceTransportError> {
        let body = serde_json::to_string(&codex::body(
            request,
            &self.adapter.config.harness.result_schema,
        ))
        .map_err(|_| InferenceTransportError)?;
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
        let terminal = serde_json::json!({"type": "response.completed", "response": response});
        Ok(InferenceResponse {
            bytes: format!("event: response.completed\ndata: {terminal}\n\n").into_bytes(),
            usage: InferenceUsage::Observed {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            },
        })
    }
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
            usage: InferenceUsage::Unknown {},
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
