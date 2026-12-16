//! Production remote worker HTTP/Unix server (`PoolWorkerServer`) for Stage 4C pool dispatch.
//!
//! Serves:
//! - `GET /v1/worker/status`: live readiness, hardware fingerprint, labels, active lanes, SHM, free disk
//! - `POST /v1/worker/lease`: atomically acquires the worker's own `launch.lock` on its work volume
//!   and reserves lanes, returning an Ed25519-signed `lease_id`
//! - `POST /v1/worker/lease/release`: best-effort early release of an unused lease
//! - `POST /v1/worker/dispatch`: validates active `lease_id` and exact pinned `adapter_digest`,
//!   executes the admitted connector or agent call, durably records the Ed25519-signed result keyed
//!   by `idempotency_key`, releases the lease/lock, and returns the signed response
//! - `GET /v1/worker/reconcile/<idempotency_key>`: returns the durable Ed25519-signed result for
//!   an interrupted dispatch so crashed clients can reconcile without double execution.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::TcpListener,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use af_connector::{Connector, Invocation, protocol::InvocationMode};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use nix::sys::statvfs::statvfs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::pool::{
    DEFAULT_LEASE_TTL_MS, DeadlineSocket, LaunchLock, MANDATORY_MIN_FREE_DISK_BYTES,
    MAX_REMOTE_DISPATCH_RESPONSE_BYTES, Os, PoolError, REMOTE_DISPATCH_REQUEST_SCHEMA,
    REMOTE_DISPATCH_RESPONSE_SCHEMA, REMOTE_LEASE_RELEASE_SCHEMA, REMOTE_LEASE_REQUEST_SCHEMA,
    REMOTE_LEASE_RESPONSE_SCHEMA, RemoteAllowance, RemoteDispatchRequest, RemoteDispatchResponse,
    RemoteLeaseReleaseRequest, RemoteLeaseRequest, RemoteLeaseResponse, RemoteWorkerStatusPayload,
    compute_result_digest, dispatch_result_signing_preimage, encode_signature,
    encode_verifying_key, lease_grant_signing_preimage, local_available_shm_bytes,
    local_host_fingerprint, sha256_hex,
};

const MAX_WORKER_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 16;
const MAX_CONTROL_CONNECTIONS: usize = 2;
const MAX_CONTROL_REQUEST_BYTES: usize = 1024;
const CONTROL_TIMEOUT: Duration = Duration::from_millis(250);
const LEASE_RELEASE_PATH: &str = "/v1/worker/lease/release";
const INVOCATION_SCHEMA: &str = "afl/worker-invocation@1";
const MAX_LEASE_TTL_MS: u64 = 10 * 60 * 1000;

/// A validated result and the usage observed by the adapter, if available.
pub type WorkerOutcome = (Value, Option<RemoteAllowance>);

/// Typed worker call error that can preserve observed usage when a provider call fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCallError {
    pub message: String,
    pub usage: Option<RemoteAllowance>,
}

impl WorkerCallError {
    pub fn observed_usage(message: impl Into<String>, usage: RemoteAllowance) -> Self {
        Self {
            message: message.into(),
            usage: Some(usage),
        }
    }
}

impl std::fmt::Display for WorkerCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for WorkerCallError {
    fn from(message: String) -> Self {
        Self {
            message,
            usage: None,
        }
    }
}

impl From<&str> for WorkerCallError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            usage: None,
        }
    }
}

/// Handler invoked by the worker for an admitted remote operation or agent call.
pub trait WorkerCallHandler: Send + Sync {
    fn execute(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> Result<WorkerOutcome, WorkerCallError>;

    /// Resolve an interrupted operation using the original invocation identity.
    /// An absent outcome gives no permission to execute the operation again.
    fn reconcile(
        &self,
        _request: &RemoteDispatchRequest,
        _cancellation: &AtomicBool,
    ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
        Ok(None)
    }

    fn execute_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        _fence: &af_connector::WorkerFence,
    ) -> Result<WorkerOutcome, WorkerCallError> {
        self.execute(request, cancellation)
    }

    fn reconcile_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        _fence: &af_connector::WorkerFence,
    ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
        self.reconcile(request, cancellation)
    }

    /// Lookup only, with the old execution fence still in place. Implementations may only
    /// retrieve an authenticated pre-existing completion from the pinned authority here.
    fn lookup_after_unconfirmed_exit(
        &self,
        _request: &RemoteDispatchRequest,
        _cancellation: &AtomicBool,
    ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
        Ok(None)
    }
}

/// Closure-backed worker handler.
pub struct FnWorkerHandler<F>(pub F);

impl<F> WorkerCallHandler for FnWorkerHandler<F>
where
    F: Fn(&RemoteDispatchRequest, &AtomicBool) -> Result<WorkerOutcome, String> + Send + Sync,
{
    fn execute(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> Result<WorkerOutcome, WorkerCallError> {
        (self.0)(request, cancellation).map_err(WorkerCallError::from)
    }
}

/// Production handler backed by a host-registered connector.
pub struct ConnectorWorkerHandler {
    connector: Connector,
    pure: bool,
    ceiling: RemoteAllowance,
}

impl ConnectorWorkerHandler {
    pub fn new(connector: Connector, pure: bool, ceiling: RemoteAllowance) -> Self {
        Self {
            connector,
            pure,
            ceiling,
        }
    }
}

impl WorkerCallHandler for ConnectorWorkerHandler {
    fn execute(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, None)
            .map_err(WorkerCallError::from)
    }

    fn reconcile(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
    ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
        self.recover(request, cancellation, None)
            .map_err(WorkerCallError::from)
    }

    fn execute_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> Result<WorkerOutcome, WorkerCallError> {
        self.invoke(request, cancellation, InvocationMode::Execute, Some(fence))
            .map_err(WorkerCallError::from)
    }

    fn reconcile_fenced(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: &af_connector::WorkerFence,
    ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
        self.recover(request, cancellation, Some(fence))
            .map_err(WorkerCallError::from)
    }
}

impl ConnectorWorkerHandler {
    fn recover(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        fence: Option<&af_connector::WorkerFence>,
    ) -> Result<Option<WorkerOutcome>, String> {
        let mode = if self.pure {
            InvocationMode::Execute
        } else {
            InvocationMode::Reconcile
        };
        self.invoke(request, cancellation, mode, fence).map(Some)
    }

