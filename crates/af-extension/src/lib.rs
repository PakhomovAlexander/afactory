//! A one-call local AFL connector. The host owns admission, routes and executable selection.

#[cfg(unix)]
mod broker;
mod confinement;
pub mod ext_test_report;
#[cfg(unix)]
mod inference;
mod offline;
mod rpc_batch;
pub mod windows_confinement;
#[cfg(target_os = "linux")]
mod worker_fence;
#[cfg(unix)]
pub use confinement::{
    ConfinedInvocation, ConfinedOutput, MAX_OVERLAY_STDERR_BYTES, OverlayInvocation, OverlayOutput,
    ReadOnlyMount, ReadWriteMount, bound_diagnostic_utf8, diagnostic_has_credential_material,
    node_prompt, sanitize_diagnostic_text, screen_overlay_stderr,
};
pub use ext_test_report::{
    EXT_TEST_REPORT_SCHEMA, ExtTestReport, ExtTestReportAuthority, LockedTargetKey,
    LockedTargetResult, OsPlatform, PlatformTestResult, TargetTestStatus,
};
pub use offline::OfflineConnector;
pub use rpc_batch::ConfinedWorkerBatch;
pub use windows_confinement::{
    AppContainerProfile, DENIED_NETWORK_CAPABILITIES, JobObjectPolicy, MAX_MAPPING_HANDLE_ID_LEN,
    MAX_WIN_RO_MAPPING_BYTES, WFP_BLOCK_ALL_LAYERS, WfpBlockAllPolicy, WinMappingAccess,
    WinRoMapping, WindowsSandboxSpec, default_windows_sandbox, validate_mapping_handle_id,
};
#[cfg(target_os = "linux")]
pub use worker_fence::worker_namespace_terminated;
pub mod protocol;
#[cfg(unix)]
mod rpc_fd;
#[cfg(unix)]
pub use rpc_fd::{UnixMount, receive_descriptors};

#[cfg(unix)]
use af_process::{ExitPolicy, SupervisedError, run_supervised_duplex_signals};
#[cfg(unix)]
pub use broker::ReadPermit;
#[cfg(unix)]
pub use inference::{
    HttpsInference, InferenceBinding, InferenceChallenge, InferenceContext, InferenceEndpoint,
    InferenceGrant, InferencePermit, InferenceTransport, InferenceTransportError,
    MAX_STREAM_RESPONSE_BYTES, ReleasePoint, recovered_response,
};
#[cfg(unix)]
use protocol::{
    AgentMessage, ArtifactResult, Call, DurableCall, EffectClass, Hello, HostMessage,
    InferenceResult, InvocationIdentity, InvocationMode, MountHandle, MountTransport,
    ObservedUsage, PermitResult, Protocol, SuspendInitiation, WatchOutcome, WatchReply, read_frame,
    write_frame,
};
use protocol::{MAX_FRAME_BYTES, ToolDescriptor};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Mutex, mpsc};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
const MAX_MOUNTS: usize = 8;
#[cfg(unix)]
const NONCE_BYTES: usize = 32;

/// Check the same local prerequisites as an inference launch, without
/// spawning a process or delivering any input.
#[cfg(unix)]
pub fn check_inference_confinement(program: &Path) -> Result<(), Error> {
    confinement::command(program).map(drop)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidDeclaration,
    InvalidArguments,
    InvalidResult,
    ProtocolMismatch,
    Frame,
    OperationUnavailable,
    ProviderTransportUnavailable,
    MountUnavailable,
    ConfinementUnavailable,
    PermitDenied,
    TimedOut,
    Cancelled,
    AgentFailed,
    AgentDiagnostic(String),
    Remote(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote(message) => write!(output, "extension error: {message}"),
            Self::AgentDiagnostic(message) => write!(output, "extension process failed: {message}"),
            Self::ProviderTransportUnavailable => write!(
                output,
                "@std/agent.run@1 requires a pinned provider harness and a signed inference broker and an explicit provider adapter"
            ),
            error => write!(output, "{error:?}"),
        }
    }
}

impl std::error::Error for Error {}

pub struct Operation {
    descriptor: ToolDescriptor,
    arguments: jsonschema::Validator,
    result: jsonschema::Validator,
}

