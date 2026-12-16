//! Synchronous Etcd v3 KV/Txn backend trait, persistent HTTP/JSON Etcd v3
//! client (`HttpEtcdV3Backend`), and deterministic fault-injecting in-memory
//! implementation (`InMemoryEtcd`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{COMPACTION_WATERMARK_KEY, Error, MAX_TXN_OPS, Result, mvcc::MvccBudget};

/// A single key-value entry with Etcd v3 MVCC revision metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub key: String,
    pub value: Vec<u8>,
    pub create_revision: u64,
    pub mod_revision: u64,
    pub version: u64,
    pub lease_id: Option<u64>,
}

/// Etcd v3 Txn precondition comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compare {
    ValueEqual {
        key: String,
        value: Vec<u8>,
    },
    ModRevisionEqual {
        key: String,
        mod_revision: u64,
    },
    CreateRevisionEqual {
        key: String,
        create_revision: u64,
    },
    VersionEqual {
        key: String,
        version: u64,
    },
    /// Succeeds when no live key starts with the given nonempty prefix.
    PrefixEmpty {
        prefix: String,
    },
    /// Succeeds iff every live key in the Etcd keyspace has `mod_revision < mod_revision`.
    KeyspaceModRevisionLess {
        mod_revision: u64,
    },
    /// Snapshot revision for guarded admission. The in-memory backend compares the
    /// revision directly. HTTP Etcd rechecks the revision immediately before
    /// the transaction, then compares the modification revisions of live keys
    /// in one range compare. Admission reserves headroom for managed lease expiry.
    ClusterRevisionEqual {
        revision: u64,
    },
}

/// Exact length in bytes of standard padded base64 encoding for `raw_len` bytes.
pub(crate) fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

impl Compare {
    /// Conservative HTTP/JSON wire byte size estimate of this compare
    /// precondition including base64 expansion and JSON framing overhead.
    pub fn encoded_bytes_estimate(&self) -> usize {
        const COMPARE_JSON_OVERHEAD: usize = 96;
        match self {
            Self::ValueEqual { key, value } => {
                COMPARE_JSON_OVERHEAD
                    + base64_encoded_len(key.len())
                    + base64_encoded_len(value.len())
            }
            Self::ModRevisionEqual { key, .. }
            | Self::CreateRevisionEqual { key, .. }
            | Self::VersionEqual { key, .. } => {
                COMPARE_JSON_OVERHEAD + base64_encoded_len(key.len())
            }
            Self::PrefixEmpty { prefix } => {
                COMPARE_JSON_OVERHEAD + 2 * base64_encoded_len(prefix.len())
            }
            Self::KeyspaceModRevisionLess { .. } | Self::ClusterRevisionEqual { .. } => {
                COMPARE_JSON_OVERHEAD + 32
            }
        }
    }
}

/// Etcd v3 Txn mutation operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOp {
    Put {
        key: String,
        value: Vec<u8>,
        lease_id: Option<u64>,
    },
    Delete {
        key: String,
    },
}

impl TxnOp {
    /// Conservative HTTP/JSON wire byte size estimate of this Txn operation
    /// including base64 expansion and JSON framing overhead.
    pub fn encoded_bytes_estimate(&self) -> usize {
        const OP_JSON_OVERHEAD: usize = 96;
        match self {
            Self::Put { key, value, .. } => {
                OP_JSON_OVERHEAD + base64_encoded_len(key.len()) + base64_encoded_len(value.len())
            }
            Self::Delete { key } => OP_JSON_OVERHEAD + base64_encoded_len(key.len()),
        }
    }
}

/// Atomic Etcd v3 compare-and-swap transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnRequest {
    pub compares: Vec<Compare>,
    pub success: Vec<TxnOp>,
    pub failure: Vec<TxnOp>,
}

impl TxnRequest {
    pub fn total_ops(&self) -> usize {
        self.success.len().max(self.failure.len())
    }

    /// Serialize this transaction into the exact HTTP/JSON wire payload sent by
    /// [`HttpEtcdV3Backend`] to `/v3/kv/txn` (including base64-encoded keys and values).
    pub fn to_http_json_bytes(&self) -> Result<Vec<u8>> {
        let body = json!({
            "compare": self.compares.iter().map(encode_compare).collect::<Vec<_>>(),
            "success": self.success.iter().map(encode_txn_op).collect::<Vec<_>>(),
            "failure": self.failure.iter().map(encode_txn_op).collect::<Vec<_>>(),
        });
        serde_json::to_vec(&body).map_err(|e| Error::BackendTransport {
            detail: format!("failed to serialize etcd request for /v3/kv/txn: {e}"),
        })
    }

    /// Exact serialized HTTP/JSON wire byte size of this Txn request as sent by
    /// [`HttpEtcdV3Backend`] (including base64 encoding of all keys and values).
    pub fn encoded_bytes_estimate(&self) -> usize {
        if let Ok(bytes) = self.to_http_json_bytes() {
            return bytes.len();
        }
        const TXN_ENVELOPE_OVERHEAD: usize = 128;
        TXN_ENVELOPE_OVERHEAD
            + self
                .compares
                .iter()
                .map(Compare::encoded_bytes_estimate)
                .sum::<usize>()
            + self
                .success
                .iter()
                .map(TxnOp::encoded_bytes_estimate)
                .sum::<usize>()
            + self
                .failure
                .iter()
                .map(TxnOp::encoded_bytes_estimate)
                .sum::<usize>()
    }
}

/// Result of an Etcd v3 transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnResponse {
    pub succeeded: bool,
    pub revision: u64,
}

/// Snapshot of Etcd v3 MVCC revision and storage utilization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MvccStatus {
    pub current_revision: u64,
    pub compacted_revision: u64,
    pub max_uncompacted_revisions: u64,
    pub db_size_bytes: u64,
    pub db_quota_bytes: u64,
    pub live_key_count: usize,
}

impl MvccStatus {
    pub fn uncompacted_revisions(&self) -> u64 {
        self.current_revision
            .saturating_sub(self.compacted_revision)
    }

    pub fn remaining_revision_headroom(&self) -> u64 {
        self.max_uncompacted_revisions
            .saturating_sub(self.uncompacted_revisions())
    }

    pub fn remaining_storage_bytes(&self) -> u64 {
        self.db_quota_bytes.saturating_sub(self.db_size_bytes)
    }
}

/// Deterministic fault injection modes for testing crash recovery and retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FaultKind {
    #[error("connection dropped before Txn commit")]
    FailBeforeCommit,
    #[error("connection dropped after Txn committed on server (ambiguous outcome)")]
    TimeoutAfterCommit,
    #[error("injected CAS precondition failure")]
    InjectedCasConflict,
}

