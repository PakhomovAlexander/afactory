//! Public contract for one-shot AFL connectors. The trusted host selects the executable,
//! declares operations, and supplies resource and egress authority.

pub use af_extension::protocol;
pub use af_extension::{ArtifactMount, Error, Invocation, Operation, ReadPermit, schema_digest};
#[cfg(unix)]
pub use af_extension::{UnixMount, receive_descriptors};

use protocol::Protocol;
use serde_json::Value;
use std::path::PathBuf;

/// An executable and its admitted operation table, using the private `--rpc-fd` socket.
pub struct Connector(af_extension::Connector);

impl Connector {
    pub fn new(
        program: PathBuf,
        protocol: Protocol,
        operations: impl IntoIterator<Item = Operation>,
    ) -> Result<Self, Error> {
        Ok(Self(af_extension::Connector::new(
            program, protocol, operations,
        )?))
    }

    pub fn invoke(&self, invocation: Invocation<'_>) -> Result<Value, Error> {
        #[cfg(unix)]
        {
            self.invoke_with_descriptors(invocation, Vec::new())
        }
        #[cfg(not(unix))]
        {
            let _ = (&self.0, invocation);
            Err(Error::ConfinementUnavailable)
        }
    }

    #[cfg(unix)]
    pub fn invoke_with_descriptors(
        &self,
        invocation: Invocation<'_>,
        mounts: Vec<UnixMount>,
    ) -> Result<Value, Error> {
        self.0.invoke_rpc_fd(invocation, mounts)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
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
}
