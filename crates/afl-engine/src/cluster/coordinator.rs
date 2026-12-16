//! Cluster Etcd v2 slot coordinator state machine.
//!
//! Enforces:
//! - `/af/v2/runs/<id>/header` root header `<= 192 KiB`,
//! - `/af/v2/runs/<id>/slot_ledger` atomic active-slot accounting against run reservations,
//! - `/af/v2/runs/<id>/slots/<slot_id>` non-leased durable slot state `< 1 KiB`,
//! - `/af/v2/runs/<id>/slot_locks/<slot_id>` lease-attached ownership lock,
//! - `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` window-anchored receipts
//!   with `sub_receipts[] < 48 KiB`, `batch_size` enforcement, and create-only immutability,
//! - `/af/v2/cas/merkle/<digest>` compaction-schedule-independent 256-ary CAS Merkle tree,
//! - atomic `(owner_id, owner_epoch, gen)`-fenced Txns advancing `last_compacted_cursor`
//!   strictly inside the same Txn that persists new CAS Merkle nodes and deletes each `<= 64`-key slice,
//! - conservative MVCC compaction & revision/storage headroom budget checks on every mutation,
//! - depth-partitioned `0..=4` slot quotas.

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::approval::ManifestRef;

use super::{
    Error, ForBatchProducer, MAX_BATCH_SIZE, MAX_BUFFER_BATCHES, MAX_COMPACT_SLICE_KEYS,
    MAX_COMPACTION_TXN_BYTES, MAX_ROARING32_SHARDS, MAX_ROOT_HEADER_BYTES, MAX_SLOT_BYTES,
    MAX_SLOTS_PER_RUN, MAX_SUBRUN_DEPTH, MAX_TXN_OPS, Result,
    backend::{
        Compare, EtcdBackend, HttpEtcdConfig, HttpEtcdV3Backend, TxnOp, TxnRequest,
        base64_encoded_len,
    },
    batch_claim_key,
    batch_producer::AggregateBatchReceipt,
    completed_batch_key, depth_quota_key, last_compaction_key,
    merkle::{self, MerkleLeafEntry},
    mvcc::{self, MvccBudget, MvccHeadroomReport},
    quota::{self, DepthQuotaConfig, QUOTA_OP_SCHEMA, QuotaOpKind, QuotaOpRecord, QuotaOpRequest},
    quota_op_key, receipt_key, receipts_prefix, run_header_key, run_slot_ledger_key, slot_key,
    slot_lock_key, validate_key_segment,
};

pub const RUN_HEADER_SCHEMA: &str = "af/cluster-run-header@2";
pub const RUN_SLOT_LEDGER_SCHEMA: &str = "af/cluster-slot-ledger@2";
pub const BATCH_ITEM_SCHEMA: &str = "afl/batch-item@4";
pub const BATCH_CLAIM_SCHEMA: &str = "af/cluster-batch-claim@5";
pub const COMPLETED_BATCH_SCHEMA: &str = "af/cluster-completed-batch@2";
pub const LAST_COMPACTION_SCHEMA: &str = "af/cluster-last-compaction@2";
pub const SLOT_SCHEMA_VERSION: u8 = 2;

// Compaction needs four base compares, two MVCC compares and up to eight
// Merkle CAS compares. Each live receipt may also need one sub-receipt CAS
// compare. Reserve worst-case capacity before admitting any additional work.
const COMPACTION_MERKLE_COMPARE_RESERVE: usize = 8;
const MAX_POINT_GUARDED_RECEIPTS: usize =
    (MAX_TXN_OPS - 4 - 2 - COMPACTION_MERKLE_COMPARE_RESERVE) / 2;

fn root_journal_key(run_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    Ok(format!(
        "{}/{run_id}/root_journal@1",
        super::KEYSPACE_PREFIX
    ))
}

fn validate_journal_token(token: &str) -> Result<()> {
    if token.len() != 64
        || !token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::Invalid("root journal transaction identity"));
    }
    Ok(())
}

/// Compute content-addressed receipt digest:
/// `SHA256("afl/batch-item@2" || canonical_receipt_bytes)`.
pub fn compute_batch_item_digest(canonical_receipt_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"afl/batch-item@2");
    hasher.update(canonical_receipt_bytes);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// A root journal publication with the slot and lease revisions it must compare.
pub struct RootJournalPublication(TxnRequest);

/// Monotonic `(owner_id, owner_epoch, gen)` fencing token held by a slot owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerFence {
    pub owner_id: String,
    pub owner_epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
}

impl OwnerFence {
    /// Expected `(owner_epoch, gen)` for the next fenced write by this owner.
    pub fn next_gen(&self) -> u64 {
        self.generation.saturating_add(1)
    }
}

/// Root run header persisted at `/af/v2/runs/<run_id>/header` (`<= 192 KiB`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRootHeader {
    pub schema: String,
    pub run_id: String,
    pub depth: u8,
    pub parent_run_id: Option<String>,
    pub pin_digest: String,
    pub reserved_slots: u32,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl RunRootHeader {
    pub fn new(
        run_id: impl Into<String>,
        depth: u8,
        parent_run_id: Option<String>,
        pin_digest: impl Into<String>,
        reserved_slots: u32,
    ) -> Result<Self> {
        let run_id = run_id.into();
        validate_key_segment("run_id", &run_id)?;
        if depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthOutOfRange { depth });
        }
        if reserved_slots == 0 || reserved_slots > MAX_SLOTS_PER_RUN {
            return Err(Error::Invalid("reserved_slots (must be 1..=48)"));
        }
        if let Some(ref parent) = parent_run_id {
            validate_key_segment("parent_run_id", parent)?;
            if depth == 0 {
                return Err(Error::Invalid("depth 0 run cannot declare parent_run_id"));
            }
        }
        let pin_digest = pin_digest.into();
        merkle::validate_sha256_digest(&pin_digest, "pin_digest")?;
        Ok(Self {
            schema: RUN_HEADER_SCHEMA.to_string(),
            run_id,
            depth,
            parent_run_id,
            pin_digest,
            reserved_slots,
            metadata: BTreeMap::new(),
        })
    }

    pub fn encode_checked(&self) -> Result<Vec<u8>> {
        if self.schema != RUN_HEADER_SCHEMA {
            return Err(Error::Invalid("RunRootHeader schema"));
        }
        validate_key_segment("run_id", &self.run_id)?;
        if self.depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthOutOfRange { depth: self.depth });
        }
        if self.reserved_slots == 0 || self.reserved_slots > MAX_SLOTS_PER_RUN {
            return Err(Error::Invalid("reserved_slots (must be 1..=48)"));
        }
        if let Some(ref parent) = self.parent_run_id {
            validate_key_segment("parent_run_id", parent)?;
            if self.depth == 0 {
                return Err(Error::Invalid("depth 0 run cannot declare parent_run_id"));
            }
        }
        merkle::validate_sha256_digest(&self.pin_digest, "pin_digest")?;
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Invalid("RunRootHeader"))?;
        if bytes.len() > MAX_ROOT_HEADER_BYTES {
            return Err(Error::RootHeaderTooLarge {
                actual: bytes.len(),
                max: MAX_ROOT_HEADER_BYTES,
            });
        }
        Ok(bytes)
    }

    fn decode_and_validate(key: &str, expected_run_id: &str, bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_ROOT_HEADER_BYTES {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!(
                    "run header size {} bytes exceeds maximum {} bytes",
                    bytes.len(),
                    MAX_ROOT_HEADER_BYTES
                ),
            });
        }
        let header: Self = serde_json::from_slice(bytes).map_err(|e| Error::CorruptState {
            key: key.to_string(),
            detail: e.to_string(),
        })?;
        if header.schema != RUN_HEADER_SCHEMA {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!(
                    "unsupported run header schema {:?} (expected {:?})",
                    header.schema, RUN_HEADER_SCHEMA
                ),
            });
        }
        if header.run_id != expected_run_id {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!(
                    "run header run_id {:?} does not match expected {:?}",
                    header.run_id, expected_run_id
                ),
            });
        }
        if header.depth > MAX_SUBRUN_DEPTH {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!(
                    "run header depth {} exceeds max {}",
                    header.depth, MAX_SUBRUN_DEPTH
                ),
            });
        }
        if header.reserved_slots == 0 || header.reserved_slots > MAX_SLOTS_PER_RUN {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!(
                    "run header reserved_slots {} out of range 1..={}",
                    header.reserved_slots, MAX_SLOTS_PER_RUN
                ),
            });
        }
        if let Some(ref parent) = header.parent_run_id {
            validate_key_segment("parent_run_id", parent).map_err(|e| Error::CorruptState {
                key: key.to_string(),
                detail: format!("invalid parent_run_id: {e}"),
            })?;
            if header.depth == 0 {
                return Err(Error::CorruptState {
                    key: key.to_string(),
                    detail: "depth 0 run header cannot declare parent_run_id".to_string(),
                });
            }
        }
        merkle::validate_sha256_digest(&header.pin_digest, "pin_digest").map_err(|e| {
            Error::CorruptState {
                key: key.to_string(),
                detail: format!("invalid pin_digest: {e}"),
            }
        })?;
        Ok(header)
    }
}

/// Active slot accounting ledger persisted at `/af/v2/runs/<run_id>/slot_ledger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSlotLedger {
    pub schema: String,
    pub run_id: String,
    pub depth: u8,
    pub active_slots: BTreeSet<String>,
}

impl RunSlotLedger {
    fn new(run_id: &str, depth: u8) -> Self {
        Self {
            schema: RUN_SLOT_LEDGER_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            depth,
            active_slots: BTreeSet::new(),
        }
    }
}

/// Lease-attached ownership lock persisted at `/af/v2/runs/<run_id>/slot_locks/<slot_id>`.
///
/// Expires when the owner's Etcd lease expires without deleting durable slot progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotOwnershipLock {
    pub v: u8,
    pub owner: String,
    pub epoch: u64,
    pub depth: u8,
    pub lease_id: u64,
}

/// Lifecycle state of an Etcd coordinator slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotLifecycle {
    Active,
    Suspended,
    Draining,
    Completed,
}

/// Status of a run-scoped `for_batch` namespace claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchClaimStatus {
    Active,
    Completed,
}

/// Run-scoped `for_batch` ownership claim persisted at
/// `/af/v2/runs/<run_id>/batch_claims/<for_batch_id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForBatchClaim {
    pub schema: String,
    pub run_id: String,
    pub for_batch_id: String,
    pub slot_id: String,
    pub status: BatchClaimStatus,
    pub receipt_contract_digest: String,
    buffer_batches: u16,
    batch_size: u32,
    total_shards: u64,
    /// Hashes of the exact admitted receipt bytes, keyed by live batch index.
    pub live_receipt_digests: BTreeMap<u64, String>,
    /// Credits held for dispatched batches without a committed receipt.
    reserved_receipts: BTreeSet<u64>,
}

/// Durable completion record persisted at
/// `/af/v2/runs/<run_id>/completed_batches/<for_batch_id>` atomically inside
/// `complete_for_batch` before clearing `slot.batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletedForBatchRecord {
    pub schema: String,
    pub run_id: String,
    pub for_batch_id: String,
    pub slot_id: String,
    pub frontier: String,
    pub last_compacted_cursor: u64,
    pub dlq_count: u64,
    pub total_rows: u64,
    pub owner_epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
}

/// Durable record of the most recent atomic compaction slice persisted at
/// `/af/v2/runs/<run_id>/last_compaction/<slot_id>` inside `compact_for_batch_slice`
/// so `TimeoutAfterCommit` retries with the pre-timeout fence reconcile idempotently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastCompactionRecord {
    pub schema: String,
    pub run_id: String,
    pub slot_id: String,
    pub for_batch_id: String,
    pub owner_id: String,
    pub owner_epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub from_cursor: u64,
    pub to_cursor: u64,
    pub deleted_count: usize,
    pub dlq_delta: u64,
    pub rows_delta: u64,
    pub frontier: String,
}

/// Compact sliding-window `for_batch` coordinator state embedded inside [`SlotState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForBatchSlotState {
    pub id: String,
    pub buf: u16,
    pub batch_size: u32,
    pub total_shards: u64,
    pub last_compacted: u64,
    pub contiguous: u64,
    /// Base64-encoded sliding-window bitset (`ceil(buf / 8) <= 128` raw bytes).
    pub bitmap_b64: String,
    pub frontier: String,
    pub dlq_count: u64,
    pub rows: u64,
}

impl ForBatchSlotState {
    fn bitmap_len(buf: u16) -> usize {
        usize::from(buf).div_ceil(8)
    }

    pub(super) fn decode_bitmap(&self, key: &str) -> Result<Vec<u8>> {
        let bytes = BASE64
            .decode(&self.bitmap_b64)
            .map_err(|e| Error::CorruptState {
                key: key.to_string(),
                detail: format!("invalid bitmap base64: {e}"),
            })?;
        let expected = Self::bitmap_len(self.buf);
        if bytes.len() != expected {
            return Err(Error::CorruptState {
                key: key.to_string(),
                detail: format!("bitmap length {} != expected {expected}", bytes.len()),
            });
        }
        Ok(bytes)
    }

    fn set_bit(bitmap: &mut [u8], offset: usize) {
        bitmap[offset / 8] |= 1u8 << (offset % 8);
    }

    pub(super) fn get_bit(bitmap: &[u8], offset: usize) -> bool {
        (bitmap[offset / 8] & (1u8 << (offset % 8))) != 0
    }

    fn shift_right(bitmap: &mut [u8], shift_bits: usize) {
        let total_bits = bitmap.len() * 8;
        if shift_bits >= total_bits {
            bitmap.fill(0);
            return;
        }
        let mut next = vec![0u8; bitmap.len()];
        for dst in 0..(total_bits - shift_bits) {
            if Self::get_bit(bitmap, dst + shift_bits) {
                Self::set_bit(&mut next, dst);
            }
        }
        bitmap.copy_from_slice(&next);
    }

    /// Active window end (exclusive): `last_compacted + buffer_batches`.
    pub fn window_end(&self) -> u64 {
        self.last_compacted.saturating_add(u64::from(self.buf))
    }

    /// Total number of batches expected for `total_shards` with `batch_size`.
    pub fn expected_total_batches(&self) -> u64 {
        self.total_shards.div_ceil(u64::from(self.batch_size))
    }
}

/// Durable fenced coordinator slot persisted at `/af/v2/runs/<run_id>/slots/<slot_id>` (`< 1 KiB`).
///
/// Never attached to a lease so lease expiry preserves cursor, bitmap, frontier, `batch_size`,
/// and monotonically increasing `epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotState {
    pub v: u8,
    pub owner: String,
    pub epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub depth: u8,
    pub state: SlotLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<ForBatchSlotState>,
}

impl SlotState {
    pub fn encode_checked(&self) -> Result<Vec<u8>> {
        if self.v != SLOT_SCHEMA_VERSION {
            return Err(Error::Invalid("SlotState schema version"));
        }
        if self.depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthOutOfRange { depth: self.depth });
        }
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Invalid("SlotState"))?;
        if bytes.len() >= MAX_SLOT_BYTES {
            return Err(Error::SlotTooLarge {
                actual: bytes.len(),
                max: MAX_SLOT_BYTES,
            });
        }
        Ok(bytes)
    }

    pub fn fence(&self) -> OwnerFence {
        OwnerFence {
            owner_id: self.owner.clone(),
            owner_epoch: self.epoch,
            generation: self.generation,
        }
    }
}

/// Configuration for initializing a `for_batch` sliding window inside a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForBatchConfig {
    pub for_batch_id: String,
    pub buffer_batches: u16,
    pub batch_size: u32,
    pub total_shards: u64,
    pub initial_frontier_digest: String,
}

/// Individual shard receipt inside a coalesced/bisected batch's `sub_receipts[]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubReceipt {
    pub shard_idx: u64,
    pub shard_id: String,
    pub row_count: u64,
    pub receipt_digest: String,
    pub is_dlq: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Out-of-slot batch receipt persisted at