/// Synchronous Etcd v3 backend interface used by the Cluster Coordinator.
pub trait EtcdBackend {
    fn get(&self, key: &str) -> Result<Option<KvEntry>>;
    fn get_prefix(&self, prefix: &str) -> Result<Vec<KvEntry>>;
    /// List keys from one revision without transferring values when supported.
    fn get_prefix_keys(&self, prefix: &str, max_keys: usize) -> Result<Vec<String>> {
        let entries = self.get_prefix(prefix)?;
        if entries.len() > max_keys {
            return Err(Error::Invalid("Etcd prefix exceeds its key limit"));
        }
        Ok(entries.into_iter().map(|entry| entry.key).collect())
    }
    fn txn(&mut self, req: TxnRequest) -> Result<TxnResponse>;
    /// Whether a transaction's cluster revision predicate includes concurrent deletions.
    fn compares_exact_cluster_revision(&self) -> bool {
        false
    }
    /// Submit `req`, enforcing that the final serialized HTTP/JSON wire payload
    /// does not exceed `max_request_bytes`
    /// when provided.
    fn txn_bounded(
        &mut self,
        req: TxnRequest,
        max_request_bytes: Option<usize>,
    ) -> Result<TxnResponse> {
        if let Some(max_bytes) = max_request_bytes {
            let actual = req.to_http_json_bytes()?.len();
            if actual > max_bytes {
                return Err(Error::TxnRequestTooLarge {
                    actual,
                    max: max_bytes,
                });
            }
        }
        self.txn(req)
    }
    fn compact(&mut self, revision: u64) -> Result<MvccStatus>;
    fn mvcc_status(&self) -> Result<MvccStatus>;
    fn grant_lease(&mut self, ttl_secs: u64) -> Result<u64>;
    fn keepalive_lease(&mut self, lease_id: u64) -> Result<u64>;
    fn revoke_lease(&mut self, lease_id: u64) -> Result<()>;
}

/// Configuration for [`InMemoryEtcd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InMemoryEtcdConfig {
    /// Maximum uncompacted revisions allowed before headroom reaches zero.
    pub max_uncompacted_revisions: u64,
    /// Simulated Etcd backend storage quota in bytes.
    pub db_quota_bytes: u64,
    /// Per-revision MVCC metadata overhead in bytes.
    pub revision_overhead_bytes: u64,
}

impl Default for InMemoryEtcdConfig {
    fn default() -> Self {
        Self {
            max_uncompacted_revisions: 10_000,
            db_quota_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB default Etcd quota
            revision_overhead_bytes: 128,
        }
    }
}

#[derive(Debug, Clone)]
struct RevisionRecord {
    history_bytes: u64,
}

#[derive(Debug, Clone)]
struct LeaseRecord {
    _ttl_secs: u64,
    keys: BTreeSet<String>,
}

/// Deterministic, synchronous in-memory Etcd v3 backend with MVCC history,
/// lease revocation, and fault injection.
#[derive(Debug, Clone)]
pub struct InMemoryEtcd {
    config: InMemoryEtcdConfig,
    current_revision: u64,
    compacted_revision: u64,
    live: BTreeMap<String, KvEntry>,
    history: BTreeMap<u64, RevisionRecord>,
    live_bytes: u64,
    history_bytes: u64,
    next_lease_id: u64,
    leases: BTreeMap<u64, LeaseRecord>,
    /// Queue of faults applied to subsequent `txn` calls (`None` = succeed normally).
    txn_faults: VecDeque<Option<FaultKind>>,
    txn_attempts: u64,
    txn_commits: u64,
    max_txn_request_bytes_seen: usize,
}

impl Default for InMemoryEtcd {
    fn default() -> Self {
        Self::new(InMemoryEtcdConfig::default())
    }
}

impl InMemoryEtcd {
    pub fn new(config: InMemoryEtcdConfig) -> Self {
        Self {
            config,
            current_revision: 1,
            compacted_revision: 0,
            live: BTreeMap::new(),
            history: BTreeMap::new(),
            live_bytes: 0,
            history_bytes: 0,
            next_lease_id: 1,
            leases: BTreeMap::new(),
            txn_faults: VecDeque::new(),
            txn_attempts: 0,
            txn_commits: 0,
            max_txn_request_bytes_seen: 0,
        }
    }

    /// Schedule a fault on the very next `txn` call.
    pub fn inject_next_txn_fault(&mut self, fault: FaultKind) {
        self.txn_faults.push_back(Some(fault));
    }

    /// Schedule a sequence of `None` (pass) or `Some(FaultKind)` outcomes for upcoming `txn` calls.
    pub fn schedule_txn_faults(&mut self, plan: impl IntoIterator<Item = Option<FaultKind>>) {
        self.txn_faults.extend(plan);
    }

    /// Number of `txn` calls attempted on this backend.
    pub fn txn_attempts(&self) -> u64 {
        self.txn_attempts
    }

    /// Number of `txn` calls that actually committed mutations.
    pub fn txn_commits(&self) -> u64 {
        self.txn_commits
    }

    /// Maximum estimated encoded request size (bytes) observed across all `txn` calls.
    pub fn max_txn_request_bytes_seen(&self) -> usize {
        self.max_txn_request_bytes_seen
    }

    /// Count all live keys starting with `prefix`.
    pub fn count_prefix(&self, prefix: &str) -> usize {
        self.live
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .count()
    }

    fn eval_compare(&self, cmp: &Compare) -> bool {
        match cmp {
            Compare::PrefixEmpty { prefix } => {
                return self
                    .live
                    .range(prefix.clone()..)
                    .next()
                    .is_none_or(|(key, _)| !key.starts_with(prefix));
            }
            Compare::KeyspaceModRevisionLess { mod_revision } => {
                return self.live.values().all(|e| e.mod_revision < *mod_revision);
            }
            Compare::ClusterRevisionEqual { revision } => {
                return self.current_revision == *revision;
            }
            _ => {}
        }
        let entry = match cmp {
            Compare::ValueEqual { key, .. }
            | Compare::ModRevisionEqual { key, .. }
            | Compare::CreateRevisionEqual { key, .. }
            | Compare::VersionEqual { key, .. } => self.live.get(key),
            Compare::PrefixEmpty { .. }
            | Compare::KeyspaceModRevisionLess { .. }
            | Compare::ClusterRevisionEqual { .. } => unreachable!(),
        };
        match cmp {
            Compare::ValueEqual { value, .. } => entry.is_some_and(|e| e.value == *value),
            Compare::ModRevisionEqual { mod_revision, .. } => {
                entry.map_or(0, |e| e.mod_revision) == *mod_revision
            }
            Compare::CreateRevisionEqual {
                create_revision, ..
            } => entry.map_or(0, |e| e.create_revision) == *create_revision,
            Compare::VersionEqual { version, .. } => entry.map_or(0, |e| e.version) == *version,
            Compare::PrefixEmpty { .. }
            | Compare::KeyspaceModRevisionLess { .. }
            | Compare::ClusterRevisionEqual { .. } => unreachable!(),
        }
    }

