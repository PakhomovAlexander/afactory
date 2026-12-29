//! Public contract for one-shot AFL connectors. The trusted host selects the executable,
//! declares operations, and supplies resource and egress authority.

pub mod domain_packs;
pub use af_extension::ext_test_report;
pub use af_extension::protocol;
pub use af_extension::windows_confinement;
#[cfg(target_os = "linux")]
pub use af_extension::worker_namespace_terminated;
pub use af_extension::{
    AppContainerProfile, EXT_TEST_REPORT_SCHEMA, Error, ExtTestReport, JobObjectPolicy,
    LockedTargetKey, LockedTargetResult, Operation, OsPlatform, PlatformTestResult,
    TargetTestStatus, WaitIdentity, WfpBlockAllPolicy, WinMappingAccess, WinRoMapping,
    WindowsSandboxSpec, WorkerFence, schema_digest,
};
#[cfg(unix)]
pub use af_extension::{
    ArtifactMount, ConfinedInvocation, ConfinedOutput, HttpsInference, InferenceBinding,
    InferenceChallenge, InferenceContext, InferenceEndpoint, InferenceGrant, InferencePermit,
    InferenceTransport, InferenceTransportError, Invocation,
    MAX_OVERLAY_STDERR_BYTES as MAX_APPLY_DIAGNOSTIC_BYTES, MAX_STREAM_RESPONSE_BYTES,
    ReadOnlyMount, ReadPermit, ReadWriteMount, UnixMount, bound_diagnostic_utf8,
    diagnostic_has_credential_material, node_prompt, receive_descriptors, recovered_response,
    sanitize_diagnostic_text, screen_overlay_stderr,
};
#[cfg(all(unix, not(test)))]
mod overlay;
#[cfg(all(unix, test))]
mod overlay {
    include!("overlay.rs");

    mod tests;
}
#[cfg(unix)]
pub use overlay::{
    BenchmarkBaseline, BenchmarkInput, BenchmarkTree, CheckProfile, CheckResult, MAX_DIFF,
    MAX_PACK, Overlay, OverlayScope, OverlayTree, PatchApplyError, PatchApplyErrorKind,
};

#[cfg(unix)]
use protocol::Protocol;
#[cfg(unix)]
use serde_json::Value;
#[cfg(unix)]
use std::path::PathBuf;

#[cfg(unix)]
/// An executable and its admitted operation table, using the private `--rpc-fd` socket.
pub struct Connector {
    subprocess: af_extension::Connector,
    overlay: Option<Overlay>,
}

#[cfg(unix)]
impl Connector {
    pub fn new(
        program: PathBuf,
        protocol: Protocol,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        Ok(Self {
            subprocess: af_extension::Connector::new(program, protocol, operations)?,
            overlay: None,
        })
    }

    /// Install an independently admitted local tool table and its resource scope.
    pub fn with_overlay(mut self, overlay: Overlay) -> Self {
        self.overlay = Some(overlay);
        self
    }

    /// Retrieve bytes named by a local overlay result for export to a host artifact store.
    pub fn overlay_artifact(&self, reference: &str) -> Option<Vec<u8>> {
        self.overlay.as_ref()?.artifact(reference)
    }

    pub fn invoke(&self, invocation: Invocation<'_>) -> Result<Value, Error> {
        self.invoke_with_descriptors(invocation, Vec::new())
    }

    /// Invoke an installed subprocess watch. Overlay tools have their own dispatch table.
    pub fn invoke_watch(&self, invocation: Invocation<'_>) -> Result<protocol::WatchReply, Error> {
        self.invoke_watch_with_ro_mounts(invocation, Vec::new())
    }

    pub fn invoke_watch_with_ro_mounts(
        &self,
        invocation: Invocation<'_>,
        ro_mounts: Vec<ReadOnlyMount>,
    ) -> Result<protocol::WatchReply, Error> {
        if overlay::is_local_operation(invocation.operation) {
            return Err(Error::OperationUnavailable);
        }
        self.subprocess
            .invoke_watch_with_ro_mounts(invocation, ro_mounts)
    }

    #[cfg(unix)]
    pub fn initiate_wait(
        &self,
        invocation: Invocation<'_>,
        identity: WaitIdentity<'_>,
    ) -> Result<Option<Value>, Error> {
        if overlay::is_local_operation(invocation.operation) {
            return Err(Error::OperationUnavailable);
        }
        self.subprocess.initiate_wait(invocation, identity)
    }

    pub fn validate_arguments(&self, operation: &str, value: &Value) -> Result<(), Error> {
        self.subprocess.validate_arguments(operation, value)
    }

    /// Check before a launch that the arguments fit the one message that carries a call.
    pub fn check_call_size(&self, operation: &str, arguments: &Value) -> Result<(), Error> {
        self.subprocess.check_call_size(operation, arguments)
    }

    pub fn validate_result(&self, operation: &str, value: &Value) -> Result<(), Error> {
        self.subprocess.validate_result(operation, value)
    }