impl Operation {
    pub fn new(descriptor: ToolDescriptor, result_schema: &Value) -> Result<Self, Error> {
        let args = Value::Object(descriptor.args_schema.clone());
        if descriptor.name.is_empty()
            || descriptor.name.len() > 128
            || !(1..MAX_FRAME_BYTES).contains(&descriptor.max_result_bytes)
            || schema_digest(&args)? != descriptor.args_schema_digest
            || !result_schema.is_object()
        {
            return Err(Error::InvalidDeclaration);
        }
        let arguments = jsonschema::validator_for(&args).map_err(|_| Error::InvalidDeclaration)?;
        let result =
            jsonschema::validator_for(result_schema).map_err(|_| Error::InvalidDeclaration)?;
        Ok(Self {
            descriptor,
            arguments,
            result,
        })
    }

    /// The host can route an admitted descriptor to a local implementation.
    pub fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    pub fn validate_arguments(&self, value: &Value) -> Result<(), Error> {
        self.arguments
            .is_valid(value)
            .then_some(())
            .ok_or(Error::InvalidArguments)
    }

    pub fn validate_result(&self, value: &Value) -> Result<(), Error> {
        if !self.result.is_valid(value)
            || serde_json::to_vec(value)
                .map_err(|_| Error::InvalidResult)?
                .len()
                > self.descriptor.max_result_bytes
        {
            return Err(Error::InvalidResult);
        }
        Ok(())
    }
}

pub fn schema_digest(schema: &Value) -> Result<String, Error> {
    let mut schema = schema.clone();
    schema.sort_all_objects();
    let bytes = serde_json::to_vec(&schema).map_err(|_| Error::InvalidDeclaration)?;
    Ok(artifact_digest(&bytes))
}

/// SHA-256 identity of the exact artifact bytes.
pub fn artifact_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(bytes)))
}

/// A verified in-memory artifact supplied by the host for this call.
#[cfg(unix)]
pub struct ArtifactMount {
    handle: MountHandle,
    bytes: Vec<u8>,
}

#[cfg(unix)]
impl ArtifactMount {
    pub fn bind(handle: MountHandle, bytes: Vec<u8>) -> Result<Self, Error> {
        let MountTransport::BrokerArtifactStream { artifact_ref } = &handle.transport else {
            return Err(Error::MountUnavailable);
        };
        if handle.name.is_empty()
            || handle.name.len() > 128
            || artifact_ref.is_empty()
            || artifact_ref.len() > 128
            || handle
                .artifact_ref
                .as_ref()
                .is_some_and(|reference| reference != artifact_ref)
            || bytes.len() > 64 * 1024
            || handle.size_bytes != bytes.len() as u64
            || handle.digest != format!("sha256:{}", hex(&Sha256::digest(&bytes)))
        {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self { handle, bytes })
    }

    fn reference(&self) -> &str {
        match &self.handle.transport {
            MountTransport::BrokerArtifactStream { artifact_ref } => artifact_ref,
            _ => unreachable!("admission accepts only broker artifact streams"),
        }
    }
}

#[cfg(unix)]
pub struct Invocation<'a> {
    pub operation: &'a str,
    pub arguments: Value,
    pub mounts: Vec<ArtifactMount>,
    /// Resource independently admitted by the host. The worker cannot select it.
    pub resource: Option<&'a str>,
    pub permit: Option<ReadPermit>,
    pub timeout: Duration,
    pub cancellation: &'a AtomicBool,
}

#[cfg(unix)]
pub struct Connector {
    program: PathBuf,
    protocol: Protocol,
    operations: BTreeMap<String, Operation>,
}

#[cfg(unix)]
enum Transport {
    Pipes,
    #[cfg(unix)]
    RpcFd(Vec<UnixMount>),
}

/// Host-owned identity of a durably recorded wait.
#[derive(Clone, Copy)]
pub struct WaitIdentity<'a> {
    pub host_wait_token: &'a str,
    pub idempotency_key: &'a str,
    pub deadline_anchor_utc_hi_ms: i64,
}

/// Tracks whether the supervised RPC created a process under a durable pool marker.
pub struct WorkerFence {
    #[cfg(target_os = "linux")]
    marker: PathBuf,
    spawned: AtomicBool,
    #[cfg(not(target_os = "linux"))]
    reaped: AtomicBool,
}

