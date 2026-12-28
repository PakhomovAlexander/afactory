//! Stage 4C `afl-env/1` parsing and homelab worker pool placement admission.
//!
//! Enforces `launch.lock` exclusion, worker readiness, hardware fingerprint and
//! placement-label parity, lane/SHM capacity, and the minimum free-disk floor
//! before admitting a pool-placed step or agent attempt.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::{fs::OpenOptionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ed25519_dalek::{Signature, SigningKey, Verifier, VerifyingKey};
use nix::{
    errno::Errno,
    fcntl::{Flock, FlockArg, OFlag},
    sys::statvfs::statvfs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub use crate::pool_worker::{
    ConnectorWorkerHandler, FnWorkerHandler, PoolWorkerConfig, PoolWorkerServer, WorkerCallError,
    WorkerCallHandler, WorkerOutcome,
};

/// Default and mandatory minimum free disk space required before dispatching work (12 GiB).
pub const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 12 * 1024 * 1024 * 1024;
/// Mandatory minimum free disk space floor that pool configuration may raise but never lower.
pub const MANDATORY_MIN_FREE_DISK_BYTES: u64 = DEFAULT_MIN_FREE_DISK_BYTES;
/// Default worker readiness probe timeout in milliseconds.
pub const DEFAULT_READINESS_TIMEOUT_MS: u32 = 30_000;
/// Upper bound on remote worker probe timeout in milliseconds.
pub const MAX_READINESS_TIMEOUT_MS: u32 = 60_000;
/// Maximum response bytes accepted from a remote worker status probe (64 KiB).
pub const MAX_REMOTE_PROBE_RESPONSE_BYTES: usize = 64 * 1024;
/// Maximum response bytes accepted from a remote worker dispatch call (4 MiB).
pub const MAX_REMOTE_DISPATCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Default worker lease TTL in milliseconds.
pub const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
/// Schema tag for remote worker lease requests.
pub const REMOTE_LEASE_REQUEST_SCHEMA: &str = "afl/remote-worker-lease@1";
/// Schema tag for remote worker lease grant responses.
pub const REMOTE_LEASE_RESPONSE_SCHEMA: &str = "afl/remote-worker-lease-grant@1";
/// Schema tag for remote worker lease release requests.
pub const REMOTE_LEASE_RELEASE_SCHEMA: &str = "afl/remote-worker-lease-release@1";
/// Schema tag for remote worker dispatch requests.
pub const REMOTE_DISPATCH_REQUEST_SCHEMA: &str = "afl/remote-worker-dispatch@1";
/// Schema tag for remote worker dispatch responses.
pub const REMOTE_DISPATCH_RESPONSE_SCHEMA: &str = "afl/remote-worker-dispatch-result@1";
/// Advisory lock file name guarding concurrent pool launches in a state dir.
pub const LAUNCH_LOCK_FILE: &str = "launch.lock";
const ACTIVE_WORKER_CALL_FILE: &str = "launch.active";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PoolError {
    #[error("invalid configuration (afl-env/1): {0}")]
    InvalidConfig(String),
    #[error("expected environment schema afl-env/1")]
    InvalidSchema,
    #[error("invalid provider binding `{0}`")]
    InvalidProvider(String),
    #[error("invalid pool binding `{0}`: {1}")]
    InvalidPool(String, String),
    #[error("invalid relative CAS root for `{0}`")]
    InvalidExtensionCasRoot(String),
    #[error("invalid target override for `{0}`")]
    InvalidExtensionTarget(String),
    #[error("invalid pool placement reference `{0}`")]
    InvalidPlacementRef(String),
    #[error("remote worker call failed for pool `{pool}` with observed usage: {detail}")]
    RemoteUsageFailure {
        pool: String,
        detail: String,
        usage: RemoteAllowance,
    },
    #[error("unknown worker pool `{0}`")]
    UnknownPool(String),
    #[error("pool `{pool}` refused: launch.lock `{path}` is already held")]
    LaunchLockBusy { pool: String, path: PathBuf },
    #[error("pool `{pool}` refused: previous placed worker exit is unconfirmed ({path})")]
    UnconfirmedWorkerExit { pool: String, path: PathBuf },
    #[error("pool `{pool}` refused: cannot acquire launch.lock `{path}`: {detail}")]
    LaunchLockIo {
        pool: String,
        path: PathBuf,
        detail: String,
    },
    #[error("pool `{pool}` refused: worker is not ready ({reason})")]
    WorkerNotReady { pool: String, reason: String },
    #[error("pool `{pool}` refused: worker OS `{actual:?}` is not in allowed os_targets")]
    OsTargetMismatch { pool: String, actual: Os },
    #[error(
        "pool `{pool}` refused: worker fingerprint `{actual}` does not match expected `{expected}`"
    )]
    WorkerFingerprintMismatch {
        pool: String,
        expected: String,
        actual: String,
    },
    #[error("pool `{pool}` refused: worker is missing required placement label `{label}`")]
    PlacementLabelMismatch { pool: String, label: String },
    #[error(
        "pool `{pool}` refused: lane capacity exhausted (active={active}, requested={requested}, max={max})"
    )]
    CapacityExhausted {
        pool: String,
        active: u32,
        requested: u32,
        max: u32,
    },
    #[error(
        "pool `{pool}` refused: insufficient shared memory (requested={requested} bytes, available={available} bytes, max={max} bytes)"
    )]
    ShmInsufficient {
        pool: String,
        requested: u64,
        available: u64,
        max: u64,
    },
    #[error(
        "pool `{pool}` refused: free disk space {free_bytes} bytes is below minimum floor {floor_bytes} bytes"
    )]
    DiskFloorRefused {
        pool: String,
        free_bytes: u64,
        floor_bytes: u64,
    },
    #[error("pool `{pool}` probe failed: {detail}")]
    ProbeIo { pool: String, detail: String },
    #[error("pool `{pool}` remote dispatch failed: {detail}")]
    RemoteDispatch { pool: String, detail: String },
    #[error("pool `{pool}` signature verification failed: {detail}")]
    SignatureInvalid { pool: String, detail: String },
    #[error("pool `{pool}` adapter digest mismatch: expected `{expected}`, got `{actual}`")]
    AdapterDigestMismatch {
        pool: String,
        expected: String,
        actual: String,
    },
    #[error("pool `{pool}` deadline exceeded: {detail}")]
    DeadlineExceeded { pool: String, detail: String },
    #[error("pool `{pool}` call cancelled")]
    Cancelled { pool: String },
    #[error("pool `{pool}` lease rejected: {detail}")]
    LeaseInvalid { pool: String, detail: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub schema: String,
    pub runtime: Runtime,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    #[serde(default)]
    pub pools: BTreeMap<String, Pool>,
    #[serde(default)]
    pub extensions: BTreeMap<String, Extension>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub max_slew_ppm: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetEnforcement {
    Hard,
    SoftPerAttempt,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub backend: String,
    pub endpoint: String,
    pub model: String,
    pub reasoning_effort: String,
    pub max_attempt_cost_usd: f64,
    pub budget_enforcement: BudgetEnforcement,
    pub credential_ref: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolDispatchMode {
    Local,
    Remote,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    pub os_targets: Vec<Os>,
    pub worker_fingerprint: String,
    pub max_lanes: u32,
    pub max_shm_bytes: u64,
    pub placement_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_mode: Option<PoolDispatchMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_launch_lock: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_timeout_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_verifying_key: Option<String>,
}

impl Pool {
    pub fn effective_dispatch_mode(&self) -> PoolDispatchMode {
        self.dispatch_mode.unwrap_or_else(|| {
            if self.endpoint.is_some() {
                PoolDispatchMode::Remote
            } else {
                PoolDispatchMode::Local
            }
        })
    }

    pub fn effective_min_free_disk_bytes(&self) -> u64 {
        self.min_free_disk_bytes
            .unwrap_or(DEFAULT_MIN_FREE_DISK_BYTES)
            .max(MANDATORY_MIN_FREE_DISK_BYTES)
    }

    pub fn effective_require_launch_lock(&self) -> bool {
        self.require_launch_lock.unwrap_or(true)
    }

    pub fn effective_readiness_timeout_ms(&self) -> u32 {
        self.readiness_timeout_ms
            .unwrap_or(DEFAULT_READINESS_TIMEOUT_MS)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Extension {
    pub cas_root_rel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_override: Option<String>,
}

pub const CODEX_SUBSCRIPTION_BACKEND: &str = "codex-subscription";
pub const ANTIGRAVITY_BACKEND: &str = "antigravity";
pub const CLAUDE_SUBSCRIPTION_BACKEND: &str = "claude-subscription";

impl Environment {
    /// Parse and validate an `afl-env/1` TOML document.
    pub fn parse(text: &str) -> Result<Self, PoolError> {
        let env: Self =
            toml::from_str(text).map_err(|error| PoolError::InvalidConfig(error.to_string()))?;
        env.validate()?;
        Ok(env)
    }

    /// Validate all structural invariants of `afl-env/1`.
    pub fn validate(&self) -> Result<(), PoolError> {
        if self.schema != "afl-env/1" {
            return Err(PoolError::InvalidSchema);
        }
        for (id, provider) in &self.providers {
            let cost = provider.max_attempt_cost_usd;
            let valid_budget = if provider.backend == CODEX_SUBSCRIPTION_BACKEND {
                cost == 0.0
                    && provider.endpoint == "codex-cli"
                    && provider.budget_enforcement == BudgetEnforcement::SoftPerAttempt
            } else if provider.backend == ANTIGRAVITY_BACKEND {
                cost == 0.0
                    && provider.endpoint == "agy-cli"
                    && provider.budget_enforcement == BudgetEnforcement::SoftPerAttempt
            } else if provider.backend == CLAUDE_SUBSCRIPTION_BACKEND {
                cost == 0.0
                    && provider.endpoint == "claude-cli"
                    && provider.budget_enforcement == BudgetEnforcement::SoftPerAttempt
            } else {
                cost.is_finite() && cost > 0.0
            };
            if !valid_budget
                || [
                    &provider.backend,
                    &provider.endpoint,
                    &provider.model,
                    &provider.reasoning_effort,
                    &provider.credential_ref,
                ]
                .iter()
                .any(|value| value.is_empty())
            {
                return Err(PoolError::InvalidProvider(id.clone()));
            }
        }
        for (id, pool) in &self.pools {
            if pool.worker_fingerprint.is_empty() {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "worker_fingerprint must be non-empty".into(),
                ));
            }
            if pool.placement_labels.iter().any(String::is_empty) {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "placement_labels entries must be non-empty".into(),
                ));
            }
            if pool.endpoint.as_ref().is_some_and(String::is_empty) {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "endpoint must be non-empty when supplied".into(),
                ));
            }
            if pool.effective_dispatch_mode() == PoolDispatchMode::Remote && pool.endpoint.is_none()
            {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "remote dispatch_mode requires a non-empty endpoint".into(),
                ));
            }
            if pool.require_launch_lock == Some(false) {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "require_launch_lock cannot be false; launch.lock is mandatory".into(),
                ));
            }
            if pool
                .min_free_disk_bytes
                .is_some_and(|bytes| bytes < MANDATORY_MIN_FREE_DISK_BYTES)
            {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    format!(
                        "min_free_disk_bytes must be at least {MANDATORY_MIN_FREE_DISK_BYTES} bytes (12 GiB)"
                    ),
                ));
            }
            if pool.readiness_timeout_ms == Some(0) {
                return Err(PoolError::InvalidPool(
                    id.clone(),
                    "readiness_timeout_ms must be positive".into(),
                ));
            }
            if let Some(key) = &pool.worker_verifying_key {
                decode_verifying_key(key, id).map_err(|_| {
                    PoolError::InvalidPool(
                        id.clone(),
                        "worker_verifying_key must be a valid base64 Ed25519 public key".into(),
                    )
                })?;
            }
        }
        for (id, extension) in &self.extensions {
            if extension
                .cas_root_rel
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
                || extension.cas_root_rel.contains(['\\', ':', '\0'])
            {
                return Err(PoolError::InvalidExtensionCasRoot(id.clone()));
            }
            if extension
                .target_override
                .as_ref()
                .is_some_and(String::is_empty)
            {
                return Err(PoolError::InvalidExtensionTarget(id.clone()));
            }
        }
        Ok(())
    }

    /// Resolve a placement reference (`env.bench_pool` or `bench_pool`) to its
    /// validated pool configuration.
    pub fn resolve_pool<'a>(&'a self, reference: &str) -> Result<ResolvedPool<'a>, PoolError> {
        let name = normalize_pool_name(reference)?;
        let pool = self
            .pools
            .get(name)
            .ok_or_else(|| PoolError::UnknownPool(name.to_owned()))?;
        if pool.os_targets.is_empty() {
            return Err(PoolError::InvalidPool(
                name.to_owned(),
                "os_targets must contain at least one OS".into(),
            ));
        }
        if pool.max_lanes == 0 {
            return Err(PoolError::InvalidPool(
                name.to_owned(),
                "max_lanes must be positive for placement".into(),
            ));
        }
        Ok(ResolvedPool {
            id: name.to_owned(),
            pool,
        })
    }
}

fn normalize_pool_name(reference: &str) -> Result<&str, PoolError> {
    let trimmed = reference.strip_prefix("env.").unwrap_or(reference);
    if trimmed.is_empty() || trimmed.contains('.') || trimmed.contains('/') {
        return Err(PoolError::InvalidPlacementRef(reference.to_owned()));
    }
    Ok(trimmed)
}

#[derive(Debug, Clone)]
pub struct ResolvedPool<'a> {
    pub id: String,
    pub pool: &'a Pool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementRequest {
    pub pool_ref: String,
    pub required_lanes: u32,
    pub required_shm_bytes: u64,
    pub expected_worker_fingerprint: Option<String>,
    pub required_labels: BTreeSet<String>,
}