    fn invoke(
        &self,
        request: &RemoteDispatchRequest,
        cancellation: &AtomicBool,
        mode: InvocationMode,
        fence: Option<&af_connector::WorkerFence>,
    ) -> Result<WorkerOutcome, String> {
        if request.ceiling != Some(self.ceiling) {
            return Err("request differs from the pinned connector allowance".into());
        }
        let invocation = Invocation {
            operation: &request.operation,
            arguments: request.arguments.clone(),
            mounts: Vec::new(),
            resource: None,
            permit: None,
            timeout: Duration::from_millis(request.timeout_ms),
            cancellation,
        };
        let identity = (!self.pure)
            .then(|| request.invocation_identity())
            .transpose()?;
        let durable = identity.as_ref().map(|identity| (identity, mode));
        self.connector
            .invoke_pooled(invocation, durable, fence)
            .map(|(value, usage)| {
                (
                    value,
                    usage.map(|usage| RemoteAllowance {
                        cost_microusd: usage.cost_microusd,
                        tokens: usage.tokens,
                    }),
                )
            })
            .map_err(|error| error.to_string())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InvocationRecord {
    schema: String,
    request: RemoteDispatchRequest,
    floor: u64,
    response: Option<RemoteDispatchResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HandlerKey {
    operation: String,
    provider: Option<String>,
}

struct RegisteredHandler<'a> {
    adapter_digest: String,
    handler: Arc<dyn WorkerCallHandler + 'a>,
}

struct ActiveLease {
    lease_id: String,
    pool_id: String,
    required_lanes: u32,
    floor: u64,
    expires_at: Instant,
    launch_lock: Arc<LaunchLock>,
    cancellation: Option<Arc<AtomicBool>>,
}

struct WorkerState {
    active_lease: Option<ActiveLease>,
    active_lanes: u32,
}

impl WorkerState {
    fn reap_expired(&mut self) {
        if let Some(lease) = &self.active_lease
            && lease.cancellation.is_none()
            && Instant::now() >= lease.expires_at
        {
            self.active_lanes = self.active_lanes.saturating_sub(lease.required_lanes);
            self.active_lease = None;
        }
    }
}

/// Configuration for [`PoolWorkerServer`].
pub struct PoolWorkerConfig {
    pub work_dir: PathBuf,
    pub worker_fingerprint: Option<String>,
    pub placement_labels: BTreeSet<String>,
    pub max_lanes: u32,
    pub available_shm_bytes: Option<u64>,
    pub free_disk_bytes_override: Option<u64>,
    pub signing_key: SigningKey,
}

/// Production remote pool worker server holding the authoritative `launch.lock`
/// on its own work volume and a durable Ed25519-signed idempotency store.
pub struct PoolWorkerServer<'a> {
    work_dir: PathBuf,
    idempotency_dir: PathBuf,
    worker_fingerprint: String,
    placement_labels: BTreeSet<String>,
    max_lanes: u32,
    available_shm_bytes: u64,
    free_disk_bytes_override: Option<u64>,
    ready: Arc<AtomicBool>,
    not_ready_reason: Arc<Mutex<Option<String>>>,
    signing_key: SigningKey,
    handlers: Mutex<BTreeMap<HandlerKey, RegisteredHandler<'a>>>,
    state: Mutex<WorkerState>,
}

impl<'a> PoolWorkerServer<'a> {
    pub fn new(config: PoolWorkerConfig) -> Result<Self, PoolError> {
        if !config.work_dir.is_absolute() {
            return Err(PoolError::ProbeIo {
                pool: "worker".into(),
                detail: "worker work_dir must be an absolute path".into(),
            });
        }
        let metadata = fs::metadata(&config.work_dir).map_err(|error| PoolError::ProbeIo {
            pool: "worker".into(),
            detail: format!("worker work_dir unavailable: {error}"),
        })?;
        if !metadata.is_dir() {
            return Err(PoolError::ProbeIo {
                pool: "worker".into(),
                detail: "worker work_dir is not a directory".into(),
            });
        }
        if config.max_lanes == 0 {
            return Err(PoolError::InvalidConfig(
                "worker max_lanes must be positive".into(),
            ));
        }
        let worker_fingerprint = match config.worker_fingerprint {
            Some(fp) if !fp.is_empty() => fp,
            Some(_) => {
                return Err(PoolError::InvalidConfig(
                    "worker_fingerprint must be non-empty".into(),
                ));
            }
            None => local_host_fingerprint("worker")?,
        };
        let available_shm_bytes = match config.available_shm_bytes {
            Some(bytes) => bytes,
            None => local_available_shm_bytes("worker")?,
        };
        let idempotency_dir = config.work_dir.join("idempotency");
        match fs::DirBuilder::new().mode(0o700).create(&idempotency_dir) {
            Ok(()) => File::open(&config.work_dir)
                .and_then(|dir| dir.sync_all())
                .map_err(worker_io)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(worker_io(error)),
        }
        let metadata = fs::symlink_metadata(&idempotency_dir).map_err(worker_io)?;
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(PoolError::InvalidConfig(
                "worker invocation directory must be private and service-owned".into(),
            ));
        }
        Ok(Self {
            work_dir: config.work_dir,
            idempotency_dir,
            worker_fingerprint,
            placement_labels: config.placement_labels,
            max_lanes: config.max_lanes,
            available_shm_bytes,
            free_disk_bytes_override: config.free_disk_bytes_override,
            ready: Arc::new(AtomicBool::new(false)),
            not_ready_reason: Arc::new(Mutex::new(None)),
            signing_key: config.signing_key,
            handlers: Mutex::new(BTreeMap::new()),
            state: Mutex::new(WorkerState {
                active_lease: None,
                active_lanes: 0,
            }),
        })
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    pub fn verifying_key_base64(&self) -> String {
        encode_verifying_key(&self.verifying_key())
    }

    pub fn worker_fingerprint(&self) -> &str {
        &self.worker_fingerprint
    }

    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    pub fn set_ready(&self, ready: bool, reason: Option<String>) {
        self.ready.store(ready, Ordering::Release);
        if let Ok(mut guard) = self.not_ready_reason.lock() {
            *guard = reason;
        }
    }

    /// Register a pinned connector operation handler with its exact `adapter_digest`.
    pub fn register_connector(
        &self,
        operation: impl Into<String>,
        adapter_digest: impl Into<String>,
        handler: Arc<dyn WorkerCallHandler + 'a>,
    ) {
        if let Ok(mut map) = self.handlers.lock() {
            map.insert(
                HandlerKey {
                    operation: operation.into(),
                    provider: None,
                },
                RegisteredHandler {
                    adapter_digest: adapter_digest.into(),
                    handler,
                },
            );
        }
    }