    fn apply_ops(&mut self, ops: &[TxnOp]) -> Result<u64> {
        if ops.is_empty() {
            return Ok(self.current_revision);
        }
        // Validate leases upfront before mutating anything.
        for op in ops {
            if let TxnOp::Put {
                lease_id: Some(id), ..
            } = op
                && !self.leases.contains_key(id)
            {
                return Err(Error::UnknownLease { lease_id: *id });
            }
        }

        let new_rev = self.current_revision + 1;
        let mut rev_history_bytes = self.config.revision_overhead_bytes;

        for op in ops {
            match op {
                TxnOp::Put {
                    key,
                    value,
                    lease_id,
                } => {
                    let entry_size = (key.len() + value.len()) as u64;
                    let (create_revision, version) = if let Some(prev) = self.live.remove(key) {
                        let prev_size = (prev.key.len() + prev.value.len()) as u64;
                        self.live_bytes = self.live_bytes.saturating_sub(prev_size);
                        rev_history_bytes = rev_history_bytes.saturating_add(prev_size);
                        if let Some(old_lease) = prev.lease_id
                            && let Some(lease) = self.leases.get_mut(&old_lease)
                        {
                            lease.keys.remove(key);
                        }
                        (prev.create_revision, prev.version + 1)
                    } else {
                        (new_rev, 1)
                    };

                    if let Some(id) = lease_id
                        && let Some(lease) = self.leases.get_mut(id)
                    {
                        lease.keys.insert(key.clone());
                    }

                    self.live_bytes = self.live_bytes.saturating_add(entry_size);
                    self.live.insert(
                        key.clone(),
                        KvEntry {
                            key: key.clone(),
                            value: value.clone(),
                            create_revision,
                            mod_revision: new_rev,
                            version,
                            lease_id: *lease_id,
                        },
                    );
                }
                TxnOp::Delete { key } => {
                    if let Some(prev) = self.live.remove(key) {
                        let prev_size = (prev.key.len() + prev.value.len()) as u64;
                        self.live_bytes = self.live_bytes.saturating_sub(prev_size);
                        rev_history_bytes = rev_history_bytes.saturating_add(prev_size);
                        if let Some(old_lease) = prev.lease_id
                            && let Some(lease) = self.leases.get_mut(&old_lease)
                        {
                            lease.keys.remove(key);
                        }
                    }
                }
            }
        }

        self.current_revision = new_rev;
        self.history_bytes = self.history_bytes.saturating_add(rev_history_bytes);
        self.history.insert(
            new_rev,
            RevisionRecord {
                history_bytes: rev_history_bytes,
            },
        );
        self.txn_commits += 1;
        Ok(new_rev)
    }
}

impl EtcdBackend for InMemoryEtcd {
    fn compares_exact_cluster_revision(&self) -> bool {
        true
    }

    fn get(&self, key: &str) -> Result<Option<KvEntry>> {
        Ok(self.live.get(key).cloned())
    }

    fn get_prefix(&self, prefix: &str) -> Result<Vec<KvEntry>> {
        Ok(self
            .live
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(_, v)| v.clone())
            .collect())
    }

    fn txn(&mut self, req: TxnRequest) -> Result<TxnResponse> {
        self.txn_attempts += 1;
        self.max_txn_request_bytes_seen = self
            .max_txn_request_bytes_seen
            .max(req.encoded_bytes_estimate());
        let total_ops = req.total_ops();
        if total_ops > MAX_TXN_OPS {
            return Err(Error::TxnTooManyOps {
                actual: total_ops,
                max: MAX_TXN_OPS,
            });
        }

        let fault = self.txn_faults.pop_front().flatten();
        if matches!(fault, Some(FaultKind::FailBeforeCommit)) {
            return Err(Error::BackendFault(FaultKind::FailBeforeCommit));
        }

        let succeeded = if matches!(fault, Some(FaultKind::InjectedCasConflict)) {
            false
        } else {
            req.compares.iter().all(|c| self.eval_compare(c))
        };

        let ops = if succeeded {
            &req.success
        } else {
            &req.failure
        };
        let revision = self.apply_ops(ops)?;

        if matches!(fault, Some(FaultKind::TimeoutAfterCommit)) {
            return Err(Error::BackendFault(FaultKind::TimeoutAfterCommit));
        }

        Ok(TxnResponse {
            succeeded,
            revision,
        })
    }

    fn compact(&mut self, revision: u64) -> Result<MvccStatus> {
        if revision > self.current_revision || revision < self.compacted_revision {
            return Err(Error::InvalidCompactionTarget {
                target: revision,
                compacted: self.compacted_revision,
                current: self.current_revision,
            });
        }

        let to_remove: Vec<u64> = self
            .history
            .range(..=revision)
            .map(|(rev, _)| *rev)
            .collect();
        for rev in to_remove {
            if let Some(record) = self.history.remove(&rev) {
                self.history_bytes = self.history_bytes.saturating_sub(record.history_bytes);
            }
        }
        self.compacted_revision = revision;
        self.mvcc_status()
    }

    fn mvcc_status(&self) -> Result<MvccStatus> {
        Ok(MvccStatus {
            current_revision: self.current_revision,
            compacted_revision: self.compacted_revision,
            max_uncompacted_revisions: self.config.max_uncompacted_revisions,
            db_size_bytes: self.live_bytes.saturating_add(self.history_bytes),
            db_quota_bytes: self.config.db_quota_bytes,
            live_key_count: self.live.len(),
        })
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> Result<u64> {
        if ttl_secs == 0 {
            return Err(Error::Invalid("lease ttl_secs"));
        }
        let id = self.next_lease_id;
        self.next_lease_id += 1;
        self.leases.insert(
            id,
            LeaseRecord {
                _ttl_secs: ttl_secs,
                keys: BTreeSet::new(),
            },
        );
        Ok(id)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> Result<u64> {
        let Some(record) = self.leases.get(&lease_id) else {
            return Err(Error::UnknownLease { lease_id });
        };
        Ok(record._ttl_secs)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> Result<()> {
        let Some(record) = self.leases.remove(&lease_id) else {
            return Err(Error::UnknownLease { lease_id });
        };
        if record.keys.is_empty() {
            return Ok(());
        }
        let ops: Vec<TxnOp> = record
            .keys
            .into_iter()
            .map(|key| TxnOp::Delete { key })
            .collect();
        let _ = self.apply_ops(&ops)?;
        Ok(())
    }
}

/// Configuration for [`HttpEtcdV3Backend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpEtcdConfig {
    /// TCP connection timeout per endpoint attempt.
    pub connect_timeout: Duration,
    /// Socket read/write timeout per HTTP request.
    pub io_timeout: Duration,
    /// Maximum uncompacted revisions budget reported in [`MvccStatus`].
    pub max_uncompacted_revisions: u64,
    /// Etcd storage quota in bytes reported in [`MvccStatus`].
    pub db_quota_bytes: u64,
    /// MVCC budget used when constructing a coordinator via `ClusterCoordinator::connect_etcd`.
    pub mvcc_budget: MvccBudget,
}

impl Default for HttpEtcdConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(10),
            max_uncompacted_revisions: 10_000,
            db_quota_bytes: 2 * 1024 * 1024 * 1024,
            mvcc_budget: MvccBudget::default(),
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedEndpoint {
    host_port: String,
    host_header: String,
}

impl ParsedEndpoint {
    fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(Error::Invalid("empty etcd endpoint"));
        }
        let rest = if let Some(stripped) = trimmed.strip_prefix("http://") {
            stripped
        } else if trimmed.contains("://") {
            return Err(Error::Invalid(
                "unsupported etcd endpoint scheme (expected http://)",
            ));
        } else {
            trimmed
        };
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(Error::Invalid("etcd endpoint authority"));
        }
        let host_port = if authority.contains(':') {
            authority.to_string()
        } else {
            format!("{authority}:2379")
        };
        Ok(Self {
            host_header: host_port.clone(),
            host_port,
        })
    }
}

