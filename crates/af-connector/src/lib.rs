//! Public contract for one-shot AFL connectors. The trusted host selects the executable,
//! declares operations, and supplies resource and egress authority.

pub use af_extension::protocol;
pub use af_extension::{
    ArtifactMount, Error, HttpsInference, InferenceBinding, InferenceChallenge, InferenceContext,
    InferenceEndpoint, InferenceGrant, InferencePermit, InferenceTransport,
    InferenceTransportError, Invocation, Operation, ReadPermit, schema_digest,
};
#[cfg(unix)]
pub use af_extension::{UnixMount, node_prompt, receive_descriptors};
#[cfg(unix)]
mod overlay;
#[cfg(unix)]
pub use overlay::{
    CheckProfile, CheckResult, MAX_DIFF, MAX_PACK, Overlay, OverlayScope, OverlayTree,
};

use protocol::Protocol;
use serde_json::Value;
use std::path::PathBuf;

/// An executable and its admitted operation table, using the private `--rpc-fd` socket.
pub struct Connector {
    subprocess: af_extension::Connector,
    #[cfg(unix)]
    overlay: Option<Overlay>,
}

impl Connector {
    pub fn new(
        program: PathBuf,
        protocol: Protocol,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        Ok(Self {
            subprocess: af_extension::Connector::new(program, protocol, operations)?,
            #[cfg(unix)]
            overlay: None,
        })
    }

    /// Install an independently admitted local tool table and its resource scope.
    #[cfg(unix)]
    pub fn with_overlay(mut self, overlay: Overlay) -> Self {
        self.overlay = Some(overlay);
        self
    }

    /// Retrieve bytes named by a local overlay result for export to a host artifact store.
    #[cfg(unix)]
    pub fn overlay_artifact(&self, reference: &str) -> Option<Vec<u8>> {
        self.overlay.as_ref()?.artifact(reference)
    }

    pub fn invoke(&self, invocation: Invocation<'_>) -> Result<Value, Error> {
        #[cfg(unix)]
        {
            self.invoke_with_descriptors(invocation, Vec::new())
        }
        #[cfg(not(unix))]
        {
            let _ = (&self.subprocess, invocation);
            Err(Error::ConfinementUnavailable)
        }
    }

    /// Invoke an installed subprocess watch. Overlay tools have their own dispatch table.
    #[cfg(unix)]
    pub fn invoke_watch(&self, invocation: Invocation<'_>) -> Result<protocol::WatchReply, Error> {
        if overlay::is_local_operation(invocation.operation) {
            return Err(Error::OperationUnavailable);
        }
        self.subprocess.invoke_watch(invocation)
    }

    pub fn validate_result(&self, operation: &str, value: &Value) -> Result<(), Error> {
        self.subprocess.validate_result(operation, value)
    }

    /// Compose a signed inference permit with a trusted host transport over private RPC.
    #[cfg(unix)]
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

    #[cfg(unix)]
    pub fn invoke_with_descriptors(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
    ) -> Result<Value, Error> {
        if overlay::is_local_operation(invocation.operation) {
            let overlay = self.overlay.as_ref().ok_or(Error::OperationUnavailable)?;
            return overlay.invoke(invocation, mounts);
        }
        self.subprocess.invoke_rpc_fd(invocation, mounts)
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