impl WorkerFence {
    pub fn new(marker: PathBuf) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = marker;
        Self {
            #[cfg(target_os = "linux")]
            marker,
            spawned: AtomicBool::new(false),
            #[cfg(not(target_os = "linux"))]
            reaped: AtomicBool::new(false),
        }
    }

    /// Called only after the supervised invocation has returned.
    pub fn can_clear(&self) -> bool {
        if !self.spawned.load(Ordering::Acquire) {
            return true;
        }
        #[cfg(target_os = "linux")]
        return worker_namespace_terminated(&self.marker);
        #[cfg(not(target_os = "linux"))]
        self.reaped.load(Ordering::Acquire)
    }
}

#[cfg(unix)]
#[derive(Default)]
struct PooledInvocation<'a> {
    durable: Option<(&'a InvocationIdentity, InvocationMode)>,
    fence: Option<&'a WorkerFence>,
}

/// The provider transport holds the same release check as the harness
/// writer. Close it before signalling the supervisor, including on
/// protocol or socket errors unrelated to authority withdrawal.
#[cfg(unix)]
fn abort_exchange(check: Option<&inference::ReleaseCheck>, abort: &AtomicBool) {
    if let Some(check) = check {
        check.close();
    }
    abort.store(true, Ordering::Release);
}

#[cfg(unix)]
impl Connector {
    pub fn new(
        program: PathBuf,
        protocol: Protocol,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        protocol.negotiate(&protocol)?;
        if !program.is_absolute() {
            return Err(Error::InvalidDeclaration);
        }
        let mut declared = BTreeMap::new();
        for operation in operations {
            let name = operation.descriptor.name.clone();
            if declared.insert(name, operation).is_some() {
                return Err(Error::InvalidDeclaration);
            }
        }
        Ok(Self {
            program,
            protocol,
            operations: declared,
        })
    }

    pub fn validate_arguments(&self, operation: &str, value: &Value) -> Result<(), Error> {
        self.operations
            .get(operation)
            .ok_or(Error::OperationUnavailable)?
            .validate_arguments(value)
    }

    pub fn invoke(&self, invocation: Invocation<'_>) -> Result<Value, Error> {
        self.invoke_using(invocation, confinement::command)
    }

    /// Invoke a one-shot worker on a private connected Unix socket, advertised as
    /// `--rpc-fd 0`. No named socket, listening port or pathname mount is exposed.
    #[cfg(unix)]
    pub fn invoke_rpc_fd(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
    ) -> Result<Value, Error> {
        self.invoke_inner(
            invocation,
            Transport::RpcFd(mounts),
            None,
            None,
            confinement::command,
        )?
        .ok_or(Error::InvalidResult)
    }

    /// Initiate a wait over the same confined one-shot descriptor transport.
    #[cfg(unix)]
    pub fn initiate_wait(
        &self,
        invocation: Invocation<'_>,
        identity: WaitIdentity<'_>,
    ) -> Result<Option<Value>, Error> {
        self.invoke_inner(
            invocation,
            Transport::RpcFd(Vec::new()),
            None,
            Some(identity),
            confinement::command,
        )
    }

    /// Invoke a one-shot worker on a private connected Unix socket, advertised as
    /// `--rpc-fd 0`, exposing host-admitted read-only path mounts inside confinement.
    #[cfg(unix)]
    pub fn invoke_rpc_fd_with_ro_mounts(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        ro_mounts: Vec<ReadOnlyMount>,
    ) -> Result<Value, Error> {
        self.invoke_rpc_fd_with_mounts(invocation, mounts, ro_mounts, Vec::new())
    }

    /// Invoke a one-shot worker on a private connected Unix socket, advertised as
    /// `--rpc-fd 0`, exposing host-admitted read-only and read-write path mounts inside
    /// confinement.
    #[cfg(unix)]
    pub fn invoke_rpc_fd_with_mounts(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        ro_mounts: Vec<ReadOnlyMount>,
        rw_mounts: Vec<ReadWriteMount>,
    ) -> Result<Value, Error> {
        self.invoke_inner(
            invocation,
            Transport::RpcFd(mounts),
            None,
            None,
            move |program| confinement::command_with_mounts(program, &ro_mounts, &rw_mounts),
        )?
        .ok_or(Error::InvalidResult)
    }

    /// Collect a terminal watch reply through the same confined descriptor transport.
    #[cfg(unix)]
    pub fn invoke_watch(&self, invocation: Invocation<'_>) -> Result<WatchReply, Error> {
        self.invoke_watch_with_ro_mounts(invocation, Vec::new())
    }