impl PlacementRequest {
    pub fn for_pool(pool_ref: impl Into<String>) -> Self {
        Self {
            pool_ref: pool_ref.into(),
            required_lanes: 1,
            required_shm_bytes: 0,
            expected_worker_fingerprint: None,
            required_labels: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerStatus {
    pub ready: bool,
    pub reason: Option<String>,
    pub os: Os,
    pub worker_fingerprint: String,
    pub placement_labels: BTreeSet<String>,
    pub active_lanes: u32,
    pub available_shm_bytes: u64,
    pub free_disk_bytes: u64,
}

/// Inspects a resolved worker pool target for readiness, hardware identity,
/// lane/SHM capacity, and available free disk space.
pub trait WorkerProbe {
    fn inspect(&self, pool: &ResolvedPool<'_>) -> Result<WorkerStatus, PoolError>;
}

/// Real host probe reading live free disk space via `statvfs` on the execution work volume.
#[derive(Debug, Clone)]
pub struct LocalHostProbe {
    pub volume_path: PathBuf,
    pub ready: bool,
    pub not_ready_reason: Option<String>,
    pub worker_fingerprint: String,
    pub placement_labels: BTreeSet<String>,
    pub active_lanes: u32,
    pub available_shm_bytes: u64,
}

impl LocalHostProbe {
    /// Observe real local host hardware identity, available SHM/memory, and
    /// host-declared labels/readiness against the execution work directory.
    /// Fails closed if any required observation is unavailable.
    pub fn from_host(
        pool_id: &str,
        work_dir: PathBuf,
        placement_labels: BTreeSet<String>,
        active_lanes: u32,
        ready: bool,
        not_ready_reason: Option<String>,
    ) -> Result<Self, PoolError> {
        if !work_dir.is_absolute() {
            return Err(PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "local worker work_dir must be an absolute path".into(),
            });
        }
        let metadata = std::fs::metadata(&work_dir).map_err(|error| PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("local worker work_dir unavailable: {error}"),
        })?;
        if !metadata.is_dir() {
            return Err(PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "local worker work_dir is not a directory".into(),
            });
        }
        let worker_fingerprint = local_host_fingerprint(pool_id)?;
        let available_shm_bytes = local_available_shm_bytes(pool_id)?;
        Ok(Self {
            volume_path: work_dir,
            ready,
            not_ready_reason,
            worker_fingerprint,
            placement_labels,
            active_lanes,
            available_shm_bytes,
        })
    }

    /// Admit local placement on the worker volume used for live disk and lock checks.
    pub fn admit(
        &self,
        env: &Environment,
        request: &PlacementRequest,
    ) -> Result<PoolLease, PoolError> {
        admit_pool_placement(env, request, &self.volume_path, self)
    }
}

/// Derive a real hardware fingerprint from the local host's CPU model, OS, and architecture.
pub fn local_host_fingerprint(pool_id: &str) -> Result<String, PoolError> {
    let cpu = read_local_cpu_model(pool_id)?;
    let slug = slugify_hardware_token(&cpu);
    if slug.is_empty() {
        return Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: "local host CPU model is empty".into(),
        });
    }
    Ok(format!(
        "hw:{slug}-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

/// Observe real available shared memory (Linux `/dev/shm`) or host memory (macOS `hw.memsize`).
pub fn local_available_shm_bytes(pool_id: &str) -> Result<u64, PoolError> {
    #[cfg(target_os = "linux")]
    {
        let stats = statvfs("/dev/shm").map_err(|error| PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("cannot statvfs /dev/shm: {error}"),
        })?;
        #[allow(clippy::unnecessary_cast)]
        let bytes = (stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64);
        Ok(bytes)
    }
    #[cfg(target_os = "macos")]
    {
        let raw = read_macos_sysctl("hw.memsize", 64, pool_id)?;
        let bytes = raw
            .trim()
            .parse::<u64>()
            .map_err(|error| PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: format!("invalid hw.memsize value: {error}"),
            })?;
        if bytes == 0 {
            return Err(PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "hw.memsize reported zero bytes".into(),
            });
        }
        Ok(bytes)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: "local SHM observation is unsupported on this OS".into(),
        })
    }
}

fn read_local_cpu_model(pool_id: &str) -> Result<String, PoolError> {
    #[cfg(target_os = "linux")]
    {
        let mut file = File::open("/proc/cpuinfo").map_err(|error| PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("cannot open /proc/cpuinfo: {error}"),
        })?;
        let mut buf = String::new();
        (&mut file)
            .take(64 * 1024)
            .read_to_string(&mut buf)
            .map_err(|error| PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: format!("cannot read /proc/cpuinfo: {error}"),
            })?;
        for prefix in ["model name", "Hardware", "Processor"] {
            if let Some(value) = buf.lines().find_map(|line| {
                let (key, rest) = line.split_once(':')?;
                (key.trim() == prefix).then(|| rest.trim().to_owned())
            }) && !value.is_empty()
            {
                return Ok(value);
            }
        }
        Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: "cannot determine CPU model from /proc/cpuinfo".into(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(brand) = read_macos_sysctl("machdep.cpu.brand_string", 256, pool_id)
            && !brand.trim().is_empty()
        {
            return Ok(brand.trim().to_owned());
        }
        let model = read_macos_sysctl("hw.model", 256, pool_id)?;
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err(PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "macOS CPU/model sysctl returned empty value".into(),
            });
        }
        Ok(trimmed.to_owned())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: "local CPU observation is unsupported on this OS".into(),
        })
    }
}

#[cfg(target_os = "macos")]
fn read_macos_sysctl(key: &str, max_bytes: usize, pool_id: &str) -> Result<String, PoolError> {
    let mut command = std::process::Command::new("/usr/sbin/sysctl");
    command.args(["-n", key]).env_clear();
    let output = af_process::run_supervised_captured_bounded_until(
        &mut command,
        None,
        Instant::now() + Duration::from_secs(2),
        af_process::ExitPolicy::KillProcessGroup,
        None,
        max_bytes,
    )
    .into_result()
    .map_err(|error| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: format!("sysctl {key} failed: {error}"),
    })?;
    if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
        return Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("sysctl {key} returned unsuccessful or truncated output"),
        });
    }
    String::from_utf8(output.stdout).map_err(|error| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: format!("sysctl {key} returned non-UTF-8 output: {error}"),
    })
}

fn slugify_hardware_token(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// JSON payload returned by a remote worker's `GET /v1/worker/status` probe endpoint.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorkerStatusPayload {
    pub ready: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub os: Os,
    pub worker_fingerprint: String,
    pub placement_labels: BTreeSet<String>,
    pub active_lanes: u32,
    pub available_shm_bytes: u64,
    pub free_disk_bytes: u64,
}

/// Bounded remote worker readiness and resource probe over HTTP (`http://`) or
/// Unix domain socket (`unix://`).
#[derive(Debug, Clone, Default)]
pub struct RemoteWorkerProbe {
    pub max_response_bytes: Option<usize>,
}

impl WorkerProbe for RemoteWorkerProbe {
    fn inspect(&self, pool: &ResolvedPool<'_>) -> Result<WorkerStatus, PoolError> {
        let raw_endpoint = pool.pool.endpoint.as_deref().ok_or_else(|| {
            PoolError::InvalidPool(
                pool.id.clone(),
                "remote dispatch_mode requires a non-empty endpoint".into(),
            )
        })?;
        let endpoint = RemoteEndpoint::parse(raw_endpoint, &pool.id)?;
        let timeout = Duration::from_millis(u64::from(
            pool.pool
                .effective_readiness_timeout_ms()
                .min(MAX_READINESS_TIMEOUT_MS),
        ));
        let max_bytes = self
            .max_response_bytes
            .unwrap_or(MAX_REMOTE_PROBE_RESPONSE_BYTES);
        let (status_code, body) = http_exchange(
            &endpoint,
            "GET",
            "/v1/worker/status",
            None,
            Instant::now() + timeout,
            None,
            max_bytes,
            &pool.id,
        )?;
        if status_code != 200 {
            return Err(PoolError::ProbeIo {
                pool: pool.id.clone(),
                detail: format!("remote worker status probe returned HTTP {status_code}"),
            });
        }
        let payload: RemoteWorkerStatusPayload =
            serde_json::from_slice(&body).map_err(|error| PoolError::ProbeIo {
                pool: pool.id.clone(),
                detail: format!("malformed remote worker status JSON: {error}"),
            })?;
        if payload.worker_fingerprint.is_empty() {
            return Err(PoolError::ProbeIo {
                pool: pool.id.clone(),
                detail: "remote worker status reported an empty worker_fingerprint".into(),
            });
        }
        Ok(WorkerStatus {
            ready: payload.ready,
            reason: payload.reason,
            os: payload.os,
            worker_fingerprint: payload.worker_fingerprint,
            placement_labels: payload.placement_labels,
            active_lanes: payload.active_lanes,
            available_shm_bytes: payload.available_shm_bytes,
            free_disk_bytes: payload.free_disk_bytes,
        })
    }
}

/// Encode an Ed25519 verifying key as standard base64.
pub fn encode_verifying_key(key: &VerifyingKey) -> String {
    BASE64.encode(key.as_bytes())
}

/// Decode a base64-encoded Ed25519 verifying key.
pub fn decode_verifying_key(encoded: &str, pool_id: &str) -> Result<VerifyingKey, PoolError> {
    let raw = BASE64
        .decode(encoded.trim())
        .map_err(|error| PoolError::SignatureInvalid {
            pool: pool_id.to_owned(),
            detail: format!("invalid base64 verifying key: {error}"),
        })?;
    let bytes: [u8; 32] = raw.try_into().map_err(|_| PoolError::SignatureInvalid {
        pool: pool_id.to_owned(),
        detail: "verifying key must be 32 bytes".into(),
    })?;
    VerifyingKey::from_bytes(&bytes).map_err(|error| PoolError::SignatureInvalid {
        pool: pool_id.to_owned(),
        detail: format!("invalid Ed25519 verifying key: {error}"),
    })
}

/// Generate a fresh Ed25519 worker signing key using OS CSPRNG.
pub fn generate_worker_signing_key() -> Result<SigningKey, PoolError> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|error| PoolError::ProbeIo {
        pool: "worker".into(),
        detail: format!("cannot generate worker signing key: {error}"),
    })?;
    Ok(SigningKey::from_bytes(&seed))
}

/// Load a base64-encoded 32-byte Ed25519 worker signing key seed from `path`,
/// optionally initializing it atomically with `0o600` permissions when `init` is true.
pub fn load_or_init_worker_signing_key(path: &Path, init: bool) -> Result<SigningKey, PoolError> {
    if init && !path.exists() {
        let key = generate_worker_signing_key()?;
        let encoded = BASE64.encode(key.to_bytes());
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| PoolError::ProbeIo {
                pool: "worker".into(),
                detail: format!("cannot create worker signing key file: {error}"),
            })?;
        file.write_all(encoded.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .map_err(|error| PoolError::ProbeIo {
                pool: "worker".into(),
                detail: format!("cannot write worker signing key file: {error}"),
            })?;
        return Ok(key);
    }
    let raw_text = std::fs::read_to_string(path).map_err(|error| PoolError::ProbeIo {
        pool: "worker".into(),
        detail: format!("cannot read worker signing key file: {error}"),
    })?;
    let raw = BASE64
        .decode(raw_text.trim())
        .map_err(|error| PoolError::SignatureInvalid {
            pool: "worker".into(),
            detail: format!("invalid base64 worker signing key: {error}"),
        })?;
    let bytes: [u8; 32] = raw.try_into().map_err(|_| PoolError::SignatureInvalid {
        pool: "worker".into(),
        detail: "worker signing key must be 32 bytes".into(),
    })?;
    Ok(SigningKey::from_bytes(&bytes))
}

pub(crate) fn encode_signature(sig: &Signature) -> String {
    BASE64.encode(sig.to_bytes())
}

fn decode_signature(encoded: &str, pool_id: &str) -> Result<Signature, PoolError> {
    let raw = BASE64
        .decode(encoded.trim())
        .map_err(|error| PoolError::SignatureInvalid {
            pool: pool_id.to_owned(),
            detail: format!("invalid base64 signature: {error}"),
        })?;
    let bytes: [u8; 64] = raw.try_into().map_err(|_| PoolError::SignatureInvalid {
        pool: pool_id.to_owned(),
        detail: "Ed25519 signature must be 64 bytes".into(),
    })?;
    Ok(Signature::from_bytes(&bytes))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

pub(crate) fn compute_result_digest(result: &Value, pool_id: &str) -> Result<String, PoolError> {
    let canonical = af_contracts::canonical_json::canonicalize(result).map_err(|error| {
        PoolError::RemoteDispatch {
            pool: pool_id.to_owned(),
            detail: format!("cannot canonicalize remote result: {error}"),
        }
    })?;
    Ok(sha256_hex(&canonical))
}

pub(crate) fn lease_grant_signing_preimage(
    lease_id: &str,
    pool_id: &str,
    worker_fingerprint: &str,
    required_lanes: u32,
    expires_in_ms: u64,
) -> Result<Vec<u8>, PoolError> {
    let canonical = af_contracts::canonical_json::canonicalize(&json!({
        "lease_id": lease_id,
        "pool_id": pool_id,
        "worker_fingerprint": worker_fingerprint,
        "required_lanes": required_lanes,
        "expires_in_ms": expires_in_ms,
    }))
    .map_err(|error| PoolError::SignatureInvalid {
        pool: pool_id.to_owned(),
        detail: format!("cannot canonicalize lease grant payload: {error}"),
    })?;
    let mut preimage = Vec::with_capacity(REMOTE_LEASE_RESPONSE_SCHEMA.len() + 1 + canonical.len());
    preimage.extend_from_slice(REMOTE_LEASE_RESPONSE_SCHEMA.as_bytes());
    preimage.push(0);
    preimage.extend_from_slice(&canonical);
    Ok(preimage)
}

pub(crate) fn dispatch_result_signing_preimage(
    worker_fingerprint: &str,
    adapter_digest: &str,
    idempotency_key: &str,
    result_digest: &str,
    usage: Option<RemoteAllowance>,
    failed_error: Option<&str>,
) -> Result<Vec<u8>, PoolError> {
    let payload = if let Some(failed_error) = failed_error {
        json!({
            "worker_fingerprint": worker_fingerprint,
            "adapter_digest": adapter_digest,
            "idempotency_key": idempotency_key,
            "result_digest": result_digest,
            "usage": usage,
            "failed_error": failed_error,
        })
    } else {
        json!({
            "worker_fingerprint": worker_fingerprint,
            "adapter_digest": adapter_digest,
            "idempotency_key": idempotency_key,
            "result_digest": result_digest,
            "usage": usage,
        })
    };
    let canonical = af_contracts::canonical_json::canonicalize(&payload).map_err(|error| {
        PoolError::SignatureInvalid {
            pool: "worker".into(),
            detail: format!("cannot canonicalize dispatch result payload: {error}"),
        }
    })?;
    let mut preimage =
        Vec::with_capacity(REMOTE_DISPATCH_RESPONSE_SCHEMA.len() + 1 + canonical.len());
    preimage.extend_from_slice(REMOTE_DISPATCH_RESPONSE_SCHEMA.as_bytes());
    preimage.push(0);
    preimage.extend_from_slice(&canonical);
    Ok(preimage)
}

/// Wire-serializable usage/ceiling allowance for remote worker calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteAllowance {
    pub cost_microusd: u64,
    pub tokens: u64,
}

impl From<crate::reducer::execution::Allowance> for RemoteAllowance {
    fn from(value: crate::reducer::execution::Allowance) -> Self {
        Self {
            cost_microusd: value.cost_microusd,
            tokens: value.tokens,
        }
    }
}

impl From<RemoteAllowance> for crate::reducer::execution::Allowance {
    fn from(value: RemoteAllowance) -> Self {
        Self {
            cost_microusd: value.cost_microusd,
            tokens: value.tokens,
        }
    }
}

/// JSON request envelope sent to a remote worker's `POST /v1/worker/lease` endpoint.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteLeaseRequest {
    pub schema: String,
    pub pool_id: String,
    pub worker_fingerprint: String,
    pub required_lanes: u32,
    pub required_shm_bytes: u64,
    pub min_free_disk_bytes: u64,
    pub ttl_ms: u64,
}

