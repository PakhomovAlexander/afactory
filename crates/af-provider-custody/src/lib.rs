//! Synchronous shared provider credential custody core scaffold.
//!
//! Exports the [`CustodyBackend`] and [`GrantAuthorityClient`] trait boundaries so Phase 1
//! (`local_vault`) and Phase 2 (`crypto`, `store`, and custody daemons) can develop in parallel
//! across disjoint modules.
//!
//! Workspace invariants enforced on this crate:
//! - `unsafe_code = "forbid"` (inherited from workspace lints)
//! - 100% synchronous core (zero `tokio`, `axum`, `hyper`, `tonic`)
//! - Zero `af-telemetry` dependency edges

use af_contracts::provider_custody::{
    BillingObservationRecord, CallAcceptTicket, CallArmRequest, CheckpointConfirmedRequest,
    ProviderCustodyContractError, RehydrateResultRequest, StoreEpochRecord,
};
use af_provider_api::{
    BillingObservation, CredentialRef, CredentialRefError, CustodyProviderState, ExecutionProfile,
    SharedProviderRefusalV1,
};
use thiserror::Error;

/// Synchronous result type returned by [`CustodyBackend`] and [`GrantAuthorityClient`].
pub type CustodyResult<T> = Result<T, CustodyError>;

/// Errors surfaced across custody backend and grant authority boundaries.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CustodyError {
    /// Deterministic shared-provider refusal carrying exact 11-level precedence.
    #[error("shared provider refused ({}/{}): provider `{}`", .0.code, .0.detail, .0.provider_id)]
    Refused(Box<SharedProviderRefusalV1>),
    /// Wire contract structural or binding validation failed.
    #[error("custody contract violation: {0}")]
    Contract(#[from] ProviderCustodyContractError),
    /// Invalid credential reference URI.
    #[error("invalid credential reference: {0}")]
    InvalidCredentialRef(#[from] CredentialRefError),
    /// Required custody dependency (Etcd, CAS, Custodian quorum, or fencer) is unavailable.
    #[error("custody backend unavailable: {0}")]
    Unavailable(String),
    /// Authenticated RPC or transport failure.
    #[error("custody transport error: {0}")]
    Transport(String),
    /// Unexpected internal custody failure.
    #[error("custody internal error: {0}")]
    Internal(String),
}

impl From<SharedProviderRefusalV1> for CustodyError {
    fn from(refusal: SharedProviderRefusalV1) -> Self {
        Self::Refused(Box::new(refusal))
    }
}

/// Authorized grant decision returned by [`GrantAuthorityClient`] before custody share release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantAuthorization {
    pub grant_id: String,
    pub run_id: String,
    pub provider_id: String,
    pub credential_ref: CredentialRef,
    pub execution_profile: ExecutionProfile,
    pub authorized_budget_ms: u64,
    pub expires_at_utc_ms: u64,
}

/// Synchronous boundary implemented by custody backends (`local_vault` in Phase 1 and the
/// HA threshold custody controller client in Phase 2).
pub trait CustodyBackend: Send + Sync {
    /// Arm and accept one bounded provider call, returning the controller-minted ticket.
    fn arm_call(&self, request: &CallArmRequest) -> CustodyResult<CallAcceptTicket>;

    /// Inspect current custody coordination state for a registered provider.
    fn provider_state(
        &self,
        provider_id: &str,
        credential_ref: &CredentialRef,
    ) -> CustodyResult<CustodyProviderState>;

    /// Record a validated post-cutoff billing observation.
    fn record_billing_observation(&self, record: &BillingObservationRecord) -> CustodyResult<()>;

    /// Read the current fenced store recovery epoch for `(store_id, run_id)`, if present.
    fn store_epoch(&self, store_id: &str, run_id: &str) -> CustodyResult<Option<StoreEpochRecord>>;

    /// Commit `CHECKPOINT_CONFIRMED` for uniform store recovery spool release.
    fn confirm_checkpoint(
        &self,
        request: &CheckpointConfirmedRequest,
    ) -> CustodyResult<StoreEpochRecord>;

    /// Execute `REHYDRATE_RESULT` against the fenced store recovery epoch.
    fn rehydrate_result(&self, request: &RehydrateResultRequest)
    -> CustodyResult<StoreEpochRecord>;
}

/// Synchronous client boundary for verifying canonical Grant Authority and billing qualification
/// before releasing shared vault credentials.
pub trait GrantAuthorityClient: Send + Sync {
    /// Verify that `request.grant_id` authorizes executing `request` under `request.credential_ref`
    /// and `request.execution_profile`.
    fn authorize_call(&self, request: &CallArmRequest) -> CustodyResult<GrantAuthorization>;

    /// Verify that an existing grant remains active and unfenced for `credential_ref`.
    fn verify_grant_active(
        &self,
        grant_id: &str,
        credential_ref: &CredentialRef,
    ) -> CustodyResult<GrantAuthorization>;

    /// Return the current identity-free billing observation and verify qualification for `profile`.
    fn verify_billing_policy(
        &self,
        provider_id: &str,
        credential_ref: &CredentialRef,
        profile: ExecutionProfile,
    ) -> CustodyResult<BillingObservation>;
}

// Compile-time assertions guaranteeing object safety and thread-safety for both trait boundaries.
const _: fn() = || {
    fn assert_backend_object_safe(_: &(dyn CustodyBackend + Send + Sync)) {}
    fn assert_grant_client_object_safe(_: &(dyn GrantAuthorityClient + Send + Sync)) {}
    let _ = assert_backend_object_safe;
    let _ = assert_grant_client_object_safe;
};