    /// Collect a terminal watch reply with host-admitted read-only path mounts.
    #[cfg(unix)]
    pub fn invoke_watch_with_ro_mounts(
        &self,
        invocation: Invocation<'_>,
        ro_mounts: Vec<ReadOnlyMount>,
    ) -> Result<WatchReply, Error> {
        self.invoke_outcome(
            invocation,
            Transport::RpcFd(Vec::new()),
            None,
            None,
            PooledInvocation::default(),
            move |program| confinement::command_with_mounts(program, &ro_mounts, &[]),
        )
        .and_then(|reply| reply.ok_or(Error::InvalidResult))
        .or_else(|error| match error {
            Error::Remote(_) => Ok(WatchReply {
                outcome: WatchOutcome::ReadFailed {},
                usage: None,
            }),
            other => Err(other),
        })
    }

    pub fn validate_result(&self, operation: &str, value: &Value) -> Result<(), Error> {
        self.operations
            .get(operation)
            .ok_or(Error::OperationUnavailable)?
            .validate_result(value)
    }

    /// Dispatch or look up an invocation through the same pinned private connector RPC.
    #[cfg(unix)]
    pub fn invoke_pooled(
        &self,
        invocation: Invocation<'_>,
        durable: Option<(&InvocationIdentity, InvocationMode)>,
        fence: Option<&WorkerFence>,
    ) -> Result<(Value, Option<ObservedUsage>), Error> {
        self.invoke_outcome(
            invocation,
            Transport::RpcFd(Vec::new()),
            None,
            None,
            PooledInvocation { durable, fence },
            confinement::command,
        )
        .and_then(|reply| {
            let reply = reply.ok_or(Error::InvalidResult)?;
            let usage = reply.usage.as_ref().map(|usage| ObservedUsage {
                cost_microusd: usage.cost_microusd,
                tokens: usage.tokens,
            });
            call_result(reply).map(|value| (value, usage))
        })
    }

    /// Run an admitted inference operation over the private descriptor RPC.
    #[cfg(unix)]
    pub fn invoke_inference(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        permit: InferencePermit,
        transport: &mut dyn InferenceTransport,
    ) -> Result<Value, Error> {
        self.invoke_inference_fenced(invocation, mounts, permit, transport, None)
    }

    /// Run private inference RPC with the pool's durable namespace fence, when supplied.
    #[cfg(unix)]
    pub fn invoke_inference_fenced(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        permit: InferencePermit,
        transport: &mut dyn InferenceTransport,
        fence: Option<&WorkerFence>,
    ) -> Result<Value, Error> {
        self.invoke_outcome(
            invocation,
            Transport::RpcFd(mounts),
            Some((permit, transport)),
            None,
            PooledInvocation {
                durable: None,
                fence,
            },
            confinement::command,
        )
        .and_then(|r| r.ok_or(Error::InvalidResult))
        .and_then(call_result)
    }

    fn invoke_using(
        &self,
        invocation: Invocation<'_>,
        launch: impl FnOnce(&Path) -> Result<Command, Error>,
    ) -> Result<Value, Error> {
        self.invoke_inner(invocation, Transport::Pipes, None, None, launch)?
            .ok_or(Error::InvalidResult)
    }

    fn invoke_inner(
        &self,
        invocation: Invocation<'_>,
        transport: Transport,
        inference: Option<(InferencePermit, &mut dyn InferenceTransport)>,
        wait: Option<WaitIdentity<'_>>,
        launch: impl FnOnce(&Path) -> Result<Command, Error>,
    ) -> Result<Option<Value>, Error> {
        self.invoke_outcome(
            invocation,
            transport,
            inference,
            wait,
            PooledInvocation::default(),
            launch,
        )?
        .map(call_result)
        .transpose()
    }