/// JSON response envelope returned by a remote worker's `POST /v1/worker/lease` endpoint.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteLeaseResponse {
    pub schema: String,
    pub lease_id: String,
    pub pool_id: String,
    pub worker_fingerprint: String,
    pub required_lanes: u32,
    pub expires_in_ms: u64,
    pub signature: String,
}

/// JSON request envelope sent to a remote worker's `POST /v1/worker/lease/release` endpoint.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteLeaseReleaseRequest {
    pub schema: String,
    pub lease_id: String,
}

/// JSON request envelope sent to a remote worker's `POST /v1/worker/dispatch` endpoint.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDispatchRequest {
    pub schema: String,
    pub pool_id: String,
    pub worker_fingerprint: String,
    pub lease_id: String,
    pub adapter_digest: String,
    pub run_id: String,
    pub frame: String,
    pub idempotency_key: String,
    pub operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling: Option<RemoteAllowance>,
    pub timeout_ms: u64,
}

impl RemoteDispatchRequest {
    pub fn invocation_identity(
        &self,
    ) -> Result<af_connector::protocol::InvocationIdentity, String> {
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        Ok(af_connector::protocol::InvocationIdentity {
            idempotency_key: self.idempotency_key.clone(),
            request_digest: sha256_hex(&bytes),
        })
    }
}

/// JSON response envelope returned by a remote worker's `POST /v1/worker/dispatch`
/// and `GET /v1/worker/reconcile/<idempotency_key>` endpoints.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDispatchResponse {
    pub schema: String,
    pub worker_fingerprint: String,
    pub adapter_digest: String,
    pub idempotency_key: String,
    pub result_digest: String,
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RemoteAllowance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_error: Option<String>,
    pub signature: String,
}

/// Persisted remote worker target metadata stored atomically alongside a claimed launch
/// so interrupted remote dispatches can be reconciled after client crash without re-running.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PersistedRemoteTarget {
    pub pool_id: String,
    pub endpoint: String,
    pub worker_fingerprint: String,
    pub worker_verifying_key: String,
    pub adapter_digest: String,
    pub idempotency_key: String,
    pub os: Os,
    pub readiness_timeout_ms: u32,
}

impl PersistedRemoteTarget {
    pub fn from_target(
        target: &PoolTarget,
        adapter_digest: &str,
        idempotency_key: &str,
    ) -> Result<Self, PoolError> {
        let endpoint = target
            .endpoint
            .clone()
            .ok_or_else(|| PoolError::RemoteDispatch {
                pool: target.pool_id.clone(),
                detail: "remote pool target is missing endpoint".into(),
            })?;
        let worker_verifying_key =
            target
                .worker_verifying_key
                .clone()
                .ok_or_else(|| PoolError::SignatureInvalid {
                    pool: target.pool_id.clone(),
                    detail: "remote pool target is missing pinned worker_verifying_key".into(),
                })?;
        Ok(Self {
            pool_id: target.pool_id.clone(),
            endpoint,
            worker_fingerprint: target.worker_fingerprint.clone(),
            worker_verifying_key,
            adapter_digest: adapter_digest.to_owned(),
            idempotency_key: idempotency_key.to_owned(),
            os: target.os,
            readiness_timeout_ms: target.readiness_timeout_ms,
        })
    }

    pub fn to_pool_target(&self) -> PoolTarget {
        PoolTarget {
            pool_id: self.pool_id.clone(),
            dispatch_mode: PoolDispatchMode::Remote,
            endpoint: Some(self.endpoint.clone()),
            worker_fingerprint: self.worker_fingerprint.clone(),
            worker_verifying_key: Some(self.worker_verifying_key.clone()),
            lease_id: None,
            os: self.os,
            free_disk_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            floor_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            readiness_timeout_ms: self.readiness_timeout_ms,
        }
    }
}

fn verify_lease_grant_signature(
    response: &RemoteLeaseResponse,
    verifying_key: &VerifyingKey,
    pool_id: &str,
) -> Result<(), PoolError> {
    if response.schema != REMOTE_LEASE_RESPONSE_SCHEMA {
        return Err(PoolError::LeaseInvalid {
            pool: pool_id.to_owned(),
            detail: format!("unexpected lease response schema `{}`", response.schema),
        });
    }
    let preimage = lease_grant_signing_preimage(
        &response.lease_id,
        &response.pool_id,
        &response.worker_fingerprint,
        response.required_lanes,
        response.expires_in_ms,
    )?;
    let sig = decode_signature(&response.signature, pool_id)?;
    verifying_key
        .verify(&preimage, &sig)
        .map_err(|error| PoolError::SignatureInvalid {
            pool: pool_id.to_owned(),
            detail: format!("remote lease grant signature invalid: {error}"),
        })
}

pub(crate) fn verify_dispatch_response(
    response: &RemoteDispatchResponse,
    target: &PoolTarget,
    expected_adapter_digest: &str,
    expected_idempotency_key: &str,
) -> Result<(), PoolError> {
    if response.schema != REMOTE_DISPATCH_RESPONSE_SCHEMA {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!(
                "unexpected remote worker dispatch schema `{}`",
                response.schema
            ),
        });
    }
    if response.worker_fingerprint != target.worker_fingerprint {
        return Err(PoolError::WorkerFingerprintMismatch {
            pool: target.pool_id.clone(),
            expected: target.worker_fingerprint.clone(),
            actual: response.worker_fingerprint.clone(),
        });
    }
    if response.adapter_digest != expected_adapter_digest {
        return Err(PoolError::AdapterDigestMismatch {
            pool: target.pool_id.clone(),
            expected: expected_adapter_digest.to_owned(),
            actual: response.adapter_digest.clone(),
        });
    }
    if response.idempotency_key != expected_idempotency_key {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!(
                "remote worker idempotency_key mismatch: expected `{expected_idempotency_key}`, got `{}`",
                response.idempotency_key
            ),
        });
    }
    let computed_digest = compute_result_digest(&response.result, &target.pool_id)?;
    if response.result_digest != computed_digest {
        return Err(PoolError::SignatureInvalid {
            pool: target.pool_id.clone(),
            detail: "remote worker result_digest does not match canonical result".into(),
        });
    }
    let key_str =
        target
            .worker_verifying_key
            .as_deref()
            .ok_or_else(|| PoolError::SignatureInvalid {
                pool: target.pool_id.clone(),
                detail: "remote pool target is missing pinned worker_verifying_key".into(),
            })?;
    let verifying_key = decode_verifying_key(key_str, &target.pool_id)?;
    let preimage = dispatch_result_signing_preimage(
        &response.worker_fingerprint,
        &response.adapter_digest,
        &response.idempotency_key,
        &response.result_digest,
        response.usage,
        response.failed_error.as_deref(),
    )?;
    let sig = decode_signature(&response.signature, &target.pool_id)?;
    verifying_key
        .verify(&preimage, &sig)
        .map_err(|error| PoolError::SignatureInvalid {
            pool: target.pool_id.clone(),
            detail: format!("remote dispatch response signature invalid: {error}"),
        })
}

/// Dispatch an admitted remote pool call (connector) to its pinned remote worker endpoint.
/// Verifies exact `adapter_digest` and Ed25519 signature before accepting the result.
pub fn dispatch_remote_pool_call(
    target: &PoolTarget,
    call: &crate::reducer::execution::Call<'_>,
    effect: &crate::storage::EffectRequest,
) -> Result<Value, PoolError> {
    let (value, _usage) = dispatch_remote_pool_call_with_usage(target, call, effect, None)?;
    Ok(value)
}

/// Dispatch an admitted remote pool call (connector or agent/provider) to its pinned remote
/// worker endpoint, returning both the verified result and optional usage allowance.
pub fn dispatch_remote_pool_call_with_usage(
    target: &PoolTarget,
    call: &crate::reducer::execution::Call<'_>,
    effect: &crate::storage::EffectRequest,
    prepared_arguments: Option<Value>,
) -> Result<(Value, Option<RemoteAllowance>), PoolError> {
    if target.dispatch_mode != PoolDispatchMode::Remote {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: "pool target is not configured for remote dispatch".into(),
        });
    }
    if call.cancellation.load(Ordering::Acquire) {
        return Err(PoolError::Cancelled {
            pool: target.pool_id.clone(),
        });
    }
    let raw_endpoint = target
        .endpoint
        .as_deref()
        .ok_or_else(|| PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: "remote pool target is missing an endpoint".into(),
        })?;
    let lease_id = target
        .lease_id
        .as_deref()
        .ok_or_else(|| PoolError::LeaseInvalid {
            pool: target.pool_id.clone(),
            detail: "remote pool target is missing worker-issued lease_id".into(),
        })?;
    if target.worker_verifying_key.is_none() {
        return Err(PoolError::SignatureInvalid {
            pool: target.pool_id.clone(),
            detail: "remote pool target is missing pinned worker_verifying_key".into(),
        });
    }
    let endpoint = RemoteEndpoint::parse(raw_endpoint, &target.pool_id).map_err(|error| {
        PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: error.to_string(),
        }
    })?;
    let timeout = call.timeout.max(Duration::from_millis(1));
    let deadline = Instant::now() + timeout;
    let request = RemoteDispatchRequest {
        schema: REMOTE_DISPATCH_REQUEST_SCHEMA.into(),
        pool_id: target.pool_id.clone(),
        worker_fingerprint: target.worker_fingerprint.clone(),
        lease_id: lease_id.to_owned(),
        adapter_digest: call.pin.adapter_digest.clone(),
        run_id: effect.run_id.clone(),
        frame: effect.frame.as_str().to_owned(),
        idempotency_key: effect.idempotency_key.clone(),
        operation: call.operation.to_owned(),
        provider: call.provider.map(str::to_owned),
        arguments: prepared_arguments.unwrap_or_else(|| call.arguments.clone()),
        tools: call.tools.to_vec(),
        read_only: call.read_only,
        ceiling: Some(call.pin.ceiling.into()),
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
    };
    let request_bytes =
        serde_json::to_vec(&request).map_err(|error| PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("cannot serialize remote dispatch request: {error}"),
        })?;
    let exchange = http_exchange(
        &endpoint,
        "POST",
        "/v1/worker/dispatch",
        Some(&request_bytes),
        deadline,
        Some(call.cancellation),
        MAX_REMOTE_DISPATCH_RESPONSE_BYTES,
        &target.pool_id,
    );
    // The request may already have crossed the dispatch boundary.
    if let Err(dispatch_error) = &exchange
        && let Err(release_error) = release_remote_lease(&endpoint, &target.pool_id, lease_id)
    {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("{dispatch_error}; {release_error}"),
        });
    }
    let (status_code, body) = exchange?;

    if status_code != 200 {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("remote worker dispatch returned HTTP {status_code}"),
        });
    }
    let response: RemoteDispatchResponse =
        serde_json::from_slice(&body).map_err(|error| PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("malformed remote worker dispatch JSON: {error}"),
        })?;
    verify_dispatch_response(
        &response,
        target,
        &call.pin.adapter_digest,
        &effect.idempotency_key,
    )?;
    if let Some(detail) = response.failed_error {
        let Some(usage) = response.usage else {
            return Err(PoolError::RemoteDispatch {
                pool: target.pool_id.clone(),
                detail: format!("remote worker failed without usage: {detail}"),
            });
        };
        return Err(PoolError::RemoteUsageFailure {
            pool: target.pool_id.clone(),
            detail,
            usage,
        });
    }
    Ok((response.result, response.usage))
}

/// Reconcile an interrupted remote dispatch via `GET /v1/worker/reconcile/<idempotency_key>`.
/// Returns `Ok(Some((result, usage)))` when the worker has a verified signed completion record,
/// or `Ok(None)` when the worker has no record for that `idempotency_key` (HTTP 404).
pub fn reconcile_remote_pool_call(
    target: &PoolTarget,
    call: &crate::reducer::execution::Call<'_>,
    effect: &crate::storage::EffectRequest,
) -> Result<Option<(Value, Option<RemoteAllowance>)>, PoolError> {
    if target.dispatch_mode != PoolDispatchMode::Remote {
        return Ok(None);
    }
    if call.cancellation.load(Ordering::Acquire) {
        return Err(PoolError::Cancelled {
            pool: target.pool_id.clone(),
        });
    }
    let raw_endpoint = target
        .endpoint
        .as_deref()
        .ok_or_else(|| PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: "remote pool target is missing an endpoint for reconcile".into(),
        })?;
    let endpoint = RemoteEndpoint::parse(raw_endpoint, &target.pool_id)?;
    let timeout = call.timeout.max(Duration::from_millis(1));
    let deadline = Instant::now() + timeout;
    let suffix = format!(
        "/v1/worker/reconcile/{}",
        percent_encode_path_segment(&effect.idempotency_key)
    );
    let (status_code, body) = http_exchange(
        &endpoint,
        "GET",
        &suffix,
        None,
        deadline,
        Some(call.cancellation),
        MAX_REMOTE_DISPATCH_RESPONSE_BYTES,
        &target.pool_id,
    )?;
    if matches!(status_code, 202 | 404) {
        return Ok(None);
    }
    if status_code != 200 {
        return Err(PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("remote worker reconcile returned HTTP {status_code}"),
        });
    }
    let response: RemoteDispatchResponse =
        serde_json::from_slice(&body).map_err(|error| PoolError::RemoteDispatch {
            pool: target.pool_id.clone(),
            detail: format!("malformed remote worker reconcile JSON: {error}"),
        })?;
    verify_dispatch_response(
        &response,
        target,
        &call.pin.adapter_digest,
        &effect.idempotency_key,
    )?;
    if let Some(detail) = response.failed_error {
        let Some(usage) = response.usage else {
            return Err(PoolError::RemoteDispatch {
                pool: target.pool_id.clone(),
                detail: format!("remote worker reconcile failed without usage: {detail}"),
            });
        };
        return Err(PoolError::RemoteUsageFailure {
            pool: target.pool_id.clone(),
            detail,
            usage,
        });
    }
    Ok(Some((response.result, response.usage)))
}

fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone)]
enum RemoteEndpoint {
    Http {
        host: String,
        port: u16,
        base_path: String,
    },
    Unix {
        socket_path: PathBuf,
        base_path: String,
    },
}