type EtcdTransport = dyn Fn(&str, &[u8], bool) -> Result<Value> + Send + Sync;

/// Persistent Etcd v3 backend speaking Etcd's standard gRPC-gateway HTTP/JSON API.
pub struct HttpEtcdV3Backend {
    endpoints: Vec<ParsedEndpoint>,
    transport: Option<Box<EtcdTransport>>,
    config: HttpEtcdConfig,
    compacted_revision: AtomicU64,
}

impl std::fmt::Debug for HttpEtcdV3Backend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpEtcdV3Backend")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Monotonic persisted MVCC compaction watermark stored at
/// [`COMPACTION_WATERMARK_KEY`] (`/af/v2/cluster/compaction_watermark`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionWatermark {
    compacted_revision: u64,
}

enum TransportError {
    /// Failed before any request bytes were written to the peer (DNS, connect, socket setup).
    BeforeSend(String),
    /// Failed while writing request bytes or reading the response after bytes may have been sent.
    AfterSend(String),
}

impl HttpEtcdV3Backend {
    /// Connect to one or more Etcd v3 HTTP gRPC-gateway endpoints and verify
    /// reachability via `/v3/maintenance/status`.
    pub fn connect(endpoints: Vec<String>, config: HttpEtcdConfig) -> Result<Self> {
        if endpoints.is_empty() {
            return Err(Error::Invalid("at least one etcd endpoint is required"));
        }
        let parsed: Vec<ParsedEndpoint> = endpoints
            .iter()
            .map(|e| ParsedEndpoint::parse(e))
            .collect::<Result<Vec<_>>>()?;
        let backend = Self {
            endpoints: parsed,
            transport: None,
            config,
            compacted_revision: AtomicU64::new(0),
        };
        // Verify connectivity immediately on connect and hydrate any persisted compaction watermark.
        let _ = backend.mvcc_status()?;
        Ok(backend)
    }

    /// Use an admitted transport, for example a host's authenticated Etcd profile.
    /// The transport must never replay a mutating request after an uncertain outcome.
    pub fn connect_with_transport(
        config: HttpEtcdConfig,
        transport: impl Fn(&str, &[u8], bool) -> Result<Value> + Send + Sync + 'static,
    ) -> Result<Self> {
        let backend = Self {
            endpoints: Vec::new(),
            transport: Some(Box::new(transport)),
            config,
            compacted_revision: AtomicU64::new(0),
        };
        backend.mvcc_status()?;
        Ok(backend)
    }

    pub fn config(&self) -> &HttpEtcdConfig {
        &self.config
    }

    fn post_json_readonly(&self, path: &str, body: &Value) -> Result<Value> {
        self.post_json(path, body, true)
    }

    fn post_json_mutating(&self, path: &str, body: &Value) -> Result<Value> {
        self.post_json(path, body, false)
    }

    fn post_json(&self, path: &str, body: &Value, is_retryable: bool) -> Result<Value> {
        let payload = serde_json::to_vec(body).map_err(|e| Error::BackendTransport {
            detail: format!("failed to serialize etcd request for {path}: {e}"),
        })?;
        self.post_json_payload(path, &payload, is_retryable)
    }

    fn post_json_payload(&self, path: &str, payload: &[u8], is_retryable: bool) -> Result<Value> {
        if let Some(transport) = &self.transport {
            return transport(path, payload, is_retryable);
        }
        let mut last_err: Option<String> = None;

        for ep in &self.endpoints {
            match self.post_json_once(ep, path, payload) {
                Ok((status, resp_bytes)) => {
                    if (200..300).contains(&status) {
                        if resp_bytes.is_empty() {
                            return Ok(json!({}));
                        }
                        return serde_json::from_slice(&resp_bytes).map_err(|e| {
                            Error::BackendTransport {
                                detail: format!(
                                    "invalid JSON from etcd {path} (status {status}): {e}"
                                ),
                            }
                        });
                    }
                    let msg = serde_json::from_slice::<Value>(&resp_bytes)
                        .ok()
                        .and_then(|v| {
                            v.get("message")
                                .or_else(|| v.get("error"))
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                        })
                        .unwrap_or_else(|| String::from_utf8_lossy(&resp_bytes).into_owned());
                    return Err(map_etcd_http_error(path, status, &msg));
                }
                Err(TransportError::BeforeSend(err)) => {
                    // No bytes were written to the socket, so failing over to the next
                    // endpoint is safe for both read-only and mutating RPCs.
                    last_err = Some(err);
                }
                Err(TransportError::AfterSend(err)) => {
                    if !is_retryable {
                        // Bytes were already written to the server; the mutation may have
                        // committed. Do NOT silently replay across endpoints — surface
                        // TimeoutAfterCommit so callers reconcile via durable op identity.
                        return Err(Error::BackendFault(FaultKind::TimeoutAfterCommit));
                    }
                    last_err = Some(err);
                }
            }
        }

        Err(Error::BackendTransport {
            detail: last_err.unwrap_or_else(|| format!("all etcd endpoints failed for {path}")),
        })
    }