    fn invoke_outcome(
        &self,
        invocation: Invocation<'_>,
        transport: Transport,
        inference: Option<(InferencePermit, &mut dyn InferenceTransport)>,
        wait: Option<WaitIdentity<'_>>,
        pooled: PooledInvocation<'_>,
        launch: impl FnOnce(&Path) -> Result<Command, Error>,
    ) -> Result<Option<WatchReply>, Error> {
        let PooledInvocation { durable, fence } = pooled;
        // A custom subprocess declaration cannot stand in for a built-in provider route.
        if invocation.operation == "@std/agent.run@1" {
            return Err(Error::ProviderTransportUnavailable);
        }
        let operation = self
            .operations
            .get(invocation.operation)
            .ok_or(Error::OperationUnavailable)?;
        let effect = operation.descriptor.effect_class;
        match effect {
            EffectClass::Inference if inference.is_none() => return Err(Error::PermitDenied),
            EffectClass::Inference => {}
            EffectClass::Pure | EffectClass::ReadOnly if inference.is_none() => {}
            EffectClass::Pure | EffectClass::ReadOnly => return Err(Error::PermitDenied),
            _ => return Err(Error::OperationUnavailable),
        }
        operation.validate_arguments(&invocation.arguments)?;
        if durable.is_some_and(|(identity, _)| {
            !identity.valid()
                || effect != EffectClass::ReadOnly
                || invocation.permit.is_some()
                || !invocation.mounts.is_empty()
        }) {
            return Err(Error::InvalidDeclaration);
        }
        if invocation.permit.as_ref().is_some_and(|permit| {
            effect != EffectClass::ReadOnly
                || !permit.matches(invocation.operation, invocation.resource)
        }) {
            return Err(Error::PermitDenied);
        }
        let mut deadline = Instant::now()
            .checked_add(invocation.timeout)
            .ok_or(Error::InvalidDeclaration)?;
        if let Some((permit, _)) = &inference {
            deadline = deadline.min(permit.admit(&invocation)?);
        }
        let release_check = inference
            .as_ref()
            .and_then(|(permit, _)| permit.release_check());
        // Managed inference only admits the private socket without mounts.
        // Pipes and descriptor transfer have no guarded send boundary.
        if release_check.is_some()
            && (!invocation.mounts.is_empty()
                || !matches!(&transport, Transport::RpcFd(mounts) if mounts.is_empty()))
        {
            return Err(Error::PermitDenied);
        }
        let check_active = || {
            if invocation.cancellation.load(Ordering::Acquire) {
                Err(Error::Cancelled)
            } else if Instant::now() >= deadline {
                Err(Error::TimedOut)
            } else {
                Ok(())
            }
        };
        check_active()?;
        let (mut command, launch_nonce) = if let Some((permit, _)) = &inference {
            let program = self
                .program
                .canonicalize()
                .map_err(|_| Error::ConfinementUnavailable)?;
            if !program.is_file() {
                return Err(Error::ConfinementUnavailable);
            }
            permit.verify_program(&program, check_active)?;
            (launch(&program)?, permit.invocation_id().to_owned())
        } else {
            (launch(&self.program)?, nonce()?)
        };
        #[cfg(target_os = "linux")]
        let (namespace, stdout) = match fence {
            Some(path) => {
                let (namespace, stdout) =
                    worker_fence::NamespaceLaunch::prepare(&mut command, &path.marker)
                        .map_err(|_| Error::ConfinementUnavailable)?;
                (Some(namespace), stdout)
            }
            None => (None, std::process::Stdio::null()),
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let stdout = std::process::Stdio::null();
        let hello = Hello {
            protocol: self.protocol.clone(),
            launch_nonce,
        };
        let has_inference = inference.is_some();
        let permit_token = invocation.permit.as_ref().map(|_| nonce()).transpose()?;
        let inference_token = has_inference.then(nonce).transpose()?;
        let mut names = BTreeSet::new();
        let mut artifacts = BTreeMap::new();
        let mut handles = Vec::new();
        if invocation.mounts.len() > MAX_MOUNTS {
            return Err(Error::InvalidDeclaration);
        }
        for mount in invocation.mounts {
            let reference = mount.reference().to_owned();
            if !names.insert(mount.handle.name.clone())
                || artifacts.insert(reference, mount.bytes).is_some()
            {
                return Err(Error::InvalidDeclaration);
            }
            handles.push(mount.handle);
        }
        #[cfg(unix)]
        if let Transport::RpcFd(mounts) = &transport {
            if mounts.len() > MAX_MOUNTS - handles.len() {
                return Err(Error::InvalidDeclaration);
            }
            for (index, mount) in mounts.iter().enumerate() {
                if !names.insert(mount.name().to_owned()) {
                    return Err(Error::InvalidDeclaration);
                }
                check_active()?;
                handles.push(mount.handle(index, check_active)?);
            }
        }
        let call = connector_call(
            invocation.operation,
            invocation.arguments,
            handles,
            permit_token.as_deref(),
            inference_token.as_deref(),
        );
        // Serialize before launch: invalid or oversized input never reaches an agent.
        let mut call_frame = Vec::new();
        let message = match (wait, durable) {
            (None, Some((identity, mode))) => {
                let call = DurableCall {
                    identity: identity.clone(),
                    operation: call.operation,
                    arguments: call.arguments,
                };
                match mode {
                    InvocationMode::Execute => HostMessage::Dispatch(call),
                    InvocationMode::Reconcile => HostMessage::Reconcile(call),
                }
            }
            (Some(identity), None) => HostMessage::SuspendInitiate(SuspendInitiation {
                call,
                host_wait_token: identity.host_wait_token.into(),
                idempotency_key: identity.idempotency_key.into(),
                deadline_anchor_utc_hi_ms: identity.deadline_anchor_utc_hi_ms,
            }),
            (None, None) => HostMessage::Call(call),
            (Some(_), Some(_)) => return Err(Error::InvalidResult),
        };
        write_frame(&mut call_frame, &message)?;

        let (send, receive) = mpsc::sync_channel::<Vec<u8>>(0);
        let abort = AtomicBool::new(false);
        let failure = Mutex::new(None);
        let negotiated = AtomicBool::new(false);
        let write_call = |writer: &mut dyn std::io::Write, frames: &mpsc::Receiver<Vec<u8>>| {
            let call = frames.recv().map_err(|_| Error::Frame)?;
            if let Err(error) = check_active() {
                failure.lock().expect("failure lock").get_or_insert(error);
                abort_exchange(release_check.as_deref(), &abort);
                return Err(Error::Frame);
            }
            write_bytes(writer, &call)
        };
        let mut hello_frame = Vec::new();
        write_frame(&mut hello_frame, &HostMessage::Hello(hello.clone()))?;
        let reader = |stdout: &mut dyn std::io::Read, launcher: Option<u32>| {
            let send = send;
            let result = (|| {
                #[cfg(not(target_os = "linux"))]
                let _ = launcher;
                #[cfg(target_os = "linux")]
                if let Some(namespace) = namespace {
                    let launcher = launcher.ok_or(Error::ConfinementUnavailable)?;
                    namespace.record(launcher, check_active)?;
                }
                let AgentMessage::Hello(offered) = read_frame(stdout)? else {
                    return Err(Error::ProtocolMismatch);
                };
                self.protocol.negotiate(&offered.protocol)?;
                if offered.launch_nonce != hello.launch_nonce {
                    return Err(Error::ProtocolMismatch);
                }
                negotiated.store(true, Ordering::Release);
                check_active()?;
                send.send(call_frame).map_err(|_| Error::Frame)?;

                let mut permit = invocation.permit;
                let mut inference = inference;
                let mut inference_delivered = false;
                let mut artifacts = artifacts;
                for _ in 0..(4 + artifacts.len() + 3 * usize::from(has_inference)) {
                    let message = read_frame(stdout)?;
                    check_active()?;
                    match message {
                        message @ (AgentMessage::Result(_)
                        | AgentMessage::Completed(_)
                        | AgentMessage::SuspendPending) => {
                            let (value, usage) = match message {
                                AgentMessage::Result(value)
                                    if durable.is_none()
                                        && (!has_inference || inference_delivered) =>
                                {
                                    (Some(value), None)
                                }
                                AgentMessage::Completed(outcome)
                                    if durable.is_some_and(|(identity, _)| {
                                        *identity == outcome.identity
                                    }) =>
                                {
                                    (
                                        Some(outcome.result),
                                        outcome.usage.map(|usage| protocol::WatchUsage {
                                            cost_microusd: usage.cost_microusd,
                                            tokens: usage.tokens,
                                        }),
                                    )
                                }
                                AgentMessage::SuspendPending
                                    if wait.is_some() && durable.is_none() && !has_inference =>
                                {
                                    (None, None)
                                }
                                _ => return Err(Error::InvalidResult),
                            };
                            if let Some(value) = &value {
                                operation.validate_result(value)?;
                            }
                            drop(send); // EOF on stdin before asking the agent to exit.
                            if stdout.read(&mut [0]).map_err(|_| Error::Frame)? != 0 {
                                return Err(Error::Frame);
                            }
                            return Ok(value.map(|value| WatchReply {
                                outcome: WatchOutcome::Completed { value },
                                usage,
                            }));
                        }
                        AgentMessage::Error(_) if has_inference || wait.is_some() => {
                            return Err(Error::AgentFailed);
                        }
                        AgentMessage::Error(message) => {
                            return Err(Error::Remote(sanitize(&message)));
                        }
                        AgentMessage::WatchResult(reply)
                            if !has_inference && wait.is_none() && durable.is_none() =>
                        {
                            drop(send);
                            if let WatchOutcome::Completed { value } = &reply.outcome {
                                operation.validate_result(value)?;
                            }
                            if stdout.read(&mut [0]).map_err(|_| Error::Frame)? != 0 {
                                return Err(Error::Frame);
                            }
                            return Ok(Some(reply));
                        }
                        AgentMessage::WatchResult(_) => return Err(Error::InvalidResult),
                        AgentMessage::ConsumePermit(token) => {
                            let reply = if permit_token.as_ref() == Some(&token) {
                                permit.take().map_or(PermitResult::Denied, |permit| {
                                    permit.consume(deadline, invocation.cancellation)
                                })
                            } else {
                                PermitResult::Denied
                            };
                            check_active()?;
                            let mut frame = Vec::new();
                            write_frame(&mut frame, &HostMessage::PermitResult(reply))?;
                            send.send(frame).map_err(|_| Error::Frame)?;
                        }
                        AgentMessage::Inference(call) => {
                            let reply = if inference_token.as_ref() == Some(&call.permit)
                                && inference
                                    .as_ref()
                                    .is_some_and(|(permit, _)| permit.allows(&call.request))
                            {
                                let (permit, transport) = inference.take().expect("matched permit");
                                permit.consume(
                                    &call.request,
                                    transport,
                                    deadline,
                                    invocation.cancellation,
                                )
                            } else {
                                InferenceResult::Denied {}
                            };
                            inference_delivered |= matches!(reply, InferenceResult::Ok { .. });
                            check_active()?;
                            let mut frame = Vec::new();
                            write_frame(&mut frame, &HostMessage::InferenceResult(reply))?;
                            send.send(frame).map_err(|_| Error::Frame)?;
                        }
                        AgentMessage::ReadArtifact(reference) => {
                            let reply = artifacts
                                .remove(&reference)
                                .map_or(ArtifactResult::Denied, ArtifactResult::Ok);
                            let mut frame = Vec::new();
                            write_frame(&mut frame, &HostMessage::ArtifactResult(reply))?;
                            send.send(frame).map_err(|_| Error::Frame)?;
                        }
                        AgentMessage::Hello(_) => return Err(Error::ProtocolMismatch),
                    }
                }
                Err(Error::Frame)
            })();
            match result {
                Ok(value) => Some(value),
                Err(error) => {
                    if error != Error::Frame || negotiated.load(Ordering::Acquire) {
                        failure.lock().expect("failure lock").get_or_insert(error);
                        abort_exchange(release_check.as_deref(), &abort);
                    }
                    None
                }
            }
        };
        let signals = [invocation.cancellation, &abort];
        if let Some(check) = &release_check {
            drop(
                check
                    .acquire(ReleasePoint::Check)
                    .ok_or(Error::PermitDenied)?,
            );
        }
        check_active()?;
        let output = match transport {
            Transport::Pipes => run_supervised_duplex_signals(
                &mut command,
                deadline.saturating_duration_since(Instant::now()),
                ExitPolicy::KillProcessGroup,
                &signals,
                |stdin| {
                    write_bytes(stdin, &hello_frame)?;
                    write_call(stdin, &receive)?;
                    write_remaining(stdin, receive)
                },
                |stdout| reader(stdout, None),
            ),
            #[cfg(unix)]
            Transport::RpcFd(mounts) => {
                command.args(["--rpc-fd", "0"]);
                af_process::run_supervised_socket_with_stdout(
                    &mut command,
                    deadline,
                    ExitPolicy::KillProcessGroup,
                    &signals,
                    stdout,
                    |socket| {
                        if let Some(check) = release_check.as_deref() {
                            let mut first = Some(hello_frame);
                            let mut arguments = true;
                            loop {
                                let hello = first.is_some();
                                let result = match first.take().map_or_else(
                                    || receive.recv_timeout(Duration::from_millis(50)),
                                    Ok,
                                ) {
                                    Ok(frame) => {
                                        // The first queued frame, after the Hello handshake,
                                        // contains the private arguments. Idle waits never
                                        // advance this boundary.
                                        let point = if !hello && arguments {
                                            arguments = false;
                                            ReleasePoint::Harness
                                        } else {
                                            ReleasePoint::Check
                                        };
                                        rpc_fd::write_managed_frame(
                                            socket,
                                            &frame,
                                            &|point| check.acquire(point),
                                            point,
                                            deadline,
                                            &signals,
                                        )
                                    }
                                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                                    Err(mpsc::RecvTimeoutError::Timeout) => check
                                        .acquire(ReleasePoint::Check)
                                        .ok_or(Error::PermitDenied)
                                        .and_then(|_| check_active()),
                                };
                                if let Err(error) = result {
                                    failure.lock().expect("failure lock").get_or_insert(error);
                                    abort_exchange(release_check.as_deref(), &abort);
                                    return Err(Error::Frame);
                                }
                            }
                        }
                        let mut writer = rpc_fd::FrameWriter(socket);
                        write_bytes(&mut writer, &hello_frame)?;
                        write_call(&mut writer, &receive)?;
                        rpc_fd::send_descriptors(socket, &mounts)?;
                        write_remaining(&mut writer, receive)
                    },
                    |socket, pid| {
                        // The supervisor starts this scoped reader only after spawn succeeds,
                        // and joins it before reporting even a timeout or cancellation.
                        if let Some(fence) = fence {
                            fence.spawned.store(true, Ordering::Release);
                        }
                        if release_check.is_some() {
                            reader(
                                &mut rpc_fd::ManagedReader {
                                    socket,
                                    deadline,
                                    signals: &signals,
                                },
                                Some(pid),
                            )
                        } else {
                            reader(socket, Some(pid))
                        }
                    },
                )
            }
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Some(fence) = fence
            && output.is_ok()
        {
            // The macOS connector profile prohibits fork.
            fence.reaped.store(true, Ordering::Release);
        }
        if invocation.cancellation.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if matches!(&output, Err(SupervisedError::TimedOut { .. })) {
            return Err(Error::TimedOut);
        }
        if let Some(error) = failure.into_inner().expect("failure lock") {
            return Err(error);
        }
        let output = output.map_err(|error| match error {
            SupervisedError::Spawn(_) => Error::ConfinementUnavailable,
            SupervisedError::TimedOut { .. } => Error::TimedOut,
            SupervisedError::Cancelled => Error::Cancelled,
            _ => Error::AgentFailed,
        })?;
        if !output.status.success() {
            if !negotiated.load(Ordering::Acquire) {
                return Err(Error::ConfinementUnavailable);
            }
            // Only a complete small capture is eligible for diagnostic redaction.
            if !has_inference
                && wait.is_none()
                && !output.stderr_held
                && output.truncation.stderr.is_none()
                && (1..=4096).contains(&output.stderr.len())
            {
                let diagnostic = sanitize(&String::from_utf8_lossy(&output.stderr));
                if !diagnostic.is_empty() {
                    return Err(Error::AgentDiagnostic(diagnostic));
                }
            }
            return Err(Error::AgentFailed);
        }
        output.input?;
        output.output.ok_or(Error::Frame)
    }
}

#[cfg(unix)]
fn call_result(reply: WatchReply) -> Result<Value, Error> {
    match reply.outcome {
        WatchOutcome::Completed { value } => Ok(value),
        WatchOutcome::ReadFailed {} => Err(Error::Remote("connector read failed".into())),
    }
}

#[cfg(unix)]
fn write_bytes(output: &mut dyn std::io::Write, bytes: &[u8]) -> Result<(), Error> {
    output
        .write_all(bytes)
        .and_then(|()| output.flush())
        .map_err(|_| Error::Frame)
}

#[cfg(unix)]
fn write_remaining(
    output: &mut dyn std::io::Write,
    frames: mpsc::Receiver<Vec<u8>>,
) -> Result<(), Error> {
    for frame in frames {
        write_bytes(output, &frame)?;
    }
    Ok(())
}

#[cfg(unix)]
fn connector_call(
    operation: &str,
    arguments: Value,
    mounts: Vec<MountHandle>,
    permit_token: Option<&str>,
    inference_token: Option<&str>,
) -> Call {
    Call {
        operation: operation.into(),
        arguments,
        mounts,
        permits: permit_token
            .into_iter()
            .chain(inference_token)
            .map(str::to_owned)
            .collect(),
    }
}

#[cfg(unix)]
fn nonce() -> Result<String, Error> {
    let mut bytes = [0; NONCE_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| Error::AgentFailed)?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing to a string succeeds");
    }
    text
}

#[cfg(unix)]
fn sanitize(message: &str) -> String {
    if af_redact::carries_auth_material(message.as_bytes()) {
        af_redact::WITHHELD_LINE.into()
    } else {
        af_redact::bounded_cli_line(message)
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod inference_tests;