impl RemoteEndpoint {
    fn parse(raw: &str, pool_id: &str) -> Result<Self, PoolError> {
        if raw.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err(PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "remote worker endpoint contains invalid whitespace or control characters"
                    .into(),
            });
        }
        if let Some(rest) = raw.strip_prefix("http://") {
            let (authority, path_part) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            if authority.is_empty() || authority.contains('@') {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "invalid HTTP remote worker authority".into(),
                });
            }
            let (host, port_str) = if let Some(ipv6) = authority.strip_prefix('[') {
                let (addr, tail) = ipv6.split_once(']').ok_or_else(|| PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "unterminated IPv6 host in remote worker endpoint".into(),
                })?;
                let port = tail.strip_prefix(':').ok_or_else(|| PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "HTTP remote worker endpoint requires an explicit port".into(),
                })?;
                (addr.to_owned(), port)
            } else {
                let (addr, port) =
                    authority
                        .rsplit_once(':')
                        .ok_or_else(|| PoolError::ProbeIo {
                            pool: pool_id.to_owned(),
                            detail: "HTTP remote worker endpoint requires host:port".into(),
                        })?;
                (addr.to_owned(), port)
            };
            let port = port_str.parse::<u16>().map_err(|_| PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: "invalid port in HTTP remote worker endpoint".into(),
            })?;
            if host.is_empty() || port == 0 {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "HTTP remote worker endpoint requires non-empty host and non-zero port"
                        .into(),
                });
            }
            return Ok(Self::Http {
                host,
                port,
                base_path: path_part.trim_end_matches('/').to_owned(),
            });
        }
        if let Some(rest) = raw
            .strip_prefix("unix://")
            .or_else(|| raw.strip_prefix("unix:"))
        {
            if rest.is_empty() || !rest.starts_with('/') {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "unix remote worker endpoint requires an absolute socket path".into(),
                });
            }
            return Ok(Self::Unix {
                socket_path: PathBuf::from(rest),
                base_path: String::new(),
            });
        }
        Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!(
                "unsupported remote worker endpoint scheme `{raw}` (expected http:// or unix://)"
            ),
        })
    }
}

pub(super) trait DeadlineSocket: Read + Write {
    fn set_io_timeouts(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl DeadlineSocket for TcpStream {
    fn set_io_timeouts(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
}

impl DeadlineSocket for UnixStream {
    fn set_io_timeouts(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
}

const IO_POLL_SLICE: Duration = Duration::from_millis(50);

fn check_cancelled(cancellation: Option<&AtomicBool>, pool_id: &str) -> Result<(), PoolError> {
    if cancellation.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(PoolError::Cancelled {
            pool: pool_id.to_owned(),
        });
    }
    Ok(())
}

fn remaining_before(deadline: Instant, pool_id: &str, phase: &str) -> Result<Duration, PoolError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(PoolError::DeadlineExceeded {
            pool: pool_id.to_owned(),
            detail: format!("call deadline exceeded during {phase}"),
        });
    }
    Ok(remaining)
}

#[allow(clippy::too_many_arguments)]
fn http_exchange(
    endpoint: &RemoteEndpoint,
    method: &str,
    suffix_path: &str,
    body: Option<&[u8]>,
    deadline: Instant,
    cancellation: Option<&AtomicBool>,
    max_response_bytes: usize,
    pool_id: &str,
) -> Result<(u16, Vec<u8>), PoolError> {
    check_cancelled(cancellation, pool_id)?;
    let _ = remaining_before(deadline, pool_id, "connect")?;

    let (host_header, full_path) = match endpoint {
        RemoteEndpoint::Http {
            host,
            port,
            base_path,
        } => {
            let formatted_host = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            (formatted_host, format!("{base_path}{suffix_path}"))
        }
        RemoteEndpoint::Unix { base_path, .. } => {
            ("localhost".to_owned(), format!("{base_path}{suffix_path}"))
        }
    };

    let mut request = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(payload) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");

    let raw_response = match endpoint {
        RemoteEndpoint::Http { host, port, .. } => {
            let addrs: Vec<_> = (host.as_str(), *port)
                .to_socket_addrs()
                .map_err(|error| PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: format!("cannot resolve remote worker endpoint: {error}"),
                })?
                .collect();
            if addrs.is_empty() {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: "remote worker endpoint resolved to no addresses".into(),
                });
            }
            let mut last_err = None;
            let mut stream = None;
            for addr in addrs {
                check_cancelled(cancellation, pool_id)?;
                let remaining = remaining_before(deadline, pool_id, "TCP connect")?;
                match TcpStream::connect_timeout(&addr, remaining) {
                    Ok(connected) => {
                        stream = Some(connected);
                        break;
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            let mut stream = stream.ok_or_else(|| PoolError::ProbeIo {
                pool: pool_id.to_owned(),
                detail: format!(
                    "cannot connect to remote worker endpoint: {}",
                    last_err
                        .map(|err| err.to_string())
                        .unwrap_or_else(|| "timed out".into())
                ),
            })?;
            write_and_read_bounded(
                &mut stream,
                request.as_bytes(),
                body,
                deadline,
                cancellation,
                max_response_bytes,
                pool_id,
            )?
        }
        RemoteEndpoint::Unix { socket_path, .. } => {
            check_cancelled(cancellation, pool_id)?;
            let _ = remaining_before(deadline, pool_id, "unix connect")?;
            let mut stream =
                UnixStream::connect(socket_path).map_err(|error| PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: format!("cannot connect to remote worker unix socket: {error}"),
                })?;
            write_and_read_bounded(
                &mut stream,
                request.as_bytes(),
                body,
                deadline,
                cancellation,
                max_response_bytes,
                pool_id,
            )?
        }
    };

    parse_http_response(&raw_response, pool_id)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn http_exchange_on_stream<S: DeadlineSocket>(
    stream: &mut S,
    endpoint: &RemoteEndpoint,
    method: &str,
    suffix_path: &str,
    body: Option<&[u8]>,
    deadline: Instant,
    cancellation: Option<&AtomicBool>,
    max_response_bytes: usize,
    pool_id: &str,
) -> Result<(u16, Vec<u8>), PoolError> {
    let (host_header, full_path) = match endpoint {
        RemoteEndpoint::Http {
            host,
            port,
            base_path,
        } => {
            let formatted_host = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            (formatted_host, format!("{base_path}{suffix_path}"))
        }
        RemoteEndpoint::Unix { base_path, .. } => {
            ("localhost".to_owned(), format!("{base_path}{suffix_path}"))
        }
    };
    let mut request = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(payload) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    let raw_response = write_and_read_bounded(
        stream,
        request.as_bytes(),
        body,
        deadline,
        cancellation,
        max_response_bytes,
        pool_id,
    )?;
    parse_http_response(&raw_response, pool_id)
}

fn configure_socket_timeout<S: DeadlineSocket>(
    stream: &S,
    slice: Duration,
    last_timeout: &mut Option<Duration>,
    pool_id: &str,
) -> Result<(), PoolError> {
    if *last_timeout == Some(slice) {
        return Ok(());
    }
    match stream.set_io_timeouts(Some(slice)) {
        Ok(()) => {
            *last_timeout = Some(slice);
            Ok(())
        }
        // On macOS, setsockopt(SO_RCVTIMEO) on a peer-closed Unix socket returns EINVAL.
        // If we already configured a bounded timeout earlier, allow the subsequent read/write
        // to observe EOF or EPIPE cleanly instead of aborting on EINVAL.
        Err(err) if err.kind() == io::ErrorKind::InvalidInput && last_timeout.is_some() => Ok(()),
        Err(error) => Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("cannot configure remote worker socket timeout: {error}"),
        }),
    }
}

fn write_all_with_deadline<S: DeadlineSocket>(
    stream: &mut S,
    mut data: &[u8],
    deadline: Instant,
    cancellation: Option<&AtomicBool>,
    last_timeout: &mut Option<Duration>,
    pool_id: &str,
    phase: &str,
) -> Result<(), PoolError> {
    while !data.is_empty() {
        check_cancelled(cancellation, pool_id)?;
        let remaining = remaining_before(deadline, pool_id, phase)?;
        let slice = remaining.min(IO_POLL_SLICE).max(Duration::from_millis(1));
        configure_socket_timeout(stream, slice, last_timeout, pool_id)?;
        match stream.write(data) {
            Ok(0) => {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: format!("remote worker socket closed during {phase}"),
                });
            }
            Ok(n) => data = &data[n..],
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: format!("failed during {phase} to remote worker: {error}"),
                });
            }
        }
    }
    Ok(())
}

fn write_and_read_bounded<S: DeadlineSocket>(
    stream: &mut S,
    headers: &[u8],
    body: Option<&[u8]>,
    deadline: Instant,
    cancellation: Option<&AtomicBool>,
    max_response_bytes: usize,
    pool_id: &str,
) -> Result<Vec<u8>, PoolError> {
    let mut last_timeout = None;
    write_all_with_deadline(
        stream,
        headers,
        deadline,
        cancellation,
        &mut last_timeout,
        pool_id,
        "request header write",
    )?;
    if let Some(payload) = body {
        write_all_with_deadline(
            stream,
            payload,
            deadline,
            cancellation,
            &mut last_timeout,
            pool_id,
            "request body write",
        )?;
    }
    check_cancelled(cancellation, pool_id)?;
    let _ = remaining_before(deadline, pool_id, "request flush")?;
    stream.flush().map_err(|error| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: format!("failed flushing request to remote worker: {error}"),
    })?;

    let mut response = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        check_cancelled(cancellation, pool_id)?;
        let remaining = remaining_before(deadline, pool_id, "response read")?;
        let slice = remaining.min(IO_POLL_SLICE).max(Duration::from_millis(1));
        configure_socket_timeout(stream, slice, &mut last_timeout, pool_id)?;
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&buf[..n]);
                if response.len() > max_response_bytes {
                    return Err(PoolError::ProbeIo {
                        pool: pool_id.to_owned(),
                        detail: format!(
                            "remote worker response exceeded maximum allowed size of {max_response_bytes} bytes"
                        ),
                    });
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail: format!("failed reading response from remote worker: {error}"),
                });
            }
        }
    }
    Ok(response)
}

fn parse_http_response(raw: &[u8], pool_id: &str) -> Result<(u16, Vec<u8>), PoolError> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: "malformed HTTP response from remote worker (missing header terminator)".into(),
        })?;
    let header_text = std::str::from_utf8(&raw[..header_end]).map_err(|_| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: "remote worker HTTP headers are not valid UTF-8".into(),
    })?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().ok_or_else(|| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: "missing HTTP status line from remote worker".into(),
    })?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or("");
    let code_str = status_parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!("unsupported HTTP version `{version}` from remote worker"),
        });
    }
    let status_code = code_str.parse::<u16>().map_err(|_| PoolError::ProbeIo {
        pool: pool_id.to_owned(),
        detail: format!("invalid HTTP status code `{code_str}` from remote worker"),
    })?;

    let mut content_length: Option<usize> = None;
    for header in lines {
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                return Err(PoolError::ProbeIo {
                    pool: pool_id.to_owned(),
                    detail:
                        "chunked transfer-encoding is not supported for remote worker responses"
                            .into(),
                });
            }
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length =
                    Some(
                        value
                            .trim()
                            .parse::<usize>()
                            .map_err(|_| PoolError::ProbeIo {
                                pool: pool_id.to_owned(),
                                detail: "invalid Content-Length header from remote worker".into(),
                            })?,
                    );
            }
        }
    }

    let body = &raw[header_end + 4..];
    if let Some(expected_len) = content_length
        && body.len() != expected_len
    {
        return Err(PoolError::ProbeIo {
            pool: pool_id.to_owned(),
            detail: format!(
                "remote worker HTTP body length {} did not match Content-Length {}",
                body.len(),
                expected_len
            ),
        });
    }
    Ok((status_code, body.to_vec()))
}

impl WorkerProbe for LocalHostProbe {
    fn inspect(&self, pool: &ResolvedPool<'_>) -> Result<WorkerStatus, PoolError> {
        let stats = statvfs(&self.volume_path).map_err(|error| PoolError::ProbeIo {
            pool: pool.id.clone(),
            detail: error.to_string(),
        })?;
        #[allow(clippy::unnecessary_cast)]
        let free_disk_bytes =
            (stats.blocks_available() as u64).saturating_mul(stats.fragment_size() as u64);
        Ok(WorkerStatus {
            ready: self.ready,
            reason: self.not_ready_reason.clone(),
            os: Os::current(),
            worker_fingerprint: self.worker_fingerprint.clone(),
            placement_labels: self.placement_labels.clone(),
            active_lanes: self.active_lanes,
            available_shm_bytes: self.available_shm_bytes,
            free_disk_bytes,
        })
    }
}

/// Advisory `flock` guard on `<lock_dir>/launch.lock`.
#[derive(Debug)]
pub struct LaunchLock {
    pool_id: String,
    path: PathBuf,
    _guard: Flock<File>,
}

impl LaunchLock {
    /// Acquire a non-blocking exclusive advisory lock on `<lock_dir>/launch.lock`.
    /// Refuses symlinks with `O_NOFOLLOW`.
    pub fn try_acquire(lock_dir: &Path, pool_id: &str) -> Result<Self, PoolError> {
        Self::acquire(lock_dir, pool_id, false).map(|(lock, _)| lock)
    }

    /// Serialize read-only authority lookups without clearing an unresolved execution fence.
    pub(super) fn acquire_for_lookup(
        lock_dir: &Path,
        pool_id: &str,
    ) -> Result<(Self, bool), PoolError> {
        Self::acquire(lock_dir, pool_id, true)
    }

