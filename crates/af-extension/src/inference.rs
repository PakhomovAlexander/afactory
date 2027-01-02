//! Admission and transport for one typed inference on the private RPC socket.

use crate::broker::valid_https_route;
use crate::protocol::{
    InferenceRequest, InferenceResponse, InferenceResult, InferenceUsage, InvocationIdentity,
    InvocationMode, MAX_FRAME_BYTES, valid_digest,
};
use crate::{Error, Invocation, hex, nonce, schema_digest};
use af_process::{ExitPolicy, run_supervised_duplex_cancellable_until};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod managed;

pub const MAX_STREAM_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Exact route selected by the host. An SDK transport also receives this binding.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceEndpoint {
    pub hostname: String,
    pub address: IpAddr,
    pub port: u16,
    pub path: String,
}

impl InferenceEndpoint {
    fn valid(&self) -> bool {
        self.port != 0
            && valid_https_route(&self.hostname, &self.path)
            // Exclude alternate numeric host spellings that curl can interpret as IPs
            // and normalize before applying a DNS override.
            && self.hostname.rsplit('.').next().is_some_and(|label| {
                label.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceBinding {
    pub operation: String,
    pub resource: String,
    pub arguments_digest: String,
    pub harness_digest: String,
    pub provider: String,
    pub endpoint: InferenceEndpoint,
    pub environment_digest: String,
    pub model: String,
    pub effort: String,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_output_tokens: u32,
    pub deadline_unix_ms: u64,
    pub attempts: u32,
}

impl InferenceBinding {
    /// Validate a mount-free, single-inference exchange before a job is spent.
    /// Deadlines, fresh nonces, signatures and authorization stay at dispatch.
    pub fn check_managed_call(
        &self,
        arguments: serde_json::Value,
        request: InferenceRequest,
    ) -> Result<(), Error> {
        use crate::protocol::{AgentMessage, HostMessage, InferenceCall, write_frame};

        if !self.valid() || !self.allows(&request) {
            return Err(Error::PermitDenied);
        }
        // An opaque permit handle is always hex with this fixed encoded
        // width. The sizing value is never issued, stored or sent.
        let permit = hex(&[0; crate::NONCE_BYTES]);
        let call =
            crate::connector_call(&self.operation, arguments, Vec::new(), None, Some(&permit));
        write_frame(&mut std::io::sink(), &HostMessage::Call(call))?;
        write_frame(
            &mut std::io::sink(),
            &AgentMessage::Inference(InferenceCall { permit, request }),
        )
    }

    fn allows(&self, request: &InferenceRequest) -> bool {
        request.model == self.model
            && request.effort == self.effort
            && !request.messages.is_empty()
            && (1..=self.max_output_tokens).contains(&request.max_output_tokens)
            && serde_json::to_vec(request).is_ok_and(|bytes| bytes.len() <= self.max_request_bytes)
    }

    fn valid(&self) -> bool {
        [
            &self.operation,
            &self.resource,
            &self.provider,
            &self.model,
            &self.effort,
        ]
        .into_iter()
        .all(|value| (1..=128).contains(&value.len()) && !value.chars().any(char::is_control))
            && [
                &self.arguments_digest,
                &self.harness_digest,
                &self.environment_digest,
            ]
            .into_iter()
            .all(|value| valid_digest(value))
            && self.endpoint.valid()
            && (1..=MAX_FRAME_BYTES - 1024).contains(&self.max_request_bytes)
            // JSON arrays of bytes use at most four bytes per byte on the wire.
            && (1..=(MAX_FRAME_BYTES - 1024) / 4).contains(&self.max_response_bytes)
            && self.max_output_tokens > 0
            && self.attempts == 1
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceGrant {
    pub invocation_id: String,
    pub binding: InferenceBinding,
}

impl InferenceGrant {
    /// Domain-separated compact JSON in this DTO's field order.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, Error> {
        if self.invocation_id.len() != 64
            || !af_redact::is_lower_hex(&self.invocation_id)
            || !self.binding.valid()
        {
            return Err(Error::PermitDenied);
        }
        let mut bytes = b"afl/inference-grant/1\n".to_vec();
        serde_json::to_writer(&mut bytes, self).map_err(|_| Error::PermitDenied)?;
        Ok(bytes)
    }
}

/// A fresh, non-cloneable host challenge. Its binding comes from the selected invocation and
/// the host's provider configuration. It is never constructed from an RPC request.
pub struct InferenceChallenge(InferenceGrant);

impl InferenceChallenge {
    pub fn new(binding: InferenceBinding) -> Result<Self, Error> {
        if !binding.valid() || remaining(binding.deadline_unix_ms).is_none() {
            return Err(Error::PermitDenied);
        }
        Ok(Self(InferenceGrant {
            invocation_id: nonce()?,
            binding,
        }))
    }

    pub fn grant(&self) -> &InferenceGrant {
        &self.0
    }

    /// Verify against the host's configured trust root and exact challenge. The move into this
    /// method prevents a signature for this invocation from minting another permit.
    pub fn authorize(
        self,
        signed: &InferenceGrant,
        signature: &str,
        trusted_key: &str,
    ) -> Result<InferencePermit, Error> {
        if self.0 != *signed
            || signature.len() > 8192
            || trusted_key.len() > 1024
            || remaining(signed.binding.deadline_unix_ms).is_none()
        {
            return Err(Error::PermitDenied);
        }
        let key =
            minisign_verify::PublicKey::decode(trusted_key).map_err(|_| Error::PermitDenied)?;
        let signature =
            minisign_verify::Signature::decode(signature).map_err(|_| Error::PermitDenied)?;
        key.verify(&signed.signing_bytes()?, &signature, false)
            .map_err(|_| Error::PermitDenied)?;
        Ok(InferencePermit(self.0, None))
    }
}

/// Verified, in-memory, single-use authority. Only an opaque handle crosses the RPC boundary.
pub struct InferencePermit(InferenceGrant, Option<Arc<ReleaseCheck>>);

pub(crate) type ReleaseGuard = Box<dyn Send + Sync>;

/// One shared denial latch for both halves of the managed connector.
pub struct ReleaseCheck {
    acquire: Box<dyn Fn(ReleasePoint) -> Option<ReleaseGuard> + Send + Sync>,
    closed: Mutex<bool>,
}

/// Hold both the local release boundary and the host's authority guard
/// through one nonblocking write. Release the mutex before dropping the
/// externally supplied guard.
pub struct ReleaseLease<'a> {
    _boundary: MutexGuard<'a, bool>,
    _authority: ReleaseGuard,
}

impl ReleaseCheck {
    fn new(acquire: impl Fn(ReleasePoint) -> Option<ReleaseGuard> + Send + Sync + 'static) -> Self {
        Self {
            acquire: Box::new(acquire),
            closed: Mutex::new(false),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.lock().map_or(true, |closed| *closed)
    }

    pub(crate) fn acquire(&self, point: ReleasePoint) -> Option<ReleaseLease<'_>> {
        if self.is_closed() {
            return None;
        }
        // Reading authority can stall. Do that outside the mutex so another
        // thread can refuse the invocation while this lookup is in progress.
        let authority = (self.acquire)(point);
        let mut closed = self.closed.lock().ok()?;
        if *closed || authority.is_none() {
            *closed = true;
            return None;
        }
        Some(ReleaseLease {
            _boundary: closed,
            _authority: authority?,
        })
    }

    pub(crate) fn close(&self) {
        if let Ok(mut closed) = self.closed.lock() {
            *closed = true;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleasePoint {
    Check,
    Harness,
    Provider,
}

impl InferencePermit {
    /// Acquire a host-side guard that excludes authority updates through one
    /// nonblocking send. Failure permanently closes this single-use permit.
    pub fn with_release_guard(
        self,
        acquire: impl Fn() -> Option<ReleaseGuard> + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        self.with_release_guard_at(move |_| acquire())
    }

    /// Identify the protected write independently of setup and liveness checks.
    pub fn with_release_guard_at(
        mut self,
        acquire: impl Fn(ReleasePoint) -> Option<ReleaseGuard> + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        if self.1.is_some() {
            return Err(Error::PermitDenied);
        }
        self.1 = Some(Arc::new(ReleaseCheck::new(acquire)));
        Ok(self)
    }

    pub(crate) fn release_check(&self) -> Option<Arc<ReleaseCheck>> {
        self.1.clone()
    }

    /// Run a single native request relay using the same signed invocation and program binding.
    #[cfg(unix)]
    pub fn native<T>(
        self,
        invocation: &Invocation<'_>,
        program: &Path,
        run: impl FnOnce(InferenceContext<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if !invocation.mounts.is_empty() || invocation.permit.is_some() {
            return Err(Error::PermitDenied);
        }
        let deadline = self.admit(invocation)?.min(
            Instant::now()
                .checked_add(invocation.timeout)
                .ok_or(Error::TimedOut)?,
        );
        let active = || {
            if invocation.cancellation.load(Ordering::Acquire) {
                Err(Error::Cancelled)
            } else if Instant::now() >= deadline {
                Err(Error::TimedOut)
            } else {
                Ok(())
            }
        };
        self.verify_program(program, active)?;
        let context = InferenceContext {
            binding: &self.0.binding,
            deadline,
            cancellation: invocation.cancellation,
            release_check: self.1.as_deref(),
        };
        if !context.is_active() {
            return Err(Error::PermitDenied);
        }
        let response = run(context)?;
        active()?;
        Ok(response)
    }

    pub(crate) fn invocation_id(&self) -> &str {
        &self.0.invocation_id
    }

    pub(crate) fn admit(&self, invocation: &Invocation<'_>) -> Result<Instant, Error> {
        let binding = &self.0.binding;
        if invocation.operation != binding.operation
            || invocation.resource != Some(binding.resource.as_str())
            || schema_digest(&invocation.arguments)? != binding.arguments_digest
        {
            return Err(Error::PermitDenied);
        }
        Instant::now()
            .checked_add(remaining(binding.deadline_unix_ms).ok_or(Error::PermitDenied)?)
            .ok_or(Error::PermitDenied)
    }

    pub(crate) fn verify_program(
        &self,
        path: &Path,
        check_active: impl Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut file = std::fs::File::open(path).map_err(|_| Error::ConfinementUnavailable)?;
        let mut digest = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            check_active()?;
            let len = file.read(&mut buffer).map_err(|_| Error::PermitDenied)?;
            if len == 0 {
                break;
            }
            digest.update(&buffer[..len]);
        }
        if format!("sha256:{}", hex(&digest.finalize())) != self.0.binding.harness_digest {
            return Err(Error::PermitDenied);
        }
        Ok(())
    }

    pub(crate) fn allows(&self, request: &InferenceRequest) -> bool {
        self.0.binding.allows(request)
    }

    pub(crate) fn consume(
        self,
        request: &InferenceRequest,
        transport: &mut dyn InferenceTransport,
        deadline: Instant,
        cancellation: &AtomicBool,
    ) -> InferenceResult {
        let context = InferenceContext {
            binding: &self.0.binding,
            deadline,
            cancellation,
            release_check: self.1.as_deref(),
        };
        if !context.is_active() {
            return InferenceResult::Denied {};
        }
        let Ok(response) = transport.infer(context, request) else {
            return InferenceResult::Failed {};
        };
        if response.bytes.len() > self.0.binding.max_response_bytes
            || af_redact::carries_auth_material(&response.bytes)
            || String::from_utf8_lossy(&response.bytes)
                .lines()
                .any(af_redact::looks_like_embedded_credential)
        {
            return InferenceResult::Failed {};
        }
        InferenceResult::Ok { response }
    }
}

fn remaining(deadline_unix_ms: u64) -> Option<Duration> {
    let deadline = UNIX_EPOCH.checked_add(Duration::from_millis(deadline_unix_ms))?;
    deadline
        .duration_since(SystemTime::now())
        .ok()
        .filter(|duration| !duration.is_zero())
}

#[derive(Clone, Copy)]
pub struct InferenceContext<'a> {
    pub binding: &'a InferenceBinding,
    pub deadline: Instant,
    pub cancellation: &'a AtomicBool,
    pub release_check: Option<&'a ReleaseCheck>,
}

impl InferenceContext<'_> {
    /// Retain the returned guard until the write completes. An unguarded
    /// ordinary invocation returns Ok(None). A missing live grant is an error.
    pub fn acquire_release(&self) -> Result<Option<ReleaseLease<'_>>, Error> {
        self.acquire_at(ReleasePoint::Provider)
    }

    fn acquire_at(&self, point: ReleasePoint) -> Result<Option<ReleaseLease<'_>>, Error> {
        let guard = self
            .release_check
            .map(|check| check.acquire(point).ok_or(Error::PermitDenied))
            .transpose()?;
        if self.cancellation.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::TimedOut);
        }
        Ok(guard)
    }

    pub fn is_active(&self) -> bool {
        self.acquire_at(ReleasePoint::Check).is_ok()
    }
}

/// Implemented by trusted host transports. Dispatch at most once, using the exact binding
/// (including provider identity, environment, and destination) and request. Apply verified TLS
/// and address pinning for network transports, with no redirects, retries or ambient egress.
/// Stop and release outstanding work on cancellation or expiry. Cap reads at the signed limit
/// and suppress credentials and transport diagnostics before returning any provider bytes.
pub trait InferenceTransport: Send {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> Result<InferenceResponse, InferenceTransportError>;
}

#[derive(Debug)]
pub struct InferenceTransportError;

/// HTTPS JSON transport for endpoints that accept the broker's typed request body. The host
/// binds the bearer credential to its independently selected provider, environment and route.
pub struct HttpsInference {
    provider: String,
    endpoint: InferenceEndpoint,
    environment_digest: String,
    bearer: String,
    invocation: Option<(InvocationIdentity, InvocationMode)>,
    managed_request_sent: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    schema: String,
    identity: InvocationIdentity,
    response: String,
}

/// Decode the exact response returned by an authenticated original inference authority.
pub fn recovered_response(
    bytes: &[u8],
    expected: &InvocationIdentity,
) -> Result<Vec<u8>, InferenceTransportError> {
    let completion: Completion =
        serde_json::from_slice(bytes).map_err(|_| InferenceTransportError)?;
    if completion.schema != "afl/inference-completed@1" || completion.identity != *expected {
        return Err(InferenceTransportError);
    }
    Ok(completion.response.into_bytes())
}

impl HttpsInference {
    pub fn new(
        provider: String,
        endpoint: InferenceEndpoint,
        environment_digest: String,
        bearer: String,
    ) -> Result<Self, Error> {
        if !valid_digest(&environment_digest)
            || !endpoint.valid()
            || !(1..=8192).contains(&bearer.len())
            || !bearer
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
        {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            provider,
            endpoint,
            environment_digest,
            bearer,
            invocation: None,
            managed_request_sent: false,
        })
    }
}