    /// Register a pinned agent/provider handler with its exact `adapter_digest`.
    pub fn register_provider(
        &self,
        operation: impl Into<String>,
        provider: impl Into<String>,
        adapter_digest: impl Into<String>,
        handler: Arc<dyn WorkerCallHandler + 'a>,
    ) {
        if let Ok(mut map) = self.handlers.lock() {
            map.insert(
                HandlerKey {
                    operation: operation.into(),
                    provider: Some(provider.into()),
                },
                RegisteredHandler {
                    adapter_digest: adapter_digest.into(),
                    handler,
                },
            );
        }
    }

    fn free_disk_bytes(&self) -> Result<u64, PoolError> {
        if let Some(override_bytes) = self.free_disk_bytes_override {
            return Ok(override_bytes);
        }
        let stats = statvfs(&self.work_dir).map_err(|error| PoolError::ProbeIo {
            pool: "worker".into(),
            detail: format!("cannot statvfs worker work_dir: {error}"),
        })?;
        #[allow(clippy::unnecessary_cast)]
        Ok((stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64))
    }

    pub fn status_payload(&self) -> Result<RemoteWorkerStatusPayload, PoolError> {
        let active_lanes = {
            let mut state = self.state.lock().map_err(|_| PoolError::ProbeIo {
                pool: "worker".into(),
                detail: "worker state lock poisoned".into(),
            })?;
            state.reap_expired();
            state.active_lanes
        };
        let reason = self
            .not_ready_reason
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        Ok(RemoteWorkerStatusPayload {
            ready: self.ready.load(Ordering::Acquire),
            reason,
            os: Os::current(),
            worker_fingerprint: self.worker_fingerprint.clone(),
            placement_labels: self.placement_labels.clone(),
            active_lanes,
            available_shm_bytes: self.available_shm_bytes,
            free_disk_bytes: self.free_disk_bytes()?,
        })
    }

    /// Serve incoming connections on a bound TCP listener until shutdown.
    pub fn serve_tcp(&self, listener: TcpListener, shutdown: &AtomicBool) -> Result<(), PoolError> {
        listener.set_nonblocking(true).map_err(worker_io)?;
        self.serve(shutdown, || {
            let (stream, _) = listener.accept()?;
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            Ok(stream)
        })
    }

    /// Serve incoming connections on a bound Unix socket listener until shutdown.
    pub fn serve_unix(
        &self,
        listener: UnixListener,
        shutdown: &AtomicBool,
    ) -> Result<(), PoolError> {
        listener.set_nonblocking(true).map_err(worker_io)?;
        self.serve(shutdown, || {
            let (stream, _) = listener.accept()?;
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
            Ok(stream)
        })
    }

    fn serve<S: DeadlineSocket + Send>(
        &self,
        shutdown: &AtomicBool,
        accept: impl Fn() -> io::Result<S>,
    ) -> Result<(), PoolError> {
        std::thread::scope(|scope| {
            let mut connections = Vec::new();
            let mut control_connections = Vec::new();
            while !shutdown.load(Ordering::Acquire) {
                connections
                    .retain(|thread: &std::thread::ScopedJoinHandle<'_, ()>| !thread.is_finished());
                control_connections
                    .retain(|thread: &std::thread::ScopedJoinHandle<'_, ()>| !thread.is_finished());
                match accept() {
                    Ok(mut stream) if connections.len() < MAX_CONNECTIONS => {
                        connections.push(scope.spawn(move || {
                            let _ = self.handle_stream(&mut stream);
                        }));
                    }
                    Ok(stream) if control_connections.len() < MAX_CONTROL_CONNECTIONS => {
                        let deadline = Instant::now() + CONTROL_TIMEOUT;
                        control_connections.push(scope.spawn(move || {
                            let _ = self.handle_control_stream(stream, deadline);
                        }));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => return Err(worker_io(err)),
                }
            }
            Ok(())
        })
    }

    fn handle_control_stream(
        &self,
        mut stream: impl DeadlineSocket,
        deadline: Instant,
    ) -> io::Result<()> {
        let request = read_http_request(&mut stream, MAX_CONTROL_REQUEST_BYTES, |stream| {
            set_control_timeout(stream, deadline)
        });
        let (status, reason, payload) = match request {
            Ok((method, path, body)) if method == "POST" && path == LEASE_RELEASE_PATH => {
                self.handle_lease_release(&body)
            }
            _ => (
                503,
                "Service Unavailable",
                json!({ "error": "ordinary worker connections are full" }),
            ),
        };
        set_control_timeout(&stream, deadline)?;
        write_json_response(&mut stream, status, reason, &payload)
    }

    /// Handle a single HTTP/1.1 request over any `Read + Write` stream.
    /// Returns the `"METHOD /path"` route string handled.
    pub fn handle_stream<S: Read + Write>(&self, stream: &mut S) -> Result<String, PoolError> {
        let (method, path, body) = match read_http_request(stream, MAX_WORKER_REQUEST_BYTES, |_| {
            Ok(())
        }) {
            Ok(req) => req,
            Err(msg) => {
                let _ = write_json_response(stream, 400, "Bad Request", &json!({ "error": msg }));
                return Err(PoolError::ProbeIo {
                    pool: "worker".into(),
                    detail: msg,
                });
            }
        };
        let route = format!("{method} {path}");
        let (status, reason, payload) = match (method.as_str(), path.as_str()) {
            ("GET", "/v1/worker/status") => self.handle_status(),
            ("POST", "/v1/worker/lease") => self.handle_lease(&body),
            ("POST", LEASE_RELEASE_PATH) => self.handle_lease_release(&body),
            ("POST", "/v1/worker/dispatch") => self.handle_dispatch(&body),
            ("GET", p) if p.starts_with("/v1/worker/reconcile/") => {
                let key = &p["/v1/worker/reconcile/".len()..];
                self.handle_reconcile(key)
            }
            _ => (404, "Not Found", json!({ "error": "unknown worker route" })),
        };
        write_json_response(stream, status, reason, &payload).map_err(|error| {
            PoolError::ProbeIo {
                pool: "worker".into(),
                detail: format!("failed writing worker response: {error}"),
            }
        })?;
        Ok(route)
    }

    fn handle_status(&self) -> (u16, &'static str, Value) {
        match self.status_payload() {
            Ok(payload) => match serde_json::to_value(payload) {
                Ok(val) => (200, "OK", val),
                Err(err) => (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                ),
            },
            Err(err) => (
                500,
                "Internal Server Error",
                json!({ "error": err.to_string() }),
            ),
        }
    }

    fn handle_lease(&self, body: &[u8]) -> (u16, &'static str, Value) {
        let req: RemoteLeaseRequest = match serde_json::from_slice(body) {
            Ok(req) => req,
            Err(err) => {
                return (
                    400,
                    "Bad Request",
                    json!({ "error": format!("invalid lease request: {err}") }),
                );
            }
        };
        if req.schema != REMOTE_LEASE_REQUEST_SCHEMA {
            return (
                400,
                "Bad Request",
                json!({ "error": format!("unexpected lease schema `{}`", req.schema) }),
            );
        }
        if req.worker_fingerprint != self.worker_fingerprint {
            return (
                409,
                "Conflict",
                json!({ "error": "worker_fingerprint mismatch" }),
            );
        }
        if !self.ready.load(Ordering::Acquire) {
            let reason = self
                .not_ready_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "worker not ready".into());
            return (503, "Service Unavailable", json!({ "error": reason }));
        }
        let free_disk = match self.free_disk_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let floor = req.min_free_disk_bytes.max(MANDATORY_MIN_FREE_DISK_BYTES);
        if free_disk < floor {
            return (
                507,
                "Insufficient Storage",
                json!({ "error": format!("free disk {free_disk} < floor {floor}") }),
            );
        }
        if req.required_shm_bytes > self.available_shm_bytes {
            return (
                503,
                "Service Unavailable",
                json!({ "error": "insufficient shared memory" }),
            );
        }

        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": "worker state lock poisoned" }),
                );
            }
        };
        state.reap_expired();
        if state.active_lease.is_some() {
            return (
                409,
                "Conflict",
                json!({ "error": "worker launch.lock is already held" }),
            );
        }
        if req.required_lanes == 0
            || state
                .active_lanes
                .checked_add(req.required_lanes)
                .is_none_or(|lanes| lanes > self.max_lanes)
        {
            return (
                409,
                "Conflict",
                json!({ "error": "worker lane capacity exhausted" }),
            );
        }
        let launch_lock = match LaunchLock::try_acquire(&self.work_dir, &req.pool_id) {
            Ok(lock) => lock,
            Err(
                error
                @ (PoolError::LaunchLockBusy { .. } | PoolError::UnconfirmedWorkerExit { .. }),
            ) => {
                return (409, "Conflict", json!({ "error": error.to_string() }));
            }
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };

        let lease_id = match generate_lease_id() {
            Ok(id) => id,
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let ttl_ms = if req.ttl_ms == 0 {
            DEFAULT_LEASE_TTL_MS
        } else {
            req.ttl_ms.min(MAX_LEASE_TTL_MS)
        };
        let preimage = match lease_grant_signing_preimage(
            &lease_id,
            &req.pool_id,
            &self.worker_fingerprint,
            req.required_lanes,
            ttl_ms,
        ) {
            Ok(bytes) => bytes,
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let signature = encode_signature(&self.signing_key.sign(&preimage));

        state.active_lanes += req.required_lanes;
        state.active_lease = Some(ActiveLease {
            lease_id: lease_id.clone(),
            pool_id: req.pool_id.clone(),
            required_lanes: req.required_lanes,
            floor,
            expires_at: Instant::now() + Duration::from_millis(ttl_ms),
            launch_lock: Arc::new(launch_lock),
            cancellation: None,
        });

        let response = RemoteLeaseResponse {
            schema: REMOTE_LEASE_RESPONSE_SCHEMA.into(),
            lease_id,
            pool_id: req.pool_id,
            worker_fingerprint: self.worker_fingerprint.clone(),
            required_lanes: req.required_lanes,
            expires_in_ms: ttl_ms,
            signature,
        };
        match serde_json::to_value(response) {
            Ok(val) => (200, "OK", val),
            Err(err) => (
                500,
                "Internal Server Error",
                json!({ "error": err.to_string() }),
            ),
        }
    }

    fn handle_lease_release(&self, body: &[u8]) -> (u16, &'static str, Value) {
        let req: RemoteLeaseReleaseRequest = match serde_json::from_slice(body) {
            Ok(req) => req,
            Err(err) => {
                return (
                    400,
                    "Bad Request",
                    json!({ "error": format!("invalid lease release request: {err}") }),
                );
            }
        };
        if req.schema != REMOTE_LEASE_RELEASE_SCHEMA {
            return (
                400,
                "Bad Request",
                json!({ "error": "unexpected lease release schema" }),
            );
        }
        let Ok(mut state) = self.state.lock() else {
            return internal("worker state lock poisoned");
        };
        if let Some(active) = &state.active_lease {
            if active.lease_id != req.lease_id {
                return (403, "Forbidden", json!({ "error": "lease_id mismatch" }));
            }
            if let Some(cancellation) = &active.cancellation {
                cancellation.store(true, Ordering::Release);
                return (202, "Accepted", json!({ "released": false }));
            }
            state.active_lanes = 0;
            state.active_lease = None;
        }
        (200, "OK", json!({ "released": true }))
    }

    fn release_lease(&self, lease_id: &str) {
        if let Ok(mut state) = self.state.lock()
            && let Some(active) = &state.active_lease
            && active.lease_id == lease_id
        {
            state.active_lanes = state.active_lanes.saturating_sub(active.required_lanes);
            state.active_lease = None;
        }
    }

    fn handle_dispatch(&self, body: &[u8]) -> (u16, &'static str, Value) {
        let req: RemoteDispatchRequest = match serde_json::from_slice(body) {
            Ok(req) => req,
            Err(err) => {
                return (
                    400,
                    "Bad Request",
                    json!({ "error": format!("invalid dispatch request: {err}") }),
                );
            }
        };
        if req.schema != REMOTE_DISPATCH_REQUEST_SCHEMA {
            return (
                400,
                "Bad Request",
                json!({ "error": format!("unexpected dispatch schema `{}`", req.schema) }),
            );
        }
        if req.worker_fingerprint != self.worker_fingerprint {
            return (
                409,
                "Conflict",
                json!({ "error": "worker_fingerprint mismatch" }),
            );
        }
        if req.timeout_ms == 0 {
            return (
                400,
                "Bad Request",
                json!({ "error": "dispatch timeout outside worker bounds" }),
            );
        }
        if req.idempotency_key.is_empty() || req.lease_id.is_empty() {
            return (
                400,
                "Bad Request",
                json!({ "error": "lease_id and idempotency_key must be non-empty" }),
            );
        }

        if !self.ready.load(Ordering::Acquire) {
            return (
                503,
                "Service Unavailable",
                json!({ "error": "worker not ready" }),
            );
        }
        let cancellation = Arc::new(AtomicBool::new(false));
        let (floor, launch_lock) = {
            let mut state = match self.state.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    return (
                        500,
                        "Internal Server Error",
                        json!({ "error": "worker state lock poisoned" }),
                    );
                }
            };
            state.reap_expired();
            let Some(lease) = state.active_lease.as_mut().filter(|lease| {
                lease.lease_id == req.lease_id
                    && lease.pool_id == req.pool_id
                    && lease.cancellation.is_none()
            }) else {
                return (
                    403,
                    "Forbidden",
                    json!({ "error": "missing, expired, mismatched, or already dispatched lease" }),
                );
            };
            lease.cancellation = Some(Arc::clone(&cancellation));
            (lease.floor, Arc::clone(&lease.launch_lock))
        };