    fn acquire(
        lock_dir: &Path,
        pool_id: &str,
        allow_read_only_lookup: bool,
    ) -> Result<(Self, bool), PoolError> {
        let path = lock_dir.join(LAUNCH_LOCK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(OFlag::O_NOFOLLOW.bits())
            .open(&path)
            .map_err(|error| PoolError::LaunchLockIo {
                pool: pool_id.to_owned(),
                path: path.clone(),
                detail: error.to_string(),
            })?;
        let guard = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| {
            if errno == Errno::EWOULDBLOCK || errno == Errno::EAGAIN {
                PoolError::LaunchLockBusy {
                    pool: pool_id.to_owned(),
                    path: path.clone(),
                }
            } else {
                PoolError::LaunchLockIo {
                    pool: pool_id.to_owned(),
                    path: path.clone(),
                    detail: errno.to_string(),
                }
            }
        })?;
        let active_path = lock_dir.join(ACTIVE_WORKER_CALL_FILE);
        match fs::symlink_metadata(&active_path) {
            Ok(_) => {
                #[cfg(target_os = "linux")]
                let terminated = af_connector::worker_namespace_terminated(&active_path);
                #[cfg(not(target_os = "linux"))]
                let terminated = false;
                if !terminated {
                    if allow_read_only_lookup {
                        return Ok((
                            Self {
                                pool_id: pool_id.to_owned(),
                                path,
                                _guard: guard,
                            },
                            true,
                        ));
                    }
                    return Err(PoolError::UnconfirmedWorkerExit {
                        pool: pool_id.to_owned(),
                        path: active_path,
                    });
                }
                fs::remove_file(&active_path)
                    .and_then(|()| File::open(lock_dir)?.sync_all())
                    .map_err(|error| PoolError::LaunchLockIo {
                        pool: pool_id.to_owned(),
                        path: active_path,
                        detail: error.to_string(),
                    })?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(PoolError::LaunchLockIo {
                    pool: pool_id.to_owned(),
                    path,
                    detail: error.to_string(),
                });
            }
        }
        Ok((
            Self {
                pool_id: pool_id.to_owned(),
                path,
                _guard: guard,
            },
            false,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keep a durable fence if the process dies before its supervised handler returns.
    /// A separate local placement uses the same lock and checks the fence under the flock.
    pub fn run_worker_call<T>(
        &self,
        call: impl FnOnce(&af_connector::WorkerFence) -> T,
    ) -> Result<T, PoolError> {
        self.run_worker_call_preserving_outcome(call)
            .map_err(|(error, _)| error)
    }

    pub(crate) fn run_worker_call_preserving_outcome<T>(
        &self,
        call: impl FnOnce(&af_connector::WorkerFence) -> T,
    ) -> Result<T, (PoolError, Option<T>)> {
        let directory = self.path.parent().expect("launch lock has a directory");
        let marker = directory.join(ACTIVE_WORKER_CALL_FILE);
        let io_error = |error: io::Error| PoolError::LaunchLockIo {
            pool: self.pool_id.clone(),
            path: marker.clone(),
            detail: error.to_string(),
        };
        let parent = File::open(directory).map_err(|e| (io_error(e), None))?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)
            .and_then(|file| file.sync_all())
            .and_then(|()| parent.sync_all())
            .map_err(|e| (io_error(e), None))?;
        let fence = af_connector::WorkerFence::new(marker.clone());
        let outcome = call(&fence);
        // The launcher can be reaped before the kernel finishes tearing down
        // its PID namespace. Hold the volume lock during this bounded grace.
        #[cfg(target_os = "linux")]
        for _ in 0..20 {
            if fence.can_clear() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !fence.can_clear() {
            return Err((
                PoolError::UnconfirmedWorkerExit {
                    pool: self.pool_id.clone(),
                    path: marker,
                },
                Some(outcome),
            ));
        }
        if let Err(error) = fs::remove_file(&marker).and_then(|()| parent.sync_all()) {
            return Err((io_error(error), Some(outcome)));
        }
        Ok(outcome)
    }
}

/// Admitted worker routing metadata extracted from a live `PoolLease`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolTarget {
    pub pool_id: String,
    pub dispatch_mode: PoolDispatchMode,
    pub endpoint: Option<String>,
    pub worker_fingerprint: String,
    pub worker_verifying_key: Option<String>,
    pub lease_id: Option<String>,
    pub os: Os,
    pub free_disk_bytes: u64,
    pub floor_bytes: u64,
    pub readiness_timeout_ms: u32,
}

#[derive(Debug)]
struct LaneReservation {
    counter: Arc<AtomicU32>,
    lanes: u32,
}

impl Drop for LaneReservation {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.lanes, Ordering::AcqRel);
    }
}

#[derive(Debug)]
struct RemoteLeaseGuard {
    endpoint: RemoteEndpoint,
    pool_id: String,
    lease_id: String,
}

impl Drop for RemoteLeaseGuard {
    fn drop(&mut self) {
        let _ = release_remote_lease(&self.endpoint, &self.pool_id, &self.lease_id);
    }
}

fn release_remote_lease(
    endpoint: &RemoteEndpoint,
    pool_id: &str,
    lease_id: &str,
) -> Result<(), PoolError> {
    let req = RemoteLeaseReleaseRequest {
        schema: REMOTE_LEASE_RELEASE_SCHEMA.into(),
        lease_id: lease_id.into(),
    };
    let failure = |detail| PoolError::RemoteDispatch {
        pool: pool_id.to_owned(),
        detail,
    };
    let bytes = serde_json::to_vec(&req).map_err(|error| failure(error.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match http_exchange(
            endpoint,
            "POST",
            "/v1/worker/lease/release",
            Some(&bytes),
            deadline.min(Instant::now() + Duration::from_millis(500)),
            None,
            MAX_REMOTE_PROBE_RESPONSE_BYTES,
            pool_id,
        ) {
            // Accepted means the active handler has been signalled. Only the worker may
            // release the volume after the handler has stopped.
            Ok((status @ (200 | 202), body))
                if serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|body| body["released"].as_bool())
                    == Some(status == 200) =>
            {
                return Ok(());
            }
            Ok((400..=499, _)) => return Err(failure("worker refused lease release".into())),
            Ok(_) | Err(_) => std::thread::sleep(
                Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
            ),
        }
    }
    Err(failure(
        "worker lease release was not confirmed before its deadline".into(),
    ))
}

/// Proof that pool placement passed `launch.lock`, worker readiness, hardware
/// fingerprint, label/capacity, and disk-floor admission.
#[derive(Debug)]
pub struct PoolLease {
    pub pool_id: String,
    pub dispatch_mode: PoolDispatchMode,
    pub endpoint: Option<String>,
    pub worker_fingerprint: String,
    pub worker_verifying_key: Option<String>,
    pub lease_id: Option<String>,
    pub os: Os,
    pub free_disk_bytes: u64,
    pub floor_bytes: u64,
    pub readiness_timeout_ms: u32,
    launch_lock: Option<LaunchLock>,
    _lane_reservation: Option<LaneReservation>,
    _remote_lease: Option<RemoteLeaseGuard>,
}

impl PoolLease {
    pub(crate) fn local_launch_lock(&self) -> Option<&LaunchLock> {
        self.launch_lock.as_ref()
    }

    pub fn launch_lock_path(&self) -> Option<&Path> {
        self.launch_lock.as_ref().map(LaunchLock::path)
    }

    pub fn target(&self) -> PoolTarget {
        PoolTarget {
            pool_id: self.pool_id.clone(),
            dispatch_mode: self.dispatch_mode,
            endpoint: self.endpoint.clone(),
            worker_fingerprint: self.worker_fingerprint.clone(),
            worker_verifying_key: self.worker_verifying_key.clone(),
            lease_id: self.lease_id.clone(),
            os: self.os,
            free_disk_bytes: self.free_disk_bytes,
            floor_bytes: self.floor_bytes,
            readiness_timeout_ms: self.readiness_timeout_ms,
        }
    }
}

/// Production remote pool admission: probes the remote worker's `GET /v1/worker/status`,
/// validates readiness/fingerprint/labels/capacity/SHM/disk-floor, and atomically acquires
/// the worker's OWN `launch.lock` via `POST /v1/worker/lease`, verifying the worker's
/// Ed25519 signature over the lease grant using the pool's pinned `worker_verifying_key`.
///
/// Independent clients with separate XDG state directories targeting the same worker are
/// serialized by the worker's own `launch.lock` (never by a client-local state dir lock).
pub fn admit_remote_pool_placement(
    env: &Environment,
    request: &PlacementRequest,
    cancellation: Option<&AtomicBool>,
) -> Result<PoolLease, PoolError> {
    let resolved = env.resolve_pool(&request.pool_ref)?;
    let pool = resolved.pool;
    let pool_id = resolved.id.clone();

    if pool.effective_dispatch_mode() != PoolDispatchMode::Remote {
        return Err(PoolError::InvalidPool(
            pool_id,
            "admit_remote_pool_placement requires dispatch_mode = remote".into(),
        ));
    }
    if pool.require_launch_lock == Some(false) {
        return Err(PoolError::InvalidPool(
            pool_id,
            "require_launch_lock cannot be false; launch.lock is mandatory".into(),
        ));
    }
    let floor_bytes = pool.effective_min_free_disk_bytes();
    if pool
        .min_free_disk_bytes
        .is_some_and(|bytes| bytes < MANDATORY_MIN_FREE_DISK_BYTES)
    {
        return Err(PoolError::InvalidPool(
            pool_id,
            format!(
                "min_free_disk_bytes must be at least {MANDATORY_MIN_FREE_DISK_BYTES} bytes (12 GiB)"
            ),
        ));
    }
    let raw_endpoint = pool.endpoint.as_deref().ok_or_else(|| {
        PoolError::InvalidPool(
            pool_id.clone(),
            "remote dispatch_mode requires a non-empty endpoint".into(),
        )
    })?;
    let verifying_key_b64 =
        pool.worker_verifying_key
            .as_deref()
            .ok_or_else(|| PoolError::SignatureInvalid {
                pool: pool_id.clone(),
                detail: "remote pool requires a pinned worker_verifying_key".into(),
            })?;
    let verifying_key = decode_verifying_key(verifying_key_b64, &pool_id)?;
    let endpoint = RemoteEndpoint::parse(raw_endpoint, &pool_id)?;
    let timeout = Duration::from_millis(u64::from(
        pool.effective_readiness_timeout_ms()
            .min(MAX_READINESS_TIMEOUT_MS),
    ));
    let deadline = Instant::now() + timeout;

    // 1. Probe worker live status.
    let (status_code, body) = http_exchange(
        &endpoint,
        "GET",
        "/v1/worker/status",
        None,
        deadline,
        cancellation,
        MAX_REMOTE_PROBE_RESPONSE_BYTES,
        &pool_id,
    )?;
    if status_code != 200 {
        return Err(PoolError::ProbeIo {
            pool: pool_id,
            detail: format!("remote worker status probe returned HTTP {status_code}"),
        });
    }
    let payload: RemoteWorkerStatusPayload =
        serde_json::from_slice(&body).map_err(|error| PoolError::ProbeIo {
            pool: pool_id.clone(),
            detail: format!("malformed remote worker status JSON: {error}"),
        })?;
    let status = WorkerStatus {
        ready: payload.ready,
        reason: payload.reason,
        os: payload.os,
        worker_fingerprint: payload.worker_fingerprint,
        placement_labels: payload.placement_labels,
        active_lanes: payload.active_lanes,
        available_shm_bytes: payload.available_shm_bytes,
        free_disk_bytes: payload.free_disk_bytes,
    };
    validate_worker_status(&pool_id, pool, request, &status, floor_bytes)?;

    // 2. Atomically acquire the worker's own launch.lock and lane reservation via POST /v1/worker/lease.
    let lease_req = RemoteLeaseRequest {
        schema: REMOTE_LEASE_REQUEST_SCHEMA.into(),
        pool_id: pool_id.clone(),
        worker_fingerprint: pool.worker_fingerprint.clone(),
        required_lanes: request.required_lanes,
        required_shm_bytes: request.required_shm_bytes,
        min_free_disk_bytes: floor_bytes,
        ttl_ms: DEFAULT_LEASE_TTL_MS,
    };
    let lease_req_bytes =
        serde_json::to_vec(&lease_req).map_err(|error| PoolError::LeaseInvalid {
            pool: pool_id.clone(),
            detail: format!("cannot serialize remote lease request: {error}"),
        })?;
    let (lease_status, lease_body) = http_exchange(
        &endpoint,
        "POST",
        "/v1/worker/lease",
        Some(&lease_req_bytes),
        deadline,
        cancellation,
        MAX_REMOTE_PROBE_RESPONSE_BYTES,
        &pool_id,
    )?;
    if lease_status == 409 {
        return Err(PoolError::LaunchLockBusy {
            pool: pool_id,
            path: PathBuf::from(format!("{raw_endpoint}/launch.lock")),
        });
    }
    if lease_status != 200 {
        return Err(PoolError::LeaseInvalid {
            pool: pool_id,
            detail: format!("remote worker lease returned HTTP {lease_status}"),
        });
    }
    let lease_resp: RemoteLeaseResponse =
        serde_json::from_slice(&lease_body).map_err(|error| PoolError::LeaseInvalid {
            pool: pool_id.clone(),
            detail: format!("malformed remote lease response JSON: {error}"),
        })?;
    if lease_resp.pool_id != pool_id
        || lease_resp.worker_fingerprint != pool.worker_fingerprint
        || lease_resp.required_lanes != request.required_lanes
    {
        return Err(PoolError::LeaseInvalid {
            pool: pool_id,
            detail: "remote lease response fields did not match request".into(),
        });
    }
    verify_lease_grant_signature(&lease_resp, &verifying_key, &pool_id)?;

    Ok(PoolLease {
        pool_id: pool_id.clone(),
        dispatch_mode: PoolDispatchMode::Remote,
        endpoint: pool.endpoint.clone(),
        worker_fingerprint: status.worker_fingerprint,
        worker_verifying_key: Some(verifying_key_b64.to_owned()),
        lease_id: Some(lease_resp.lease_id.clone()),
        os: status.os,
        free_disk_bytes: status.free_disk_bytes,
        floor_bytes,
        readiness_timeout_ms: pool.effective_readiness_timeout_ms(),
        launch_lock: None,
        _lane_reservation: None,
        _remote_lease: Some(RemoteLeaseGuard {
            endpoint,
            pool_id,
            lease_id: lease_resp.lease_id,
        }),
    })
}

fn validate_worker_status(
    pool_id: &str,
    pool: &Pool,
    request: &PlacementRequest,
    status: &WorkerStatus,
    floor_bytes: u64,
) -> Result<(), PoolError> {
    if !status.ready {
        return Err(PoolError::WorkerNotReady {
            pool: pool_id.to_owned(),
            reason: status
                .reason
                .clone()
                .unwrap_or_else(|| "worker reported not ready".into()),
        });
    }
    if !pool.os_targets.contains(&status.os) {
        return Err(PoolError::OsTargetMismatch {
            pool: pool_id.to_owned(),
            actual: status.os,
        });
    }
    if status.worker_fingerprint != pool.worker_fingerprint {
        return Err(PoolError::WorkerFingerprintMismatch {
            pool: pool_id.to_owned(),
            expected: pool.worker_fingerprint.clone(),
            actual: status.worker_fingerprint.clone(),
        });
    }
    if let Some(expected) = &request.expected_worker_fingerprint
        && status.worker_fingerprint != *expected
    {
        return Err(PoolError::WorkerFingerprintMismatch {
            pool: pool_id.to_owned(),
            expected: expected.clone(),
            actual: status.worker_fingerprint.clone(),
        });
    }
    for label in pool
        .placement_labels
        .iter()
        .chain(request.required_labels.iter())
    {
        if !status.placement_labels.contains(label) {
            return Err(PoolError::PlacementLabelMismatch {
                pool: pool_id.to_owned(),
                label: label.clone(),
            });
        }
    }
    if request.required_lanes == 0
        || status
            .active_lanes
            .checked_add(request.required_lanes)
            .is_none_or(|lanes| lanes > pool.max_lanes)
    {
        return Err(PoolError::CapacityExhausted {
            pool: pool_id.to_owned(),
            active: status.active_lanes,
            requested: request.required_lanes,
            max: pool.max_lanes,
        });
    }
    if request.required_shm_bytes > pool.max_shm_bytes
        || request.required_shm_bytes > status.available_shm_bytes
    {
        return Err(PoolError::ShmInsufficient {
            pool: pool_id.to_owned(),
            requested: request.required_shm_bytes,
            available: status.available_shm_bytes,
            max: pool.max_shm_bytes,
        });
    }
    if status.free_disk_bytes < floor_bytes {
        return Err(PoolError::DiskFloorRefused {
            pool: pool_id.to_owned(),
            free_bytes: status.free_disk_bytes,
            floor_bytes,
        });
    }
    Ok(())
}