impl HttpsInference {
    /// Sticky for this transport. The first positive wire write after the TLS
    /// handshake counts, even if a later write or the response fails.
    pub fn managed_request_sent(&self) -> bool {
        self.managed_request_sent
    }

    /// Bind worker-owned identity and choose dispatch or a read-only outcome lookup.
    pub fn with_invocation(
        mut self,
        identity: InvocationIdentity,
        mode: InvocationMode,
    ) -> Result<Self, Error> {
        if !identity.valid() {
            return Err(Error::InvalidDeclaration);
        }
        self.invocation = Some((identity, mode));
        Ok(self)
    }

    pub fn invocation(&self) -> Option<(&InvocationIdentity, InvocationMode)> {
        self.invocation
            .as_ref()
            .map(|(identity, mode)| (identity, *mode))
    }

    /// Exchange a trusted host codec's JSON body using this exact signed endpoint.
    /// Recovery only performs GET on the original route and requires a completed receipt.
    pub fn post_json(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
    ) -> Result<Vec<u8>, InferenceTransportError> {
        self.post_bounded(
            context,
            body,
            &[],
            context.binding.max_response_bytes,
            |_| {},
        )
    }

    /// Exchange a streaming JSON/SSE model response whose raw wire stream may exceed the
    /// single-frame connector response limit before the host extracts a compact final value.
    pub fn post_json_stream(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
        max_stream_bytes: usize,
    ) -> Result<Vec<u8>, InferenceTransportError> {
        self.post_json_stream_observed(context, body, max_stream_bytes, |_| {})
    }