    fn post_json_once(
        &self,
        ep: &ParsedEndpoint,
        path: &str,
        payload: &[u8],
    ) -> std::result::Result<(u16, Vec<u8>), TransportError> {
        let addrs: Vec<_> = ep
            .host_port
            .to_socket_addrs()
            .map_err(|e| TransportError::BeforeSend(format!("resolve {}: {e}", ep.host_port)))?
            .collect();
        let mut stream_opt = None;
        let mut connect_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.config.connect_timeout) {
                Ok(s) => {
                    stream_opt = Some(s);
                    break;
                }
                Err(e) => connect_err = Some(e),
            }
        }
        let mut stream = stream_opt.ok_or_else(|| {
            TransportError::BeforeSend(format!(
                "connect {}: {}",
                ep.host_port,
                connect_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no resolved addresses".to_string())
            ))
        })?;
        stream
            .set_read_timeout(Some(self.config.io_timeout))
            .map_err(|e| TransportError::BeforeSend(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(self.config.io_timeout))
            .map_err(|e| TransportError::BeforeSend(format!("set_write_timeout: {e}")))?;

        let header = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            ep.host_header,
            payload.len()
        );
        stream
            .write_all(header.as_bytes())
            .and_then(|()| stream.write_all(payload))
            .and_then(|()| stream.flush())
            .map_err(|e| TransportError::AfterSend(format!("write {path}: {e}")))?;

        read_http_response(stream)
            .map_err(|e| TransportError::AfterSend(format!("read {path}: {e}")))
    }

    fn read_compaction_watermark(&self) -> Result<Option<(u64, u64)>> {
        let Some(entry) = self.get(COMPACTION_WATERMARK_KEY)? else {
            return Ok(None);
        };
        let parsed: CompactionWatermark =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: COMPACTION_WATERMARK_KEY.to_string(),
                detail: e.to_string(),
            })?;
        Ok(Some((parsed.compacted_revision, entry.mod_revision)))
    }

    fn persist_compaction_watermark(&mut self, revision: u64) -> Result<u64> {
        for _ in 0..8 {
            let existing = self.read_compaction_watermark()?;
            if let Some((existing_rev, _)) = existing
                && existing_rev >= revision
            {
                self.compacted_revision
                    .fetch_max(existing_rev, Ordering::SeqCst);
                return Ok(existing_rev);
            }
            let compare = match existing {
                Some((_, mod_rev)) => Compare::ModRevisionEqual {
                    key: COMPACTION_WATERMARK_KEY.to_string(),
                    mod_revision: mod_rev,
                },
                None => Compare::CreateRevisionEqual {
                    key: COMPACTION_WATERMARK_KEY.to_string(),
                    create_revision: 0,
                },
            };
            let payload = serde_json::to_vec(&CompactionWatermark {
                compacted_revision: revision,
            })
            .map_err(|e| Error::CorruptState {
                key: COMPACTION_WATERMARK_KEY.to_string(),
                detail: e.to_string(),
            })?;
            let budget = self.config.mvcc_budget;
            let resp = super::mvcc::execute_guarded_txn(
                self,
                &budget,
                TxnRequest {
                    compares: vec![compare],
                    success: vec![TxnOp::Put {
                        key: COMPACTION_WATERMARK_KEY.to_string(),
                        value: payload,
                        lease_id: None,
                    }],
                    failure: vec![],
                },
            )?;
            if resp.succeeded {
                self.compacted_revision
                    .fetch_max(revision, Ordering::SeqCst);
                return Ok(revision);
            }
        }
        if let Some((latest, _)) = self.read_compaction_watermark()? {
            self.compacted_revision.fetch_max(latest, Ordering::SeqCst);
            return Ok(latest);
        }
        Err(Error::CasConflict {
            resource: "compaction watermark",
        })
    }
}

/// Maximum bounded retries for [`HttpEtcdV3Backend::mvcc_status`] to observe a consistent
/// `(revision_before == maintenance_revision == revision_after)` snapshot before failing closed.
const MAX_MVCC_STATUS_SNAPSHOT_RETRIES: usize = 8;

/// Observe a consistent `(revision, db_size_bytes, live_key_count)` snapshot by bracketing
/// `/v3/maintenance/status` with two `/v3/kv/range` (`count_only: true`) reads and verifying
/// `rev_before == maint_rev == rev_after`.
///
/// Prevents pairing a stale `dbSize` from `/v3/maintenance/status` with a newer revision
/// observed by a subsequent `/v3/kv/range` call after a large concurrent write.
fn fetch_consistent_mvcc_snapshot<FRange, FMaint>(
    max_retries: usize,
    mut read_range_count: FRange,
    mut read_maint_status: FMaint,
) -> Result<(u64, u64, usize)>
where
    FRange: FnMut() -> Result<(u64, usize)>,
    FMaint: FnMut() -> Result<(u64, u64)>,
{
    const MAINT_ENDPOINT: &str = "/v3/maintenance/status";
    let mut last_revs = (0u64, 0u64, 0u64);
    for _ in 0..max_retries {
        let (rev_before, _) = read_range_count()?;
        let (maint_rev, db_size_bytes) = read_maint_status()?;
        let (rev_after, live_key_count) = read_range_count()?;
        if rev_before == maint_rev && maint_rev == rev_after {
            return Ok((rev_after, db_size_bytes, live_key_count));
        }
        last_revs = (rev_before, maint_rev, rev_after);
    }
    Err(Error::InvalidBackendResponse {
        endpoint: MAINT_ENDPOINT,
        detail: format!(
            "failed to observe consistent MVCC status snapshot after {max_retries} attempts \
             (rev_before={}, maint_rev={}, rev_after={})",
            last_revs.0, last_revs.1, last_revs.2
        ),
    })
}

fn is_already_compacted_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("required revision has been compacted") || lower.contains("already compacted")
}

fn map_etcd_http_error(path: &str, status: u16, msg: &str) -> Error {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("requested lease not found") || lower.contains("unknown lease") {
        return Error::UnknownLease { lease_id: 0 };
    }
    Error::BackendTransport {
        detail: format!("etcd {path} returned HTTP {status}: {msg}"),
    }
}

fn read_http_response(stream: TcpStream) -> std::io::Result<(u16, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed HTTP status line: {status_line:?}"),
            )
        })?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = val.trim();
            if name_lower == "content-length" {
                content_length = val_trimmed.parse::<usize>().ok();
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let body = if chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line)?;
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() {
                break;
            }
            let chunk_len = usize::from_str_radix(size_hex, 16).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid chunk size {size_hex:?}: {e}"),
                )
            })?;
            if chunk_len == 0 {
                // Consume trailing CRLF/trailers.
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; chunk_len];
            reader.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        out
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };

    Ok((status, body))
}

fn prefix_range_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.last_mut() {
        if *last < 0xff {
            *last += 1;
            return end;
        }
        end.pop();
    }
    vec![0u8]
}

fn parse_u64_field(obj: &Value, field: &str) -> u64 {
    match obj.get(field) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn decode_lease_id(value: &Value) -> Option<u64> {
    // Etcd defines lease IDs as signed int64. The engine treats the bits as
    // opaque, including when Etcd chooses an ID with the high bit set.
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(id) => id.parse::<i64>().ok(),
        _ => None,
    }
    .map(|id| id as u64)
}

fn parse_lease_id(obj: &Value, field: &str) -> u64 {
    obj.get(field).and_then(decode_lease_id).unwrap_or(0)
}