/// `/af/v2/runs/<run_id>/receipts/<for_batch_id>/<batch_idx>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchReceipt {
    pub schema: String,
    pub batch_idx: u64,
    pub shard_start: u64,
    pub shard_end: u64,
    pub row_count: u64,
    pub owner_epoch: u64,
    #[serde(rename = "gen")]
    pub generation: u64,
    pub receipt_digest: String,
    pub is_dlq: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) aggregate_contract_digest: Option<String>,
    #[serde(with = "super::sub_receipt_wire")]
    pub sub_receipts: Vec<SubReceipt>,
}

impl BatchReceipt {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        batch_idx: u64,
        shard_start: u64,
        shard_end: u64,
        row_count: u64,
        fence: &OwnerFence,
        receipt_digest: impl Into<String>,
        is_dlq: bool,
        sub_receipts: Vec<SubReceipt>,
    ) -> Self {
        Self {
            schema: BATCH_ITEM_SCHEMA.to_string(),
            batch_idx,
            shard_start,
            shard_end,
            row_count,
            owner_epoch: fence.owner_epoch,
            generation: fence.next_gen(),
            receipt_digest: receipt_digest.into(),
            is_dlq,
            aggregate_contract_digest: None,
            sub_receipts,
        }
    }

    pub fn validate_and_encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        self.encode()
    }

    pub(super) fn validate(&self) -> Result<()> {
        if self.schema != BATCH_ITEM_SCHEMA {
            return Err(Error::Invalid("BatchReceipt schema"));
        }
        if self.shard_end <= self.shard_start
            || self.shard_end - self.shard_start > u64::from(MAX_BATCH_SIZE)
        {
            return Err(Error::Invalid("BatchReceipt shard range (1..=256)"));
        }
        if self.sub_receipts.len() > MAX_BATCH_SIZE as usize {
            return Err(Error::Invalid("sub_receipts length exceeds 256"));
        }
        merkle::validate_sha256_digest(&self.receipt_digest, "receipt_digest")?;
        if let Some(digest) = &self.aggregate_contract_digest {
            merkle::validate_sha256_digest(digest, "aggregate_contract_digest")?;
            if self.is_dlq || !self.sub_receipts.is_empty() {
                return Err(Error::Invalid(
                    "aggregate receipt cannot include per-shard outcomes",
                ));
            }
        }
        merkle::encode_sub_receipts(&self.sub_receipts)?;
        merkle::validate_sub_receipts_coverage(
            self.shard_start,
            self.shard_end,
            self.row_count,
            self.is_dlq,
            &self.sub_receipts,
        )
    }

    fn encode(&self) -> Result<Vec<u8>> {
        if self.sub_receipts.is_empty() && self.aggregate_contract_digest.is_none() {
            return Err(Error::Invalid(
                "aggregate receipt is missing producer evidence",
            ));
        }
        serde_json::to_vec(self).map_err(|_| Error::Invalid("BatchReceipt serialization"))
    }

    fn decode(key: &str, bytes: &[u8]) -> Result<Self> {
        let invalid = |detail| Error::CorruptState {
            key: key.to_owned(),
            detail,
        };
        let receipt: Self =
            serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?;
        if receipt
            .validate_and_encode()
            .map_err(|error| invalid(error.to_string()))?
            != bytes
        {
            return Err(invalid("noncanonical batch receipt encoding".into()));
        }
        Ok(receipt)
    }

    /// Compare canonical batch content/identity fields (excluding ephemeral fencing metadata).
    pub fn same_canonical_content(&self, other: &Self) -> bool {
        self.schema == other.schema
            && self.batch_idx == other.batch_idx
            && self.shard_start == other.shard_start
            && self.shard_end == other.shard_end
            && self.row_count == other.row_count
            && self.receipt_digest == other.receipt_digest
            && self.is_dlq == other.is_dlq
            && self.aggregate_contract_digest == other.aggregate_contract_digest
            && self.sub_receipts == other.sub_receipts
    }
}

/// Summary of one atomic `<= 64`-key cursor-folding compaction Txn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReport {
    pub compacted_start: u64,
    pub compacted_end: u64,
    pub keys_deleted: usize,
    pub new_frontier: String,
    pub dlq_added: u64,
    pub rows_added: u64,
}

/// Stage 7A Cluster Etcd v2 slot coordinator.
#[derive(Debug)]
pub struct ClusterCoordinator<B: EtcdBackend> {
    backend: B,
    mvcc_budget: MvccBudget,
    max_txn_request_bytes: usize,
}

impl ClusterCoordinator<HttpEtcdV3Backend> {
    /// Connect to a live Etcd v3 cluster over its HTTP/JSON gRPC-gateway API.
    pub fn connect_etcd(endpoints: Vec<String>, config: HttpEtcdConfig) -> Result<Self> {
        let mvcc_budget = config.mvcc_budget;
        let backend = HttpEtcdV3Backend::connect(endpoints, config)?;
        Ok(Self::new(backend, mvcc_budget))
    }
}

impl<B: EtcdBackend> ClusterCoordinator<B> {
    pub fn new(backend: B, mvcc_budget: MvccBudget) -> Self {
        Self {
            backend,
            mvcc_budget,
            max_txn_request_bytes: MAX_COMPACTION_TXN_BYTES,
        }
    }

    /// Override the maximum encoded byte budget for a single atomic compaction Etcd Txn.
    /// Defaults to [`MAX_COMPACTION_TXN_BYTES`] (1 MiB, safely under Etcd's 1.5 MiB default limit).
    /// Values above [`MAX_COMPACTION_TXN_BYTES`] are rejected; lower limits remain supported.
    pub fn with_max_txn_request_bytes(mut self, max_txn_request_bytes: usize) -> Result<Self> {
        if max_txn_request_bytes == 0 {
            return Err(Error::Invalid("max_txn_request_bytes must be > 0"));
        }
        if max_txn_request_bytes > MAX_COMPACTION_TXN_BYTES {
            return Err(Error::Invalid(
                "max_txn_request_bytes must be <= MAX_COMPACTION_TXN_BYTES (1 MiB)",
            ));
        }
        self.max_txn_request_bytes = max_txn_request_bytes;
        Ok(self)
    }

    pub fn max_txn_request_bytes(&self) -> usize {
        self.max_txn_request_bytes
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn mvcc_budget(&self) -> &MvccBudget {
        &self.mvcc_budget
    }

    pub fn into_backend(self) -> B {
        self.backend
    }

    /// Initialize depth-partitioned `0..=4` quota tiers in Etcd with MVCC headroom enforcement.
    pub fn init_depth_quotas(&mut self, config: &DepthQuotaConfig) -> Result<()> {
        quota::init_tiers_with_budget(&mut self.backend, config, &self.mvcc_budget)
    }

    /// Check Etcd v3 MVCC revision and storage headroom against the configured budget.
    pub fn check_mvcc_headroom(
        &self,
        planned_revisions: u64,
        planned_bytes: u64,
    ) -> Result<MvccHeadroomReport> {
        mvcc::check_headroom(
            &self.backend,
            &self.mvcc_budget,
            planned_revisions,
            planned_bytes,
        )
    }

    /// Trigger Etcd MVCC compaction if uncompacted revision lag exceeds the budget trigger.
    pub fn maybe_compact_mvcc(&mut self) -> Result<Option<super::backend::MvccStatus>> {
        mvcc::compact_if_needed(&mut self.backend, &self.mvcc_budget)
    }

    /// Check if `run_id` is already durably registered and reconcile against `header`.
    /// Returns `Ok(true)` when the durable header matches `header` identically and its
    /// slot ledger / depth quota tier are intact; `Err(Error::AlreadyExists)` on header
    /// conflict; `Ok(false)` when no registration exists yet.
    fn reconcile_existing_run_registration(
        &self,
        header: &RunRootHeader,
        header_key: &str,
        ledger_key: &str,
    ) -> Result<bool> {
        let Some(existing_entry) = self.backend.get(header_key)? else {
            return Ok(false);
        };
        let existing_header =
            RunRootHeader::decode_and_validate(header_key, &header.run_id, &existing_entry.value)?;
        if existing_header != *header {
            return Err(Error::AlreadyExists {
                resource: "run root header",
                key: header_key.to_string(),
            });
        }
        let (ledger, _) = self
            .read_slot_ledger(&header.run_id)
            .map_err(|err| match err {
                Error::NotFound { .. } => Error::CorruptState {
                    key: ledger_key.to_string(),
                    detail: format!(
                        "run root header exists at {header_key} but slot ledger is missing"
                    ),
                },
                other => other,
            })?;
        if ledger.depth != header.depth {
            return Err(Error::CorruptState {
                key: ledger_key.to_string(),
                detail: format!(
                    "slot ledger depth {} does not match run header depth {}",
                    ledger.depth, header.depth
                ),
            });
        }
        let _ = quota::read_tier(&self.backend, header.depth)?;
        Ok(true)
    }

    /// Atomically register a run root header (`<= 192 KiB`), initialize its active slot ledger,
    /// and reserve its depth-partitioned active slots in one Etcd Txn.
    ///
    /// Idempotently reconciles an exact retry after an ambiguous `TimeoutAfterCommit` even
    /// when the depth tier is now at capacity, and rejects conflicting headers with
    /// [`Error::AlreadyExists`].
    pub fn register_run(&mut self, header: &RunRootHeader) -> Result<()> {
        let header_bytes = header.encode_checked()?;
        let header_key = run_header_key(&header.run_id)?;
        let ledger_key = run_slot_ledger_key(&header.run_id)?;
        let quota_key = depth_quota_key(header.depth)?;

        if self.reconcile_existing_run_registration(header, &header_key, &ledger_key)? {
            return Ok(());
        }

        let (mut tier, tier_mod_rev) = quota::read_tier(&self.backend, header.depth)?;
        let available = tier.active_available();
        if header.reserved_slots > available {
            return Err(Error::DepthTierSaturated {
                depth: header.depth,
                pool: "active",
                requested: header.reserved_slots,
                available,
                cap: tier.active_cap,
            });
        }
        let current_active = tier.active.get(&header.run_id).copied().unwrap_or(0);
        let current_suspended = tier.suspended.get(&header.run_id).copied().unwrap_or(0);
        if current_active
            .saturating_add(current_suspended)
            .saturating_add(header.reserved_slots)
            > MAX_SLOTS_PER_RUN
        {
            return Err(Error::Invalid("per-run slot reservation exceeds 48"));
        }
        *tier.active.entry(header.run_id.clone()).or_insert(0) += header.reserved_slots;
        let tier_bytes = serde_json::to_vec(&tier).map_err(|e| Error::CorruptState {
            key: quota_key.clone(),
            detail: e.to_string(),
        })?;

        let ledger = RunSlotLedger::new(&header.run_id, header.depth);
        let ledger_bytes = serde_json::to_vec(&ledger).map_err(|e| Error::CorruptState {
            key: ledger_key.clone(),
            detail: e.to_string(),
        })?;

        let success = vec![
            TxnOp::Put {
                key: quota_key.clone(),
                value: tier_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: header_key.clone(),
                value: header_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: ledger_key.clone(),
                value: ledger_bytes,
                lease_id: None,
            },
        ];

        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: vec![
                    Compare::ModRevisionEqual {
                        key: quota_key,
                        mod_revision: tier_mod_rev,
                    },
                    Compare::CreateRevisionEqual {
                        key: header_key.clone(),
                        create_revision: 0,
                    },
                    Compare::CreateRevisionEqual {
                        key: ledger_key.clone(),
                        create_revision: 0,
                    },
                ],
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            if self.reconcile_existing_run_registration(header, &header_key, &ledger_key)? {
                return Ok(());
            }
            return Err(Error::CasConflict {
                resource: "run registration",
            });
        }
        Ok(())
    }

    /// Read a persisted run root header.
    pub fn get_run_header(&self, run_id: &str) -> Result<Option<RunRootHeader>> {
        let key = run_header_key(run_id)?;
        let Some(entry) = self.backend.get(&key)? else {
            return Ok(None);
        };
        let header = RunRootHeader::decode_and_validate(&key, run_id, &entry.value)?;
        Ok(Some(header))
    }

    fn read_run_header_required(&self, run_id: &str) -> Result<(RunRootHeader, u64)> {
        let key = run_header_key(run_id)?;
        let entry = self.backend.get(&key)?.ok_or_else(|| Error::NotFound {
            resource: "run root header",
            key: key.clone(),
        })?;
        let header = RunRootHeader::decode_and_validate(&key, run_id, &entry.value)?;
        Ok((header, entry.mod_revision))
    }