        // Always release the lease on exit from dispatch!
        struct LeaseReleaseGuard<'a, 'handler> {
            server: &'a PoolWorkerServer<'handler>,
            lease_id: String,
        }
        impl Drop for LeaseReleaseGuard<'_, '_> {
            fn drop(&mut self) {
                self.server.release_lease(&self.lease_id);
            }
        }
        let _lease_guard = LeaseReleaseGuard {
            server: self,
            lease_id: req.lease_id.clone(),
        };

        match self.free_disk_bytes() {
            Ok(bytes) if bytes >= floor => {}
            Ok(bytes) => {
                return (
                    507,
                    "Insufficient Storage",
                    json!({ "error": format!("free disk {bytes} < floor {floor}") }),
                );
            }
            Err(error) => return internal(error),
        }
        let mut req = req;
        req.lease_id.clear();
        match self.load_invocation(&req.idempotency_key) {
            Ok(Some(record)) => {
                let mut original = record.request.clone();
                original.timeout_ms = req.timeout_ms;
                if original != req {
                    return (
                        409,
                        "Conflict",
                        json!({ "error": "idempotency key bound to another invocation" }),
                    );
                }
                self.reconcile_invocation(record, &cancellation, &launch_lock, false)
            }
            Ok(None) => {
                let Some(handler) = self.handler(&req) else {
                    return (
                        403,
                        "Forbidden",
                        json!({ "error": "operation or pinned adapter digest is not registered" }),
                    );
                };
                let record = InvocationRecord {
                    schema: INVOCATION_SCHEMA.into(),
                    request: req,
                    floor,
                    response: None,
                };
                if let Err(error) = self.store_invocation(&record) {
                    return internal(error);
                }
                match launch_lock.run_worker_call_preserving_outcome(|fence| {
                    handler.execute_fenced(&record.request, &cancellation, fence)
                }) {
                    Ok(Ok(outcome)) => self.complete_invocation(record, outcome),
                    Ok(Err(WorkerCallError {
                        message,
                        usage: Some(usage),
                    })) => self.fail_invocation_with_usage(record, message, usage),
                    Ok(Err(error)) => internal(error),
                    Err((error, Some(outcome))) => {
                        if let Some(usage) = observed_usage_from_execute(&outcome) {
                            let _ =
                                self.fail_invocation_with_usage(record, error.to_string(), usage);
                        }
                        internal(error)
                    }
                    Err((error, None)) => internal(error),
                }
            }
            Err(error) => internal(error),
        }
    }