    /// A trusted host codec may retain the disposition and meter of a
    /// discarded managed stream. Never forward or log its borrowed contents.
    pub fn post_json_stream_observed(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
        max_stream_bytes: usize,
        observe_discard: impl FnOnce(&[u8]),
    ) -> Result<Vec<u8>, InferenceTransportError> {
        let limit = max_stream_bytes.clamp(
            context.binding.max_response_bytes,
            MAX_STREAM_RESPONSE_BYTES,
        );
        self.post_bounded(context, body, &[], limit, observe_discard)
    }

    /// Apply the same screening to a complete bounded managed response
    /// regardless of transport. A screened reply always fails the exchange.
    pub fn screen_managed_response(
        &self,
        bytes: Vec<u8>,
        observe_discard: impl FnOnce(&[u8]),
    ) -> Result<Vec<u8>, InferenceTransportError> {
        if String::from_utf8_lossy(&bytes).contains(&self.bearer) {
            observe_discard(&bytes);
            return Err(InferenceTransportError);
        }
        Ok(bytes)
    }

    /// Relay the Kimi CLI's request identity while keeping authorization host-side.
    pub fn post_kimi_cli(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, InferenceTransportError> {
        if headers.iter().any(|(name, value)| {
            !matches!(
                *name,
                "user-agent" | "x-msh-platform" | "x-msh-version" | "x-msh-device-id"
            ) || !(1..=256).contains(&value.len())
                || !value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        }) {
            return Err(InferenceTransportError);
        }
        self.post_bounded(
            context,
            body,
            headers,
            context.binding.max_response_bytes,
            |_| {},
        )
    }

    fn post_bounded(
        &mut self,
        context: InferenceContext<'_>,
        body: &str,
        headers: &[(&str, &str)],
        max_bytes: usize,
        observe_discard: impl FnOnce(&[u8]),
    ) -> Result<Vec<u8>, InferenceTransportError> {
        let binding = context.binding;
        if !context.is_active()
            || body.len() > binding.max_request_bytes
            || body.contains(['\n', '\r'])
            || self.provider != binding.provider
            || self.endpoint != binding.endpoint
            || self.environment_digest != binding.environment_digest
        {
            return Err(InferenceTransportError);
        }
        if context.release_check.is_some() {
            // Only the single direct POST is eligible. No recovery, CLI
            // headers or fallback to a sender outside the live grant.
            if self.invocation.is_some() || !headers.is_empty() {
                return Err(InferenceTransportError);
            }
            let bytes = managed::post(
                context,
                &self.bearer,
                body,
                max_bytes,
                &mut self.managed_request_sent,
            )
            .map_err(|_| InferenceTransportError)?;
            return self.screen_managed_response(bytes, observe_discard);
        }
        let InferenceEndpoint {
            hostname,
            address,
            port,
            path,
        } = &self.endpoint;
        let ip = match address {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        // curl's quoted config syntax needs both escapes. JSON emits no literal line breaks.
        let mut input = format!("header = \"Authorization: Bearer {}\"\n", self.bearer);
        let recovery = self.invocation.as_ref().and_then(|(identity, mode)| {
            use std::fmt::Write as _;

            writeln!(
                input,
                "header = \"Idempotency-Key: {}\"",
                identity.idempotency_key
            )
            .expect("writing to String cannot fail");
            writeln!(
                input,
                "header = \"AFL-Invocation-Digest: {}\"",
                identity.request_digest
            )
            .expect("writing to String cannot fail");
            matches!(mode, InvocationMode::Reconcile).then_some(identity)
        });
        if recovery.is_none() {
            use std::fmt::Write as _;

            let escaped = body.replace('\\', "\\\\").replace('"', "\\\"");
            writeln!(input, "data-binary = \"{escaped}\"").expect("writing to String cannot fail");
        }
        let mut command = Command::new("/usr/bin/curl");
        command.env_clear().current_dir("/").args([
            "--disable",
            "--silent",
            "--noproxy",
            "*",
            "--proto",
            "=https",
            "--http1.1",
            "--request",
            if recovery.is_some() { "GET" } else { "POST" },
            "--path-as-is",
            "--resolve",
            &format!("{hostname}:{port}:{ip}"),
            "--header",
            "Content-Type: application/json",
            "--max-filesize",
            &max_bytes.to_string(),
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
        ]);
        for (name, value) in headers {
            command.arg("--header").arg(format!("{name}: {value}"));
        }
        command.args(["--", &format!("https://{hostname}:{port}{path}")]);
        let output = run_supervised_duplex_cancellable_until(
            &mut command,
            context.deadline,
            ExitPolicy::KillProcessGroup,
            context.cancellation,
            |stdin| stdin.write_all(input.as_bytes()),
            |stdout| {
                // Bound reads even on curl versions whose --max-filesize only inspects headers.
                let mut bytes = Vec::new();
                stdout
                    .take((max_bytes + 5) as u64)
                    .read_to_end(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            },
        )
        .map_err(|_| InferenceTransportError)?;
        if !output.status.success() || output.input.is_err() {
            return Err(InferenceTransportError);
        }
        let mut bytes = output.output.map_err(|_| InferenceTransportError)?;
        if bytes.len() > max_bytes + 4 {
            return Err(InferenceTransportError);
        }
        let end = bytes.len().checked_sub(4).ok_or(InferenceTransportError)?;
        let status = &bytes[end..];
        if (recovery.is_some() && status != b"\n200")
            || !status.starts_with(b"\n2")
            || !status[2..].iter().all(u8::is_ascii_digit)
        {
            return Err(InferenceTransportError);
        }
        bytes.truncate(end);
        if String::from_utf8_lossy(&bytes).contains(&self.bearer) {
            return Err(InferenceTransportError);
        }
        let bytes = match recovery {
            Some(expected) => recovered_response(&bytes, expected)?,
            None => bytes,
        };
        if bytes.len() > max_bytes || String::from_utf8_lossy(&bytes).contains(&self.bearer) {
            return Err(InferenceTransportError);
        }
        Ok(bytes)
    }
}

impl InferenceTransport for HttpsInference {
    fn infer(
        &mut self,
        context: InferenceContext<'_>,
        request: &InferenceRequest,
    ) -> Result<InferenceResponse, InferenceTransportError> {
        let body = serde_json::to_string(request).map_err(|_| InferenceTransportError)?;
        Ok(InferenceResponse {
            bytes: self.post_json(context, &body)?,
            usage: InferenceUsage::Unknown {},
        })
    }
}
