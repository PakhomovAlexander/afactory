//! A one-call local AFL connector. The host owns admission, routes and executable selection.

mod broker;
mod confinement;
pub mod protocol;
#[cfg(unix)]
mod rpc_fd;
#[cfg(unix)]
pub use rpc_fd::{UnixMount, receive_descriptors};

use af_process::{ExitPolicy, SupervisedError, run_supervised_duplex_signals};
pub use broker::ReadPermit;
use protocol::{
    AgentMessage, ArtifactResult, Call, EffectClass, Hello, HostMessage, MAX_FRAME_BYTES,
    MountHandle, MountTransport,
};
use protocol::{PermitResult, Protocol, ToolDescriptor, read_frame, write_frame};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

const MAX_MOUNTS: usize = 8;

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
                "@std/agent.run@1 requires a pinned provider harness and a signed inference broker; this connector supports only scoped HTTPS GET permits"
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
}

pub fn schema_digest(schema: &Value) -> Result<String, Error> {
    let mut schema = schema.clone();
    schema.sort_all_objects();
    let bytes = serde_json::to_vec(&schema).map_err(|_| Error::InvalidDeclaration)?;
    Ok(format!("sha256:{}", hex(&Sha256::digest(bytes))))
}

/// A verified in-memory artifact supplied by the host for this call.
pub struct ArtifactMount {
    handle: MountHandle,
    bytes: Vec<u8>,
}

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

pub struct Connector {
    program: PathBuf,
    protocol: Protocol,
    operations: BTreeMap<String, Operation>,
}

enum Transport {
    Pipes,
    #[cfg(unix)]
    RpcFd(Vec<UnixMount>),
}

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
        self.invoke_inner(invocation, Transport::RpcFd(mounts), confinement::command)
    }

    fn invoke_using(
        &self,
        invocation: Invocation<'_>,
        launch: impl FnOnce(&Path) -> Result<Command, Error>,
    ) -> Result<Value, Error> {
        self.invoke_inner(invocation, Transport::Pipes, launch)
    }

    fn invoke_inner(
        &self,
        invocation: Invocation<'_>,
        transport: Transport,
        launch: impl FnOnce(&Path) -> Result<Command, Error>,
    ) -> Result<Value, Error> {
        // A custom subprocess declaration cannot stand in for a built-in provider route.
        if invocation.operation == "@std/agent.run@1" {
            return Err(Error::ProviderTransportUnavailable);
        }
        let operation = self
            .operations
            .get(invocation.operation)
            .ok_or(Error::OperationUnavailable)?;
        let effect = operation.descriptor.effect_class;
        if !matches!(effect, EffectClass::Pure | EffectClass::ReadOnly) {
            return Err(Error::OperationUnavailable);
        }
        if !operation.arguments.is_valid(&invocation.arguments) {
            return Err(Error::InvalidArguments);
        }
        if invocation.permit.as_ref().is_some_and(|permit| {
            effect != EffectClass::ReadOnly
                || !permit.matches(invocation.operation, invocation.resource)
        }) {
            return Err(Error::PermitDenied);
        }
        let deadline = Instant::now()
            .checked_add(invocation.timeout)
            .ok_or(Error::InvalidDeclaration)?;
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
        let mut command = launch(&self.program)?;
        let hello = Hello {
            protocol: self.protocol.clone(),
            launch_nonce: nonce()?,
        };
        let permit_token = invocation.permit.as_ref().map(|_| nonce()).transpose()?;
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
        let call = Call {
            operation: invocation.operation.into(),
            arguments: invocation.arguments,
            mounts: handles,
            permits: permit_token.iter().cloned().collect(),
        };
        // Serialize before launch: invalid or oversized input never reaches an agent.
        let mut call_frame = Vec::new();
        write_frame(&mut call_frame, &HostMessage::Call(call))?;

        let (send, receive) = mpsc::sync_channel::<Vec<u8>>(0);
        let abort = AtomicBool::new(false);
        let failure = Mutex::new(None);
        let negotiated = AtomicBool::new(false);
        let mut hello_frame = Vec::new();
        write_frame(&mut hello_frame, &HostMessage::Hello(hello.clone()))?;
        let reader = |stdout: &mut dyn std::io::Read| {
            let send = send;
            let result = (|| {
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
                let mut artifacts = artifacts;
                for _ in 0..(4 + artifacts.len()) {
                    let message = read_frame(stdout)?;
                    check_active()?;
                    match message {
                        AgentMessage::Result(value) => {
                            drop(send); // EOF on stdin before asking the agent to exit.
                            if serde_json::to_vec(&value)
                                .map_err(|_| Error::InvalidResult)?
                                .len()
                                > operation.descriptor.max_result_bytes
                                || !operation.result.is_valid(&value)
                            {
                                return Err(Error::InvalidResult);
                            }
                            if stdout.read(&mut [0]).map_err(|_| Error::Frame)? != 0 {
                                return Err(Error::Frame);
                            }
                            return Ok(value);
                        }
                        AgentMessage::Error(message) => {
                            return Err(Error::Remote(sanitize(&message)));
                        }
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
                        *failure.lock().expect("single failure writer") = Some(error);
                        abort.store(true, Ordering::Release);
                    }
                    None
                }
            }
        };
        let signals = [invocation.cancellation, &abort];
        let output = match transport {
            Transport::Pipes => run_supervised_duplex_signals(
                &mut command,
                deadline.saturating_duration_since(Instant::now()),
                ExitPolicy::KillProcessGroup,
                &signals,
                |stdin| {
                    write_bytes(stdin, &hello_frame)?;
                    write_remaining(stdin, receive)
                },
                reader,
            ),
            #[cfg(unix)]
            Transport::RpcFd(mounts) => {
                command.args(["--rpc-fd", "0"]);
                af_process::run_supervised_socket(
                    &mut command,
                    deadline,
                    ExitPolicy::KillProcessGroup,
                    &signals,
                    |socket| {
                        write_bytes(socket, &hello_frame)?;
                        let call = receive.recv().map_err(|_| Error::Frame)?;
                        write_bytes(socket, &call)?;
                        rpc_fd::send_descriptors(&*socket, &mounts)?;
                        write_remaining(socket, receive)
                    },
                    |socket| reader(socket),
                )
            }
        };
        if invocation.cancellation.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if matches!(&output, Err(SupervisedError::TimedOut { .. })) {
            return Err(Error::TimedOut);
        }
        if let Some(error) = failure.into_inner().expect("single failure writer") {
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
            if !output.stderr_held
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

fn write_bytes(output: &mut dyn std::io::Write, bytes: &[u8]) -> Result<(), Error> {
    output
        .write_all(bytes)
        .and_then(|()| output.flush())
        .map_err(|_| Error::Frame)
}

fn write_remaining(
    output: &mut dyn std::io::Write,
    frames: mpsc::Receiver<Vec<u8>>,
) -> Result<(), Error> {
    for frame in frames {
        write_bytes(output, &frame)?;
    }
    Ok(())
}

fn nonce() -> Result<String, Error> {
    let mut bytes = [0; 32];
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

fn sanitize(message: &str) -> String {
    if af_redact::carries_auth_material(message.as_bytes()) {
        af_redact::WITHHELD_LINE.into()
    } else {
        af_redact::bounded_cli_line(message)
    }
}

#[cfg(test)]
mod tests;
