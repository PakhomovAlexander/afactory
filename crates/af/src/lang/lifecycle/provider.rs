//! A host-registered one-shot inference harness using the signed connector broker.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use af_connector::{
    Connector, Error, HttpsInference, InferenceBinding, InferenceChallenge, InferenceEndpoint,
    InferenceTransport, Invocation, protocol::EffectClass, schema_digest,
};
use afl_engine::{
    approval::RunContext,
    reducer::{
        self,
        execution::{Adapter, Call, DispatchKind, OperationPin},
    },
    storage::EffectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{LoadedPin, Result, digest, execution::ConnectorConfiguration, refused};
use crate::lang::config::{BudgetEnforcement, Provider};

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
    hard_cost_cap_microusd: u64,
    #[cfg(test)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture_socket: Option<PathBuf>,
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
        if provider.backend != "afl-https-inference" {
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
        let cost = (provider.max_attempt_cost_usd.get_ref() * 1_000_000.0).ceil();
        if self.harness.operation.name != AGENT
            || self.harness.operation.effect_class != EffectClass::Inference
            || self.harness.authority_instance_id.is_empty()
            || provider.endpoint != route
            || !matches!(provider.budget_enforcement, BudgetEnforcement::Hard)
            || provider.credential_ref != self.credential_ref
            || pin.pin.environment_digest != self.environment_digest
            || cost >= i64::MAX as f64
            || self.hard_cost_cap_microusd == 0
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
        drop(adapter.transport().map_err(refused)?);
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
        self.output_tokens(call).map(drop)
    }

    fn output_tokens(&self, call: &Call<'_>) -> reducer::Result<u32> {
        let remaining = call.arguments["context"]["max_tokens"]
            .as_u64()
            .and_then(|tokens| call.pin.ceiling.tokens.checked_sub(tokens))
            .filter(|remaining| *remaining > 0)
            .ok_or(afl_engine::storage::Error::Budget)?;
        Ok(remaining.min(u64::from(self.config.max_output_tokens)) as u32)
    }

    fn transport(&self) -> std::result::Result<Box<dyn InferenceTransport>, Error> {
        #[cfg(test)]
        if let Some(socket) = &self.config.fixture_socket {
            return Ok(Box::new(FixtureTransport(socket.clone())));
        }
        Ok(Box::new(HttpsInference::new(
            self.id.into(),
            self.config.endpoint.clone(),
            self.config.environment_digest.clone(),
            self.bearer.clone(),
        )?))
    }
}

impl Adapter for ProviderAdapter<'_> {
    fn dispatch(&self, call: &Call<'_>, _effect: &EffectRequest) -> reducer::Result<Value> {
        let mut arguments = call.arguments.clone();
        arguments["model"] = Value::String(self.settings.model.clone());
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
            max_output_tokens: self.output_tokens(call)?,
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
        let mut transport = self.transport()?;
        Ok(self.connector.invoke_inference(
            Invocation {
                operation: AGENT,
                arguments,
                mounts: vec![],
                resource: Some(self.id),
                permit: None,
                timeout: deadline.saturating_duration_since(Instant::now()),
                cancellation: call.cancellation,
            },
            vec![],
            permit,
            transport.as_mut(),
        )?)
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
        use std::{io::Read, net::Shutdown, os::unix::net::UnixStream};

        use af_connector::{
            InferenceTransportError,
            protocol::{InferenceResponse, InferenceUsage},
        };

        if !context.is_active() || !context.binding.endpoint.address.is_loopback() {
            return Err(InferenceTransportError);
        }
        let socket = UnixStream::connect(&self.0).map_err(|_| InferenceTransportError)?;
        let remaining = Some(context.deadline.saturating_duration_since(Instant::now()));
        socket
            .set_write_timeout(remaining)
            .map_err(|_| InferenceTransportError)?;
        socket
            .set_read_timeout(remaining)
            .map_err(|_| InferenceTransportError)?;
        serde_json::to_writer(&socket, request).map_err(|_| InferenceTransportError)?;
        socket
            .shutdown(Shutdown::Write)
            .map_err(|_| InferenceTransportError)?;
        let limit = context.binding.max_response_bytes;
        let mut bytes = Vec::new();
        socket
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| InferenceTransportError)?;
        if bytes.len() > limit || !context.is_active() {
            return Err(InferenceTransportError);
        }
        Ok(InferenceResponse {
            bytes,
            usage: InferenceUsage::Unknown {},
        })
    }
}
