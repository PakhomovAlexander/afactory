//! Structured error types for `af-controller`.

use af_contracts::controller::ControllerContractError;
use std::path::PathBuf;
use thiserror::Error;

/// Convenience result alias for controller operations.
pub type Result<T> = std::result::Result<T, ControllerError>;

/// Errors returned by controller subsystems.
#[derive(Debug, Error)]
pub enum ControllerError {
    /// A contract schema validation or serialization rule was violated.
    #[error("contract error: {0}")]
    Contract(#[from] ControllerContractError),

    /// A filesystem or OS I/O error occurred.
    #[error("i/o error ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    /// Another active controller instance already holds the single-node state lock.
    #[error("controller lock already held at {path}")]
    LockContention { path: PathBuf },

    /// The controller state directory or lock file failed security/permission validation.
    #[error("unsafe state path {path}: {reason}")]
    UnsafeStatePath { path: PathBuf, reason: String },

    /// The elector no longer holds active leadership for the expected local lock handle.
    #[error("leadership lost (expected handle {expected_handle}, active={active})")]
    LeadershipLost { expected_handle: u64, active: bool },

    /// An invariant or invalid argument error.
    #[error("invalid controller state: {0}")]
    InvalidState(String),
}

impl ControllerError {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}