/// Resolve and admit a worker pool placement request against `afl-env/1`,
/// enforcing `launch.lock`, worker readiness, fingerprint/OS/label/capacity
/// checks, and minimum free disk floor.
pub fn admit_pool_placement(
    env: &Environment,
    request: &PlacementRequest,
    lock_dir: &Path,
    probe: &dyn WorkerProbe,
) -> Result<PoolLease, PoolError> {
    admit_pool_placement_with_lanes(env, request, lock_dir, probe, None)
}

/// Like [`admit_pool_placement`], and also increments/decrements a runtime
/// `active_lanes` counter for the lifetime of the returned [`PoolLease`].
pub fn admit_pool_placement_with_lanes(
    env: &Environment,
    request: &PlacementRequest,
    lock_dir: &Path,
    probe: &dyn WorkerProbe,
    active_lanes_counter: Option<Arc<AtomicU32>>,
) -> Result<PoolLease, PoolError> {
    let resolved = env.resolve_pool(&request.pool_ref)?;
    let pool = resolved.pool;
    let pool_id = resolved.id.clone();

    if pool.require_launch_lock == Some(false) {
        return Err(PoolError::InvalidPool(
            pool_id,
            "require_launch_lock cannot be false; launch.lock is mandatory".into(),
        ));
    }
    if pool
        .min_free_disk_bytes
        .is_some_and(|bytes| bytes < MANDATORY_MIN_FREE_DISK_BYTES)
    {
        return Err(PoolError::InvalidPool(
            pool_id,
            format!(
                "min_free_disk_bytes must be at least {MANDATORY_MIN_FREE_DISK_BYTES} bytes (12 GiB)"
            ),
        ));
    }

    let launch_lock = Some(LaunchLock::try_acquire(lock_dir, &pool_id)?);

    let status = probe.inspect(&resolved)?;
    if !status.ready {
        return Err(PoolError::WorkerNotReady {
            pool: pool_id,
            reason: status
                .reason
                .unwrap_or_else(|| "worker reported not ready".into()),
        });
    }
    if !pool.os_targets.contains(&status.os) {
        return Err(PoolError::OsTargetMismatch {
            pool: pool_id,
            actual: status.os,
        });
    }
    if status.worker_fingerprint != pool.worker_fingerprint {
        return Err(PoolError::WorkerFingerprintMismatch {
            pool: pool_id,
            expected: pool.worker_fingerprint.clone(),
            actual: status.worker_fingerprint,
        });
    }
    if let Some(expected) = &request.expected_worker_fingerprint
        && status.worker_fingerprint != *expected
    {
        return Err(PoolError::WorkerFingerprintMismatch {
            pool: pool_id,
            expected: expected.clone(),
            actual: status.worker_fingerprint,
        });
    }
    for label in pool
        .placement_labels
        .iter()
        .chain(request.required_labels.iter())
    {
        if !status.placement_labels.contains(label) {
            return Err(PoolError::PlacementLabelMismatch {
                pool: pool_id,
                label: label.clone(),
            });
        }
    }
    if request.required_lanes == 0
        || status
            .active_lanes
            .checked_add(request.required_lanes)
            .is_none_or(|lanes| lanes > pool.max_lanes)
    {
        return Err(PoolError::CapacityExhausted {
            pool: pool_id,
            active: status.active_lanes,
            requested: request.required_lanes,
            max: pool.max_lanes,
        });
    }
    if request.required_shm_bytes > pool.max_shm_bytes
        || request.required_shm_bytes > status.available_shm_bytes
    {
        return Err(PoolError::ShmInsufficient {
            pool: pool_id,
            requested: request.required_shm_bytes,
            available: status.available_shm_bytes,
            max: pool.max_shm_bytes,
        });
    }
    let floor_bytes = pool.effective_min_free_disk_bytes();
    if status.free_disk_bytes < floor_bytes {
        return Err(PoolError::DiskFloorRefused {
            pool: pool_id,
            free_bytes: status.free_disk_bytes,
            floor_bytes,
        });
    }

    let lane_reservation = active_lanes_counter.map(|counter| {
        counter.fetch_add(request.required_lanes, Ordering::AcqRel);
        LaneReservation {
            counter,
            lanes: request.required_lanes,
        }
    });

    Ok(PoolLease {
        pool_id,
        dispatch_mode: pool.effective_dispatch_mode(),
        endpoint: pool.endpoint.clone(),
        worker_fingerprint: status.worker_fingerprint,
        worker_verifying_key: pool.worker_verifying_key.clone(),
        lease_id: None,
        os: status.os,
        free_disk_bytes: status.free_disk_bytes,
        floor_bytes,
        readiness_timeout_ms: pool.effective_readiness_timeout_ms(),
        launch_lock,
        _lane_reservation: lane_reservation,
        _remote_lease: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ENV: &str = r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[pools.bench_pool]
os_targets = ["linux"]
worker_fingerprint = "hw:epyc-9354-linux-x86_64:rev4"
max_lanes = 32
max_shm_bytes = 34359738368
placement_labels = ["af-homelab-pool", "isolated-bench"]
dispatch_mode = "remote"
endpoint = "ssh://bench-01.homelab.lan"
min_free_disk_bytes = 12884901888
require_launch_lock = true
readiness_timeout_ms = 15000
"#;

    struct StaticProbe(WorkerStatus);

    impl WorkerProbe for StaticProbe {
        fn inspect(&self, _pool: &ResolvedPool<'_>) -> Result<WorkerStatus, PoolError> {
            Ok(self.0.clone())
        }
    }

    fn healthy_bench_status() -> WorkerStatus {
        WorkerStatus {
            ready: true,
            reason: None,
            os: Os::Linux,
            worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4".into(),
            placement_labels: ["af-homelab-pool", "isolated-bench"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            active_lanes: 4,
            available_shm_bytes: 16 * 1024 * 1024 * 1024,
            free_disk_bytes: 64 * 1024 * 1024 * 1024,
        }
    }

    #[test]
    fn parses_remote_bench_pool_and_admits_with_launch_lock() {
        let env = Environment::parse(SAMPLE_ENV).unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let probe = StaticProbe(healthy_bench_status());
        let lease = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        )
        .unwrap();
        assert_eq!(lease.pool_id, "bench_pool");
        assert_eq!(lease.dispatch_mode, PoolDispatchMode::Remote);
        assert_eq!(
            lease.endpoint.as_deref(),
            Some("ssh://bench-01.homelab.lan")
        );
        assert_eq!(lease.floor_bytes, DEFAULT_MIN_FREE_DISK_BYTES);
        assert!(lease.launch_lock_path().is_some());

        // While the lease holds launch.lock, a concurrent admission must fail closed.
        let busy = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        )
        .unwrap_err();
        assert!(matches!(busy, PoolError::LaunchLockBusy { .. }));

        // Dropping the lease releases launch.lock for the next dispatch.
        drop(lease);
        let second = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        );
        assert!(second.is_ok());
    }

    #[test]
    fn refuses_not_ready_worker_and_releases_launch_lock() {
        let env = Environment::parse(SAMPLE_ENV).unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let mut status = healthy_bench_status();
        status.ready = false;
        status.reason = Some("thermal throttling".into());
        let err = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(status),
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::WorkerNotReady { .. }));

        // Lock must not be leaked after refusal.
        let retry = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(healthy_bench_status()),
        );
        assert!(retry.is_ok());
    }

    #[test]
    fn refuses_below_minimum_disk_floor() {
        let env = Environment::parse(SAMPLE_ENV).unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let mut status = healthy_bench_status();
        status.free_disk_bytes = DEFAULT_MIN_FREE_DISK_BYTES - 1;
        let err = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(status),
        )
        .unwrap_err();
        assert_eq!(
            err,
            PoolError::DiskFloorRefused {
                pool: "bench_pool".into(),
                free_bytes: DEFAULT_MIN_FREE_DISK_BYTES - 1,
                floor_bytes: DEFAULT_MIN_FREE_DISK_BYTES,
            }
        );
    }

    #[test]
    fn refuses_fingerprint_and_label_mismatches_and_remote_without_endpoint() {
        let env = Environment::parse(SAMPLE_ENV).unwrap();
        let lock_dir = tempfile::tempdir().unwrap();
        let mut wrong_fp = healthy_bench_status();
        wrong_fp.worker_fingerprint = "hw:apple-m4-darwin-arm64:rev1".into();
        let err = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(wrong_fp),
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::WorkerFingerprintMismatch { .. }));

        let mut missing_label = healthy_bench_status();
        missing_label.placement_labels.remove("isolated-bench");
        let err = admit_pool_placement(
            &env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(missing_label),
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::PlacementLabelMismatch { .. }));

        let bad_remote = SAMPLE_ENV.replace("endpoint = \"ssh://bench-01.homelab.lan\"\n", "");
        let err = Environment::parse(&bad_remote).unwrap_err();
        assert!(matches!(err, PoolError::InvalidPool(..)));
    }

    #[test]
    fn refuses_launch_lock_and_disk_floor_bypasses_and_allows_higher_floor() {
        let lock_dir = tempfile::tempdir().unwrap();
        let probe = StaticProbe(healthy_bench_status());

        // Bypass attempt 1: require_launch_lock = false rejected at parse time.
        let no_lock_toml =
            SAMPLE_ENV.replace("require_launch_lock = true", "require_launch_lock = false");
        let err = Environment::parse(&no_lock_toml).unwrap_err();
        assert!(matches!(err, PoolError::InvalidPool(ref id, _) if id == "bench_pool"));

        // Bypass attempt 1b: require_launch_lock = false rejected at admission even if constructed directly.
        let mut bypassed_env = Environment::parse(SAMPLE_ENV).unwrap();
        bypassed_env
            .pools
            .get_mut("bench_pool")
            .unwrap()
            .require_launch_lock = Some(false);
        let err = admit_pool_placement(
            &bypassed_env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::InvalidPool(ref id, _) if id == "bench_pool"));

        // Bypass attempt 2: min_free_disk_bytes below 12 GiB rejected at parse time.
        let low_floor_toml = SAMPLE_ENV.replace(
            "min_free_disk_bytes = 12884901888",
            "min_free_disk_bytes = 1073741824",
        );
        let err = Environment::parse(&low_floor_toml).unwrap_err();
        assert!(matches!(err, PoolError::InvalidPool(ref id, _) if id == "bench_pool"));

        // Bypass attempt 2b: min_free_disk_bytes below 12 GiB rejected at admission even if constructed directly.
        let mut low_floor_env = Environment::parse(SAMPLE_ENV).unwrap();
        low_floor_env
            .pools
            .get_mut("bench_pool")
            .unwrap()
            .min_free_disk_bytes = Some(MANDATORY_MIN_FREE_DISK_BYTES - 1);
        let err = admit_pool_placement(
            &low_floor_env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::InvalidPool(ref id, _) if id == "bench_pool"));

        // Raising the floor above 12 GiB (e.g. 24 GiB) is permitted and enforced.
        let raised_floor = 24 * 1024 * 1024 * 1024u64;
        let raised_toml = SAMPLE_ENV.replace(
            "min_free_disk_bytes = 12884901888",
            &format!("min_free_disk_bytes = {raised_floor}"),
        );
        let raised_env = Environment::parse(&raised_toml).unwrap();
        let mut status = healthy_bench_status();
        status.free_disk_bytes = raised_floor - 1;
        let err = admit_pool_placement(
            &raised_env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &StaticProbe(status),
        )
        .unwrap_err();
        assert_eq!(
            err,
            PoolError::DiskFloorRefused {
                pool: "bench_pool".into(),
                free_bytes: raised_floor - 1,
                floor_bytes: raised_floor,
            }
        );

        let lease = admit_pool_placement(
            &raised_env,
            &PlacementRequest::for_pool("env.bench_pool"),
            lock_dir.path(),
            &probe,
        )
        .unwrap();
        assert_eq!(lease.floor_bytes, raised_floor);
    }

    #[allow(clippy::too_many_arguments)]
    fn exchange_with_worker(
        server: &Arc<PoolWorkerServer<'static>>,
        endpoint: &RemoteEndpoint,
        method: &str,
        suffix_path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
        cancellation: Option<&AtomicBool>,
        pool_id: &str,
    ) -> Result<(u16, Vec<u8>), PoolError> {
        let (mut client, mut srv) = UnixStream::pair().unwrap();
        let server_clone = Arc::clone(server);
        let handle = std::thread::spawn(move || server_clone.handle_stream(&mut srv));
        let res = http_exchange_on_stream(
            &mut client,
            endpoint,
            method,
            suffix_path,
            body,
            Instant::now() + timeout,
            cancellation,
            MAX_REMOTE_DISPATCH_RESPONSE_BYTES,
            pool_id,
        );
        drop(client);
        let _ = handle.join().unwrap();
        res
    }

    #[test]
    fn remote_lease_release_retries_an_interrupted_control_exchange() {
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("worker.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = RemoteEndpoint::Unix {
            socket_path,
            base_path: String::new(),
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(3);
                let accept = || loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "release exchange never arrived");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept failed: {error}"),
                    }
                };
                drop(accept());
                let mut control = accept();
                control.set_io_timeouts(Some(Duration::from_secs(1))).unwrap();
                let expected = br#"{"schema":"afl/remote-worker-lease-release@1","lease_id":"original-lease"}"#;
                let mut request = Vec::new();
                while !request.ends_with(expected) {
                    let mut byte = [0];
                    control.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                    assert!(request.len() < 1024);
                }
                assert!(request.starts_with(b"POST /v1/worker/lease/release HTTP/1.1\r\n"));
                control.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 18\r\n\r\n{\"released\":false}").unwrap();
            });
            release_remote_lease(&endpoint, "fixture", "original-lease").unwrap();
            worker.join().unwrap();
        });
    }

    #[test]
    fn remote_worker_endpoint_parsing_validates_schemes_and_rejects_malformed() {
        assert!(matches!(
            RemoteEndpoint::parse("http://127.0.0.1:8080/worker", "p"),
            Ok(RemoteEndpoint::Http { ref host, port: 8080, ref base_path })
                if host == "127.0.0.1" && base_path == "/worker"
        ));
        assert!(matches!(
            RemoteEndpoint::parse("http://[::1]:9090", "p"),
            Ok(RemoteEndpoint::Http { ref host, port: 9090, ref base_path })
                if host == "::1" && base_path.is_empty()
        ));
        assert!(matches!(
            RemoteEndpoint::parse("unix:///tmp/af-worker.sock", "p"),
            Ok(RemoteEndpoint::Unix { ref socket_path, .. })
                if socket_path == Path::new("/tmp/af-worker.sock")
        ));
        for bad in [
            "ssh://bench-01.homelab.lan",
            "http://bench-01",
            "http://bench-01:0",
            "http://127.0.0.1:8080/bad\r\nHeader: x",
            "unix://relative/path.sock",
        ] {
            assert!(
                RemoteEndpoint::parse(bad, "p").is_err(),
                "expected invalid endpoint `{bad}` to fail closed"
            );
        }
    }

    #[test]
    fn remote_connector_usage_settles_equally_after_response_or_recovery() {
        use crate::{
            reducer::execution::{
                Adapter, Allowance, Call, DispatchKind, Observation, OperationPin,
            },
            storage::{
                AttemptBudget, ConsumerBinding, EffectKey, EffectRequest, EffectState, FrameKey,
                Reservation, RunHeader, Store,
            },
        };
        use af_connector::{Connector, protocol::Protocol};
        use std::{os::unix::net::UnixListener, sync::atomic::AtomicUsize};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("worker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let calls = AtomicUsize::new(0);
        let worker = PoolWorkerServer::new(PoolWorkerConfig {
            work_dir: dir.path().to_owned(),
            worker_fingerprint: Some("fixture".into()),
            placement_labels: BTreeSet::new(),
            max_lanes: 1,
            available_shm_bytes: Some(0),
            free_disk_bytes_override: Some(2 * MANDATORY_MIN_FREE_DISK_BYTES),
            signing_key: generate_worker_signing_key().unwrap(),
        })
        .unwrap();
        let operation = "@af/github@2.fetch_issue@2";
        let digest = format!("sha256:{}", "a".repeat(64));
        let charge = Allowance {
            cost_microusd: 4,
            tokens: 5,
        };
        let counter = &calls;
        worker.register_connector(
            operation,
            &digest,
            Arc::new(FnWorkerHandler(
                move |_: &RemoteDispatchRequest, _: &AtomicBool| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    Ok((
                        json!({"title":"observed issue"}),
                        Some(RemoteAllowance {
                            cost_microusd: charge.cost_microusd,
                            tokens: charge.tokens,
                        }),
                    ))
                },
            )),
        );
        let env = Environment::parse(&format!(
            r#"
schema = "afl-env/1"
[runtime]
max_slew_ppm = 100500
[pools.fixture]
os_targets = ["linux", "macos"]
worker_fingerprint = "fixture"
max_lanes = 1
max_shm_bytes = 0
placement_labels = []
endpoint = "unix://{}"
worker_verifying_key = "{}"
"#,
            socket.display(),
            worker.verifying_key_base64()
        ))
        .unwrap();
        let adapter = Connector::new(
            "/unused".into(),
            Protocol::rc1(digest.clone(), digest.clone()).unwrap(),
            [],
        )
        .unwrap();
        let pin = OperationPin {
            adapter_digest: digest,
            authority_instance_id: "fixture".into(),
            kind: DispatchKind::Local,
            ceiling: Allowance {
                cost_microusd: 10,
                tokens: 20,
            },
        };
        let budget = AttemptBudget {
            attempt: pin.ceiling,
            run: Allowance {
                cost_microusd: 14,
                tokens: 25,
            },
        };
        let shutdown = AtomicBool::new(false);
        worker.set_ready(true, None);
        std::thread::scope(|scope| {
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            let _stop = Stop(&shutdown);
            scope.spawn(|| worker.serve_unix(listener, &shutdown).unwrap());
            for (id, recover) in [("normal", false), ("interrupted", true)] {
                let db = dir.path().join(format!("{id}.sqlite"));
                let mut store = Store::create(&db).unwrap();
                store
                    .record_run(
                        id,
                        &RunHeader {
                            pin_digest: "fixture".into(),
                            bytes: vec![],
                        },
                    )
                    .unwrap();
                let frame = FrameKey::new("fk1:read").unwrap();
                let effect = EffectRequest {
                    key: EffectKey {
                        authority_instance_id: "fixture".into(),
                        effect_id: id.into(),
                    },
                    run_id: id.into(),
                    frame: frame.clone(),
                    idempotency_key: id.into(),
                    consumer: ConsumerBinding {
                        op_id: operation.into(),
                        args_jcs: b"{}".to_vec(),
                    },
                };
                let next = EffectRequest {
                    key: EffectKey {
                        effect_id: format!("{id}-next"),
                        ..effect.key.clone()
                    },
                    frame: FrameKey::new("fk1:next").unwrap(),
                    idempotency_key: format!("{id}-next"),
                    ..effect.clone()
                };
                assert_eq!(
                    store.reserve_operation(&effect, budget).unwrap(),
                    Reservation::Send
                );
                assert!(matches!(
                    store.reserve_operation(&next, budget),
                    Err(crate::storage::Error::Budget)
                ));
                let lease = admit_remote_pool_placement(
                    &env,
                    &PlacementRequest::for_pool("env.fixture"),
                    None,
                )
                .unwrap();
                let mut call = Call {
                    frame: &frame,
                    operation,
                    arguments: &json!({}),
                    provider: None,
                    pin: &pin,
                    timeout: Duration::from_secs(5),
                    tools: &[],
                    memory_bindings: vec![],
                    memory_snapshots: vec![],
                    read_only: true,
                    result_type: &Value::Null,
                    cancellation: &shutdown,
                    placement: Some("env.fixture"),
                    pool_target: Some(lease.target()),
                    local_launch_lock: None,
                    workspace_access: None,
                };
                let persisted = PersistedRemoteTarget::from_target(
                    call.pool_target.as_ref().unwrap(),
                    &pin.adapter_digest,
                    id,
                )
                .unwrap();
                assert!(
                    store
                        .claim_launch_with_remote_target(
                            &effect.key,
                            Some(&serde_json::to_vec(&persisted).unwrap())
                        )
                        .unwrap()
                );
                let (value, usage) = adapter.dispatch_with_usage(&call, &effect).unwrap();
                drop(lease);
                let (value, usage) = if recover {
                    // Only the worker has committed the response. Reopen the client journal.
                    drop(store);
                    store = Store::open(&db).unwrap();
                    let target: PersistedRemoteTarget =
                        serde_json::from_slice(&store.remote_target(&effect.key).unwrap().unwrap())
                            .unwrap();
                    call.pool_target = Some(target.to_pool_target());
                    let (Observation::Completed(value), usage) =
                        adapter.reconcile_with_usage(&call, &effect).unwrap()
                    else {
                        panic!("worker did not return its recorded result");
                    };
                    (value, usage)
                } else {
                    (value, usage)
                };
                assert_eq!(usage, Some(charge));
                let result = serde_json::to_vec(&value).unwrap();
                store
                    .complete_operation(&effect, result.clone(), usage)
                    .unwrap();
                drop(store);
                let mut store = Store::open(&db).unwrap();
                assert_eq!(
                    store.reserve_operation(&effect, budget).unwrap(),
                    Reservation::Replay(EffectState::Completed(result))
                );
                assert_eq!(
                    store.reserve_operation(&next, budget).unwrap(),
                    Reservation::Send
                );
                let amounts: (i64, i64, i64) = rusqlite::Connection::open(&db).unwrap().query_row(
                    "SELECT count(*), sum(cost_microusd), sum(tokens) FROM operation_attempts WHERE run_id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ).unwrap();
                assert_eq!(amounts, (2, 14, 25));
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn pool_worker_server_serializes_independent_clients_and_verifies_ed25519_and_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let worker_work_dir = dir.path().join("worker-vol");
        let client_a_state = dir.path().join("client-a-xdg");
        let client_b_state = dir.path().join("client-b-xdg");
        std::fs::create_dir_all(&worker_work_dir).unwrap();
        std::fs::create_dir_all(&client_a_state).unwrap();
        std::fs::create_dir_all(&client_b_state).unwrap();

        let signing_key = generate_worker_signing_key().unwrap();
        let verifying_key = signing_key.verifying_key();
        let verifying_key_b64 = encode_verifying_key(&verifying_key);
        let fp = "hw:epyc-9354-linux-x86_64:rev4";

        let server = Arc::new(
            PoolWorkerServer::new(PoolWorkerConfig {
                work_dir: worker_work_dir.clone(),
                worker_fingerprint: Some(fp.into()),
                placement_labels: ["af-homelab-pool", "isolated-bench"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                max_lanes: 4,
                available_shm_bytes: Some(16 * 1024 * 1024 * 1024),
                free_disk_bytes_override: Some(64 * 1024 * 1024 * 1024),
                signing_key,
            })
            .unwrap(),
        );

        let connector_digest =
            "sha256:1111111111111111111111111111111111111111111111111111111111111111";
        let agent_digest =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222";
        let connector_exec_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let connector_counter = Arc::clone(&connector_exec_count);
        server.register_connector(
            "@af/bench@1.run_suite@1",
            connector_digest,
            Arc::new(FnWorkerHandler(
                move |req: &RemoteDispatchRequest, _: &AtomicBool| {
                    connector_counter.fetch_add(1, Ordering::AcqRel);
                    Ok((
                        json!({
                            "dispatched_op": req.operation,
                            "echo_args": req.arguments,
                            "idempotency_key": req.idempotency_key,
                        }),
                        None,
                    ))
                },
            )),
        );

        let agent_exec_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent_counter = Arc::clone(&agent_exec_count);
        server.register_provider(
            "@std/agent@1.run@1",
            "codex_personal",
            agent_digest,
            Arc::new(FnWorkerHandler(
                move |req: &RemoteDispatchRequest, _: &AtomicBool| {
                    agent_counter.fetch_add(1, Ordering::AcqRel);
                    assert_eq!(req.provider.as_deref(), Some("codex_personal"));
                    assert!(req.ceiling.is_some());
                    Ok((
                        json!({
                            "patch_summary": "tuned dispatch queue",
                            "model": req.arguments["model"],
                        }),
                        Some(RemoteAllowance {
                            cost_microusd: 4200,
                            tokens: 1200,
                        }),
                    ))
                },
            )),
        );

        server.set_ready(true, None);
        let endpoint_str = "unix:///tmp/af-test-worker.sock";
        let endpoint = RemoteEndpoint::parse(endpoint_str, "bench_pool").unwrap();

        // 1. GET /v1/worker/status reports live worker state.
        let (code, body) = exchange_with_worker(
            &server,
            &endpoint,
            "GET",
            "/v1/worker/status",
            None,
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(code, 200);
        let status: RemoteWorkerStatusPayload = serde_json::from_slice(&body).unwrap();
        assert!(status.ready);
        assert_eq!(status.worker_fingerprint, fp);
        assert_eq!(status.active_lanes, 0);

        // 2. Client A acquires worker's OWN launch.lock via POST /v1/worker/lease.
        let lease_req = RemoteLeaseRequest {
            schema: REMOTE_LEASE_REQUEST_SCHEMA.into(),
            pool_id: "bench_pool".into(),
            worker_fingerprint: fp.into(),
            required_lanes: 1,
            required_shm_bytes: 0,
            min_free_disk_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            ttl_ms: DEFAULT_LEASE_TTL_MS,
        };
        let lease_req_bytes = serde_json::to_vec(&lease_req).unwrap();
        let (code_a, body_a) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/lease",
            Some(&lease_req_bytes),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(code_a, 200);
        let lease_a: RemoteLeaseResponse = serde_json::from_slice(&body_a).unwrap();
        verify_lease_grant_signature(&lease_a, &verifying_key, "bench_pool").unwrap();

        // Verify worker's OWN launch.lock on worker_work_dir is actively held!
        assert!(matches!(
            LaunchLock::try_acquire(&worker_work_dir, "bench_pool"),
            Err(PoolError::LaunchLockBusy { .. })
        ));
        // Meanwhile client_a_state and client_b_state have NO lock files at all.
        assert!(!client_a_state.join(LAUNCH_LOCK_FILE).exists());
        assert!(!client_b_state.join(LAUNCH_LOCK_FILE).exists());

        // 3. Independent Client B (separate state dir) targeting the same worker MUST be serialized (409 Conflict)!
        let (code_b, _) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/lease",
            Some(&lease_req_bytes),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(
            code_b, 409,
            "second independent client must be refused with 409 while worker holds launch.lock"
        );

        // 4. Dispatch with mismatched adapter_digest is rejected fail-closed (403) and releases lease!
        let bad_digest_req = RemoteDispatchRequest {
            schema: REMOTE_DISPATCH_REQUEST_SCHEMA.into(),
            pool_id: "bench_pool".into(),
            worker_fingerprint: fp.into(),
            lease_id: lease_a.lease_id.clone(),
            adapter_digest:
                "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".into(),
            run_id: "run-1".into(),
            frame: "fk1:baseline".into(),
            idempotency_key: "eff-bad-digest".into(),
            operation: "@af/bench@1.run_suite@1".into(),
            provider: None,
            arguments: json!({"metric": "p99"}),
            tools: Vec::new(),
            read_only: true,
            ceiling: None,
            timeout_ms: 5000,
        };
        let (bad_code, _) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/dispatch",
            Some(&serde_json::to_vec(&bad_digest_req).unwrap()),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(bad_code, 403);
        assert_eq!(connector_exec_count.load(Ordering::Acquire), 0);

        // 5. Client B can now acquire a lease and dispatch the connector with exact pinned adapter_digest!
        let (code_b2, body_b2) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/lease",
            Some(&lease_req_bytes),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(code_b2, 200);
        let lease_b: RemoteLeaseResponse = serde_json::from_slice(&body_b2).unwrap();

        let dispatch_req = RemoteDispatchRequest {
            schema: REMOTE_DISPATCH_REQUEST_SCHEMA.into(),
            pool_id: "bench_pool".into(),
            worker_fingerprint: fp.into(),
            lease_id: lease_b.lease_id.clone(),
            adapter_digest: connector_digest.into(),
            run_id: "run-1".into(),
            frame: "fk1:baseline".into(),
            idempotency_key: "eff-connector-1".into(),
            operation: "@af/bench@1.run_suite@1".into(),
            provider: None,
            arguments: json!({"metric": "p99_dispatch_us"}),
            tools: Vec::new(),
            read_only: true,
            ceiling: Some(RemoteAllowance {
                cost_microusd: 0,
                tokens: 0,
            }),
            timeout_ms: 5000,
        };
        let (disp_code, disp_body) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/dispatch",
            Some(&serde_json::to_vec(&dispatch_req).unwrap()),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(disp_code, 200);
        assert_eq!(connector_exec_count.load(Ordering::Acquire), 1);

        let disp_resp: RemoteDispatchResponse = serde_json::from_slice(&disp_body).unwrap();
        let target = PoolTarget {
            pool_id: "bench_pool".into(),
            dispatch_mode: PoolDispatchMode::Remote,
            endpoint: Some(endpoint_str.into()),
            worker_fingerprint: fp.into(),
            worker_verifying_key: Some(verifying_key_b64.clone()),
            lease_id: Some(lease_b.lease_id.clone()),
            os: Os::current(),
            free_disk_bytes: 64 * 1024 * 1024 * 1024,
            floor_bytes: MANDATORY_MIN_FREE_DISK_BYTES,
            readiness_timeout_ms: 5000,
        };
        verify_dispatch_response(&disp_resp, &target, connector_digest, "eff-connector-1").unwrap();

        let mut wrong_worker = target.clone();
        wrong_worker.worker_fingerprint = "different-worker".into();
        assert!(
            verify_dispatch_response(
                &disp_resp,
                &wrong_worker,
                connector_digest,
                "eff-connector-1"
            )
            .is_err()
        );
        assert!(
            verify_dispatch_response(
                &disp_resp,
                &target,
                connector_digest,
                "different-invocation"
            )
            .is_err()
        );

        // Tamper checks: bad signature, bad result, bad adapter_digest, wrong verifying key all fail closed!
        let mut tampered_sig = disp_resp.clone();
        tampered_sig.signature = BASE64.encode([0u8; 64]);
        assert!(matches!(
            verify_dispatch_response(&tampered_sig, &target, connector_digest, "eff-connector-1"),
            Err(PoolError::SignatureInvalid { .. })
        ));
        let mut tampered_result = disp_resp.clone();
        tampered_result.result["dispatched_op"] = json!("tampered");
        assert!(matches!(
            verify_dispatch_response(
                &tampered_result,
                &target,
                connector_digest,
                "eff-connector-1"
            ),
            Err(PoolError::SignatureInvalid { .. })
        ));
        assert!(matches!(
            verify_dispatch_response(
                &disp_resp,
                &target,
                "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "eff-connector-1"
            ),
            Err(PoolError::AdapterDigestMismatch { .. })
        ));
        let wrong_key = generate_worker_signing_key().unwrap().verifying_key();
        let mut wrong_key_target = target.clone();
        wrong_key_target.worker_verifying_key = Some(encode_verifying_key(&wrong_key));
        assert!(matches!(
            verify_dispatch_response(
                &disp_resp,
                &wrong_key_target,
                connector_digest,
                "eff-connector-1"
            ),
            Err(PoolError::SignatureInvalid { .. })
        ));

        // 6. Crash-and-reconcile via GET /v1/worker/reconcile/<idempotency_key> returns signed result WITHOUT re-running!
        let (rec_code, rec_body) = exchange_with_worker(
            &server,
            &endpoint,
            "GET",
            "/v1/worker/reconcile/eff-connector-1",
            None,
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(rec_code, 200);
        assert_eq!(
            connector_exec_count.load(Ordering::Acquire),
            1,
            "reconcile must never re-execute"
        );
        let rec_resp: RemoteDispatchResponse = serde_json::from_slice(&rec_body).unwrap();
        verify_dispatch_response(&rec_resp, &target, connector_digest, "eff-connector-1").unwrap();
        assert_eq!(rec_resp.result, disp_resp.result);

        // Unknown idempotency_key returns 404.
        let (miss_code, _) = exchange_with_worker(
            &server,
            &endpoint,
            "GET",
            "/v1/worker/reconcile/never-ran",
            None,
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(miss_code, 404);

        // 7. End-to-end placed agent/provider dispatch with usage receipt!
        let (code_ag, body_ag) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/lease",
            Some(&lease_req_bytes),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(code_ag, 200);
        let lease_ag: RemoteLeaseResponse = serde_json::from_slice(&body_ag).unwrap();
        let agent_req = RemoteDispatchRequest {
            schema: REMOTE_DISPATCH_REQUEST_SCHEMA.into(),
            pool_id: "bench_pool".into(),
            worker_fingerprint: fp.into(),
            lease_id: lease_ag.lease_id.clone(),
            adapter_digest: agent_digest.into(),
            run_id: "run-1".into(),
            frame: "fk1:agent".into(),
            idempotency_key: "eff-agent-1".into(),
            operation: "@std/agent@1.run@1".into(),
            provider: Some("codex_personal".into()),
            arguments: json!({"model": "gpt-5.4", "role": "optimizer"}),
            tools: vec![json!({"operation": "@af/bench@1.run_suite@1"})],
            read_only: true,
            ceiling: Some(RemoteAllowance {
                cost_microusd: 50_000,
                tokens: 8000,
            }),
            timeout_ms: 5000,
        };
        let (ag_code, ag_body) = exchange_with_worker(
            &server,
            &endpoint,
            "POST",
            "/v1/worker/dispatch",
            Some(&serde_json::to_vec(&agent_req).unwrap()),
            Duration::from_secs(5),
            None,
            "bench_pool",
        )
        .unwrap();
        assert_eq!(ag_code, 200);
        assert_eq!(agent_exec_count.load(Ordering::Acquire), 1);
        let ag_resp: RemoteDispatchResponse = serde_json::from_slice(&ag_body).unwrap();
        verify_dispatch_response(&ag_resp, &target, agent_digest, "eff-agent-1").unwrap();
        assert_eq!(
            ag_resp.usage,
            Some(RemoteAllowance {
                cost_microusd: 4200,
                tokens: 1200,
            })
        );
        assert_eq!(ag_resp.result["patch_summary"], "tuned dispatch queue");

        // Tampering with usage invalidates the Ed25519 signature!
        let mut tampered_usage = ag_resp.clone();
        tampered_usage.usage = Some(RemoteAllowance {
            cost_microusd: 0,
            tokens: 0,
        });
        assert!(matches!(
            verify_dispatch_response(&tampered_usage, &target, agent_digest, "eff-agent-1"),
            Err(PoolError::SignatureInvalid { .. })
        ));
    }

    #[test]
    fn remote_http_exchange_enforces_absolute_deadline_against_slow_drip_and_honors_cancellation() {
        let endpoint =
            RemoteEndpoint::parse("unix:///tmp/af-slow-drip.sock", "bench_pool").unwrap();

        // 1. Slow-drip peer sends 1 byte every 25ms forever. With a 120ms absolute deadline,
        // the client MUST abort with DeadlineExceeded without resetting the timeout per byte.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let stop_drip = Arc::new(AtomicBool::new(false));
        let stop_drip_clone = Arc::clone(&stop_drip);
        let dripper = std::thread::spawn(move || {
            let mut req_buf = [0u8; 512];
            let _ = server.read(&mut req_buf);
            let header = b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\n\r\n";
            let _ = server.write_all(header);
            while !stop_drip_clone.load(Ordering::Acquire) {
                if server.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let started = Instant::now();
        let err = http_exchange_on_stream(
            &mut client,
            &endpoint,
            "GET",
            "/v1/worker/status",
            None,
            started + Duration::from_millis(120),
            None,
            MAX_REMOTE_PROBE_RESPONSE_BYTES,
            "bench_pool",
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        stop_drip.store(true, Ordering::Release);
        drop(client);
        let _ = dripper.join();

        assert!(
            matches!(err, PoolError::DeadlineExceeded { .. }),
            "expected DeadlineExceeded for slow-drip worker, got: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "slow-drip deadline took too long: {elapsed:?}"
        );

        // 2. Stalled peer with a 10s deadline MUST abort promptly when cancellation is flipped.
        let (mut client2, mut server2) = UnixStream::pair().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flipper = Arc::clone(&cancel);
        let flipper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_flipper.store(true, Ordering::Release);
        });
        let staller = std::thread::spawn(move || {
            let mut req_buf = [0u8; 512];
            let _ = server2.read(&mut req_buf);
            std::thread::sleep(Duration::from_secs(2));
        });

        let started2 = Instant::now();
        let err2 = http_exchange_on_stream(
            &mut client2,
            &endpoint,
            "GET",
            "/v1/worker/status",
            None,
            started2 + Duration::from_secs(10),
            Some(&cancel),
            MAX_REMOTE_PROBE_RESPONSE_BYTES,
            "bench_pool",
        )
        .unwrap_err();
        let elapsed2 = started2.elapsed();
        drop(client2);
        let _ = flipper.join();
        drop(staller);

        assert!(
            matches!(err2, PoolError::Cancelled { .. }),
            "expected Cancelled when cancellation flag flips, got: {err2:?}"
        );
        assert!(
            elapsed2 < Duration::from_millis(500),
            "cancellation took too long: {elapsed2:?}"
        );
    }

    #[test]
    fn persisted_remote_target_round_trips_through_store_for_crash_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::storage::Store::create(dir.path().join("run.sqlite")).unwrap();
        let header = crate::storage::RunHeader {
            pin_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000004"
                .into(),
            bytes: b"header".to_vec(),
        };
        store.record_run("run-crash-1", &header).unwrap();
        let key = crate::storage::EffectKey {
            authority_instance_id: "bench-connector".into(),
            effect_id: "eff-crash-1".into(),
        };
        let effect = crate::storage::EffectRequest {
            key: key.clone(),
            run_id: "run-crash-1".into(),
            frame: crate::storage::FrameKey::new("fk1:baseline").unwrap(),
            idempotency_key: "eff-crash-1".into(),
            consumer: crate::storage::ConsumerBinding {
                op_id: "@af/bench@1.run_suite@1".into(),
                args_jcs: b"{}".to_vec(),
            },
        };
        let budget = crate::storage::AttemptBudget {
            attempt: crate::reducer::execution::Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
            run: crate::reducer::execution::Allowance {
                cost_microusd: 0,
                tokens: 0,
            },
        };
        let _ = store.reserve_operation(&effect, budget).unwrap();

        let signing_key = generate_worker_signing_key().unwrap();
        let vk_b64 = encode_verifying_key(&signing_key.verifying_key());
        let persisted = PersistedRemoteTarget {
            pool_id: "bench_pool".into(),
            endpoint: "http://127.0.0.1:9999".into(),
            worker_fingerprint: "hw:epyc-9354-linux-x86_64:rev4".into(),
            worker_verifying_key: vk_b64.clone(),
            adapter_digest:
                "sha256:1111111111111111111111111111111111111111111111111111111111111111".into(),
            idempotency_key: "eff-crash-1".into(),
            os: Os::Linux,
            readiness_timeout_ms: 5000,
        };
        let bytes = serde_json::to_vec(&persisted).unwrap();
        assert!(
            store
                .claim_launch_with_remote_target(&key, Some(&bytes))
                .unwrap()
        );
        assert!(store.launch_recorded(&key).unwrap());

        // Simulated crash & reopen: persisted remote target is recovered cleanly.
        let recovered_bytes = store
            .remote_target(&key)
            .unwrap()
            .expect("remote target persisted");
        let recovered: PersistedRemoteTarget = serde_json::from_slice(&recovered_bytes).unwrap();
        assert_eq!(recovered, persisted);
        let pool_target = recovered.to_pool_target();
        assert_eq!(pool_target.dispatch_mode, PoolDispatchMode::Remote);
        assert_eq!(
            pool_target.worker_verifying_key.as_deref(),
            Some(vk_b64.as_str())
        );
        assert_eq!(
            pool_target.endpoint.as_deref(),
            Some("http://127.0.0.1:9999")
        );
    }

    #[test]
    fn local_host_probe_observes_real_host_and_fails_closed_on_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let lock_dir = dir.path().join("state");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        let real_fp = local_host_fingerprint("local_pool").unwrap();
        let real_shm = local_available_shm_bytes("local_pool").unwrap();
        assert!(real_fp.starts_with("hw:"));
        assert!(real_shm > 0);

        let os_str = match Os::current() {
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Windows => "windows",
        };
        let make_env = |fp: &str, max_lanes: u32, max_shm: u64, min_disk: u64| {
            let text = format!(
                r#"schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[pools.local_pool]
os_targets = ["{os_str}"]
worker_fingerprint = "{fp}"
max_lanes = {max_lanes}
max_shm_bytes = {max_shm}
placement_labels = ["af-local-host", "isolated-bench"]
dispatch_mode = "local"
min_free_disk_bytes = {min_disk}
require_launch_lock = true
"#
            );
            Environment::parse(&text).unwrap()
        };

        let host_labels: BTreeSet<String> = ["af-local-host", "isolated-bench"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // 1. Wrong fingerprint fails closed (real host fingerprint != pool expectation).
        let wrong_fp_env = make_env(
            "hw:definitely-wrong-fingerprint-0000",
            2,
            real_shm,
            MANDATORY_MIN_FREE_DISK_BYTES,
        );
        let probe = LocalHostProbe::from_host(
            "local_pool",
            work_dir.clone(),
            host_labels.clone(),
            0,
            true,
            None,
        )
        .unwrap();
        let err = admit_pool_placement(
            &wrong_fp_env,
            &PlacementRequest::for_pool("env.local_pool"),
            &lock_dir,
            &probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::WorkerFingerprintMismatch { .. }));

        // 2. Missing host label fails closed (labels come from host config, not pool).
        let matching_env = make_env(&real_fp, 2, real_shm, MANDATORY_MIN_FREE_DISK_BYTES);
        let incomplete_labels: BTreeSet<String> = ["af-local-host".into()].into_iter().collect();
        let missing_label_probe = LocalHostProbe::from_host(
            "local_pool",
            work_dir.clone(),
            incomplete_labels,
            0,
            true,
            None,
        )
        .unwrap();
        let err = admit_pool_placement(
            &matching_env,
            &PlacementRequest::for_pool("env.local_pool"),
            &lock_dir,
            &missing_label_probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::PlacementLabelMismatch { .. }));

        // 3. Exhausted active lanes fails closed.
        let exhausted_probe = LocalHostProbe::from_host(
            "local_pool",
            work_dir.clone(),
            host_labels.clone(),
            2,
            true,
            None,
        )
        .unwrap();
        let err = admit_pool_placement(
            &matching_env,
            &PlacementRequest::for_pool("env.local_pool"),
            &lock_dir,
            &exhausted_probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::CapacityExhausted { .. }));

        // 4. Insufficient SHM fails closed (request exceeds actual host SHM even if <= pool max).
        let high_shm_env = make_env(
            &real_fp,
            2,
            real_shm.saturating_add(1024 * 1024),
            MANDATORY_MIN_FREE_DISK_BYTES,
        );
        let mut shm_req = PlacementRequest::for_pool("env.local_pool");
        shm_req.required_shm_bytes = real_shm.saturating_add(1);
        let err = admit_pool_placement(&high_shm_env, &shm_req, &lock_dir, &probe).unwrap_err();
        assert!(matches!(err, PoolError::ShmInsufficient { .. }));

        // 5. Low work-volume free disk fails closed (measured on work_dir via statvfs).
        let unreachable_disk_env = make_env(&real_fp, 2, real_shm, u64::MAX);
        let err = admit_pool_placement(
            &unreachable_disk_env,
            &PlacementRequest::for_pool("env.local_pool"),
            &lock_dir,
            &probe,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::DiskFloorRefused { .. }));

        // 6. Missing work_dir fails closed at probe creation.
        let missing_work = dir.path().join("does-not-exist");
        let err = LocalHostProbe::from_host(
            "local_pool",
            missing_work,
            host_labels.clone(),
            0,
            true,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, PoolError::ProbeIo { .. }));

        // 7. Active lane counter increments on lease grant and decrements on drop.
        let counter = Arc::new(AtomicU32::new(0));
        let status = probe
            .inspect(&matching_env.resolve_pool("local_pool").unwrap())
            .unwrap();
        if status.free_disk_bytes >= MANDATORY_MIN_FREE_DISK_BYTES {
            let lease = admit_pool_placement_with_lanes(
                &matching_env,
                &PlacementRequest::for_pool("env.local_pool"),
                &lock_dir,
                &probe,
                Some(Arc::clone(&counter)),
            )
            .unwrap();
            assert_eq!(counter.load(Ordering::Acquire), 1);
            drop(lease);
            assert_eq!(counter.load(Ordering::Acquire), 0);
        }
    }
}
