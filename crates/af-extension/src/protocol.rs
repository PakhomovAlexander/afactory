//! Wire types shared by the host and its local agent.
use crate::Error;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::io::{Read, Write};

pub const RPC_VERSION: &str = "afl-ext/rpc@1";
pub const HARNESS_ABI: &str = "afl-harness@1";
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Protocol {
    pub rpc_version: String,
    pub harness_abi_version: String,
    pub harness_schemas_digest: String,
    pub wit_world_digest: String,
}

impl Protocol {
    pub fn rc1(harness_schemas_digest: String, wit_world_digest: String) -> Result<Self, Error> {
        if !valid_digest(&harness_schemas_digest) || !valid_digest(&wit_world_digest) {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            rpc_version: RPC_VERSION.into(),
            harness_abi_version: HARNESS_ABI.into(),
            harness_schemas_digest,
            wit_world_digest,
        })
    }

    pub fn negotiate(&self, offered: &Self) -> Result<(), Error> {
        if self == offered
            && self.rpc_version == RPC_VERSION
            && self.harness_abi_version == HARNESS_ABI
            && valid_digest(&self.harness_schemas_digest)
            && valid_digest(&self.wit_world_digest)
        {
            Ok(())
        } else {
            Err(Error::ProtocolMismatch)
        }
    }
}

pub(crate) fn valid_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && af_redact::is_lower_hex(hex))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub protocol: Protocol,
    pub launch_nonce: String,
}