fn parse_required_u64_field(obj: &Value, field: &str, endpoint: &'static str) -> Result<u64> {
    match obj.get(field) {
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| Error::InvalidBackendResponse {
            endpoint,
            detail: format!("field {field:?} is not a valid unsigned 64-bit integer"),
        }),
        Some(Value::String(s)) => s.parse::<u64>().map_err(|_| Error::InvalidBackendResponse {
            endpoint,
            detail: format!("field {field:?} value {s:?} is not a valid unsigned 64-bit integer"),
        }),
        Some(_) => Err(Error::InvalidBackendResponse {
            endpoint,
            detail: format!("field {field:?} has unexpected JSON type"),
        }),
        None => Err(Error::InvalidBackendResponse {
            endpoint,
            detail: format!("missing required field {field:?}"),
        }),
    }
}

fn parse_kv_entry(kv: &Value) -> Result<KvEntry> {
    let key_b64 = kv
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::BackendTransport {
            detail: "etcd kv missing key field".to_string(),
        })?;
    let key_bytes = BASE64
        .decode(key_b64)
        .map_err(|e| Error::BackendTransport {
            detail: format!("invalid base64 key from etcd: {e}"),
        })?;
    let key = String::from_utf8(key_bytes).map_err(|e| Error::BackendTransport {
        detail: format!("non-utf8 key from etcd: {e}"),
    })?;
    let value = match kv.get("value").and_then(Value::as_str) {
        Some(v_b64) => BASE64.decode(v_b64).map_err(|e| Error::BackendTransport {
            detail: format!("invalid base64 value from etcd: {e}"),
        })?,
        None => Vec::new(),
    };
    let create_revision = parse_u64_field(kv, "create_revision");
    let mod_revision = parse_u64_field(kv, "mod_revision");
    let version = parse_u64_field(kv, "version");
    let lease_raw = parse_lease_id(kv, "lease");
    let lease_id = (lease_raw != 0).then_some(lease_raw);

    Ok(KvEntry {
        key,
        value,
        create_revision,
        mod_revision,
        version,
        lease_id,
    })
}

fn encode_compare(cmp: &Compare) -> Value {
    match cmp {
        Compare::ValueEqual { key, value } => json!({
            "key": BASE64.encode(key.as_bytes()),
            "result": "EQUAL",
            "target": "VALUE",
            "value": BASE64.encode(value),
        }),
        Compare::ModRevisionEqual { key, mod_revision } => json!({
            "key": BASE64.encode(key.as_bytes()),
            "result": "EQUAL",
            "target": "MOD",
            "mod_revision": mod_revision.to_string(),
        }),
        Compare::CreateRevisionEqual {
            key,
            create_revision,
        } => json!({
            "key": BASE64.encode(key.as_bytes()),
            "result": "EQUAL",
            "target": "CREATE",
            "create_revision": create_revision.to_string(),
        }),
        Compare::VersionEqual { key, version } => json!({
            "key": BASE64.encode(key.as_bytes()),
            "result": "EQUAL",
            "target": "VERSION",
            "version": version.to_string(),
        }),
        // An empty range compares as create revision zero. Every live entry
        // has a positive create revision.
        Compare::PrefixEmpty { prefix } => json!({
            "key": BASE64.encode(prefix.as_bytes()),
            "range_end": BASE64.encode(prefix_range_end(prefix.as_bytes())),
            "result": "EQUAL",
            "target": "CREATE",
            "create_revision": "0",
        }),
        Compare::KeyspaceModRevisionLess { mod_revision } => json!({
            "key": BASE64.encode([0u8]),
            "range_end": BASE64.encode([0u8]),
            "result": "LESS",
            "target": "MOD",
            "mod_revision": mod_revision.to_string(),
        }),
        // The HTTP backend checks the observed revision before submitting
        // this live-key modification comparison.
        Compare::ClusterRevisionEqual { revision } => json!({
            "key": BASE64.encode([0u8]),
            "range_end": BASE64.encode([0u8]),
            "result": "LESS",
            "target": "MOD",
            "mod_revision": revision.saturating_add(1).to_string(),
        }),
    }
}

fn encode_txn_op(op: &TxnOp) -> Value {
    match op {
        TxnOp::Put {
            key,
            value,
            lease_id,
        } => {
            let mut put = serde_json::Map::new();
            put.insert("key".to_string(), json!(BASE64.encode(key.as_bytes())));
            put.insert("value".to_string(), json!(BASE64.encode(value)));
            if let Some(id) = lease_id {
                put.insert("lease".to_string(), json!((*id as i64).to_string()));
            }
            json!({ "request_put": put })
        }
        TxnOp::Delete { key } => json!({
            "request_delete_range": {
                "key": BASE64.encode(key.as_bytes()),
            }
        }),
    }
}

impl EtcdBackend for HttpEtcdV3Backend {
    fn get(&self, key: &str) -> Result<Option<KvEntry>> {
        const RANGE: &str = "/v3/kv/range";
        let invalid = |detail: &str| Error::InvalidBackendResponse {
            endpoint: RANGE,
            detail: detail.to_string(),
        };
        let resp = self.post_json_readonly(
            RANGE,
            &json!({
                "key": BASE64.encode(key.as_bytes()),
            }),
        )?;
        let response = resp
            .as_object()
            .ok_or_else(|| invalid("invalid single-key range response"))?;
        let rows = match response.get("kvs") {
            None => &[][..],
            Some(Value::Array(rows)) => rows,
            _ => return Err(invalid("invalid single-key range entries")),
        };
        if rows.len() > 1
            || response
                .get("more")
                .is_some_and(|more| more.as_bool() != Some(false))
            || (response.contains_key("count")
                && parse_required_u64_field(&resp, "count", RANGE)? != rows.len() as u64)
        {
            return Err(invalid("invalid single-key range cardinality"));
        }
        rows.first()
            .map(|row| {
                let entry = parse_kv_entry(row)?;
                if entry.key != key {
                    return Err(invalid("single-key range returned a different key"));
                }
                Ok(entry)
            })
            .transpose()
    }