    fn read_slot_ledger(&self, run_id: &str) -> Result<(RunSlotLedger, u64)> {
        let key = run_slot_ledger_key(run_id)?;
        let entry = self.backend.get(&key)?.ok_or_else(|| Error::NotFound {
            resource: "run slot ledger",
            key: key.clone(),
        })?;
        let ledger: RunSlotLedger =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: key.clone(),
                detail: e.to_string(),
            })?;
        if ledger.schema != RUN_SLOT_LEDGER_SCHEMA || ledger.run_id != run_id {
            return Err(Error::CorruptState {
                key,
                detail: "slot ledger schema or run_id mismatch".to_string(),
            });
        }
        Ok((ledger, entry.mod_revision))
    }

    fn read_active_lock(
        &self,
        run_id: &str,
        slot_id: &str,
        slot: &SlotState,
        fence: &OwnerFence,
    ) -> Result<(String, u64)> {
        let lock_key = slot_lock_key(run_id, slot_id)?;
        let Some(entry) = self.backend.get(&lock_key)? else {
            return Err(Error::StaleOwnerFence {
                expected_owner: "<expired>".to_string(),
                expected_epoch: slot.epoch,
                expected_gen: slot.generation,
                actual_owner: fence.owner_id.clone(),
                actual_epoch: fence.owner_epoch,
                actual_gen: fence.generation,
            });
        };
        let lock: SlotOwnershipLock =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: lock_key.clone(),
                detail: e.to_string(),
            })?;
        if lock.v != SLOT_SCHEMA_VERSION || lock.lease_id == 0 {
            return Err(Error::CorruptState {
                key: lock_key,
                detail: format!(
                    "unexpected slot lock version {} or lease_id {}",
                    lock.v, lock.lease_id
                ),
            });
        }
        if entry.lease_id != Some(lock.lease_id) {
            return Err(Error::CorruptState {
                key: lock_key,
                detail: format!(
                    "slot lock attached lease {:?} does not match payload lease_id {}",
                    entry.lease_id, lock.lease_id
                ),
            });
        }
        if lock.owner != fence.owner_id || lock.epoch != fence.owner_epoch {
            return Err(Error::StaleOwnerFence {
                expected_owner: lock.owner,
                expected_epoch: lock.epoch,
                expected_gen: slot.generation,
                actual_owner: fence.owner_id.clone(),
                actual_epoch: fence.owner_epoch,
                actual_gen: fence.generation,
            });
        }
        if slot.state != SlotLifecycle::Active {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }
        Ok((lock_key, entry.mod_revision))
    }

    /// Reconcile an existing `SlotOwnershipLock` for an idempotent retry after
    /// `TimeoutAfterCommit` on `acquire_slot`, `takeover_slot`, or `resume_suspended_slot`.
    ///
    /// Returns `Ok(slot)` when the existing lock's `(owner, lease_id)` matches the request
    /// (including the Etcd entry's attached lease), `slot.owner == owner_id`,
    /// `slot.epoch == lock.epoch`, `slot.state == SlotLifecycle::Active`, `slot.depth`
    /// matches `expected_depth` (if specified), and `slot_id` is present in
    /// `RunSlotLedger.active_slots`. Rejects conflicting owners/leases with
    /// [`Error::SlotAlreadyOwned`].
    #[allow(clippy::too_many_arguments)]
    fn reconcile_existing_slot_lock(
        &self,
        run_id: &str,
        slot_id: &str,
        owner_id: &str,
        lease_id: u64,
        expected_depth: Option<u8>,
        lock_key: &str,
        lock_entry: &super::backend::KvEntry,
    ) -> Result<SlotState> {
        let lock: SlotOwnershipLock =
            serde_json::from_slice(&lock_entry.value).map_err(|e| Error::CorruptState {
                key: lock_key.to_string(),
                detail: e.to_string(),
            })?;
        if lock.v != SLOT_SCHEMA_VERSION || lock.lease_id == 0 {
            return Err(Error::CorruptState {
                key: lock_key.to_string(),
                detail: format!(
                    "unexpected slot lock version {} or lease_id {}",
                    lock.v, lock.lease_id
                ),
            });
        }
        if lock_entry.lease_id != Some(lock.lease_id) {
            return Err(Error::CorruptState {
                key: lock_key.to_string(),
                detail: format!(
                    "slot lock attached lease {:?} does not match payload lease_id {}",
                    lock_entry.lease_id, lock.lease_id
                ),
            });
        }
        if lock.owner != owner_id || lock.lease_id != lease_id {
            return Err(Error::SlotAlreadyOwned {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
            });
        }
        if let Some(depth) = expected_depth
            && lock.depth != depth
        {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: lock.depth,
                actual_depth: depth,
            });
        }
        let (slot, _) = self.read_slot(run_id, slot_id)?;
        if let Some(depth) = expected_depth
            && slot.depth != depth
        {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: slot.depth,
                actual_depth: depth,
            });
        }
        if slot.state != SlotLifecycle::Active {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }
        if slot.owner != owner_id || slot.epoch != lock.epoch {
            return Err(Error::SlotAlreadyOwned {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
            });
        }
        let (ledger, _) = self.read_slot_ledger(run_id)?;
        if ledger.depth != slot.depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: ledger.depth,
                actual_depth: slot.depth,
            });
        }
        if !ledger.active_slots.contains(slot_id) {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }
        Ok(slot)
    }

    fn read_active_batch_claim(
        &self,
        run_id: &str,
        for_batch_id: &str,
        slot_id: &str,
    ) -> Result<(String, ForBatchClaim, u64)> {
        let claim_key = batch_claim_key(run_id, for_batch_id)?;
        let entry = self
            .backend
            .get(&claim_key)?
            .ok_or_else(|| Error::NotFound {
                resource: "for_batch claim",
                key: claim_key.clone(),
            })?;
        let claim: ForBatchClaim =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: claim_key.clone(),
                detail: e.to_string(),
            })?;
        if claim.schema != BATCH_CLAIM_SCHEMA
            || !(1..=MAX_BATCH_SIZE).contains(&claim.batch_size)
            || !(1..=MAX_BUFFER_BATCHES).contains(&claim.buffer_batches)
            || claim.total_shards > MAX_ROARING32_SHARDS
            || claim.live_receipt_digests.len() + claim.reserved_receipts.len()
                > usize::from(claim.buffer_batches)
            || claim.live_receipt_digests.values().any(|digest| {
                merkle::validate_sha256_digest(digest, "live receipt digest").is_err()
            })
            || serde_json::to_vec(&claim).map_err(|_| Error::Invalid("batch claim encoding"))?
                != entry.value
            || claim.run_id != run_id
            || claim.for_batch_id != for_batch_id
            || merkle::validate_sha256_digest(
                &claim.receipt_contract_digest,
                "receipt_contract_digest",
            )
            .is_err()
        {
            return Err(Error::CorruptState {
                key: claim_key,
                detail: "for_batch claim schema or identity mismatch".to_string(),
            });
        }
        if claim.slot_id != slot_id {
            return Err(Error::BatchClaimMismatch {
                for_batch_id: for_batch_id.to_string(),
                expected_slot_id: claim.slot_id,
                actual_slot_id: slot_id.to_string(),
            });
        }
        if claim.status != BatchClaimStatus::Active {
            return Err(Error::Invalid("for_batch claim is not active"));
        }
        Ok((claim_key, claim, entry.mod_revision))
    }

    #[allow(clippy::too_many_arguments)]
    fn retire_and_reduce_active_quota(
        &mut self,
        depth: u8,
        run_id: &str,
        slots: u32,
        retire_slot_ids: &[&str],
        op_id: &str,
        suspend: bool,
        owner: Option<&OwnerFence>,
    ) -> Result<()> {
        validate_key_segment("run_id", run_id)?;
        let op_key = quota_op_key(op_id)?;
        if slots == 0 {
            return Err(Error::Invalid("slots must be > 0"));
        }
        if retire_slot_ids.len() > slots as usize {
            return Err(Error::Invalid(
                "cannot retire more slot IDs than slots being suspended/released",
            ));
        }

        let mut canonical_retired = Vec::with_capacity(retire_slot_ids.len());
        let mut seen_retired = BTreeSet::new();
        for &sid in retire_slot_ids {
            validate_key_segment("slot_id", sid)?;
            if !seen_retired.insert(sid) {
                return Err(Error::Invalid("duplicate slot_id in retire_slot_ids"));
            }
            canonical_retired.push(sid.to_string());
        }
        canonical_retired.sort();

        let req = QuotaOpRequest {
            kind: if suspend {
                QuotaOpKind::SuspendActive
            } else {
                QuotaOpKind::ReleaseActive
            },
            depth,
            run_id: run_id.to_string(),
            slots,
            retired_slots: canonical_retired.clone(),
        };
        if quota::check_idempotent_op(&self.backend, op_id, &req)?.is_some() {
            return Ok(());
        }

        let quota_key = depth_quota_key(depth)?;
        let ledger_key = run_slot_ledger_key(run_id)?;
        let (mut tier, tier_mod_rev) = quota::read_tier(&self.backend, depth)?;
        let (mut ledger, ledger_mod_rev) = self.read_slot_ledger(run_id)?;
        if ledger.depth != depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: ledger.depth,
                actual_depth: depth,
            });
        }

        let active_held = tier.active.get(run_id).copied().unwrap_or(0);
        if active_held < slots {
            return Err(Error::Invalid(if suspend {
                "cannot suspend more active slots than held"
            } else {
                "cannot release more active slots than held"
            }));
        }
        if suspend {
            let available = tier.suspended_available();
            if slots > available {
                return Err(Error::DepthTierSaturated {
                    depth,
                    pool: "suspended",
                    requested: slots,
                    available,
                    cap: tier.suspended_cap,
                });
            }
        }

        let mut compares = Vec::with_capacity(3 + canonical_retired.len() * 2);
        compares.push(Compare::ModRevisionEqual {
            key: quota_key.clone(),
            mod_revision: tier_mod_rev,
        });
        compares.push(Compare::ModRevisionEqual {
            key: ledger_key.clone(),
            mod_revision: ledger_mod_rev,
        });
        compares.push(Compare::CreateRevisionEqual {
            key: op_key.clone(),
            create_revision: 0,
        });

        let mut success = Vec::with_capacity(3 + canonical_retired.len() * 2);

        for slot_id in &canonical_retired {
            if !ledger.active_slots.remove(slot_id) {
                return Err(Error::NotFound {
                    resource: "active slot in run ledger",
                    key: slot_key(run_id, slot_id)?,
                });
            }
            let s_key = slot_key(run_id, slot_id)?;
            let lock_key = slot_lock_key(run_id, slot_id)?;
            let (mut slot, slot_mod_rev) = self.read_slot(run_id, slot_id)?;
            let owned_lock = owner
                .map(|fence| {
                    verify_fence(&slot, fence)?;
                    self.read_active_lock(run_id, slot_id, &slot, fence)
                        .map(|(_, revision)| revision)
                })
                .transpose()?;
            if !suspend && let Some(ref active_batch) = slot.batch {
                return Err(Error::ActiveBatchExists {
                    slot_id: slot_id.clone(),
                    for_batch_id: active_batch.id.clone(),
                });
            }
            slot.epoch = slot.epoch.saturating_add(1);
            slot.generation = 1;
            slot.state = if suspend {
                SlotLifecycle::Suspended
            } else {
                SlotLifecycle::Completed
            };
            let slot_bytes = slot.encode_checked()?;
            compares.push(Compare::ModRevisionEqual {
                key: s_key.clone(),
                mod_revision: slot_mod_rev,
            });
            success.push(TxnOp::Put {
                key: s_key,
                value: slot_bytes,
                lease_id: None,
            });

            let lock_revision = match owned_lock {
                Some(revision) => Some(revision),
                None => self.backend.get(&lock_key)?.map(|entry| entry.mod_revision),
            };
            if let Some(mod_revision) = lock_revision {
                compares.push(Compare::ModRevisionEqual {
                    key: lock_key.clone(),
                    mod_revision,
                });
                success.push(TxnOp::Delete { key: lock_key });
            } else {
                compares.push(Compare::CreateRevisionEqual {
                    key: lock_key,
                    create_revision: 0,
                });
            }
        }

        let remaining_active_quota = active_held - slots;
        let remaining_active_slots = ledger.active_slots.len() as u32;
        if remaining_active_slots > remaining_active_quota {
            return Err(Error::ActiveSlotsRemain {
                run_id: run_id.to_string(),
                active_slots: remaining_active_slots,
                remaining_quota: remaining_active_quota,
            });
        }

        if active_held == slots {
            tier.active.remove(run_id);
        } else {
            tier.active
                .insert(run_id.to_string(), remaining_active_quota);
        }
        if suspend {
            *tier.suspended.entry(run_id.to_string()).or_insert(0) += slots;
        }

        let tier_bytes = serde_json::to_vec(&tier).map_err(|e| Error::CorruptState {
            key: quota_key.clone(),
            detail: e.to_string(),
        })?;
        let op_record = QuotaOpRecord {
            schema: QUOTA_OP_SCHEMA.to_string(),
            op_id: op_id.to_string(),
            request: req.clone(),
            resulting_tier: tier,
        };
        let op_bytes = serde_json::to_vec(&op_record).map_err(|e| Error::CorruptState {
            key: op_key.clone(),
            detail: e.to_string(),
        })?;

        success.push(TxnOp::Put {
            key: quota_key,
            value: tier_bytes,
            lease_id: None,
        });
        success.push(TxnOp::Put {
            key: op_key,
            value: op_bytes,
            lease_id: None,
        });
        if !canonical_retired.is_empty() {
            let ledger_bytes = serde_json::to_vec(&ledger).map_err(|e| Error::CorruptState {
                key: ledger_key.clone(),
                detail: e.to_string(),
            })?;
            success.push(TxnOp::Put {
                key: ledger_key,
                value: ledger_bytes,
                lease_id: None,
            });
        }

        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares,
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            if quota::check_idempotent_op(&self.backend, op_id, &req)?.is_some() {
                return Ok(());
            }
            return Err(Error::CasConflict {
                resource: if suspend {
                    "suspend run slots"
                } else {
                    "release run slots"
                },
            });
        }
        Ok(())
    }

    /// Atomically move `slots` for `run_id` at `depth` from active to suspended return-capacity,
    /// retiring/fencing any specified `retire_slot_ids` (deleting their ownership locks, bumping
    /// their durable epochs, and removing them from `RunSlotLedger`) and recording an idempotent
    /// quota operation at `/af/v2/quota/ops/<op_id>` in ONE Etcd Txn.
    ///
    /// Refuses if active slots remaining in `RunSlotLedger` would exceed the reduced active quota.
    pub fn suspend_run_slots(
        &mut self,
        depth: u8,
        run_id: &str,
        slots: u32,
        retire_slot_ids: &[&str],
        op_id: &str,
    ) -> Result<()> {
        self.retire_and_reduce_active_quota(
            depth,
            run_id,
            slots,
            retire_slot_ids,
            op_id,
            true,
            None,
        )
    }

    /// Move `slots` for `run_id` at `depth` from suspended return-capacity back to active
    /// with durable idempotency at `/af/v2/quota/ops/<op_id>`.
    pub fn resume_run_slots(
        &mut self,
        depth: u8,
        run_id: &str,
        slots: u32,
        op_id: &str,
    ) -> Result<()> {
        let _ = quota::resume_slots_with_budget(
            &mut self.backend,
            depth,
            run_id,
            slots,
            op_id,
            &self.mvcc_budget,
        )?;
        Ok(())
    }

    /// Atomically release `slots` active slots for `run_id` at `depth`, retiring/fencing any
    /// specified `retire_slot_ids` (deleting their ownership locks, bumping their durable epochs,
    /// and removing them from `RunSlotLedger`) and recording an idempotent quota operation at
    /// `/af/v2/quota/ops/<op_id>` in ONE Etcd Txn.
    ///
    /// Refuses if active slots remaining in `RunSlotLedger` would exceed the reduced active quota.
    pub fn release_run_slots(
        &mut self,
        depth: u8,
        run_id: &str,
        slots: u32,
        retire_slot_ids: &[&str],
        op_id: &str,
    ) -> Result<()> {
        self.retire_and_reduce_active_quota(
            depth,
            run_id,
            slots,
            retire_slot_ids,
            op_id,
            false,
            None,
        )
    }

    /// Release suspended slots for `run_id` at `depth` with durable idempotency at
    /// `/af/v2/quota/ops/<op_id>`.
    pub fn release_suspended_run_slots(
        &mut self,
        depth: u8,
        run_id: &str,
        slots: u32,
        op_id: &str,
    ) -> Result<()> {
        let _ = quota::release_suspended_with_budget(
            &mut self.backend,
            depth,
            run_id,
            slots,
            op_id,
            &self.mvcc_budget,
        )?;
        Ok(())
    }

    /// Atomically acquire (or reacquire after lease expiry) a coordinator slot at
    /// `/af/v2/runs/<run_id>/slots/<slot_id>` (`< 1 KiB`), binding it to the registered
    /// run header, depth quota reservation, and active slot ledger.
    ///
    /// Durable slot state is stored without a lease; `lease_id` is attached exclusively to
    /// `/af/v2/runs/<run_id>/slot_locks/<slot_id>` so lease expiry never deletes durable
    /// slot progress and subsequent reacquisition monotonically advances `owner_epoch`.
    pub fn acquire_slot(
        &mut self,
        run_id: &str,
        slot_id: &str,
        owner_id: impl Into<String>,
        depth: u8,
        lease_id: Option<u64>,
    ) -> Result<OwnerFence> {
        let lease_id = require_valid_lease(lease_id)?;
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let lock_key = slot_lock_key(run_id, slot_id)?;
        let header_key = run_header_key(run_id)?;
        let ledger_key = run_slot_ledger_key(run_id)?;
        let owner_id = owner_id.into();
        validate_key_segment("owner_id", &owner_id)?;

        let (header, header_mod_rev) = self.read_run_header_required(run_id)?;
        if depth != header.depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: header.depth,
                actual_depth: depth,
            });
        }
        let quota_key = depth_quota_key(depth)?;
        let (tier, tier_mod_rev) = quota::read_tier(&self.backend, depth)?;
        let tier_active_for_run = tier.active.get(run_id).copied().unwrap_or(0);
        let effective_limit = header
            .reserved_slots
            .min(tier_active_for_run)
            .min(tier.active_cap);

        let (mut ledger, ledger_mod_rev) = self.read_slot_ledger(run_id)?;
        let existing_slot_entry = self.backend.get(&s_key)?;
        let existing_lock_entry = self.backend.get(&lock_key)?;

        if let Some(lock_entry) = existing_lock_entry {
            let reconciled = self.reconcile_existing_slot_lock(
                run_id,
                slot_id,
                &owner_id,
                lease_id,
                Some(depth),
                &lock_key,
                &lock_entry,
            )?;
            if reconciled.batch.is_some() {
                self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
                self.require_observed_revision(revision)?;
            }
            return Ok(reconciled.fence());
        }

        let (slot, slot_compare) = if let Some(entry) = existing_slot_entry {
            // Reacquiring a durable slot after its prior ownership lease expired:
            // preserve durable progress and monotonically advance `epoch`.
            let mut existing: SlotState =
                serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                    key: s_key.clone(),
                    detail: e.to_string(),
                })?;
            if existing.depth != depth {
                return Err(Error::SlotDepthMismatch {
                    run_id: run_id.to_string(),
                    expected_depth: existing.depth,
                    actual_depth: depth,
                });
            }
            if existing.state != SlotLifecycle::Active {
                return Err(Error::InvalidSlotState {
                    run_id: run_id.to_string(),
                    slot_id: slot_id.to_string(),
                    state: existing.state,
                });
            }
            existing.owner = owner_id.clone();
            existing.epoch = existing.epoch.saturating_add(1);
            existing.generation = 1;
            existing.state = SlotLifecycle::Active;
            (
                existing,
                Compare::ModRevisionEqual {
                    key: s_key.clone(),
                    mod_revision: entry.mod_revision,
                },
            )
        } else {
            (
                SlotState {
                    v: SLOT_SCHEMA_VERSION,
                    owner: owner_id.clone(),
                    epoch: 1,
                    generation: 1,
                    depth,
                    state: SlotLifecycle::Active,
                    batch: None,
                },
                Compare::CreateRevisionEqual {
                    key: s_key.clone(),
                    create_revision: 0,
                },
            )
        };

        let ledger_changed = if ledger.active_slots.contains(slot_id) {
            if (ledger.active_slots.len() as u32) > effective_limit {
                return Err(Error::SlotReservationExceeded {
                    run_id: run_id.to_string(),
                    active_slots: ledger.active_slots.len() as u32,
                    reserved_slots: effective_limit,
                });
            }
            false
        } else {
            let active_now = ledger.active_slots.len() as u32;
            if active_now >= effective_limit {
                return Err(Error::SlotReservationExceeded {
                    run_id: run_id.to_string(),
                    active_slots: active_now,
                    reserved_slots: effective_limit,
                });
            }
            ledger.active_slots.insert(slot_id.to_string());
            true
        };

        let receipt_compares = self.receipt_recovery_compares(run_id, slot_id, &slot, revision)?;
        let slot_bytes = slot.encode_checked()?;
        let lock = SlotOwnershipLock {
            v: SLOT_SCHEMA_VERSION,
            owner: owner_id.clone(),
            epoch: slot.epoch,
            depth,
            lease_id,
        };
        let lock_bytes = serde_json::to_vec(&lock).map_err(|e| Error::CorruptState {
            key: lock_key.clone(),
            detail: e.to_string(),
        })?;

        let mut success = Vec::with_capacity(3);
        if ledger_changed {
            let ledger_bytes = serde_json::to_vec(&ledger).map_err(|e| Error::CorruptState {
                key: ledger_key.clone(),
                detail: e.to_string(),
            })?;
            success.push(TxnOp::Put {
                key: ledger_key.clone(),
                value: ledger_bytes,
                lease_id: None,
            });
        }
        success.push(TxnOp::Put {
            key: s_key.clone(),
            value: slot_bytes,
            lease_id: None,
        });
        success.push(TxnOp::Put {
            key: lock_key.clone(),
            value: lock_bytes,
            lease_id: Some(lease_id),
        });

        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: [
                    Compare::ModRevisionEqual {
                        key: header_key,
                        mod_revision: header_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: quota_key,
                        mod_revision: tier_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: ledger_key,
                        mod_revision: ledger_mod_rev,
                    },
                    slot_compare,
                    Compare::CreateRevisionEqual {
                        key: lock_key.clone(),
                        create_revision: 0,
                    },
                ]
                .into_iter()
                .chain(receipt_compares)
                .collect(),
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let retry_revision = self.backend.mvcc_status()?.current_revision;
            if let Some(lock_entry) = self.backend.get(&lock_key)? {
                let reconciled = self.reconcile_existing_slot_lock(
                    run_id,
                    slot_id,
                    &owner_id,
                    lease_id,
                    Some(depth),
                    &lock_key,
                    &lock_entry,
                )?;
                if reconciled.batch.is_some() {
                    self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
                    self.require_observed_revision(retry_revision)?;
                }
                return Ok(reconciled.fence());
            }
            return Err(Error::CasConflict {
                resource: "slot acquisition",
            });
        }
        Ok(slot.fence())
    }

    /// Explicitly transition a `Suspended` durable slot back to `Active` and acquire its
    /// lease-attached ownership lock, binding it to the registered run header, active depth
    /// quota reservation (which must have been resumed via [`Self::resume_run_slots`] or
    /// otherwise available), and `RunSlotLedger`.
    ///
    /// Rejects non-`Suspended` slots (`Active`, `Draining`, `Completed`) with
    /// [`Error::InvalidSlotState`], enforces depth and active quota headroom, preserves
    /// durable `for_batch` progress, and monotonically advances `owner_epoch`.
    pub fn resume_suspended_slot(
        &mut self,
        run_id: &str,
        slot_id: &str,
        owner_id: impl Into<String>,
        depth: u8,
        lease_id: Option<u64>,
    ) -> Result<(OwnerFence, SlotState)> {
        let lease_id = require_valid_lease(lease_id)?;
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let lock_key = slot_lock_key(run_id, slot_id)?;
        let header_key = run_header_key(run_id)?;
        let ledger_key = run_slot_ledger_key(run_id)?;
        let owner_id = owner_id.into();
        validate_key_segment("owner_id", &owner_id)?;

        let (header, header_mod_rev) = self.read_run_header_required(run_id)?;
        if depth != header.depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: header.depth,
                actual_depth: depth,
            });
        }

        if let Some(lock_entry) = self.backend.get(&lock_key)? {
            let reconciled = self.reconcile_existing_slot_lock(
                run_id,
                slot_id,
                &owner_id,
                lease_id,
                Some(depth),
                &lock_key,
                &lock_entry,
            )?;
            if reconciled.batch.is_some() {
                self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
                self.require_observed_revision(revision)?;
            }
            return Ok((reconciled.fence(), reconciled));
        }

        let quota_key = depth_quota_key(depth)?;
        let (tier, tier_mod_rev) = quota::read_tier(&self.backend, depth)?;
        let tier_active_for_run = tier.active.get(run_id).copied().unwrap_or(0);
        let effective_limit = header
            .reserved_slots
            .min(tier_active_for_run)
            .min(tier.active_cap);

        let (mut ledger, ledger_mod_rev) = self.read_slot_ledger(run_id)?;
        if ledger.depth != depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: ledger.depth,
                actual_depth: depth,
            });
        }

        let (mut slot, slot_mod_rev) = self.read_slot(run_id, slot_id)?;
        if slot.depth != depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: slot.depth,
                actual_depth: depth,
            });
        }
        if slot.state != SlotLifecycle::Suspended {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }

        let ledger_changed = if ledger.active_slots.contains(slot_id) {
            if (ledger.active_slots.len() as u32) > effective_limit {
                return Err(Error::SlotReservationExceeded {
                    run_id: run_id.to_string(),
                    active_slots: ledger.active_slots.len() as u32,
                    reserved_slots: effective_limit,
                });
            }
            false
        } else {
            let active_now = ledger.active_slots.len() as u32;
            if active_now >= effective_limit {
                return Err(Error::SlotReservationExceeded {
                    run_id: run_id.to_string(),
                    active_slots: active_now,
                    reserved_slots: effective_limit,
                });
            }
            ledger.active_slots.insert(slot_id.to_string());
            true
        };

        slot.owner = owner_id.clone();
        slot.epoch = slot.epoch.saturating_add(1);
        slot.generation = 1;
        slot.state = SlotLifecycle::Active;

        let receipt_compares = self.receipt_recovery_compares(run_id, slot_id, &slot, revision)?;
        let slot_bytes = slot.encode_checked()?;
        let lock = SlotOwnershipLock {
            v: SLOT_SCHEMA_VERSION,
            owner: owner_id.clone(),
            epoch: slot.epoch,
            depth,
            lease_id,
        };
        let lock_bytes = serde_json::to_vec(&lock).map_err(|e| Error::CorruptState {
            key: lock_key.clone(),
            detail: e.to_string(),
        })?;

        let mut success = Vec::with_capacity(3);
        if ledger_changed {
            let ledger_bytes = serde_json::to_vec(&ledger).map_err(|e| Error::CorruptState {
                key: ledger_key.clone(),
                detail: e.to_string(),
            })?;
            success.push(TxnOp::Put {
                key: ledger_key.clone(),
                value: ledger_bytes,
                lease_id: None,
            });
        }
        success.push(TxnOp::Put {
            key: s_key.clone(),
            value: slot_bytes,
            lease_id: None,
        });
        success.push(TxnOp::Put {
            key: lock_key.clone(),
            value: lock_bytes,
            lease_id: Some(lease_id),
        });

        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: [
                    Compare::ModRevisionEqual {
                        key: header_key,
                        mod_revision: header_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: quota_key,
                        mod_revision: tier_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: ledger_key,
                        mod_revision: ledger_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: s_key.clone(),
                        mod_revision: slot_mod_rev,
                    },
                    Compare::CreateRevisionEqual {
                        key: lock_key.clone(),
                        create_revision: 0,
                    },
                ]
                .into_iter()
                .chain(receipt_compares)
                .collect(),
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let retry_revision = self.backend.mvcc_status()?.current_revision;
            if let Some(lock_entry) = self.backend.get(&lock_key)? {
                let reconciled = self.reconcile_existing_slot_lock(
                    run_id,
                    slot_id,
                    &owner_id,
                    lease_id,
                    Some(depth),
                    &lock_key,
                    &lock_entry,
                )?;
                if reconciled.batch.is_some() {
                    self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
                    self.require_observed_revision(retry_revision)?;
                }
                return Ok((reconciled.fence(), reconciled));
            }
            return Err(Error::CasConflict {
                resource: "slot resumption",
            });
        }
        Ok((slot.fence(), slot))
    }

    /// Read a durable slot and its Etcd `mod_revision`.
    pub fn read_slot(&self, run_id: &str, slot_id: &str) -> Result<(SlotState, u64)> {
        let key = slot_key(run_id, slot_id)?;
        let entry = self.backend.get(&key)?.ok_or_else(|| Error::NotFound {
            resource: "slot",
            key: key.clone(),
        })?;
        let slot: SlotState =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key,
                detail: e.to_string(),
            })?;
        Ok((slot, entry.mod_revision))
    }

    /// Atomically take over an existing active slot, incrementing `owner_epoch` and fencing out
    /// any previous owner while preserving persisted `for_batch` cursor, `batch_size`, and frontier state.
    ///
    /// Rejects retired (`Suspended` / `Completed` / `Draining`) slots, slots absent from
    /// `RunSlotLedger.active_slots`, or runs lacking active quota in their depth tier, and
    /// compares the slot, ledger, and depth tier revisions inside the same atomic Etcd Txn.
    pub fn takeover_slot(
        &mut self,
        run_id: &str,
        slot_id: &str,
        new_owner_id: impl Into<String>,
        new_lease_id: Option<u64>,
    ) -> Result<(OwnerFence, SlotState)> {
        let new_lease_id = require_valid_lease(new_lease_id)?;
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let lock_key = slot_lock_key(run_id, slot_id)?;
        let ledger_key = run_slot_ledger_key(run_id)?;
        let new_owner_id = new_owner_id.into();
        validate_key_segment("owner_id", &new_owner_id)?;

        if let Some(lock_entry) = self.backend.get(&lock_key)? {
            let reconciled = self.reconcile_existing_slot_lock(
                run_id,
                slot_id,
                &new_owner_id,
                new_lease_id,
                None,
                &lock_key,
                &lock_entry,
            )?;
            self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
            self.require_observed_revision(revision)?;
            return Ok((reconciled.fence(), reconciled));
        }

        let (mut slot, mod_rev) = self.read_slot(run_id, slot_id)?;
        if slot.state != SlotLifecycle::Active {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }

        let (ledger, ledger_mod_rev) = self.read_slot_ledger(run_id)?;
        if ledger.depth != slot.depth {
            return Err(Error::SlotDepthMismatch {
                run_id: run_id.to_string(),
                expected_depth: ledger.depth,
                actual_depth: slot.depth,
            });
        }
        if !ledger.active_slots.contains(slot_id) {
            return Err(Error::InvalidSlotState {
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                state: slot.state,
            });
        }

        let quota_key = depth_quota_key(slot.depth)?;
        let (tier, tier_mod_rev) = quota::read_tier(&self.backend, slot.depth)?;
        let active_quota = tier.active.get(run_id).copied().unwrap_or(0);
        let active_slots = ledger.active_slots.len() as u32;
        if active_quota == 0 || active_slots > active_quota {
            return Err(Error::SlotReservationExceeded {
                run_id: run_id.to_string(),
                active_slots,
                reserved_slots: active_quota,
            });
        }

        let receipt_compares = self.receipt_recovery_compares(run_id, slot_id, &slot, revision)?;
        slot.owner = new_owner_id.clone();
        slot.epoch = slot.epoch.saturating_add(1);
        slot.generation = 1;
        let slot_bytes = slot.encode_checked()?;

        let lock = SlotOwnershipLock {
            v: SLOT_SCHEMA_VERSION,
            owner: new_owner_id.clone(),
            epoch: slot.epoch,
            depth: slot.depth,
            lease_id: new_lease_id,
        };
        let lock_bytes = serde_json::to_vec(&lock).map_err(|e| Error::CorruptState {
            key: lock_key.clone(),
            detail: e.to_string(),
        })?;

        let success = vec![
            TxnOp::Put {
                key: s_key.clone(),
                value: slot_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: lock_key.clone(),
                value: lock_bytes,
                lease_id: Some(new_lease_id),
            },
        ];
        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: [
                    Compare::ModRevisionEqual {
                        key: s_key,
                        mod_revision: mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: ledger_key,
                        mod_revision: ledger_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: quota_key,
                        mod_revision: tier_mod_rev,
                    },
                    Compare::CreateRevisionEqual {
                        key: lock_key.clone(),
                        create_revision: 0,
                    },
                ]
                .into_iter()
                .chain(receipt_compares)
                .collect(),
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let retry_revision = self.backend.mvcc_status()?.current_revision;
            if let Some(lock_entry) = self.backend.get(&lock_key)? {
                let reconciled = self.reconcile_existing_slot_lock(
                    run_id,
                    slot_id,
                    &new_owner_id,
                    new_lease_id,
                    None,
                    &lock_key,
                    &lock_entry,
                )?;
                self.validate_slot_receipts(run_id, slot_id, &reconciled)?;
                self.require_observed_revision(retry_revision)?;
                return Ok((reconciled.fence(), reconciled));
            }
            return Err(Error::CasConflict {
                resource: "slot takeover",
            });
        }
        let fence = slot.fence();
        Ok((fence, slot))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_reconcile_init_for_batch(
        &self,
        run_id: &str,
        slot_id: &str,
        s_key: &str,
        slot: &SlotState,
        fence: &OwnerFence,
        producer: &ForBatchProducer,
        expected_frontier: &str,
    ) -> Result<Option<OwnerFence>> {
        if slot.owner != fence.owner_id
            || slot.epoch != fence.owner_epoch
            || slot.generation != fence.next_gen()
        {
            return Ok(None);
        }
        let Some(ref existing) = slot.batch else {
            return Ok(None);
        };
        let config = producer.config();
        let exact_config_match = existing.id == config.for_batch_id
            && existing.buf == config.buffer_batches
            && existing.batch_size == config.batch_size
            && existing.total_shards == config.total_shards
            && existing.frontier == expected_frontier;
        let fresh_window = existing.last_compacted == 0
            && existing.contiguous == 0
            && existing.dlq_count == 0
            && existing.rows == 0
            && existing.decode_bitmap(s_key)?.iter().all(|&b| b == 0);
        if exact_config_match && fresh_window {
            let (_, claim, _) =
                self.read_active_batch_claim(run_id, &config.for_batch_id, slot_id)?;
            verify_receipt_contract(&claim, producer)?;
            self.validate_live_receipts(run_id, existing, &claim)?;
            return Ok(Some(slot.fence()));
        }
        if existing.id == config.for_batch_id || fresh_window {
            return Err(Error::Invalid(
                "conflicting for_batch config on idempotent retry",
            ));
        }
        Ok(None)
    }

    /// Initialize a `for_batch` sliding window inside an owned slot.
    /// The complete inventory must fit the receipt limit before any slot work.
    /// Its contract digest is committed atomically with the new slot window.
    ///
    /// Admits zero-shard batches (`config.total_shards == 0`) with a canonical, durable,
    /// reconstructible empty Merkle frontier persisted atomically in CAS so completion
    /// produces valid empty output and DLQ manifests without dispatching receipts.
    ///
    /// Rejects initialization if the slot already has an active `for_batch` window
    /// (call [`Self::complete_for_batch`] first) or if live receipt keys already exist
    /// for `config.for_batch_id`. Retries after `TimeoutAfterCommit` with the pre-timeout
    /// fence and matching persisted window configuration reconcile idempotently.
    pub fn init_for_batch(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        producer: &ForBatchProducer,
        _lease_id: Option<u64>,
    ) -> Result<OwnerFence> {
        let config = producer.config();
        merkle::validate_identifier(&config.for_batch_id, "for_batch_id")?;
        producer.validate_receipt_allowance()?;
        merkle::validate_sha256_digest(&config.initial_frontier_digest, "initial_frontier_digest")?;
        let empty_root = if config.total_shards == 0 {
            Some(merkle::empty_merkle_root()?)
        } else {
            None
        };
        let initial_frontier = empty_root
            .as_ref()
            .map_or(config.initial_frontier_digest.as_str(), |r| {
                r.digest.as_str()
            })
            .to_string();

        let s_key = slot_key(run_id, slot_id)?;
        let (mut slot, mod_rev) = self.read_slot(run_id, slot_id)?;
        let (lock_key, lock_mod_rev) = self.read_active_lock(run_id, slot_id, &slot, fence)?;

        if let Some(reconciled_fence) = self.try_reconcile_init_for_batch(
            run_id,
            slot_id,
            &s_key,
            &slot,
            fence,
            producer,
            &initial_frontier,
        )? {
            return Ok(reconciled_fence);
        }

        verify_fence(&slot, fence)?;

        if let Some(ref existing) = slot.batch {
            return Err(Error::ActiveBatchExists {
                slot_id: slot_id.to_string(),
                for_batch_id: existing.id.clone(),
            });
        }

        let claim_key = batch_claim_key(run_id, &config.for_batch_id)?;
        if self.backend.get(&claim_key)?.is_some() {
            return Err(Error::AlreadyExists {
                resource: "for_batch claim",
                key: claim_key,
            });
        }

        let prefix = receipts_prefix(run_id, &config.for_batch_id)?;
        let live = self.receipt_indices(&prefix, MAX_BUFFER_BATCHES)?.len();
        if live > 0 {
            return Err(Error::UncompactedReceiptsRemain {
                for_batch_id: config.for_batch_id.clone(),
                live_receipts: live,
                last_compacted: 0,
                contiguous: 0,
            });
        }

        let claim = ForBatchClaim {
            schema: BATCH_CLAIM_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            for_batch_id: config.for_batch_id.clone(),
            slot_id: slot_id.to_string(),
            status: BatchClaimStatus::Active,
            receipt_contract_digest: producer.contract_digest().into(),
            buffer_batches: config.buffer_batches,
            batch_size: config.batch_size,
            total_shards: config.total_shards,
            live_receipt_digests: BTreeMap::new(),
            reserved_receipts: BTreeSet::new(),
        };
        let claim_bytes = encode_batch_claim(&claim)?;

        let bitmap = vec![0u8; ForBatchSlotState::bitmap_len(config.buffer_batches)];
        slot.batch = Some(ForBatchSlotState {
            id: config.for_batch_id.clone(),
            buf: config.buffer_batches,
            batch_size: config.batch_size,
            total_shards: config.total_shards,
            last_compacted: 0,
            contiguous: 0,
            bitmap_b64: BASE64.encode(&bitmap),
            frontier: initial_frontier.clone(),
            dlq_count: 0,
            rows: 0,
        });
        slot.generation = fence.next_gen();
        let slot_bytes = slot.encode_checked()?;

        let mut compares = vec![
            Compare::ModRevisionEqual {
                key: s_key.clone(),
                mod_revision: mod_rev,
            },
            Compare::ModRevisionEqual {
                key: lock_key,
                mod_revision: lock_mod_rev,
            },
            Compare::CreateRevisionEqual {
                key: claim_key.clone(),
                create_revision: 0,
            },
            Compare::PrefixEmpty { prefix },
        ];
        let mut success = vec![
            TxnOp::Put {
                key: claim_key.clone(),
                value: claim_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: s_key.clone(),
                value: slot_bytes,
                lease_id: None,
            },
        ];
        if let Some(empty_node) = empty_root {
            if let Some(existing_node) = self.backend.get(&empty_node.key)? {
                if existing_node.value != empty_node.bytes {
                    return Err(Error::CorruptCasEntry {
                        key: empty_node.key,
                        detail: format!(
                            "existing empty merkle node CAS bytes do not match canonical bytes for {}",
                            empty_node.digest
                        ),
                    });
                }
                compares.push(Compare::ModRevisionEqual {
                    key: empty_node.key,
                    mod_revision: existing_node.mod_revision,
                });
            } else {
                compares.push(Compare::CreateRevisionEqual {
                    key: empty_node.key.clone(),
                    create_revision: 0,
                });
                success.push(TxnOp::Put {
                    key: empty_node.key,
                    value: empty_node.bytes,
                    lease_id: None,
                });
            }
        }
        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares,
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let (latest_slot, _) = self.read_slot(run_id, slot_id)?;
            if let Some(reconciled_fence) = self.try_reconcile_init_for_batch(
                run_id,
                slot_id,
                &s_key,
                &latest_slot,
                fence,
                producer,
                &initial_frontier,
            )? {
                return Ok(reconciled_fence);
            }
            if self.backend.get(&claim_key)?.is_some() {
                return Err(Error::AlreadyExists {
                    resource: "for_batch claim",
                    key: claim_key,
                });
            }
            return Err(Error::CasConflict {
                resource: "for_batch init",
            });
        }
        Ok(slot.fence())
    }

    /// Read a durable completed `for_batch` record persisted at
    /// `/af/v2/runs/<run_id>/completed_batches/<for_batch_id>`.
    pub fn get_completed_batch(
        &self,
        run_id: &str,
        for_batch_id: &str,
    ) -> Result<Option<CompletedForBatchRecord>> {
        let key = completed_batch_key(run_id, for_batch_id)?;
        let Some(entry) = self.backend.get(&key)? else {
            return Ok(None);
        };
        let record: CompletedForBatchRecord =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: key.clone(),
                detail: e.to_string(),
            })?;
        if record.schema != COMPLETED_BATCH_SCHEMA
            || record.run_id != run_id
            || record.for_batch_id != for_batch_id
        {
            return Err(Error::CorruptState {
                key,
                detail: "completed_batch schema or identity mismatch".to_string(),
            });
        }
        Ok(Some(record))
    }

    /// Explicitly close/complete the active `for_batch` window on an owned slot.
    ///
    /// Atomically persists a durable [`CompletedForBatchRecord`] at
    /// `/af/v2/runs/<run_id>/completed_batches/<for_batch_id>`, transitions the
    /// run-scoped batch claim to [`BatchClaimStatus::Completed`], and clears `slot.batch`
    /// in ONE Etcd Txn. Retries after `TimeoutAfterCommit` reconcile and return the
    /// durable completion record idempotently.
    pub fn complete_for_batch(
        &mut self,
        run_id: &str,
        slot_id: &str,
        for_batch_id: &str,
        fence: &OwnerFence,
        _lease_id: Option<u64>,
    ) -> Result<(OwnerFence, CompletedForBatchRecord)> {
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let completed_key = completed_batch_key(run_id, for_batch_id)?;
        let (mut slot, mod_rev) = self.read_slot(run_id, slot_id)?;
        let (lock_key, lock_mod_rev) = self.read_active_lock(run_id, slot_id, &slot, fence)?;

        // Reconcile idempotently if this completion already committed (e.g., TimeoutAfterCommit).
        if let Some(existing) = self.get_completed_batch(run_id, for_batch_id)? {
            return self
                .reconcile_batch_completion(run_id, slot_id, fence, &slot, existing, revision);
        }

        verify_fence(&slot, fence)?;

        let batch = slot
            .batch
            .as_ref()
            .ok_or(Error::Invalid("slot has no active for_batch window"))?;
        if batch.id != for_batch_id {
            return Err(Error::Invalid(
                "slot active for_batch_id does not match requested for_batch_id",
            ));
        }

        let (claim_key, mut claim, claim_mod_rev) =
            self.read_active_batch_claim(run_id, for_batch_id, slot_id)?;

        verify_batch_geometry(batch, &claim, &s_key)?;
        let expected_total_batches = batch.expected_total_batches();
        let bitmap = batch.decode_bitmap(&s_key)?;
        let has_uncompacted_bits = bitmap.iter().any(|&b| b != 0);
        // The transaction must cover this empty-prefix observation even if
        // the MVCC guard subsequently reads a newer revision.
        let live_receipts = self.live_receipt_count(run_id, &batch.id)?;
        if batch.contiguous != batch.last_compacted
            || has_uncompacted_bits
            || live_receipts > 0
            || !claim.live_receipt_digests.is_empty()
            || !claim.reserved_receipts.is_empty()
        {
            return Err(Error::UncompactedReceiptsRemain {
                for_batch_id: batch.id.clone(),
                live_receipts,
                last_compacted: batch.last_compacted,
                contiguous: batch.contiguous,
            });
        }
        if batch.last_compacted != expected_total_batches {
            return Err(Error::IncompleteForBatch {
                for_batch_id: batch.id.clone(),
                last_compacted: batch.last_compacted,
                expected_total_batches,
            });
        }

        let completed = slot.batch.take().expect("checked Some above");
        let next_gen = fence.next_gen();
        slot.generation = next_gen;
        let slot_bytes = slot.encode_checked()?;

        let record = CompletedForBatchRecord {
            schema: COMPLETED_BATCH_SCHEMA.to_string(),
            run_id: run_id.to_string(),
            for_batch_id: completed.id,
            slot_id: slot_id.to_string(),
            frontier: completed.frontier,
            last_compacted_cursor: completed.last_compacted,
            dlq_count: completed.dlq_count,
            total_rows: completed.rows,
            owner_epoch: fence.owner_epoch,
            generation: next_gen,
        };
        let record_bytes = serde_json::to_vec(&record).map_err(|e| Error::CorruptState {
            key: completed_key.clone(),
            detail: e.to_string(),
        })?;

        claim.status = BatchClaimStatus::Completed;
        let claim_bytes = encode_batch_claim(&claim)?;

        let success = vec![
            TxnOp::Put {
                key: completed_key.clone(),
                value: record_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: claim_key.clone(),
                value: claim_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: s_key.clone(),
                value: slot_bytes,
                lease_id: None,
            },
        ];
        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: vec![
                    Compare::ClusterRevisionEqual { revision },
                    Compare::ModRevisionEqual {
                        key: s_key,
                        mod_revision: mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: lock_key,
                        mod_revision: lock_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: claim_key,
                        mod_revision: claim_mod_rev,
                    },
                    Compare::CreateRevisionEqual {
                        key: completed_key,
                        create_revision: 0,
                    },
                ],
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let revision = self.backend.mvcc_status()?.current_revision;
            if let Some(existing) = self.get_completed_batch(run_id, for_batch_id)? {
                let (latest_slot, _) = self.read_slot(run_id, slot_id)?;
                return self.reconcile_batch_completion(
                    run_id,
                    slot_id,
                    fence,
                    &latest_slot,
                    existing,
                    revision,
                );
            }
            return Err(Error::CasConflict {
                resource: "for_batch completion",
            });
        }
        Ok((slot.fence(), record))
    }

    fn reconcile_batch_completion(
        &self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        slot: &SlotState,
        record: CompletedForBatchRecord,
        revision: u64,
    ) -> Result<(OwnerFence, CompletedForBatchRecord)> {
        let live_receipts = self.live_receipt_count(run_id, &record.for_batch_id)?;
        if live_receipts != 0 {
            return Err(Error::UncompactedReceiptsRemain {
                for_batch_id: record.for_batch_id,
                live_receipts,
                last_compacted: record.last_compacted_cursor,
                contiguous: record.last_compacted_cursor,
            });
        }
        self.require_observed_revision(revision)?;
        reconcile_completed_batch(slot, slot_id, fence, record)
    }

    pub(super) fn check_batch_producer(
        &self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        producer: &ForBatchProducer,
    ) -> Result<()> {
        let revision = self.backend.mvcc_status()?.current_revision;
        let (slot, _) = self.read_slot(run_id, slot_id)?;
        self.read_active_lock(run_id, slot_id, &slot, fence)?;
        verify_fence(&slot, fence)?;
        let batch = slot
            .batch
            .ok_or(Error::Invalid("slot has no active for_batch window"))?;
        let (_, claim, _) = self.read_active_batch_claim(run_id, &batch.id, slot_id)?;
        verify_receipt_contract(&claim, producer)?;
        self.validate_live_receipts(run_id, &batch, &claim)?;
        self.require_observed_revision(revision)?;
        Ok(())
    }

    pub(super) fn update_dispatch_reservation(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        producer: &ForBatchProducer,
        batch_idx: u64,
        reserve: bool,
    ) -> Result<OwnerFence> {
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let (mut slot, slot_mod_rev) = self.read_slot(run_id, slot_id)?;
        let (lock_key, lock_mod_rev) = self.read_active_lock(run_id, slot_id, &slot, fence)?;
        verify_fence(&slot, fence)?;
        let batch = slot
            .batch
            .as_ref()
            .ok_or(Error::Invalid("slot has no active for_batch window"))?;
        let (key, mut claim, mod_revision) =
            self.read_active_batch_claim(run_id, &batch.id, slot_id)?;
        verify_receipt_contract(&claim, producer)?;
        let guards = self.validate_live_receipts(run_id, batch, &claim)?;

        if batch_idx < batch.last_compacted {
            return Err(Error::BatchAlreadyCompacted {
                batch_idx,
                last_compacted_cursor: batch.last_compacted,
            });
        }
        if batch_idx >= batch.window_end() {
            return Err(Error::BatchOutsideWindow {
                batch_idx,
                window_start: batch.last_compacted,
                window_end: batch.window_end(),
            });
        }
        if claim.live_receipt_digests.contains_key(&batch_idx) {
            return Err(Error::Invalid("batch receipt already committed"));
        }
        if claim.reserved_receipts.contains(&batch_idx) == reserve {
            self.require_observed_revision(revision)?;
            return Ok(slot.fence());
        }

        let mut success = Vec::with_capacity(2);
        if reserve {
            self.check_receipt_capacity(batch, batch_idx, &claim)?;
            claim.reserved_receipts.insert(batch_idx);
        } else {
            claim.reserved_receipts.remove(&batch_idx);
            // Fence delayed cancellation retries before making this credit reusable.
            slot.generation = fence
                .generation
                .checked_add(1)
                .ok_or(Error::Invalid("receipt cancellation generation overflow"))?;
            success.push(TxnOp::Put {
                key: s_key.clone(),
                value: slot.encode_checked()?,
                lease_id: None,
            });
        }
        success.push(TxnOp::Put {
            key: key.clone(),
            value: encode_batch_claim(&claim)?,
            lease_id: None,
        });
        let response = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: [
                    Compare::ClusterRevisionEqual { revision },
                    Compare::ModRevisionEqual {
                        key: s_key,
                        mod_revision: slot_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: lock_key,
                        mod_revision: lock_mod_rev,
                    },
                    Compare::ModRevisionEqual { key, mod_revision },
                ]
                .into_iter()
                .chain(point_compares(&guards))
                .collect(),
                success,
                failure: vec![],
            },
        )?;
        if !response.succeeded {
            return Err(Error::CasConflict {
                resource: "receipt dispatch reservation",
            });
        }
        Ok(slot.fence())
    }

    /// Record one window-anchored batch receipt at
    /// `/af/v2/runs/<run_id>/receipts/<for_batch_id>/<batch_idx>` and update the
    /// slot sliding-window bitmap & `contiguous_cursor` in ONE atomic
    /// `(owner_id, owner_epoch, gen)`-fenced Txn.
    ///
    /// Enforces create-only receipt immutability (`create_revision == 0`): retrying an
    /// identical receipt reconciles idempotently, while any conflicting receipt is rejected.
    /// The producer must match the durable claim, including for aggregate receipts.
    pub fn record_batch_receipt(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        receipt: &BatchReceipt,
        producer: &ForBatchProducer,
    ) -> Result<OwnerFence> {
        self.record_receipt(run_id, slot_id, fence, receipt, producer, false)
    }

    /// Record an ordinary aggregate created by the producer for the admitted inventory.
    pub fn record_aggregate_receipt(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        receipt: &AggregateBatchReceipt,
        producer: &ForBatchProducer,
    ) -> Result<OwnerFence> {
        self.record_receipt(run_id, slot_id, fence, receipt.as_receipt(), producer, true)
    }

    fn record_receipt(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        receipt: &BatchReceipt,
        producer: &ForBatchProducer,
        producer_created_aggregate: bool,
    ) -> Result<OwnerFence> {
        let revision = self.backend.mvcc_status()?.current_revision;
        receipt.validate()?;
        let s_key = slot_key(run_id, slot_id)?;
        let (mut slot, mod_rev) = self.read_slot(run_id, slot_id)?;

        let (lock_key, lock_mod_rev) = self.read_active_lock(run_id, slot_id, &slot, fence)?;

        let batch = slot
            .batch
            .as_ref()
            .ok_or(Error::Invalid("slot has no active for_batch window"))?;
        let for_batch_id = batch.id.clone();
        let (claim_key, mut claim, claim_mod_rev) =
            self.read_active_batch_claim(run_id, &for_batch_id, slot_id)?;
        verify_receipt_contract(&claim, producer)?;
        verify_batch_geometry(batch, &claim, &s_key)?;
        let batch_size = batch.batch_size;
        let total_shards = batch.total_shards;
        let expected_total_batches = batch.expected_total_batches();
        let window_start = batch.last_compacted;
        let window_end = batch.window_end();

        let r_key = receipt_key(run_id, &for_batch_id, receipt.batch_idx)?;

        // Check for an already-committed receipt to reconcile identical retries idempotently
        // (including immediate retries after TimeoutAfterCommit) and reject conflicts.
        if let Some(existing_entry) = self.backend.get(&r_key)? {
            producer.validate_receipt(receipt, producer_created_aggregate)?;
            self.validate_live_receipts(run_id, batch, &claim)?;
            self.require_observed_revision(revision)?;
            return reconcile_existing_receipt(
                &slot,
                fence,
                receipt,
                &r_key,
                &existing_entry.value,
            );
        }

        verify_fence(&slot, fence)?;

        if receipt.owner_epoch != fence.owner_epoch || receipt.generation != fence.next_gen() {
            return Err(Error::StaleOwnerFence {
                expected_owner: fence.owner_id.clone(),
                expected_epoch: fence.owner_epoch,
                expected_gen: fence.next_gen(),
                actual_owner: fence.owner_id.clone(),
                actual_epoch: receipt.owner_epoch,
                actual_gen: receipt.generation,
            });
        }

        if receipt.batch_idx < window_start {
            return Err(Error::BatchAlreadyCompacted {
                batch_idx: receipt.batch_idx,
                last_compacted_cursor: window_start,
            });
        }
        if receipt.batch_idx >= expected_total_batches {
            return Err(Error::BatchOutOfRange {
                batch_idx: receipt.batch_idx,
                expected_total_batches,
            });
        }
        if receipt.batch_idx >= window_end {
            return Err(Error::BatchOutsideWindow {
                batch_idx: receipt.batch_idx,
                window_start,
                window_end,
            });
        }

        // Enforce persisted `batch_size` against both shard range and `sub_receipts`.
        let shard_count = receipt.shard_end.saturating_sub(receipt.shard_start);
        if shard_count > u64::from(batch_size) {
            return Err(Error::BatchSizeExceeded {
                batch_idx: receipt.batch_idx,
                actual: shard_count as usize,
                max: batch_size,
            });
        }
        if receipt.sub_receipts.len() > batch_size as usize {
            return Err(Error::BatchSizeExceeded {
                batch_idx: receipt.batch_idx,
                actual: receipt.sub_receipts.len(),
                max: batch_size,
            });
        }

        // Bind `batch_idx` strictly to its exact expected `[shard_start, shard_end)` slice.
        let expected_start = receipt.batch_idx * u64::from(batch_size);
        let expected_end = expected_start
            .saturating_add(u64::from(batch_size))
            .min(total_shards);
        if receipt.shard_start != expected_start || receipt.shard_end != expected_end {
            return Err(Error::ShardRangeMismatch {
                batch_idx: receipt.batch_idx,
                expected_start,
                expected_end,
                actual_start: receipt.shard_start,
                actual_end: receipt.shard_end,
            });
        }

        producer.validate_receipt(receipt, producer_created_aggregate)?;
        let mut guards = self.validate_live_receipts(run_id, batch, &claim)?;
        if !claim.reserved_receipts.contains(&receipt.batch_idx) {
            self.check_receipt_capacity(batch, receipt.batch_idx, &claim)?;
        }
        claim.reserved_receipts.remove(&receipt.batch_idx);
        if !receipt.sub_receipts.is_empty() {
            // A conflicting payload would strand this receipt on immediate
            // replay or compaction. Compare even when the key is absent.
            let (key, revision) = self.observe_sub_receipt_cas(receipt)?;
            guards.insert(key, revision);
        }
        let receipt_bytes = receipt.encode()?;
        claim.live_receipt_digests.insert(
            receipt.batch_idx,
            admitted_receipt_digest(&claim.receipt_contract_digest, &receipt_bytes),
        );

        let batch = slot
            .batch
            .as_mut()
            .expect("slot.batch verified present above");
        let mut bitmap = batch.decode_bitmap(&s_key)?;
        let offset = (receipt.batch_idx - window_start) as usize;
        ForBatchSlotState::set_bit(&mut bitmap, offset);
        while batch.contiguous < window_end {
            let cur_offset = (batch.contiguous - window_start) as usize;
            if ForBatchSlotState::get_bit(&bitmap, cur_offset) {
                batch.contiguous += 1;
            } else {
                break;
            }
        }
        batch.bitmap_b64 = BASE64.encode(&bitmap);
        slot.generation = fence.next_gen();

        let slot_bytes = slot.encode_checked()?;
        let success = vec![
            TxnOp::Put {
                key: claim_key.clone(),
                value: encode_batch_claim(&claim)?,
                lease_id: None,
            },
            TxnOp::Put {
                key: r_key.clone(),
                value: receipt_bytes,
                lease_id: None,
            },
            TxnOp::Put {
                key: s_key.clone(),
                value: slot_bytes,
                lease_id: None,
            },
        ];
        let resp = mvcc::execute_guarded_txn(
            &mut self.backend,
            &self.mvcc_budget,
            TxnRequest {
                compares: [
                    Compare::ClusterRevisionEqual { revision },
                    Compare::ModRevisionEqual {
                        key: s_key,
                        mod_revision: mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: lock_key,
                        mod_revision: lock_mod_rev,
                    },
                    Compare::ModRevisionEqual {
                        key: claim_key,
                        mod_revision: claim_mod_rev,
                    },
                    Compare::CreateRevisionEqual {
                        key: r_key.clone(),
                        create_revision: 0,
                    },
                ]
                .into_iter()
                .chain(point_compares(&guards))
                .collect(),
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            let retry_revision = self.backend.mvcc_status()?.current_revision;
            if let Some(existing_entry) = self.backend.get(&r_key)? {
                let (latest_slot, _) = self.read_slot(run_id, slot_id)?;
                self.read_active_lock(run_id, slot_id, &latest_slot, fence)?;
                let batch = latest_slot
                    .batch
                    .as_ref()
                    .filter(|batch| batch.id == for_batch_id)
                    .ok_or(Error::Invalid("batch window changed during receipt commit"))?;
                let (_, claim, _) = self.read_active_batch_claim(run_id, &batch.id, slot_id)?;
                verify_receipt_contract(&claim, producer)?;
                self.validate_live_receipts(run_id, batch, &claim)?;
                self.require_observed_revision(retry_revision)?;
                return reconcile_existing_receipt(
                    &latest_slot,
                    fence,
                    receipt,
                    &r_key,
                    &existing_entry.value,
                );
            }
            return Err(Error::CasConflict {
                resource: "batch receipt commit",
            });
        }
        Ok(slot.fence())
    }

    fn try_reconcile_compaction_slice(
        &self,
        run_id: &str,
        slot_id: &str,
        slot: &SlotState,
        fence: &OwnerFence,
    ) -> Result<Option<(OwnerFence, CompactionReport)>> {
        if slot.owner != fence.owner_id
            || slot.epoch != fence.owner_epoch
            || slot.generation != fence.next_gen()
        {
            return Ok(None);
        }
        let Some(ref batch) = slot.batch else {
            return Ok(None);
        };
        let lc_key = last_compaction_key(run_id, slot_id)?;
        let Some(entry) = self.backend.get(&lc_key)? else {
            return Ok(None);
        };
        let rec: LastCompactionRecord =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: lc_key.clone(),
                detail: e.to_string(),
            })?;
        if rec.schema != LAST_COMPACTION_SCHEMA || rec.run_id != run_id || rec.slot_id != slot_id {
            return Err(Error::CorruptState {
                key: lc_key,
                detail: "last_compaction schema or identity mismatch".to_string(),
            });
        }
        if rec.owner_id == fence.owner_id
            && rec.owner_epoch == fence.owner_epoch
            && rec.generation == fence.next_gen()
            && rec.for_batch_id == batch.id
            && rec.to_cursor == batch.last_compacted
            && rec.frontier == batch.frontier
        {
            return Ok(Some((
                slot.fence(),
                CompactionReport {
                    compacted_start: rec.from_cursor,
                    compacted_end: rec.to_cursor,
                    keys_deleted: rec.deleted_count,
                    new_frontier: rec.frontier,
                    dlq_added: rec.dlq_delta,
                    rows_added: rec.rows_delta,
                },
            )));
        }
        Ok(None)
    }

    /// Fold and delete one contiguous slice of `<= 64` receipt keys in a SINGLE atomic
    /// `(owner_id, owner_epoch, gen)`-fenced Etcd Txn that persists new 256-ary CAS Merkle
    /// nodes, advances `last_compacted_cursor`, updates `merkle_frontier_digest`, shifts the
    /// sliding bitmap, records the slice in `/af/v2/runs/<run_id>/last_compaction/<slot_id>`,
    /// and deletes those exact `<= 64` `/receipts/` keys.
    ///
    /// Retries after `TimeoutAfterCommit` with the pre-timeout fence reconcile idempotently.
    /// Returns `Ok(None)` when `contiguous_cursor == last_compacted_cursor`.
    pub fn compact_for_batch_slice(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        _lease_id: Option<u64>,
    ) -> Result<Option<(OwnerFence, CompactionReport)>> {
        let revision = self.backend.mvcc_status()?.current_revision;
        let s_key = slot_key(run_id, slot_id)?;
        let (slot, slot_mod_rev) = self.read_slot(run_id, slot_id)?;
        let (lock_key, lock_mod_rev) = self.read_active_lock(run_id, slot_id, &slot, fence)?;

        let initial_batch = slot
            .batch
            .as_ref()
            .ok_or(Error::Invalid("slot has no active for_batch window"))?;
        let for_batch_id = initial_batch.id.clone();
        let (claim_key, claim, claim_mod_rev) =
            self.read_active_batch_claim(run_id, &for_batch_id, slot_id)?;
        let guards = self.validate_live_receipts(run_id, initial_batch, &claim)?;

        if let Some(reconciled) =
            self.try_reconcile_compaction_slice(run_id, slot_id, &slot, fence)?
        {
            self.require_observed_revision(revision)?;
            return Ok(Some(reconciled));
        }

        verify_fence(&slot, fence)?;

        if initial_batch.contiguous <= initial_batch.last_compacted {
            self.require_observed_revision(revision)?;
            return Ok(None);
        }

        let start = initial_batch.last_compacted;
        let max_end = initial_batch
            .contiguous
            .min(start.saturating_add(MAX_COMPACT_SLICE_KEYS as u64));
        let max_slice = (max_end - start) as usize;
        debug_assert!(max_slice > 0 && max_slice <= MAX_COMPACT_SLICE_KEYS);

        // Conservative op reserve for 1 slot put + 1 last_compaction put + 1 mvcc_guard put
        // + up to 8 new 256-ary Merkle CAS nodes.
        const MERKLE_AND_SLOT_OP_RESERVE: usize = 12;
        const MVCC_COMPARE_RESERVE: usize = 2;
        const TXN_ENVELOPE_RESERVE_BYTES: usize = 128;
        const OP_OR_COMPARE_FRAMING_BYTES: usize = 96;
        const LAST_COMPACTION_VALUE_RESERVE_BYTES: usize = 512;
        const MERKLE_BASE_RESERVE_BYTES: usize = 1024;
        const MERKLE_LEAF_ESTIMATE_BYTES: usize = 400;

        let effective_max_txn_bytes = self.max_txn_request_bytes.min(MAX_COMPACTION_TXN_BYTES);
        let mvcc_guard_overhead_bytes = mvcc::guarded_txn_wire_overhead_bytes();

        let lc_key = last_compaction_key(run_id, slot_id)?;
        let mut base_compares = vec![
            Compare::ClusterRevisionEqual { revision },
            Compare::ModRevisionEqual {
                key: s_key.clone(),
                mod_revision: slot_mod_rev,
            },
            Compare::ModRevisionEqual {
                key: lock_key,
                mod_revision: lock_mod_rev,
            },
            Compare::ModRevisionEqual {
                key: claim_key.clone(),
                mod_revision: claim_mod_rev,
            },
        ];
        base_compares.extend(point_compares(&guards));
        let base_txn_bytes = TXN_ENVELOPE_RESERVE_BYTES
            + mvcc_guard_overhead_bytes
            + base_compares
                .iter()
                .map(Compare::encoded_bytes_estimate)
                .sum::<usize>()
            + OP_OR_COMPARE_FRAMING_BYTES
            + base64_encoded_len(s_key.len())
            + base64_encoded_len(MAX_SLOT_BYTES)
            + OP_OR_COMPARE_FRAMING_BYTES
            + base64_encoded_len(lc_key.len())
            + base64_encoded_len(LAST_COMPACTION_VALUE_RESERVE_BYTES)
            + base64_encoded_len(MERKLE_BASE_RESERVE_BYTES)
            + OP_OR_COMPARE_FRAMING_BYTES
            + base64_encoded_len(claim_key.len())
            + base64_encoded_len(encode_batch_claim(&claim)?.len());

        let mut slice_limit = max_slice;
        let (candidate_slot, resp, end, slice_len, new_frontier, dlq_added, rows_added) = loop {
            let iter_end = start.saturating_add(slice_limit as u64);
            let mut compares = Vec::with_capacity(base_compares.len() + slice_limit);
            compares.extend(base_compares.iter().cloned());

            let mut delete_ops = Vec::with_capacity(slice_limit);
            let mut sub_cas_puts: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            let mut existing_cas_revs: BTreeMap<String, u64> = BTreeMap::new();
            let mut leaves = Vec::with_capacity(slice_limit);
            let mut dlq_added = 0u64;
            let mut rows_added = 0u64;
            let mut planned_txn_bytes = base_txn_bytes;

            for idx in start..iter_end {
                let r_key = receipt_key(run_id, &for_batch_id, idx)?;
                let entry = self
                    .backend
                    .get(&r_key)?
                    .ok_or(Error::MissingReceiptInSlice { batch_idx: idx })?;
                let receipt =
                    decode_admitted_receipt(&r_key, &entry.value, idx, initial_batch, &claim)?;
                let (leaf, persisted_subs) = MerkleLeafEntry::from_receipt(&receipt)?;
                let mut needs_sub_put = false;
                let mut existing_sub_rev: Option<(String, u64)> = None;
                let mut sub_delta_bytes = 0usize;
                if let Some(ref subs) = persisted_subs {
                    if let Some(planned_bytes) = sub_cas_puts.get(&subs.key) {
                        if planned_bytes != &subs.bytes {
                            return Err(Error::CorruptCasEntry {
                                key: subs.key.clone(),
                                detail: format!(
                                    "conflicting canonical sub_receipts bytes for {}",
                                    subs.digest
                                ),
                            });
                        }
                    } else if let Some(existing_sub) = self.backend.get(&subs.key)? {
                        if existing_sub.value != subs.bytes {
                            return Err(Error::CorruptCasEntry {
                                key: subs.key.clone(),
                                detail: format!(
                                    "existing sub_receipts CAS bytes do not match canonical bytes for {}",
                                    subs.digest
                                ),
                            });
                        }
                        if !existing_cas_revs.contains_key(&subs.key) {
                            sub_delta_bytes =
                                OP_OR_COMPARE_FRAMING_BYTES + base64_encoded_len(subs.key.len());
                            existing_sub_rev = Some((subs.key.clone(), existing_sub.mod_revision));
                        }
                    } else {
                        needs_sub_put = true;
                        // Put op + CreateRevisionEqual compare for the new sub_receipts CAS entry.
                        sub_delta_bytes = (OP_OR_COMPARE_FRAMING_BYTES
                            + base64_encoded_len(subs.key.len())
                            + base64_encoded_len(subs.bytes.len()))
                            + (OP_OR_COMPARE_FRAMING_BYTES + base64_encoded_len(subs.key.len()));
                    }
                }
                let receipt_delta_bytes =
                    (OP_OR_COMPARE_FRAMING_BYTES + base64_encoded_len(r_key.len())) * 2
                        + base64_encoded_len(MERKLE_LEAF_ESTIMATE_BYTES)
                        + sub_delta_bytes;
                let projected_bytes = planned_txn_bytes.saturating_add(receipt_delta_bytes);
                let projected_ops = MERKLE_AND_SLOT_OP_RESERVE
                    + sub_cas_puts.len()
                    + usize::from(needs_sub_put)
                    + delete_ops.len()
                    + 1;
                let mut projected_compares =
                    base_compares.len() + COMPACTION_MERKLE_COMPARE_RESERVE + MVCC_COMPARE_RESERVE;
                if guards.is_empty() {
                    projected_compares += existing_cas_revs.len()
                        + usize::from(existing_sub_rev.is_some())
                        + sub_cas_puts.len()
                        + usize::from(needs_sub_put)
                        + delete_ops.len()
                        + 1;
                }
                if (projected_ops > MAX_TXN_OPS
                    || projected_compares > MAX_TXN_OPS
                    || projected_bytes > effective_max_txn_bytes)
                    && !leaves.is_empty()
                {
                    break;
                }

                planned_txn_bytes = projected_bytes;
                if let Some((cas_key, mod_rev)) = existing_sub_rev {
                    existing_cas_revs.insert(cas_key, mod_rev);
                }
                if needs_sub_put && let Some(subs) = persisted_subs {
                    sub_cas_puts.insert(subs.key, subs.bytes);
                }
                dlq_added = dlq_added
                    .checked_add(leaf.dlq_shards)
                    .ok_or(Error::Invalid("compaction dlq_count overflow"))?;
                rows_added = rows_added
                    .checked_add(leaf.row_count)
                    .ok_or(Error::Invalid("compaction row_count overflow"))?;
                if !guards.contains_key(&r_key) {
                    compares.push(Compare::ModRevisionEqual {
                        key: r_key.clone(),
                        mod_revision: entry.mod_revision,
                    });
                }
                delete_ops.push(TxnOp::Delete { key: r_key });
                leaves.push(leaf);
            }

            let slice_len = leaves.len();
            let end = start.saturating_add(slice_len as u64);

            let prev_root = (start > 0).then_some(initial_batch.frontier.as_str());
            let (new_frontier, merkle_nodes) =
                merkle::append_leaves(&self.backend, prev_root, start, leaves)?;

            let mut merkle_puts = Vec::with_capacity(merkle_nodes.len());
            let mut new_cas_keys: BTreeSet<String> = sub_cas_puts.keys().cloned().collect();
            for node in merkle_nodes {
                if let Some(existing_node) = self.backend.get(&node.key)? {
                    if existing_node.value != node.bytes {
                        return Err(Error::CorruptCasEntry {
                            key: node.key,
                            detail: format!(
                                "existing merkle node CAS bytes do not match canonical bytes for {}",
                                node.digest
                            ),
                        });
                    }
                    existing_cas_revs
                        .entry(node.key)
                        .or_insert(existing_node.mod_revision);
                } else if new_cas_keys.insert(node.key.clone()) {
                    merkle_puts.push(TxnOp::Put {
                        key: node.key,
                        value: node.bytes,
                        lease_id: None,
                    });
                }
            }
            for (cas_key, mod_revision) in existing_cas_revs {
                if !guards.contains_key(&cas_key) {
                    compares.push(Compare::ModRevisionEqual {
                        key: cas_key,
                        mod_revision,
                    });
                }
            }
            for cas_key in new_cas_keys {
                if !guards.contains_key(&cas_key) {
                    compares.push(Compare::CreateRevisionEqual {
                        key: cas_key,
                        create_revision: 0,
                    });
                }
            }

            let mut candidate_slot = slot.clone();
            let candidate_batch = candidate_slot
                .batch
                .as_mut()
                .expect("slot.batch verified present above");
            let mut bitmap = candidate_batch.decode_bitmap(&s_key)?;
            ForBatchSlotState::shift_right(&mut bitmap, slice_len);
            candidate_batch.bitmap_b64 = BASE64.encode(&bitmap);
            candidate_batch.last_compacted = end;
            candidate_batch.frontier = new_frontier.clone();
            candidate_batch.dlq_count = candidate_batch
                .dlq_count
                .checked_add(dlq_added)
                .ok_or(Error::Invalid("cumulative dlq_count overflow"))?;
            candidate_batch.rows = candidate_batch
                .rows
                .checked_add(rows_added)
                .ok_or(Error::Invalid("cumulative row_count overflow"))?;
            let next_gen = fence.next_gen();
            candidate_slot.generation = next_gen;

            let slot_bytes = candidate_slot.encode_checked()?;
            let lc_record = LastCompactionRecord {
                schema: LAST_COMPACTION_SCHEMA.to_string(),
                run_id: run_id.to_string(),
                slot_id: slot_id.to_string(),
                for_batch_id: for_batch_id.clone(),
                owner_id: fence.owner_id.clone(),
                owner_epoch: fence.owner_epoch,
                generation: next_gen,
                from_cursor: start,
                to_cursor: end,
                deleted_count: slice_len,
                dlq_delta: dlq_added,
                rows_delta: rows_added,
                frontier: new_frontier.clone(),
            };
            let lc_bytes = serde_json::to_vec(&lc_record).map_err(|e| Error::CorruptState {
                key: lc_key.clone(),
                detail: e.to_string(),
            })?;

            let mut updated_claim = claim.clone();
            for idx in start..end {
                updated_claim.live_receipt_digests.remove(&idx);
            }
            let mut success =
                Vec::with_capacity(3 + merkle_puts.len() + sub_cas_puts.len() + slice_len);
            success.push(TxnOp::Put {
                key: claim_key.clone(),
                value: encode_batch_claim(&updated_claim)?,
                lease_id: None,
            });
            success.push(TxnOp::Put {
                key: s_key.clone(),
                value: slot_bytes,
                lease_id: None,
            });
            success.push(TxnOp::Put {
                key: lc_key.clone(),
                value: lc_bytes,
                lease_id: None,
            });
            success.extend(merkle_puts);
            for (sub_key, sub_bytes) in sub_cas_puts {
                success.push(TxnOp::Put {
                    key: sub_key,
                    value: sub_bytes,
                    lease_id: None,
                });
            }
            success.extend(delete_ops);

            let txn_req = TxnRequest {
                compares,
                success,
                failure: vec![],
            };
            let actual_txn_bytes = txn_req
                .to_http_json_bytes()?
                .len()
                .saturating_add(mvcc_guard_overhead_bytes);
            if actual_txn_bytes > effective_max_txn_bytes {
                if slice_len > 1 {
                    let scaled = (slice_len.saturating_mul(effective_max_txn_bytes))
                        / actual_txn_bytes.max(1);
                    slice_limit = scaled.max(1).min(slice_len - 1);
                    continue;
                }
                return Err(Error::TxnRequestTooLarge {
                    actual: actual_txn_bytes,
                    max: effective_max_txn_bytes,
                });
            }

            match mvcc::execute_guarded_txn_bounded(
                &mut self.backend,
                &self.mvcc_budget,
                txn_req,
                Some(effective_max_txn_bytes),
            ) {
                Ok(resp) => {
                    break (
                        candidate_slot,
                        resp,
                        end,
                        slice_len,
                        new_frontier,
                        dlq_added,
                        rows_added,
                    );
                }
                Err(Error::TxnRequestTooLarge { actual, max }) => {
                    if slice_len > 1 {
                        let scaled =
                            (slice_len.saturating_mul(effective_max_txn_bytes)) / actual.max(1);
                        slice_limit = scaled.max(1).min(slice_len - 1);
                        continue;
                    }
                    return Err(Error::TxnRequestTooLarge { actual, max });
                }
                Err(err) => return Err(err),
            }
        };
        if !resp.succeeded {
            let retry_revision = self.backend.mvcc_status()?.current_revision;
            let (latest_slot, _) = self.read_slot(run_id, slot_id)?;
            self.read_active_lock(run_id, slot_id, &latest_slot, fence)?;
            if let Some(reconciled) =
                self.try_reconcile_compaction_slice(run_id, slot_id, &latest_slot, fence)?
            {
                self.validate_slot_receipts(run_id, slot_id, &latest_slot)?;
                self.require_observed_revision(retry_revision)?;
                return Ok(Some(reconciled));
            }
            return Err(Error::CasConflict {
                resource: "atomic cursor compaction",
            });
        }

        let report = CompactionReport {
            compacted_start: start,
            compacted_end: end,
            keys_deleted: slice_len,
            new_frontier,
            dlq_added,
            rows_added,
        };
        Ok(Some((candidate_slot.fence(), report)))
    }

    /// Drain all currently contiguous batches in `<= 64`-key atomic Txn slices.
    pub fn compact_all_contiguous(
        &mut self,
        run_id: &str,
        slot_id: &str,
        initial_fence: &OwnerFence,
        lease_id: Option<u64>,
    ) -> Result<(OwnerFence, Vec<CompactionReport>)> {
        let mut fence = initial_fence.clone();
        let mut reports = Vec::new();
        let max_slices = usize::from(MAX_BUFFER_BATCHES);
        for _ in 0..max_slices {
            match self.compact_for_batch_slice(run_id, slot_id, &fence, lease_id)? {
                Some((next_fence, report)) => {
                    fence = next_fence;
                    reports.push(report);
                }
                None => break,
            }
        }
        Ok((fence, reports))
    }

    /// Reconstruct and cryptographically verify all compacted leaf entries from a
    /// 256-ary CAS Merkle frontier root digest.
    pub fn reconstruct_merkle_leaves(&self, root_digest: &str) -> Result<Vec<MerkleLeafEntry>> {
        merkle::reconstruct_leaves(&self.backend, root_digest)
    }

    /// Load and cryptographically verify a compacted batch's `sub_receipts[]` payload from CAS.
    pub fn load_sub_receipts(&self, digest: &str) -> Result<Vec<SubReceipt>> {
        merkle::load_sub_receipts(&self.backend, digest)
    }

    /// Load, SHA-256 verify, and decode a persisted Roaring32 bitmap from CAS.
    pub fn load_roaring_bitmap(&self, digest: &str) -> Result<Vec<u32>> {
        merkle::load_roaring_bitmap(&self.backend, digest)
    }

    /// Reconstruct and verify a 256-ary CAS Merkle frontier tree, persist its canonical
    /// Roaring32 bitmap of admitted non-DLQ shard indices to CAS, and produce a canonical
    /// [`ManifestRef`].
    pub fn build_manifest_ref(&mut self, root_digest: &str) -> Result<ManifestRef> {
        merkle::build_manifest_ref_with_limit(
            &mut self.backend,
            root_digest,
            &self.mvcc_budget,
            self.max_txn_request_bytes,
        )
    }

    /// Reconstruct and verify a 256-ary CAS Merkle frontier tree, persist its canonical
    /// Roaring32 bitmap of quarantined DLQ shard indices to CAS, and produce the quarantine
    /// [`ManifestRef`].
    pub fn build_dlq_manifest_ref(&mut self, root_digest: &str) -> Result<ManifestRef> {
        merkle::build_dlq_manifest_ref_with_limit(
            &mut self.backend,
            root_digest,
            &self.mvcc_budget,
            self.max_txn_request_bytes,
        )
    }

    /// Count live Etcd receipt keys under `/af/v2/runs/<run_id>/receipts/<for_batch_id>/`.
    pub fn live_receipt_count(&self, run_id: &str, for_batch_id: &str) -> Result<usize> {
        let prefix = receipts_prefix(run_id, for_batch_id)?;
        Ok(self.receipt_indices(&prefix, MAX_BUFFER_BATCHES)?.len())
    }

    fn receipt_indices(&self, prefix: &str, limit: u16) -> Result<BTreeSet<u64>> {
        self.backend
            .get_prefix_keys(prefix, usize::from(limit))?
            .into_iter()
            .map(|key| {
                let index = key
                    .strip_prefix(prefix)
                    .and_then(|suffix| suffix.parse::<u64>().ok())
                    .filter(|index| key == format!("{prefix}{index}"));
                index.ok_or_else(|| Error::CorruptState {
                    key,
                    detail: "noncanonical receipt key".into(),
                })
            })
            .collect()
    }

    /// Verify that the exact slot fence still has a live ownership lock.
    pub fn check_slot_fence(&self, run_id: &str, slot_id: &str, fence: &OwnerFence) -> Result<()> {
        let (slot, _) = self.read_slot(run_id, slot_id)?;
        verify_fence(&slot, fence)?;
        self.read_active_lock(run_id, slot_id, &slot, fence)?;
        Ok(())
    }

    /// Read the last durable publication decision for the host-local root journal.
    pub fn root_journal_head(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self.read_root_journal_head(run_id)?.map(|(token, _)| token))
    }

    fn read_root_journal_head(&self, run_id: &str) -> Result<Option<(String, u64)>> {
        let key = root_journal_key(run_id)?;
        self.backend
            .get(&key)?
            .map(|entry| {
                let token = String::from_utf8(entry.value)
                    .map_err(|_| Error::Invalid("root journal transaction identity"))?;
                validate_journal_token(&token)?;
                if entry.key != key
                    || entry.lease_id.is_some()
                    || entry.create_revision == 0
                    || entry.mod_revision < entry.create_revision
                    || entry.version == 0
                {
                    return Err(Error::Invalid("root journal publication metadata"));
                }
                Ok((token, entry.mod_revision))
            })
            .transpose()
    }

    /// Read the committed root journal head under the exact live fence.
    #[doc(hidden)]
    pub fn root_journal_for_owner(
        &self,
        run_id: &str,
        fence: &OwnerFence,
        projecting: bool,
    ) -> Result<Option<String>> {
        let head = self.read_root_journal_head(run_id)?;
        let (slot, slot_revision) = self.read_slot(run_id, "root")?;
        verify_fence(&slot, fence)?;
        let (_, lock_revision) = self.read_active_lock(run_id, "root", &slot, fence)?;
        if lock_revision == 0 || slot_revision < lock_revision {
            return Err(Error::Invalid("root journal fence revision"));
        }
        // Acquisition creates the lease lock. Publication leaves the slot and
        // lock unchanged. Recovery uses an earlier epoch's head, projection this epoch's.
        match head {
            Some((token, revision))
                if (projecting && revision > slot_revision)
                    || (!projecting && revision < lock_revision) =>
            {
                Ok(Some(token))
            }
            None if !projecting => Ok(None),
            _ => Err(Error::Invalid(
                "root journal publication outside the requested epoch",
            )),
        }
    }

    /// Bind a staged SQLite transaction to the exact observed root slot and lease.
    pub fn prepare_root_journal(
        &self,
        run_id: &str,
        fence: &OwnerFence,
        token: &str,
    ) -> Result<RootJournalPublication> {
        validate_journal_token(token)?;
        let slot_key = slot_key(run_id, "root")?;
        let (slot, slot_revision) = self.read_slot(run_id, "root")?;
        verify_fence(&slot, fence)?;
        let (lock_key, lock_revision) = self.read_active_lock(run_id, "root", &slot, fence)?;
        let journal_key = root_journal_key(run_id)?;
        let head_revision = self
            .backend
            .get(&journal_key)?
            .map_or(0, |entry| entry.mod_revision);
        Ok(RootJournalPublication(TxnRequest {
            compares: vec![
                Compare::ModRevisionEqual {
                    key: slot_key,
                    mod_revision: slot_revision,
                },
                Compare::ModRevisionEqual {
                    key: lock_key,
                    mod_revision: lock_revision,
                },
                Compare::ModRevisionEqual {
                    key: journal_key.clone(),
                    mod_revision: head_revision,
                },
            ],
            success: vec![TxnOp::Put {
                key: journal_key,
                value: token.as_bytes().to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        }))
    }

    /// Publish the identity only if the bound slot and its lease are still current.
    pub fn publish_root_journal(&mut self, publication: RootJournalPublication) -> Result<()> {
        let response =
            mvcc::execute_guarded_txn(&mut self.backend, &self.mvcc_budget, publication.0)?;
        if !response.succeeded {
            return Err(Error::CasConflict {
                resource: "root journal publication",
            });
        }
        Ok(())
    }

    /// Complete a run's single root slot and release its quota under its live fence.
    pub fn release_owned_root_slot(
        &mut self,
        run_id: &str,
        slot_id: &str,
        fence: &OwnerFence,
        op_id: &str,
    ) -> Result<()> {
        validate_key_segment("op_id", op_id)?;
        // A completion receipt belongs to the owner that retired the slot.
        // Another epoch cannot use the idempotency path to bypass its fence.
        let mut hash = Sha256::new();
        hash.update(b"afl/root-slot-completion@1\0");
        for part in [run_id, slot_id, op_id, &fence.owner_id] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        hash.update(fence.owner_epoch.to_be_bytes());
        hash.update(fence.generation.to_be_bytes());
        let scoped_op = af_contracts::hex::encode(&hash.finalize());
        self.retire_and_reduce_active_quota(
            0,
            run_id,
            1,
            &[slot_id],
            &scoped_op,
            false,
            Some(fence),
        )
    }

    /// Crash-recovery entry point: atomically fences out the prior owner (`epoch + 1`),
    /// verifies that all live receipt keys match the persisted window bitmap,
    /// and returns the new [`OwnerFence`] and [`SlotState`] for resumption.
    pub fn recover_slot(
        &mut self,
        run_id: &str,
        slot_id: &str,
        new_owner_id: impl Into<String>,
        new_lease_id: Option<u64>,
    ) -> Result<(OwnerFence, SlotState)> {
        self.takeover_slot(run_id, slot_id, new_owner_id, new_lease_id)
    }

    fn require_observed_revision(&self, revision: u64) -> Result<()> {
        if self.backend.mvcc_status()?.current_revision != revision {
            return Err(Error::CasConflict {
                resource: "receipt window observation",
            });
        }
        Ok(())
    }

    fn receipt_recovery_compares(
        &self,
        run_id: &str,
        slot_id: &str,
        slot: &SlotState,
        revision: u64,
    ) -> Result<Vec<Compare>> {
        let mut compares = self.validate_slot_receipts(run_id, slot_id, slot)?;
        if slot.batch.is_some() {
            compares.push(Compare::ClusterRevisionEqual { revision });
        }
        Ok(compares)
    }

    fn validate_slot_receipts(
        &self,
        run_id: &str,
        slot_id: &str,
        slot: &SlotState,
    ) -> Result<Vec<Compare>> {
        let Some(batch) = &slot.batch else {
            return Ok(vec![]);
        };
        let (key, claim, mod_revision) =
            self.read_active_batch_claim(run_id, &batch.id, slot_id)?;
        let guards = self.validate_live_receipts(run_id, batch, &claim)?;
        let mut compares = vec![Compare::ModRevisionEqual { key, mod_revision }];
        compares.extend(point_compares(&guards));
        Ok(compares)
    }

    fn check_receipt_capacity(
        &self,
        batch: &ForBatchSlotState,
        batch_idx: u64,
        claim: &ForBatchClaim,
    ) -> Result<()> {
        if self.backend.compares_exact_cluster_revision() {
            return Ok(());
        }
        // If no prefix can be drained yet, leave a credit for the batch that
        // can unblock it, even if later batches finish first.
        let reserve = batch.contiguous == batch.last_compacted
            && batch_idx != batch.contiguous
            && !claim.reserved_receipts.contains(&batch.contiguous);
        let occupied = claim.live_receipt_digests.len() + claim.reserved_receipts.len();
        if occupied >= MAX_POINT_GUARDED_RECEIPTS - usize::from(reserve) {
            return Err(Error::BatchReceiptBackpressure {
                batch_idx,
                contiguous: batch.contiguous,
            });
        }
        Ok(())
    }

    fn validate_live_receipts(
        &self,
        run_id: &str,
        batch: &ForBatchSlotState,
        claim: &ForBatchClaim,
    ) -> Result<BTreeMap<String, Option<u64>>> {
        let mut guards = BTreeMap::new();
        let point_guards = !self.backend.compares_exact_cluster_revision();
        let prefix = receipts_prefix(run_id, &batch.id)?;
        let invalid = |detail: &str| Error::CorruptState {
            key: prefix.clone(),
            detail: detail.to_owned(),
        };
        verify_batch_geometry(batch, claim, &prefix)?;
        let bitmap = batch.decode_bitmap(&prefix)?;
        let end = batch.window_end().min(batch.expected_total_batches());
        if batch.last_compacted > batch.contiguous || batch.contiguous > end {
            return Err(invalid("invalid receipt window cursors"));
        }

        let mut indices = self.receipt_indices(&prefix, batch.buf)?;
        let needs_cursor_credit = batch.contiguous == batch.last_compacted
            && batch.contiguous < end
            && !claim.reserved_receipts.contains(&batch.contiguous);
        if point_guards
            && indices.len() + claim.reserved_receipts.len()
                > MAX_POINT_GUARDED_RECEIPTS - usize::from(needs_cursor_credit)
        {
            return Err(invalid(
                "receipt window exceeds Etcd point comparison capacity",
            ));
        }
        if claim
            .reserved_receipts
            .iter()
            .any(|idx| *idx < batch.last_compacted || *idx >= end || indices.contains(idx))
        {
            return Err(invalid("invalid receipt dispatch reservation"));
        }
        for offset in 0..bitmap.len() * 8 {
            let idx = batch.last_compacted + offset as u64;
            let present = idx < end && indices.remove(&idx);
            if idx < batch.contiguous && !present {
                return Err(Error::MissingReceiptInSlice { batch_idx: idx });
            }
            if ForBatchSlotState::get_bit(&bitmap, offset) != present
                || claim.live_receipt_digests.contains_key(&idx) != present
            {
                return Err(invalid(
                    "receipt key, admission evidence and persisted window bitmap disagree",
                ));
            }
            if present {
                let key = receipt_key(run_id, &batch.id, idx)?;
                let entry = self
                    .backend
                    .get(&key)?
                    .ok_or(Error::MissingReceiptInSlice { batch_idx: idx })?;
                let receipt = decode_admitted_receipt(&key, &entry.value, idx, batch, claim)?;
                if point_guards {
                    guards.insert(key, Some(entry.mod_revision));
                }
                if !receipt.sub_receipts.is_empty() {
                    let (key, revision) = self.observe_sub_receipt_cas(&receipt)?;
                    if point_guards {
                        guards.insert(key, revision);
                    }
                }
            }
        }
        if !indices.is_empty()
            || claim
                .live_receipt_digests
                .keys()
                .any(|idx| *idx < batch.last_compacted || *idx >= end)
        {
            return Err(invalid(
                "receipt or admission evidence outside the active window",
            ));
        }
        Ok(guards)
    }

    fn observe_sub_receipt_cas(&self, receipt: &BatchReceipt) -> Result<(String, Option<u64>)> {
        let payload = merkle::encode_sub_receipts_cas(&receipt.sub_receipts)?;
        let cas = self.backend.get(&payload.key)?;
        if cas.as_ref().is_some_and(|cas| cas.value != payload.bytes) {
            return Err(Error::CorruptCasEntry {
                key: payload.key,
                detail: "stored CAS payload differs from admitted sub-receipts".into(),
            });
        }
        Ok((payload.key, cas.map(|entry| entry.mod_revision)))
    }
}

fn point_compares(guards: &BTreeMap<String, Option<u64>>) -> impl Iterator<Item = Compare> {
    guards.iter().map(|(key, revision)| match *revision {
        Some(mod_revision) => Compare::ModRevisionEqual {
            key: key.clone(),
            mod_revision,
        },
        None => Compare::CreateRevisionEqual {
            key: key.clone(),
            create_revision: 0,
        },
    })
}

fn verify_batch_geometry(
    batch: &ForBatchSlotState,
    claim: &ForBatchClaim,
    key: &str,
) -> Result<()> {
    if batch.buf != claim.buffer_batches
        || batch.batch_size != claim.batch_size
        || batch.total_shards != claim.total_shards
    {
        return Err(Error::CorruptState {
            key: key.to_owned(),
            detail: "receipt window geometry differs from admitted claim".into(),
        });
    }
    Ok(())
}

fn encode_batch_claim(claim: &ForBatchClaim) -> Result<Vec<u8>> {
    serde_json::to_vec(claim).map_err(|_| Error::Invalid("batch claim encoding"))
}

fn admitted_receipt_digest(contract_digest: &str, canonical_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"afl/admitted-batch-receipt@1");
    hasher.update(contract_digest.as_bytes());
    hasher.update(canonical_bytes);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

fn decode_admitted_receipt(
    key: &str,
    bytes: &[u8],
    batch_idx: u64,
    batch: &ForBatchSlotState,
    claim: &ForBatchClaim,
) -> Result<BatchReceipt> {
    let receipt = BatchReceipt::decode(key, bytes)?;
    let width = u64::from(batch.batch_size);
    let start = batch_idx * width;
    if receipt.batch_idx != batch_idx
        || receipt.shard_start != start
        || receipt.shard_end != (start + width).min(batch.total_shards)
        || claim.live_receipt_digests.get(&batch_idx)
            != Some(&admitted_receipt_digest(
                &claim.receipt_contract_digest,
                bytes,
            ))
        || (receipt.sub_receipts.is_empty()
            && receipt.aggregate_contract_digest.as_deref()
                != Some(claim.receipt_contract_digest.as_str()))
    {
        return Err(Error::CorruptState {
            key: key.to_owned(),
            detail: "stored receipt differs from admitted receipt content".into(),
        });
    }
    Ok(receipt)
}

fn verify_receipt_contract(claim: &ForBatchClaim, producer: &ForBatchProducer) -> Result<()> {
    if claim.receipt_contract_digest != producer.contract_digest() {
        return Err(Error::Invalid(
            "for_batch receipt contract differs from admitted inventory",
        ));
    }
    Ok(())
}

fn require_valid_lease(lease_id: Option<u64>) -> Result<u64> {
    match lease_id {
        Some(id) if id > 0 => Ok(id),
        Some(_) => Err(Error::InvalidLease("lease_id must be > 0")),
        None => Err(Error::InvalidLease(
            "slot ownership lock requires an active lease_id",
        )),
    }
}

fn verify_fence(slot: &SlotState, fence: &OwnerFence) -> Result<()> {
    if slot.owner != fence.owner_id
        || slot.epoch != fence.owner_epoch
        || slot.generation != fence.generation
    {
        return Err(Error::StaleOwnerFence {
            expected_owner: slot.owner.clone(),
            expected_epoch: slot.epoch,
            expected_gen: slot.generation,
            actual_owner: fence.owner_id.clone(),
            actual_epoch: fence.owner_epoch,
            actual_gen: fence.generation,
        });
    }
    Ok(())
}

fn reconcile_existing_receipt(
    slot: &SlotState,
    fence: &OwnerFence,
    incoming: &BatchReceipt,
    r_key: &str,
    existing_bytes: &[u8],
) -> Result<OwnerFence> {
    if slot.owner != fence.owner_id || slot.epoch != fence.owner_epoch {
        return Err(Error::StaleOwnerFence {
            expected_owner: slot.owner.clone(),
            expected_epoch: slot.epoch,
            expected_gen: slot.generation,
            actual_owner: fence.owner_id.clone(),
            actual_epoch: fence.owner_epoch,
            actual_gen: fence.generation,
        });
    }

    let existing = BatchReceipt::decode(r_key, existing_bytes)?;

    let is_current_fence = slot.generation == fence.generation;
    let is_immediate_retry = slot.generation == fence.next_gen()
        && existing.owner_epoch == incoming.owner_epoch
        && existing.generation == incoming.generation;

    if !is_current_fence && !is_immediate_retry {
        return Err(Error::StaleOwnerFence {
            expected_owner: slot.owner.clone(),
            expected_epoch: slot.epoch,
            expected_gen: slot.generation,
            actual_owner: fence.owner_id.clone(),
            actual_epoch: fence.owner_epoch,
            actual_gen: fence.generation,
        });
    }

    if existing.same_canonical_content(incoming) {
        Ok(slot.fence())
    } else {
        Err(Error::ConflictingReceipt {
            batch_idx: incoming.batch_idx,
            key: r_key.to_string(),
        })
    }
}

fn reconcile_completed_batch(
    slot: &SlotState,
    slot_id: &str,
    fence: &OwnerFence,
    existing: CompletedForBatchRecord,
) -> Result<(OwnerFence, CompletedForBatchRecord)> {
    if existing.slot_id != slot_id {
        return Err(Error::BatchClaimMismatch {
            for_batch_id: existing.for_batch_id,
            expected_slot_id: existing.slot_id,
            actual_slot_id: slot_id.to_string(),
        });
    }
    if slot.owner != fence.owner_id || slot.epoch != fence.owner_epoch {
        return Err(Error::StaleOwnerFence {
            expected_owner: slot.owner.clone(),
            expected_epoch: slot.epoch,
            expected_gen: slot.generation,
            actual_owner: fence.owner_id.clone(),
            actual_epoch: fence.owner_epoch,
            actual_gen: fence.generation,
        });
    }
    let is_current_fence = slot.generation == fence.generation;
    let is_immediate_retry = slot.generation == fence.next_gen()
        && existing.owner_epoch == fence.owner_epoch
        && existing.generation == fence.next_gen();
    if !is_current_fence && !is_immediate_retry {
        return Err(Error::StaleOwnerFence {
            expected_owner: slot.owner.clone(),
            expected_epoch: slot.epoch,
            expected_gen: slot.generation,
            actual_owner: fence.owner_id.clone(),
            actual_epoch: fence.owner_epoch,
            actual_gen: fence.generation,
        });
    }
    Ok((slot.fence(), existing))
}