impl Hello {
    /// Validate a host hello against the agent's own supported identifiers before replying.
    pub fn accept(self, supported: &Protocol) -> Result<Self, Error> {
        supported.negotiate(&self.protocol)?;
        if self.launch_nonce.len() != 64 || !af_redact::is_lower_hex(&self.launch_nonce) {
            return Err(Error::ProtocolMismatch);
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountHandle {
    pub name: String,
    pub digest: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    pub transport: MountTransport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MountTransport {
    UnixScmRightsFd {
        ancillary_index: u32,
        verified_ro: VerifiedReadOnly,
    },
    WinRoMapping {
        mapping_handle_id: String,
        verified_ro: VerifiedReadOnly,
    },
    BrokerArtifactStream {
        artifact_ref: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct VerifiedReadOnly;

impl TryFrom<bool> for VerifiedReadOnly {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        value.then_some(Self).ok_or("verified_ro must be true")
    }
}

impl From<VerifiedReadOnly> for bool {
    fn from(_: VerifiedReadOnly) -> Self {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    Pure,
    ReadOnly,
    Inference,
    SandboxExec,
    CasMutation,
    ReconcilableMutation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
    pub name: String,
    pub args_schema_digest: String,
    pub args_schema: Map<String, Value>,
    pub effect_class: EffectClass,
    pub max_result_bytes: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub operation: String,
    pub arguments: Value,
    pub mounts: Vec<MountHandle>,
    pub permits: Vec<String>,
}

/// Initiation metadata is supplied by the host, outside the workflow arguments.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuspendInitiation {
    pub call: Call,
    pub host_wait_token: String,
    pub idempotency_key: String,
    pub deadline_anchor_utc_hi_ms: i64,
}

/// Identity of the exact invocation durably recorded by the pool worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationIdentity {
    pub idempotency_key: String,
    pub request_digest: String,
}

impl InvocationIdentity {
    pub(crate) fn valid(&self) -> bool {
        (1..=256).contains(&self.idempotency_key.len())
            && self
                .idempotency_key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
            && valid_digest(&self.request_digest)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum InvocationMode {
    Execute,
    Reconcile,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableCall {
    pub identity: InvocationIdentity,
    pub operation: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedUsage {
    pub cost_microusd: u64,
    pub tokens: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableResult {
    pub identity: InvocationIdentity,
    pub result: Value,
    #[serde(deserialize_with = "Option::deserialize")]
    pub usage: Option<ObservedUsage>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum HostMessage {
    #[serde(rename = "hello")]
    Hello(Hello),
    #[serde(rename = "call")]
    Call(Call),
    #[serde(rename = "suspend/initiate")]
    SuspendInitiate(SuspendInitiation),
    #[serde(rename = "afl/connector-dispatch@1")]
    Dispatch(DurableCall),
    #[serde(rename = "afl/connector-reconcile@1")]
    Reconcile(DurableCall),
    #[serde(rename = "permit/result")]
    PermitResult(PermitResult),
    #[serde(rename = "inference/result")]
    InferenceResult(InferenceResult),
    #[serde(rename = "artifact/result")]
    ArtifactResult(ArtifactResult),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum AgentMessage {
    #[serde(rename = "hello")]
    Hello(Hello),
    #[serde(rename = "result")]
    Result(Value),
    #[serde(rename = "suspend/pending")]
    SuspendPending,
    #[serde(rename = "afl/connector-completed@1")]
    Completed(DurableResult),
    #[serde(rename = "error")]
    Error(String),
    #[serde(rename = "watch.result@1")]
    WatchResult(WatchReply),
    #[serde(rename = "req.consume_permit")]
    ConsumePermit(String),
    #[serde(rename = "req.inference")]
    Inference(InferenceCall),
    #[serde(rename = "req.read_artifact")]
    ReadArtifact(String),
}

/// Terminal observation from a local Connector, optionally carrying actual usage.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchReply {
    pub outcome: WatchOutcome,
    pub usage: Option<WatchUsage>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum WatchOutcome {
    Completed { value: Value },
    ReadFailed {},
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchUsage {
    pub cost_microusd: u64,
    pub tokens: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PermitResult {
    Ok(String),
    Denied,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "bytes",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ArtifactResult {
    Ok(Vec<u8>),
    Denied,
}

/// Length-prefixed JSON on an anonymous pipe. The length is a big-endian u32; zero is invalid.
pub fn read_frame<T: DeserializeOwned>(input: &mut dyn Read) -> Result<T, Error> {
    let mut header = [0; 4];
    input.read_exact(&mut header).map_err(|_| Error::Frame)?;
    let len = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_FRAME_BYTES).contains(&len) {
        return Err(Error::Frame);
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).map_err(|_| Error::Frame)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::Frame)
}

pub fn write_frame<T: Serialize>(output: &mut dyn Write, message: &T) -> Result<(), Error> {
    let mut bytes = Vec::new();
    serde_json::to_writer(
        LimitedWriter {
            remaining: MAX_FRAME_BYTES,
            output: &mut bytes,
        },
        message,
    )
    .map_err(|_| Error::Frame)?;
    let length = u32::try_from(bytes.len()).map_err(|_| Error::Frame)?;
    output
        .write_all(&length.to_be_bytes())
        .and_then(|()| output.write_all(&bytes))
        .and_then(|()| output.flush())
        .map_err(|_| Error::Frame)
}

struct LimitedWriter<'a> {
    remaining: usize,
    output: &'a mut Vec<u8>,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("frame limit"))?;
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Input to the one-shot inference callback. The permit is opaque to the harness.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceCall {
    pub permit: String,
    pub request: InferenceRequest,
}

/// The model input surface has no tools, execution options, endpoint or headers.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceRequest {
    pub model: String,
    pub effort: String,
    pub messages: Vec<InferenceMessage>,
    pub max_output_tokens: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceMessage {
    pub role: InferenceRole,
    pub content: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum InferenceResult {
    Ok { response: InferenceResponse },
    Denied {},
    Failed {},
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceResponse {
    pub bytes: Vec<u8>,
    pub usage: InferenceUsage,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InferenceUsage {
    Unknown {},
    Observed {
        input_tokens: u64,
        output_tokens: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frame_limit_and_read_only_mount_discriminants_fail_closed() {
        let oversized = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        assert_eq!(
            read_frame::<Value>(&mut oversized.as_slice()),
            Err(Error::Frame)
        );
        let mut destination = Vec::new();
        assert_eq!(
            write_frame(&mut destination, &"x".repeat(MAX_FRAME_BYTES)),
            Err(Error::Frame)
        );
        assert!(destination.is_empty());

        let mut transport = json!({
            "kind": "unix_scm_rights_fd",
            "ancillary_index": 0,
            "verified_ro": true
        });
        let mount = serde_json::from_value::<MountTransport>(transport.clone()).unwrap();
        assert_eq!(serde_json::to_value(mount).unwrap(), transport);
        transport["verified_ro"] = json!(false);
        assert!(serde_json::from_value::<MountTransport>(transport).is_err());
        assert!(
            serde_json::from_value::<MountTransport>(json!({"kind":"path","path":"/tmp/file"}))
                .is_err()
        );
    }

    #[test]
    fn agents_accept_only_matching_protocols_and_nonce_shapes() {
        let protocol = Protocol::rc1(
            format!("sha256:{}", "a".repeat(64)),
            format!("sha256:{}", "b".repeat(64)),
        )
        .unwrap();
        let hello = Hello {
            protocol: protocol.clone(),
            launch_nonce: "a".repeat(64),
        };
        assert_eq!(hello.clone().accept(&protocol), Ok(hello.clone()));
        let mut wrong = hello.clone();
        wrong.protocol.wit_world_digest = format!("sha256:{}", "f".repeat(64));
        assert_eq!(wrong.accept(&protocol), Err(Error::ProtocolMismatch));
        let mut wrong = hello;
        wrong.launch_nonce = "A".repeat(64);
        assert_eq!(wrong.accept(&protocol), Err(Error::ProtocolMismatch));
    }
}