    fn get_prefix(&self, prefix: &str) -> Result<Vec<KvEntry>> {
        const RANGE: &str = "/v3/kv/range";
        let invalid = |detail: &str| Error::InvalidBackendResponse {
            endpoint: RANGE,
            detail: detail.to_string(),
        };
        let range_end = prefix_range_end(prefix.as_bytes());
        let resp = self.post_json_readonly(
            RANGE,
            &json!({
                "key": BASE64.encode(prefix.as_bytes()),
                "range_end": BASE64.encode(&range_end),
            }),
        )?;
        let response = resp
            .as_object()
            .ok_or_else(|| invalid("invalid prefix range response"))?;
        let rows = match response.get("kvs") {
            None => &[][..],
            Some(Value::Array(rows)) => rows,
            _ => return Err(invalid("invalid prefix range entries")),
        };
        if response
            .get("more")
            .is_some_and(|more| more.as_bool() != Some(false))
        {
            return Err(invalid("expected a complete prefix range response"));
        }
        if let Some(count) = response.get("count")
            && (count
                .as_str()
                .is_some_and(|s| !s.bytes().all(|byte| byte.is_ascii_digit()))
                || parse_required_u64_field(&resp, "count", RANGE)? != rows.len() as u64)
        {
            return Err(invalid("invalid prefix range cardinality"));
        }
        let entries = rows
            .iter()
            .map(|row| {
                if row.get("value").is_some_and(|value| !value.is_string())
                    || row
                        .get("lease")
                        .is_some_and(|lease| decode_lease_id(lease).is_none())
                {
                    return Err(invalid("invalid prefix range entry value or lease"));
                }
                let entry = parse_kv_entry(row)?;
                if !entry.key.starts_with(prefix) {
                    return Err(invalid(
                        "prefix range returned a key outside the requested prefix",
                    ));
                }
                Ok(entry)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut keys = BTreeSet::new();
        if entries.iter().any(|entry| !keys.insert(&entry.key)) {
            return Err(invalid("prefix range returned duplicate keys"));
        }
        Ok(entries)
    }

    fn get_prefix_keys(&self, prefix: &str, max_keys: usize) -> Result<Vec<String>> {
        const RANGE: &str = "/v3/kv/range";
        const PAGE_KEYS: usize = 64;
        const PAGE_RESPONSE_BUDGET: usize = 256 * 1024;
        let invalid = |detail: &str| Error::InvalidBackendResponse {
            endpoint: RANGE,
            detail: detail.to_string(),
        };
        let end = prefix_range_end(prefix.as_bytes());
        // Reserve space for the metadata and a u64 receipt-index suffix.
        // Leave room for headers in the profile transport's response limit.
        let row_bytes = base64_encoded_len(prefix.len().saturating_add(20)).saturating_add(256);
        let page_keys = (PAGE_RESPONSE_BUDGET / row_bytes).clamp(1, PAGE_KEYS);
        let mut start = prefix.as_bytes().to_vec();
        let mut revision = 0;
        let mut keys = Vec::new();
        loop {
            let limit = page_keys.min(max_keys.saturating_sub(keys.len()).saturating_add(1));
            let page = self.post_json_readonly(
                RANGE,
                &json!({
                    "key": BASE64.encode(&start),
                    "range_end": BASE64.encode(&end),
                    "keys_only": true,
                    "sort_target": "KEY",
                    "sort_order": "ASCEND",
                    "limit": limit.to_string(),
                    "revision": revision.to_string(),
                }),
            )?;
            let current = parse_required_u64_field(&page["header"], "revision", RANGE)?;
            if current == 0 || current < revision {
                return Err(invalid("invalid paginated range revision"));
            }
            if revision == 0 {
                revision = current;
            }
            let rows = match page.get("kvs") {
                None => &[][..],
                Some(Value::Array(rows)) => rows,
                _ => return Err(invalid("invalid paginated range entries")),
            };
            let more = match page.get("more") {
                None => false,
                Some(Value::Bool(more)) => *more,
                _ => return Err(invalid("invalid paginated range continuation")),
            };
            if rows.len() > limit || (more && rows.len() != limit) {
                return Err(invalid("invalid paginated range page length"));
            }
            for row in rows {
                if row
                    .get("value")
                    .is_some_and(|value| value.as_str() != Some(""))
                {
                    return Err(invalid("keys-only range returned a value"));
                }
                let entry = parse_kv_entry(row)?;
                if !entry.key.starts_with(prefix)
                    || entry.key.as_bytes() < start.as_slice()
                    || keys.last().is_some_and(|previous| previous >= &entry.key)
                    || entry.create_revision == 0
                    || entry.mod_revision < entry.create_revision
                    || entry.mod_revision > revision
                    || entry.version == 0
                {
                    return Err(invalid("invalid or out-of-order paginated range key"));
                }
                keys.push(entry.key);
            }
            if keys.len() > max_keys || (more && keys.len() == max_keys) {
                return Err(Error::Invalid("Etcd prefix exceeds its key limit"));
            }
            if !more {
                return Ok(keys);
            }
            start = keys
                .last()
                .expect("nonempty continuation")
                .as_bytes()
                .to_vec();
            start.push(0);
        }
    }

    fn txn(&mut self, req: TxnRequest) -> Result<TxnResponse> {
        self.txn_bounded(req, None)
    }

    fn txn_bounded(
        &mut self,
        req: TxnRequest,
        max_request_bytes: Option<usize>,
    ) -> Result<TxnResponse> {
        if let Some(revision) = req.compares.iter().find_map(|compare| match compare {
            Compare::ClusterRevisionEqual { revision } => Some(*revision),
            _ => None,
        }) {
            use super::MVCC_GUARD_KEY;
            let compares_guard = req.compares.iter().any(|compare| match compare {
                Compare::ModRevisionEqual { key, .. }
                | Compare::CreateRevisionEqual { key, .. } => key == MVCC_GUARD_KEY,
                _ => false,
            });
            let updates_guard = req.success.iter().any(|op| {
                matches!(op,
                TxnOp::Put { key, lease_id: None, .. } if key == MVCC_GUARD_KEY)
            });
            if !compares_guard || !updates_guard || !req.failure.is_empty() {
                return Err(Error::Invalid(
                    "HTTP Etcd revision observation requires the shared mutation guard",
                ));
            }
            const RANGE: &str = "/v3/kv/range";
            let observation = self.post_json_readonly(
                RANGE,
                &json!({"key": BASE64.encode(MVCC_GUARD_KEY.as_bytes()), "count_only": true}),
            )?;
            let current = parse_required_u64_field(&observation["header"], "revision", RANGE)?;
            if current != revision {
                return Ok(TxnResponse {
                    succeeded: false,
                    revision: current,
                });
            }
            // Keep the live-key comparison in the atomic transaction. This
            // detects surviving puts by writers that bypass the shared guard.
            // Etcd range comparisons do not inspect deleted keys.
        }
        let total_ops = req.total_ops();
        if total_ops > MAX_TXN_OPS {
            return Err(Error::TxnTooManyOps {
                actual: total_ops,
                max: MAX_TXN_OPS,
            });
        }
        if req.compares.len() > MAX_TXN_OPS {
            return Err(Error::TxnTooManyOps {
                actual: req.compares.len(),
                max: MAX_TXN_OPS,
            });
        }
        let payload = req.to_http_json_bytes()?;
        if let Some(max_bytes) = max_request_bytes
            && payload.len() > max_bytes
        {
            return Err(Error::TxnRequestTooLarge {
                actual: payload.len(),
                max: max_bytes,
            });
        }
        let resp = self.post_json_payload("/v3/kv/txn", &payload, false)?;
        let succeeded = resp
            .get("succeeded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let revision = resp
            .get("header")
            .map(|h| parse_u64_field(h, "revision"))
            .unwrap_or(0);
        Ok(TxnResponse {
            succeeded,
            revision,
        })
    }

    fn compact(&mut self, revision: u64) -> Result<MvccStatus> {
        let status = self.mvcc_status()?;
        if revision > status.current_revision || revision < status.compacted_revision {
            return Err(Error::InvalidCompactionTarget {
                target: revision,
                compacted: status.compacted_revision,
                current: status.current_revision,
            });
        }
        match self.post_json_mutating(
            "/v3/kv/compaction",
            &json!({
                "revision": revision.to_string(),
                "physical": true,
            }),
        ) {
            Ok(_) => {}
            Err(Error::BackendTransport { ref detail }) if is_already_compacted_error(detail) => {}
            Err(e) => return Err(e),
        }
        self.compacted_revision
            .fetch_max(revision, Ordering::SeqCst);
        self.compacted_revision
            .fetch_max(revision, Ordering::SeqCst);
        let _ = self.persist_compaction_watermark(revision)?;
        self.mvcc_status()
    }

    fn mvcc_status(&self) -> Result<MvccStatus> {
        const MAINT_ENDPOINT: &str = "/v3/maintenance/status";
        const RANGE_ENDPOINT: &str = "/v3/kv/range";

        let range_count_body = json!({
            "key": BASE64.encode([0u8]),
            "range_end": BASE64.encode([0u8]),
            "count_only": true,
        });

        let (current_revision, db_size_bytes, live_key_count) = fetch_consistent_mvcc_snapshot(
            MAX_MVCC_STATUS_SNAPSHOT_RETRIES,
            || {
                let resp = self.post_json_readonly(RANGE_ENDPOINT, &range_count_body)?;
                let header = resp
                    .get("header")
                    .ok_or_else(|| Error::InvalidBackendResponse {
                        endpoint: RANGE_ENDPOINT,
                        detail: "missing required field \"header\"".to_string(),
                    })?;
                let rev = parse_required_u64_field(header, "revision", RANGE_ENDPOINT)?;
                let count = parse_u64_field(&resp, "count") as usize;
                Ok((rev, count))
            },
            || {
                let maint = self.post_json_readonly(MAINT_ENDPOINT, &json!({}))?;
                let db_size_bytes = parse_required_u64_field(&maint, "dbSize", MAINT_ENDPOINT)?;
                let maint_header =
                    maint
                        .get("header")
                        .ok_or_else(|| Error::InvalidBackendResponse {
                            endpoint: MAINT_ENDPOINT,
                            detail: "missing required field \"header\"".to_string(),
                        })?;
                let maint_rev = parse_required_u64_field(maint_header, "revision", MAINT_ENDPOINT)?;
                Ok((maint_rev, db_size_bytes))
            },
        )?;

        if let Some((persisted_watermark, _)) = self.read_compaction_watermark()?
            && persisted_watermark > 0
        {
            self.compacted_revision
                .fetch_max(persisted_watermark, Ordering::SeqCst);
        }

        Ok(MvccStatus {
            current_revision,
            compacted_revision: self.compacted_revision.load(Ordering::SeqCst),
            max_uncompacted_revisions: self.config.max_uncompacted_revisions,
            db_size_bytes,
            db_quota_bytes: self.config.db_quota_bytes,
            live_key_count,
        })
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> Result<u64> {
        if ttl_secs == 0 {
            return Err(Error::Invalid("lease ttl_secs"));
        }
        let resp = self.post_json_mutating(
            "/v3/lease/grant",
            &json!({
                "TTL": ttl_secs.to_string(),
            }),
        )?;
        let id = parse_lease_id(&resp, "ID");
        if id == 0 {
            return Err(Error::BackendTransport {
                detail: "etcd /v3/lease/grant returned missing or zero lease ID".to_string(),
            });
        }
        Ok(id)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> Result<u64> {
        let resp = self.post_json_mutating(
            "/v3/lease/keepalive",
            &json!({
                "ID": (lease_id as i64).to_string(),
            }),
        )?;
        let inner = resp.get("result").unwrap_or(&resp);
        let ttl = parse_u64_field(inner, "TTL");
        if ttl == 0 {
            return Err(Error::UnknownLease { lease_id });
        }
        Ok(ttl)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> Result<()> {
        let _ = self.post_json_mutating(
            "/v3/lease/revoke",
            &json!({
                "ID": (lease_id as i64).to_string(),
            }),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn consistent_mvcc_snapshot_retries_on_concurrent_large_write_and_refuses_floor_breach() {
        // Simulate a large non-guarded write landing strictly between maintenance/status
        // (rev 10, dbSize 4 KiB) and the trailing range call (rev 11, dbSize 60 KiB).
        // The snapshot helper MUST NOT pair stale dbSize=4 KiB with rev=11; it must retry
        // and return the consistent (rev=11, dbSize=60 KiB) snapshot so headroom admission
        // refuses a mutation that would cross the storage floor.
        let range_calls = RefCell::new(0usize);
        let maint_calls = RefCell::new(0usize);
        let state = RefCell::new((10u64, 4_096u64, 5usize)); // (rev, db_size, count)

        let (rev, db_size, count) = fetch_consistent_mvcc_snapshot(
            MAX_MVCC_STATUS_SNAPSHOT_RETRIES,
            || {
                let mut calls = range_calls.borrow_mut();
                *calls += 1;
                let (r, _, c) = *state.borrow();
                Ok((r, c))
            },
            || {
                let mut calls = maint_calls.borrow_mut();
                *calls += 1;
                let (r, db, _) = *state.borrow();
                if *calls == 1 {
                    // Inject a large non-guarded write right after maintenance/status returns.
                    *state.borrow_mut() = (11, 60_000, 6);
                }
                Ok((r, db))
            },
        )
        .expect("should converge on second attempt");

        assert_eq!(rev, 11);
        assert_eq!(db_size, 60_000);
        assert_eq!(count, 6);
        assert_eq!(*maint_calls.borrow(), 2);
        assert_eq!(*range_calls.borrow(), 4);

        // Verify headroom check refuses a mutation when quota is 64 KiB and floor is 8 KiB
        // (stale dbSize=4 KiB would have wrongly admitted it; fresh dbSize=60 KiB refuses).
        let status = MvccStatus {
            current_revision: rev,
            compacted_revision: 0,
            max_uncompacted_revisions: 100,
            db_size_bytes: db_size,
            db_quota_bytes: 65_536,
            live_key_count: count,
        };
        let budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 8_192,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        assert!(status.remaining_storage_bytes() < budget.min_storage_headroom_bytes);
    }

    #[test]
    fn consistent_mvcc_snapshot_fails_closed_when_revisions_never_stabilize() {
        let rev = RefCell::new(10u64);
        let err = fetch_consistent_mvcc_snapshot(
            MAX_MVCC_STATUS_SNAPSHOT_RETRIES,
            || {
                let mut r = rev.borrow_mut();
                *r += 1;
                Ok((*r, 1))
            },
            || Ok((*rev.borrow(), 4_096)),
        )
        .expect_err("persistent revision skew must fail closed");

        assert!(matches!(
            err,
            Error::InvalidBackendResponse {
                endpoint: "/v3/maintenance/status",
                ..
            }
        ));
    }
}