    fn handler(&self, req: &RemoteDispatchRequest) -> Option<Arc<dyn WorkerCallHandler + 'a>> {
        let handlers = self.handlers.lock().ok()?;
        let key = HandlerKey {
            operation: req.operation.clone(),
            provider: req.provider.clone(),
        };
        let registration = handlers.get(&key)?;
        (registration.adapter_digest == req.adapter_digest)
            .then(|| Arc::clone(&registration.handler))
    }

    fn reconcile_invocation(
        &self,
        record: InvocationRecord,
        cancellation: &AtomicBool,
        launch_lock: &LaunchLock,
        execution_fenced: bool,
    ) -> (u16, &'static str, Value) {
        if let Some(response) = record.response {
            return (200, "OK", json!(response));
        }
        match self.free_disk_bytes() {
            Ok(bytes) if bytes >= record.floor => {}
            Ok(_) => {
                return (
                    507,
                    "Insufficient Storage",
                    json!({ "error": "worker disk floor refused reconciliation" }),
                );
            }
            Err(error) => return internal(error),
        }
        let Some(handler) = self.handler(&record.request) else {
            return (
                202,
                "Accepted",
                json!({ "error": "original adapter is unavailable" }),
            );
        };
        let lookup = if execution_fenced {
            Ok(handler.lookup_after_unconfirmed_exit(&record.request, cancellation))
        } else {
            launch_lock.run_worker_call_preserving_outcome(|fence| {
                handler.reconcile_fenced(&record.request, cancellation, fence)
            })
        };
        match lookup {
            Ok(Ok(Some(outcome))) => self.complete_invocation(record, outcome),
            Ok(Ok(None)) => (
                202,
                "Accepted",
                json!({ "error": "invocation outcome unknown" }),
            ),
            Ok(Err(WorkerCallError {
                message,
                usage: Some(usage),
            })) => self.fail_invocation_with_usage(record, message, usage),
            Ok(Err(_)) => (
                202,
                "Accepted",
                json!({ "error": "original adapter could not confirm the invocation outcome" }),
            ),
            Err((error, Some(outcome))) => {
                if let Some(usage) = observed_usage_from_reconcile(&outcome) {
                    let _ = self.fail_invocation_with_usage(record, error.to_string(), usage);
                }
                internal(error)
            }
            Err((error, None)) => internal(error),
        }
    }

    fn complete_invocation(
        &self,
        record: InvocationRecord,
        (result, usage): WorkerOutcome,
    ) -> (u16, &'static str, Value) {
        if let Some((usage, ceiling)) = usage.zip(record.request.ceiling)
            && (usage.tokens > ceiling.tokens || usage.cost_microusd > ceiling.cost_microusd)
        {
            return self.fail_invocation_with_usage(
                record,
                "worker result exceeds pinned allowance".into(),
                usage,
            );
        }
        self.persist_signed_response(record, result, usage, None)
    }

    fn fail_invocation_with_usage(
        &self,
        record: InvocationRecord,
        error: String,
        usage: RemoteAllowance,
    ) -> (u16, &'static str, Value) {
        self.persist_signed_response(record, Value::Null, Some(usage), Some(error))
    }

    fn persist_signed_response(
        &self,
        mut record: InvocationRecord,
        result: Value,
        usage: Option<RemoteAllowance>,
        failed_error: Option<String>,
    ) -> (u16, &'static str, Value) {
        let req = &record.request;
        let result_digest = match compute_result_digest(&result, &req.pool_id) {
            Ok(digest) => digest,
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let preimage = match dispatch_result_signing_preimage(
            &self.worker_fingerprint,
            &req.adapter_digest,
            &req.idempotency_key,
            &result_digest,
            usage,
            failed_error.as_deref(),
        ) {
            Ok(bytes) => bytes,
            Err(err) => {
                return (
                    500,
                    "Internal Server Error",
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let signature = encode_signature(&self.signing_key.sign(&preimage));
        let response = RemoteDispatchResponse {
            schema: REMOTE_DISPATCH_RESPONSE_SCHEMA.into(),
            worker_fingerprint: self.worker_fingerprint.clone(),
            adapter_digest: req.adapter_digest.clone(),
            idempotency_key: req.idempotency_key.clone(),
            result_digest,
            result,
            usage,
            failed_error,
            signature,
        };

        let payload = json!(&response);
        record.response = Some(response);
        match self.store_invocation(&record) {
            Ok(()) => (200, "OK", payload),
            Err(error) => internal(error),
        }
    }

    fn handle_reconcile(&self, raw_key: &str) -> (u16, &'static str, Value) {
        let key = percent_decode(raw_key);
        match self.load_invocation(&key) {
            Ok(Some(InvocationRecord {
                response: Some(response),
                ..
            })) => (200, "OK", json!(response)),
            Ok(Some(record)) => {
                if !self.ready.load(Ordering::Acquire) {
                    return (
                        503,
                        "Service Unavailable",
                        json!({ "error": "worker not ready" }),
                    );
                }
                let (lock, execution_fenced) =
                    match LaunchLock::acquire_for_lookup(&self.work_dir, &record.request.pool_id) {
                        Ok(lock) => lock,
                        Err(PoolError::LaunchLockBusy { .. }) => {
                            return (202, "Accepted", json!({ "error": "worker busy" }));
                        }
                        Err(error) => return internal(error),
                    };
                // Re-read under the same lock used by execution and other reconcilers.
                match self.load_invocation(&key) {
                    Ok(Some(record)) => self.reconcile_invocation(
                        record,
                        &AtomicBool::new(false),
                        &lock,
                        execution_fenced,
                    ),
                    Ok(None) => internal("invocation disappeared"),
                    Err(error) => internal(error),
                }
            }
            Ok(None) => (404, "Not Found", json!({ "error": "invocation not found" })),
            Err(error) => internal(error),
        }
    }

    fn idempotency_path(&self, idempotency_key: &str) -> PathBuf {
        let digest = sha256_hex(idempotency_key.as_bytes());
        let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
        self.idempotency_dir.join(format!("{hex}.json"))
    }

    fn load_invocation(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<InvocationRecord>, PoolError> {
        let path = self.idempotency_path(idempotency_key);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(PoolError::ProbeIo {
                    pool: "worker".into(),
                    detail: format!("cannot read idempotency record: {err}"),
                });
            }
        };
        if !file.metadata().map_err(worker_io)?.is_file() {
            return Err(PoolError::InvalidConfig(
                "worker invocation record must be a regular file".into(),
            ));
        }
        let limit = (MAX_WORKER_REQUEST_BYTES + MAX_REMOTE_DISPATCH_RESPONSE_BYTES + 1024) as u64;
        let mut bytes = Vec::new();
        file.take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(worker_io)?;
        if bytes.len() as u64 > limit {
            return Err(PoolError::InvalidConfig(
                "worker invocation record exceeds size limit".into(),
            ));
        }
        let record: InvocationRecord =
            serde_json::from_slice(&bytes).map_err(|err| PoolError::ProbeIo {
                pool: "worker".into(),
                detail: format!("corrupt idempotency record: {err}"),
            })?;
        if record.schema != INVOCATION_SCHEMA
            || record.floor < MANDATORY_MIN_FREE_DISK_BYTES
            || record.request.schema != REMOTE_DISPATCH_REQUEST_SCHEMA
            || !record.request.lease_id.is_empty()
            || record.request.timeout_ms == 0
            || record.request.idempotency_key != idempotency_key
            || record.request.worker_fingerprint != self.worker_fingerprint
        {
            return Err(PoolError::ProbeIo {
                pool: "worker".into(),
                detail: "idempotency record key mismatch".into(),
            });
        }
        Ok(Some(record))
    }

    fn store_invocation(&self, record: &InvocationRecord) -> Result<(), PoolError> {
        let final_path = self.idempotency_path(&record.request.idempotency_key);
        let bytes = serde_json::to_vec(record).map_err(|err| PoolError::ProbeIo {
            pool: "worker".into(),
            detail: format!("cannot serialize idempotency record: {err}"),
        })?;
        if record.response.as_ref().is_some_and(|response| {
            serde_json::to_vec(response).map_or(true, |bytes| {
                bytes.len() > MAX_REMOTE_DISPATCH_RESPONSE_BYTES
            })
        }) {
            return Err(PoolError::ProbeIo {
                pool: "worker".into(),
                detail: "worker response exceeds maximum allowed size".into(),
            });
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.idempotency_dir).map_err(worker_io)?;
        file.write_all(&bytes)
            .and_then(|()| file.as_file().sync_all())
            .map_err(worker_io)?;
        file.persist(&final_path)
            .map_err(|error| worker_io(error.error))?;
        File::open(&self.idempotency_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(worker_io)
    }
}

fn worker_io(error: io::Error) -> PoolError {
    PoolError::ProbeIo {
        pool: "worker".into(),
        detail: error.to_string(),
    }
}

fn observed_usage_from_execute(
    outcome: &Result<WorkerOutcome, WorkerCallError>,
) -> Option<RemoteAllowance> {
    match outcome {
        Ok((_, usage)) => *usage,
        Err(WorkerCallError { usage, .. }) => *usage,
    }
}

fn observed_usage_from_reconcile(
    outcome: &Result<Option<WorkerOutcome>, WorkerCallError>,
) -> Option<RemoteAllowance> {
    match outcome {
        Ok(Some((_, usage))) => *usage,
        Ok(None) => None,
        Err(WorkerCallError { usage, .. }) => *usage,
    }
}

fn internal(error: impl std::fmt::Display) -> (u16, &'static str, Value) {
    (
        500,
        "Internal Server Error",
        json!({ "error": error.to_string() }),
    )
}

fn generate_lease_id() -> Result<String, PoolError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| PoolError::ProbeIo {
        pool: "worker".into(),
        detail: format!("cannot generate lease_id: {error}"),
    })?;
    Ok(format!("lease-{}", af_contracts::hex::encode(&bytes)))
}

fn set_control_timeout(stream: &impl DeadlineSocket, deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    stream.set_io_timeouts(Some(remaining))
}

fn read_http_request<S: Read>(
    stream: &mut S,
    max_body_bytes: usize,
    before_read: impl Fn(&S) -> io::Result<()>,
) -> Result<(String, String, Vec<u8>), String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Err("HTTP request headers exceeded 64 KiB".into());
        }
        before_read(stream).map_err(|error| error.to_string())?;
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("failed reading HTTP request headers: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP request headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "HTTP request headers are not valid UTF-8".to_owned())?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| "missing HTTP request line".to_owned())?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing HTTP method".to_owned())?
        .to_owned();
    let path = parts
        .next()
        .ok_or_else(|| "missing HTTP path".to_owned())?
        .to_owned();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unsupported HTTP version `{version}`"));
    }

    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value
                .trim()
                .parse::<usize>()
                .map_err(|_| "invalid Content-Length header".to_owned())?;
        }
    }
    if content_length > max_body_bytes {
        return Err(format!(
            "HTTP request body exceeded maximum allowed size of {max_body_bytes} bytes"
        ));
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        before_read(stream).map_err(|error| error.to_string())?;
        let n = stream
            .read(&mut chunk[..to_read])
            .map_err(|e| format!("failed reading HTTP request body: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP request body".into());
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok((method, path, body))
}

fn write_json_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    payload: &Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn unconfirmed_worker_exit_fences_a_new_process_and_local_placement() {
        use std::process::{Child, Command, Stdio};

        let server = |work: &Path| {
            let server = PoolWorkerServer::new(PoolWorkerConfig {
                work_dir: work.to_path_buf(),
                worker_fingerprint: Some("test-worker".into()),
                placement_labels: BTreeSet::new(),
                max_lanes: 1,
                available_shm_bytes: Some(0),
                free_disk_bytes_override: Some(MANDATORY_MIN_FREE_DISK_BYTES),
                signing_key: SigningKey::from_bytes(&[42; 32]),
            })
            .unwrap();
            server.set_ready(true, None);
            server
        };
        let lease = serde_json::to_vec(&RemoteLeaseRequest {
            schema: REMOTE_LEASE_REQUEST_SCHEMA.into(),
            pool_id: "crash-test".into(),
            worker_fingerprint: "test-worker".into(),
            required_lanes: 1,
            required_shm_bytes: 0,
            min_free_disk_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            ttl_ms: DEFAULT_LEASE_TTL_MS,
        })
        .unwrap();
        let request = |grant: &Value, key: &str| {
            serde_json::to_vec(&json!({
                "schema": REMOTE_DISPATCH_REQUEST_SCHEMA,
                "pool_id": "crash-test",
                "worker_fingerprint": "test-worker",
                "lease_id": grant["lease_id"],
                "adapter_digest": "fixture",
                "run_id": "run",
                "frame": "fk1:probe",
                "idempotency_key": key,
                "operation": "probe",
                "arguments": {},
                "timeout_ms": 5000
            }))
            .unwrap()
        };
        if let Some(work) = std::env::var_os("AF_TEST_AFL_CRASH_FENCE") {
            let work = PathBuf::from(work);
            let worker = server(&work);
            worker.register_connector(
                "probe",
                "fixture",
                Arc::new(FnWorkerHandler(
                    move |_: &RemoteDispatchRequest, _: &AtomicBool| {
                        fs::write(work.join("connector-request"), []).unwrap();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while Instant::now() < deadline {
                            if let Ok(result) = fs::read_to_string(work.join("old-effect")) {
                                return Ok((json!(result), None));
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err("fixture connector timed out".into())
                    },
                )),
            );
            let (status, _, grant) = worker.handle_lease(&lease);
            assert_eq!(status, 200);
            panic!(
                "worker returned before crash: {:?}",
                worker.handle_dispatch(&request(&grant, "crash-run"))
            );
        }

        struct Process(Child);
        impl Drop for Process {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        let mut connector = Process(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    "read -r proceed && test -f connector-request && printf '%s' \"$proceed\" > old-effect",
                ])
                .current_dir(work)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut worker = Process(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "pool_worker::tests::unconfirmed_worker_exit_fences_a_new_process_and_local_placement",
                ])
                .env("AF_TEST_AFL_CRASH_FENCE", work)
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !work.join("connector-request").exists() {
            assert!(
                worker.0.try_wait().unwrap().is_none(),
                "worker exited early"
            );
            assert!(
                Instant::now() < deadline,
                "worker did not reach the connector"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            LaunchLock::try_acquire(work, "local"),
            Err(PoolError::LaunchLockBusy { .. })
        ));
        worker.0.kill().unwrap();
        assert!(!worker.0.wait().unwrap().success());
        assert!(connector.0.try_wait().unwrap().is_none());
        let replacement = server(work);
        assert_eq!(replacement.handle_lease(&lease).0, 409);
        assert_eq!(replacement.handle_reconcile("crash-run").0, 202);
        let Err(PoolError::UnconfirmedWorkerExit { path, .. }) =
            LaunchLock::try_acquire(work, "local")
        else {
            panic!("local placement must also refuse an unconfirmed exit");
        };

        connector.0.kill().unwrap();
        assert!(!connector.0.wait().unwrap().success());
        // The synthetic handler did not register a namespace, so even knowing that
        // its fixture child exited cannot make the unverifiable marker reusable.
        assert!(path.exists());
        assert_eq!(replacement.handle_lease(&lease).0, 409);
        assert!(!work.join("old-effect").exists());
    }

    #[test]
    fn active_lease_release_requires_its_capability_and_waits_for_handler_exit() {
        let supervisor_may_exit = AtomicBool::new(false);
        let work = tempfile::tempdir().unwrap();
        let config = || PoolWorkerConfig {
            work_dir: work.path().to_path_buf(),
            worker_fingerprint: Some("test-worker".into()),
            placement_labels: BTreeSet::new(),
            max_lanes: 1,
            available_shm_bytes: Some(0),
            free_disk_bytes_override: Some(MANDATORY_MIN_FREE_DISK_BYTES),
            signing_key: SigningKey::from_bytes(&[42; 32]),
        };
        let server = PoolWorkerServer::new(config()).unwrap();
        let (started, wait_started) = mpsc::channel();
        let (cancelled, wait_cancelled) = mpsc::channel();
        let allow_exit = &supervisor_may_exit;
        let underlying_result = work.path().join("underlying-result");
        let result_path = underlying_result.clone();
        server.register_connector(
            "probe",
            "fixture",
            Arc::new(FnWorkerHandler(
                move |request: &RemoteDispatchRequest, cancellation: &AtomicBool| {
                    fs::write(&result_path, &request.idempotency_key).unwrap();
                    started.send(()).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !cancellation.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(cancellation.load(Ordering::Acquire));
                    cancelled.send(()).unwrap();
                    while !allow_exit.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(allow_exit.load(Ordering::Acquire));
                    Err("cancelled".into())
                },
            )),
        );
        server.set_ready(true, None);
        let lease = serde_json::to_vec(&RemoteLeaseRequest {
            schema: REMOTE_LEASE_REQUEST_SCHEMA.into(),
            pool_id: "bench_pool".into(),
            worker_fingerprint: "test-worker".into(),
            required_lanes: 1,
            required_shm_bytes: 0,
            min_free_disk_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            ttl_ms: DEFAULT_LEASE_TTL_MS,
        })
        .unwrap();
        let (status, _, grant) = server.handle_lease(&lease);
        assert_eq!(status, 200);
        let request = serde_json::to_vec(&json!({
            "schema": REMOTE_DISPATCH_REQUEST_SCHEMA,
            "pool_id": "bench_pool",
            "worker_fingerprint": "test-worker",
            "lease_id": grant["lease_id"],
            "adapter_digest": "fixture",
            "run_id": "run",
            "frame": "fk1:probe",
            "idempotency_key": "probe-run",
            "operation": "probe",
            "arguments": {},
            "timeout_ms": 5000
        }))
        .unwrap();
        let release = |id| {
            serde_json::to_vec(&json!({
                "schema": REMOTE_LEASE_RELEASE_SCHEMA,
                "lease_id": id
            }))
            .unwrap()
        };
        let socket_path = work.path().join("worker.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shutdown = AtomicBool::new(false);
        let (accepted, wait_accepted) = mpsc::channel();
        let connect = || {
            let stream = UnixStream::connect(&socket_path).unwrap();
            stream
                .set_io_timeouts(Some(Duration::from_secs(5)))
                .unwrap();
            wait_accepted.recv_timeout(Duration::from_secs(5)).unwrap();
            stream
        };
        let post = |mut stream: UnixStream, path: &str, body: &[u8]| {
            write!(
                stream,
                "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap()
        };
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| {
                server.serve(&shutdown, || {
                    let (stream, _) = listener.accept()?;
                    stream.set_nonblocking(false)?;
                    stream.set_io_timeouts(Some(Duration::from_secs(5)))?;
                    accepted.send(()).unwrap();
                    Ok(stream)
                })
            });
            // Stop the scoped accept loop even if an assertion panics.
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let stop = Stop(&shutdown);
            let dispatch_socket = connect();
            let dispatch = scope.spawn(|| post(dispatch_socket, "/v1/worker/dispatch", &request));
            wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
            let idle: Vec<_> = (1..MAX_CONNECTIONS).map(|_| connect()).collect();
            // Expiry may only reap unused grants.
            server
                .state
                .lock()
                .unwrap()
                .active_lease
                .as_mut()
                .unwrap()
                .expires_at = Instant::now();
            assert_eq!(
                post(connect(), LEASE_RELEASE_PATH, &release("unknown")),
                403
            );
            assert_eq!(server.status_payload().unwrap().active_lanes, 1);
            assert!(wait_cancelled.try_recv().is_err());

            assert_eq!(
                post(
                    connect(),
                    LEASE_RELEASE_PATH,
                    &release(grant["lease_id"].as_str().unwrap())
                ),
                202
            );
            wait_cancelled.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(server.handle_lease(&lease).0, 409);
            assert!(matches!(
                LaunchLock::try_acquire(server.work_dir(), "bench_pool"),
                Err(PoolError::LaunchLockBusy { .. })
            ));
            supervisor_may_exit.store(true, Ordering::Release);
            assert_eq!(dispatch.join().unwrap(), 500);
            drop(idle);
            drop(stop);
            serving.join().unwrap().unwrap();
        });
        assert_eq!(server.status_payload().unwrap().active_lanes, 0);
        assert_eq!(server.handle_reconcile("probe-run").0, 202);
        assert_eq!(server.handle_lease(&lease).0, 200);
        drop(server);
        struct Reconciler(PathBuf);
        impl WorkerCallHandler for Reconciler {
            fn execute(
                &self,
                _: &RemoteDispatchRequest,
                _: &AtomicBool,
            ) -> Result<WorkerOutcome, WorkerCallError> {
                panic!("a pending dispatch must reconcile");
            }

            fn reconcile(
                &self,
                request: &RemoteDispatchRequest,
                _: &AtomicBool,
            ) -> Result<Option<WorkerOutcome>, WorkerCallError> {
                let key = fs::read_to_string(&self.0).unwrap();
                assert_eq!(request.idempotency_key, key);
                Ok(Some((
                    json!(key),
                    Some(RemoteAllowance {
                        tokens: 7,
                        cost_microusd: 4,
                    }),
                )))
            }
        }

        let reopened = PoolWorkerServer::new(config()).unwrap();
        reopened.set_ready(true, None);
        let pending = fs::read(reopened.idempotency_path("probe-run")).unwrap();
        let reconciler = Arc::new(Reconciler(underlying_result));
        reopened.register_connector("probe", "different-pin", reconciler.clone());
        assert_eq!(reopened.handle_reconcile("probe-run").0, 202);
        assert_eq!(
            fs::read(reopened.idempotency_path("probe-run")).unwrap(),
            pending
        );
        reopened.register_connector("probe", "fixture", reconciler);
        let (status, _, response) = reopened.handle_reconcile("probe-run");
        assert_eq!(status, 200);
        assert_eq!(response["result"], "probe-run");
        assert_eq!(response["usage"]["tokens"], 7);
        assert_eq!(reopened.handle_reconcile("probe-run").2, response);
        let bytes = fs::read(reopened.idempotency_path("probe-run")).unwrap();
        let record: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(record["response"], response);
        let schema: Value = serde_json::from_str(include_str!(
            "../../../schemas/afl-worker-invocation-v1.json"
        ))
        .unwrap();
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .is_valid(&record)
        );
    }
}