    /// Call a pinned connector using the pool worker's durable invocation identity.
    #[cfg(unix)]
    pub fn invoke_pooled(
        &self,
        invocation: Invocation<'_>,
        durable: Option<(&protocol::InvocationIdentity, protocol::InvocationMode)>,
        fence: Option<&WorkerFence>,
    ) -> Result<(Value, Option<protocol::ObservedUsage>), Error> {
        if overlay::is_local_operation(invocation.operation) {
            return Err(Error::OperationUnavailable);
        }
        self.subprocess.invoke_pooled(invocation, durable, fence)
    }

    /// Compose a signed inference permit with a trusted host transport over private RPC.
    pub fn invoke_inference(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        permit: InferencePermit,
        transport: &mut dyn InferenceTransport,
    ) -> Result<Value, Error> {
        self.subprocess
            .invoke_inference(invocation, mounts, permit, transport)
    }

    /// Use the same supervised RPC while recording the pool worker's namespace evidence.
    #[cfg(unix)]
    pub fn invoke_inference_fenced(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        permit: InferencePermit,
        transport: &mut dyn InferenceTransport,
        fence: Option<&WorkerFence>,
    ) -> Result<Value, Error> {
        self.subprocess
            .invoke_inference_fenced(invocation, mounts, permit, transport, fence)
    }

    #[cfg(unix)]
    pub fn invoke_with_descriptors(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
    ) -> Result<Value, Error> {
        self.invoke_with_mounts(invocation, mounts, Vec::new(), Vec::new())
    }

    pub fn invoke_with_mounts(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
        ro_mounts: Vec<ReadOnlyMount>,
        rw_mounts: Vec<ReadWriteMount>,
    ) -> Result<Value, Error> {
        if overlay::is_local_operation(invocation.operation) {
            let overlay = self.overlay.as_ref().ok_or(Error::OperationUnavailable)?;
            return overlay.invoke(invocation, mounts);
        }
        self.subprocess
            .invoke_rpc_fd_with_mounts(invocation, mounts, ro_mounts, rw_mounts)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use protocol::{EffectClass, ToolDescriptor};
    use serde_json::json;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[test]
    fn public_connector_refuses_an_operation_absent_from_its_table() {
        let digest = schema_digest(&json!({})).unwrap();
        let protocol = Protocol::rc1(digest.clone(), digest).unwrap();
        let connector = Connector::new("/missing-worker".into(), protocol, []).unwrap();
        assert_eq!(
            connector.invoke(Invocation {
                operation: "fixture.unknown@1",
                arguments: json!({}),
                mounts: vec![],
                resource: None,
                permit: None,
                timeout: Duration::from_secs(2),
                cancellation: &AtomicBool::new(false),
            }),
            Err(Error::OperationUnavailable)
        );
    }

    #[test]
    fn inference_requires_an_independently_authorized_permit() {
        let schema = json!({"type": "object"});
        let digest = schema_digest(&schema).unwrap();
        let protocol = Protocol::rc1(digest.clone(), digest.clone()).unwrap();
        let operation = "fixture.infer@1";
        let declaration = Operation::new(
            ToolDescriptor {
                name: operation.into(),
                args_schema_digest: digest,
                args_schema: schema.as_object().unwrap().clone(),
                effect_class: EffectClass::Inference,
                max_result_bytes: 100,
            },
            &schema,
        )
        .unwrap();
        let connector = Connector::new("/missing-worker".into(), protocol, [declaration]).unwrap();
        assert_eq!(
            connector.invoke(Invocation {
                operation,
                arguments: json!({}),
                mounts: vec![],
                resource: Some("fixture"),
                permit: None,
                timeout: Duration::from_secs(2),
                cancellation: &AtomicBool::new(false),
            }),
            Err(Error::PermitDenied)
        );
    }

    #[test]
    fn public_connector_cannot_route_agent_run_through_a_custom_worker() {
        let schema = json!({"type": "object"});
        let digest = schema_digest(&schema).unwrap();
        let protocol = Protocol::rc1(digest.clone(), digest.clone()).unwrap();
        let operation = "@std/agent.run@1";
        let declaration = Operation::new(
            ToolDescriptor {
                name: operation.into(),
                args_schema_digest: digest,
                args_schema: schema.as_object().unwrap().clone(),
                effect_class: EffectClass::ReadOnly,
                max_result_bytes: 100,
            },
            &schema,
        )
        .unwrap();
        let connector = Connector::new("/missing-worker".into(), protocol, [declaration]).unwrap();
        let error = connector
            .invoke(Invocation {
                operation,
                arguments: json!({}),
                mounts: vec![],
                resource: None,
                permit: None,
                timeout: Duration::from_secs(2),
                cancellation: &AtomicBool::new(false),
            })
            .unwrap_err();
        assert_eq!(error, Error::ProviderTransportUnavailable);
        assert!(error.to_string().contains("signed inference broker"));
    }
}

/// Git's canonical binary patch for a pair of admitted trees or commits.
pub fn canonical_patch_args<'a>(base: &'a str, head: &'a str) -> [&'a str; 26] {
    [
        "-c",
        "core.quotePath=true",
        "-c",
        "core.attributesFile=/dev/null",
        "diff-tree",
        "--no-commit-id",
        "-r",
        "--patch",
        "--binary",
        "--full-index",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--diff-algorithm=myers",
        "--no-indent-heuristic",
        "-U3",
        "--inter-hunk-context=0",
        "--ignore-submodules=none",
        "--submodule=short",
        base,
        head,
        "--",
    ]
}
