//! Stage 7A Cluster Etcd v2 slot coordinator protocol and state machine.
//!
//! Implements:
//! - `/af/v2/runs/<id>/header` root run headers (`<= 192 KiB`),
//! - `/af/v2/runs/<id>/slots/<slot_id>` fenced slot state (`< 1 KiB`),
//! - `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` window-anchored batch receipts
//!   with `sub_receipts[]` capped below 48 KiB and atomic `<= 64`-key cursor-folding Txns,
//! - `/af/v2/quotas/depth/<0..=4>` depth-partitioned slot quotas,
//! - Etcd v3 MVCC compaction and revision/storage headroom budget enforcement,
//! - Synchronous `EtcdBackend` abstraction with a deterministic fault-injecting `InMemoryEtcd`.

pub mod backend;
mod batch_producer;
pub mod coordinator;
pub mod merkle;
pub mod mvcc;
pub mod quota;
mod sub_receipt_wire;

pub use backend::{
    Compare, EtcdBackend, FaultKind, HttpEtcdConfig, HttpEtcdV3Backend, InMemoryEtcd,
    InMemoryEtcdConfig, KvEntry, MvccStatus, TxnOp, TxnRequest, TxnResponse,
};
pub use batch_producer::{AdmittedForBatch, AggregateBatchReceipt, ForBatchProducer, ShardOutcome};
pub use coordinator::{
    BatchClaimStatus, BatchReceipt, ClusterCoordinator, CompactionReport, CompletedForBatchRecord,
    ForBatchClaim, ForBatchConfig, ForBatchSlotState, LastCompactionRecord, OwnerFence,
    RootJournalPublication, RunRootHeader, RunSlotLedger, SlotLifecycle, SlotOwnershipLock,
    SlotState, SubReceipt, compute_batch_item_digest,
};
pub use merkle::{
    MERKLE_FANOUT, MerkleLeafEntry, MerkleNode, MerkleStreamStats, RoaringBitmap, decode_roaring32,
    empty_merkle_root, encode_roaring32, load_roaring_bitmap, load_sub_receipts,
    persist_roaring_bitmap, visit_leaves,
};
pub use mvcc::{
    MAX_SLOT_LOCK_KEY_BYTES, MAX_SLOT_LOCK_VALUE_BYTES, MVCC_LEASE_EXPIRY_OVERHEAD_BYTES,
    MVCC_OP_OVERHEAD_BYTES, MVCC_REVISION_OVERHEAD_ESTIMATE_BYTES, MvccBudget, MvccHeadroomReport,
    check_txn_headroom, estimate_txn_storage_bytes, execute_guarded_txn,
    execute_guarded_txn_bounded,
};
pub use quota::{
    DepthQuotaConfig, DepthQuotaState, DepthQuotaTier, QuotaOpKind, QuotaOpRecord, QuotaOpRequest,
};

/// Keyspace root for Cluster Etcd v2 run state.
pub const KEYSPACE_PREFIX: &str = "/af/v2/runs";
/// Keyspace root for depth-partitioned cluster slot quotas.
pub const QUOTA_PREFIX: &str = "/af/v2/quotas/depth";
/// Keyspace root for idempotent quota operation records.
pub const QUOTA_OPS_PREFIX: &str = "/af/v2/quota/ops";
/// Keyspace root for content-addressed 256-ary Merkle nodes.
pub const MERKLE_CAS_PREFIX: &str = "/af/v2/cas/merkle";
/// Keyspace root for content-addressed canonical `sub_receipts[]` payloads.
pub const SUB_RECEIPTS_CAS_PREFIX: &str = "/af/v2/cas/sub_receipts";
/// Keyspace root for content-addressed canonical Roaring32 bitmaps.
pub const BITMAP_CAS_PREFIX: &str = "/af/v2/cas/bitmap";
/// Keyspace root for content-addressed chunks of large Roaring32 bitmaps.
pub const BITMAP_CHUNK_CAS_PREFIX: &str = "/af/v2/cas/bitmap_chunk";
/// Monotonic persisted MVCC compaction watermark key.
pub const COMPACTION_WATERMARK_KEY: &str = "/af/v2/cluster/compaction_watermark";
/// Shared Etcd key used to serialize MVCC revision/storage headroom admission
/// atomically inside mutating transactions.
pub const MVCC_GUARD_KEY: &str = "/af/v2/cluster/mvcc_guard";

/// Maximum encoded byte length (strictly less than 1 KiB) for a slot value.
pub const MAX_SLOT_BYTES: usize = 1024;
/// Maximum encoded byte length (strictly below 48 KiB) for `sub_receipts[]`.
pub const MAX_SUB_RECEIPTS_BYTES: usize = 48 * 1024 - 1;
/// Maximum encoded byte length (192 KiB) for a run root header.
pub const MAX_ROOT_HEADER_BYTES: usize = 192 * 1024;
/// Maximum receipt keys folded and deleted inside one atomic Etcd Txn.
pub const MAX_COMPACT_SLICE_KEYS: usize = 64;
/// Etcd `--max-txn-ops` upper bound enforced on every Txn.
pub const MAX_TXN_OPS: usize = 128;
/// Default maximum encoded byte size (1 MiB) for a single atomic compaction Etcd Txn,
/// safely below Etcd's 1.5 MiB default `--max-request-bytes` limit.
pub const MAX_COMPACTION_TXN_BYTES: usize = 1_048_576;
/// Maximum `buffer_batches` window size (1024 bits = 128 B sliding bitmap).
pub const MAX_BUFFER_BATCHES: u16 = 1024;
/// Maximum `batch_size` for a receipt with bounded per-shard metadata.
pub const MAX_BATCH_SIZE: u32 = 256;
/// Maximum concurrent slot reservations per run.
pub const MAX_SLOTS_PER_RUN: u32 = 48;
/// Maximum recursive sub-run nesting depth (`0..=4`).
pub const MAX_SUBRUN_DEPTH: u8 = 4;
/// Maximum `total_shards` representable in a 0-based `Roaring32` bitmap (`0..=u32::MAX`).
pub const MAX_ROARING32_SHARDS: u64 = u32::MAX as u64 + 1;
/// Maximum byte length of a single Etcd cluster key segment / identifier (`run_id`,
/// `parent_run_id`, `slot_id`, `owner_id`, `op_id`, CAS digests).
///
/// Bounding `run_id`, `slot_id`, and `owner_id` statically bounds the maximum Etcd MVCC
/// storage impact of a concurrent slot-ownership lease expiry within
/// [`MVCC_LEASE_EXPIRY_OVERHEAD_BYTES`].
pub const MAX_CLUSTER_ID_LEN: usize = 128;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error(
        "key segment {segment:?} for {kind} contains disallowed characters, is empty, or exceeds {MAX_CLUSTER_ID_LEN} bytes"
    )]
    InvalidKeySegment { kind: &'static str, segment: String },
    #[error("depth {depth} exceeds maximum sub-run depth {MAX_SUBRUN_DEPTH}")]
    DepthOutOfRange { depth: u8 },
    #[error(
        "depth tier {depth} {pool} quota saturated: requested {requested}, available {available}, cap {cap}"
    )]
    DepthTierSaturated {
        depth: u8,
        pool: &'static str,
        requested: u32,
        available: u32,
        cap: u32,
    },
    #[error("slot value size {actual} bytes must be strictly less than {max} bytes (< 1 KiB)")]
    SlotTooLarge { actual: usize, max: usize },
    #[error("encoded sub_receipts size {actual} bytes exceeds maximum {max} bytes")]
    SubReceiptsTooLarge { actual: usize, max: usize },
    #[error("root header size {actual} bytes exceeds maximum {max} bytes (192 KiB)")]
    RootHeaderTooLarge { actual: usize, max: usize },
    #[error("txn operation count {actual} exceeds Etcd max-txn-ops {max}")]
    TxnTooManyOps { actual: usize, max: usize },
    #[error("txn request size {actual} bytes exceeds maximum {max} bytes")]
    TxnRequestTooLarge { actual: usize, max: usize },
    #[error(
        "MVCC headroom exhausted: remaining revisions {remaining_revisions} (need {required_revisions}), remaining bytes {remaining_bytes} (need {required_bytes})"
    )]
    MvccHeadroomExhausted {
        remaining_revisions: u64,
        required_revisions: u64,
        remaining_bytes: u64,
        required_bytes: u64,
    },
    #[error("invalid MVCC compaction target {target}: compacted={compacted}, current={current}")]
    InvalidCompactionTarget {
        target: u64,
        compacted: u64,
        current: u64,
    },
    #[error(
        "stale owner fence: expected owner={expected_owner:?} epoch={expected_epoch} gen={expected_gen}, got owner={actual_owner:?} epoch={actual_epoch} gen={actual_gen}"
    )]
    StaleOwnerFence {
        expected_owner: String,
        expected_epoch: u64,
        expected_gen: u64,
        actual_owner: String,
        actual_epoch: u64,
        actual_gen: u64,
    },
    #[error(
        "slot depth mismatch for run {run_id}: expected registered depth {expected_depth}, got {actual_depth}"
    )]
    SlotDepthMismatch {
        run_id: String,
        expected_depth: u8,
        actual_depth: u8,
    },
    #[error(
        "slot reservation exceeded for run {run_id}: active_slots={active_slots}, reserved_slots={reserved_slots}"
    )]
    SlotReservationExceeded {
        run_id: String,
        active_slots: u32,
        reserved_slots: u32,
    },
    #[error("slot {slot_id} already has an active for_batch window {for_batch_id}")]
    ActiveBatchExists {
        slot_id: String,
        for_batch_id: String,
    },
    #[error(
        "cannot close for_batch {for_batch_id}: uncompacted receipts remain (live={live_receipts}, last_compacted={last_compacted}, contiguous={contiguous})"
    )]
    UncompactedReceiptsRemain {
        for_batch_id: String,
        live_receipts: usize,
        last_compacted: u64,
        contiguous: u64,
    },
    #[error("conflicting receipt for batch {batch_idx} at {key}")]
    ConflictingReceipt { batch_idx: u64, key: String },
    #[error(
        "batch {batch_idx} shard/sub-receipt count {actual} exceeds configured batch_size {max}"
    )]
    BatchSizeExceeded {
        batch_idx: u64,
        actual: usize,
        max: u32,
    },
    #[error("CAS conflict on {resource}")]
    CasConflict { resource: &'static str },
    #[error("missing {resource}: {key}")]
    NotFound { resource: &'static str, key: String },
    #[error("already exists: {resource} ({key})")]
    AlreadyExists { resource: &'static str, key: String },
    #[error("batch {batch_idx} is outside active window [{window_start}, {window_end})")]
    BatchOutsideWindow {
        batch_idx: u64,
        window_start: u64,
        window_end: u64,
    },
    #[error("no Etcd receipt credit for batch {batch_idx}, next contiguous batch is {contiguous}")]
    BatchReceiptBackpressure { batch_idx: u64, contiguous: u64 },
    #[error("batch {batch_idx} has already been compacted (cursor={last_compacted_cursor})")]
    BatchAlreadyCompacted {
        batch_idx: u64,
        last_compacted_cursor: u64,
    },
    #[error("missing receipt for batch {batch_idx} during atomic compaction")]
    MissingReceiptInSlice { batch_idx: u64 },
    #[error("corrupted persisted state at {key}: {detail}")]
    CorruptState { key: String, detail: String },
    #[error("corrupt CAS entry at {key}: {detail}")]
    CorruptCasEntry { key: String, detail: String },
    #[error("invalid slot ownership lease: {0}")]
    InvalidLease(&'static str),
    #[error("backend fault: {0}")]
    BackendFault(FaultKind),
    #[error("backend transport error: {detail}")]
    BackendTransport { detail: String },
    #[error("invalid backend response from {endpoint}: {detail}")]
    InvalidBackendResponse {
        endpoint: &'static str,
        detail: String,
    },
    #[error("unknown or expired lease {lease_id}")]
    UnknownLease { lease_id: u64 },
    #[error(
        "cannot reduce active quota for run {run_id} below active slots: active_slots={active_slots}, remaining_quota={remaining_quota}"
    )]
    ActiveSlotsRemain {
        run_id: String,
        active_slots: u32,
        remaining_quota: u32,
    },
    #[error("conflicting idempotent quota operation {op_id}")]
    ConflictingQuotaOp { op_id: String },
    #[error(
        "depth tier {depth} persisted quota limits (active_cap={persisted_active_cap}, suspended_cap={persisted_suspended_cap}) do not match requested config (active_cap={requested_active_cap}, suspended_cap={requested_suspended_cap})"
    )]
    QuotaConfigMismatch {
        depth: u8,
        persisted_active_cap: u32,
        persisted_suspended_cap: u32,
        requested_active_cap: u32,
        requested_suspended_cap: u32,
    },
    #[error("for_batch {for_batch_id} is claimed by slot {expected_slot_id}, not {actual_slot_id}")]
    BatchClaimMismatch {
        for_batch_id: String,
        expected_slot_id: String,
        actual_slot_id: String,
    },
    #[error("slot {slot_id} for run {run_id} is not active (state={state:?})")]
    InvalidSlotState {
        run_id: String,
        slot_id: String,
        state: SlotLifecycle,
    },
    #[error("slot {slot_id} for run {run_id} is already owned by a live lease holder")]
    SlotAlreadyOwned { run_id: String, slot_id: String },
    #[error(
        "batch {batch_idx} is out of range for expected_total_batches {expected_total_batches}"
    )]
    BatchOutOfRange {
        batch_idx: u64,
        expected_total_batches: u64,
    },
    #[error(
        "batch {batch_idx} shard range [{actual_start}, {actual_end}) does not match expected [{expected_start}, {expected_end})"
    )]
    ShardRangeMismatch {
        batch_idx: u64,
        expected_start: u64,
        expected_end: u64,
        actual_start: u64,
        actual_end: u64,
    },
    #[error(
        "cannot complete for_batch {for_batch_id}: compacted {last_compacted} of {expected_total_batches} expected batches"
    )]
    IncompleteForBatch {
        for_batch_id: String,
        last_compacted: u64,
        expected_total_batches: u64,
    },
}

pub(crate) fn validate_key_segment(kind: &'static str, segment: &str) -> Result<()> {
    if segment.is_empty()
        || segment.len() > MAX_CLUSTER_ID_LEN
        || segment == "."
        || segment == ".."
        || !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(Error::InvalidKeySegment {
            kind,
            segment: segment.to_string(),
        });
    }
    Ok(())
}

/// Canonical Etcd v2 key for a run's root header: `/af/v2/runs/<run_id>/header`.
pub fn run_header_key(run_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/header"))
}

/// Canonical Etcd v2 key for a run's active slot ledger: `/af/v2/runs/<run_id>/slot_ledger`.
pub fn run_slot_ledger_key(run_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/slot_ledger"))
}

/// Canonical Etcd v2 key for durable slot state: `/af/v2/runs/<run_id>/slots/<slot_id>`.
pub fn slot_key(run_id: &str, slot_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    validate_key_segment("slot_id", slot_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/slots/{slot_id}"))
}

/// Canonical Etcd v2 key for a lease-attached slot ownership lock:
/// `/af/v2/runs/<run_id>/slot_locks/<slot_id>`.
pub fn slot_lock_key(run_id: &str, slot_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    validate_key_segment("slot_id", slot_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/slot_locks/{slot_id}"))
}

/// Canonical Etcd v2 prefix for all lease-attached slot ownership locks of a run:
/// `/af/v2/runs/<run_id>/slot_locks/`.
pub fn slot_locks_prefix(run_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/slot_locks/"))
}

/// Canonical Etcd v2 key for a content-addressed 256-ary Merkle node:
/// `/af/v2/cas/merkle/<digest>`.
pub fn merkle_cas_key(digest: &str) -> Result<String> {
    validate_key_segment("merkle_digest", digest)?;
    Ok(format!("{MERKLE_CAS_PREFIX}/{digest}"))
}

/// Canonical Etcd v2 key for a content-addressed `sub_receipts[]` payload:
/// `/af/v2/cas/sub_receipts/<digest>`.
pub fn sub_receipts_cas_key(digest: &str) -> Result<String> {
    validate_key_segment("sub_receipts_digest", digest)?;
    Ok(format!("{SUB_RECEIPTS_CAS_PREFIX}/{digest}"))
}

/// Canonical Etcd v2 key for a content-addressed Roaring32 bitmap:
/// `/af/v2/cas/bitmap/<digest>`.
pub fn bitmap_cas_key(digest: &str) -> Result<String> {
    validate_key_segment("bitmap_digest", digest)?;
    Ok(format!("{BITMAP_CAS_PREFIX}/{digest}"))
}

/// Canonical Etcd v2 key for a content-addressed Roaring32 bitmap chunk:
/// `/af/v2/cas/bitmap_chunk/<digest>`.
pub fn bitmap_chunk_cas_key(digest: &str) -> Result<String> {
    validate_key_segment("bitmap_chunk_digest", digest)?;
    Ok(format!("{BITMAP_CHUNK_CAS_PREFIX}/{digest}"))
}

/// Canonical Etcd v2 key for an idempotent quota mutation record:
/// `/af/v2/quota/ops/<op_id>`.
pub fn quota_op_key(op_id: &str) -> Result<String> {
    validate_key_segment("op_id", op_id)?;
    Ok(format!("{QUOTA_OPS_PREFIX}/{op_id}"))
}

/// Canonical Etcd v2 key for a run-scoped `for_batch` namespace claim:
/// `/af/v2/runs/<run_id>/batch_claims/<for_batch_id>`.
pub fn batch_claim_key(run_id: &str, for_batch_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    merkle::validate_identifier(for_batch_id, "for_batch_id")?;
    Ok(format!(
        "{KEYSPACE_PREFIX}/{run_id}/batch_claims/{for_batch_id}"
    ))
}

/// Canonical Etcd v2 key for a durable completed `for_batch` record:
/// `/af/v2/runs/<run_id>/completed_batches/<for_batch_id>`.
pub fn completed_batch_key(run_id: &str, for_batch_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    merkle::validate_identifier(for_batch_id, "for_batch_id")?;
    Ok(format!(
        "{KEYSPACE_PREFIX}/{run_id}/completed_batches/{for_batch_id}"
    ))
}

/// Canonical Etcd v2 key for a slot's durable last compaction slice record:
/// `/af/v2/runs/<run_id>/last_compaction/<slot_id>`.
pub fn last_compaction_key(run_id: &str, slot_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    validate_key_segment("slot_id", slot_id)?;
    Ok(format!(
        "{KEYSPACE_PREFIX}/{run_id}/last_compaction/{slot_id}"
    ))
}

/// Canonical Etcd v2 prefix for all slots of a run: `/af/v2/runs/<run_id>/slots/`.
pub fn slots_prefix(run_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    Ok(format!("{KEYSPACE_PREFIX}/{run_id}/slots/"))
}

/// Canonical Etcd v2 key for a batch receipt:
/// `/af/v2/runs/<run_id>/receipts/<for_batch_id>/<batch_idx>`.
pub fn receipt_key(run_id: &str, for_batch_id: &str, batch_idx: u64) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    merkle::validate_identifier(for_batch_id, "for_batch_id")?;
    Ok(format!(
        "{KEYSPACE_PREFIX}/{run_id}/receipts/{for_batch_id}/{batch_idx}"
    ))
}

/// Canonical Etcd v2 prefix for all active receipts of a `for_batch` loop:
/// `/af/v2/runs/<run_id>/receipts/<for_batch_id>/`.
pub fn receipts_prefix(run_id: &str, for_batch_id: &str) -> Result<String> {
    validate_key_segment("run_id", run_id)?;
    merkle::validate_identifier(for_batch_id, "for_batch_id")?;
    Ok(format!(
        "{KEYSPACE_PREFIX}/{run_id}/receipts/{for_batch_id}/"
    ))
}

/// Canonical Etcd v2 key for a depth-partitioned quota tier:
/// `/af/v2/quotas/depth/<depth>`.
pub fn depth_quota_key(depth: u8) -> Result<String> {
    if depth > MAX_SUBRUN_DEPTH {
        return Err(Error::DepthOutOfRange { depth });
    }
    Ok(format!("{QUOTA_PREFIX}/{depth}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_key_builders_and_validation() {
        assert_eq!(run_header_key("run-1").unwrap(), "/af/v2/runs/run-1/header");
        assert_eq!(
            slot_key("run-1", "slot-0").unwrap(),
            "/af/v2/runs/run-1/slots/slot-0"
        );
        assert_eq!(
            receipt_key("run-1", "fb_1", 42).unwrap(),
            "/af/v2/runs/run-1/receipts/fb_1/42"
        );
        assert_eq!(depth_quota_key(0).unwrap(), "/af/v2/quotas/depth/0");
        assert_eq!(depth_quota_key(4).unwrap(), "/af/v2/quotas/depth/4");

        assert!(matches!(
            depth_quota_key(5),
            Err(Error::DepthOutOfRange { depth: 5 })
        ));
        assert!(matches!(
            slot_key("bad/run", "slot-0"),
            Err(Error::InvalidKeySegment { kind: "run_id", .. })
        ));
        assert!(matches!(
            slot_key("run-1", ".."),
            Err(Error::InvalidKeySegment {
                kind: "slot_id",
                ..
            })
        ));
    }

    #[test]
    fn root_journal_rejects_a_prepared_publication_after_lease_revocation() {
        let mut coordinator = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
        coordinator.init_depth_quotas(&Default::default()).unwrap();
        let run =
            RunRootHeader::new("run", 0, None, format!("sha256:{}", "a".repeat(64)), 1).unwrap();
        coordinator.register_run(&run).unwrap();
        let lease = coordinator.backend_mut().grant_lease(30).unwrap();
        let fence = coordinator
            .acquire_slot("run", "root", "owner", 0, Some(lease))
            .unwrap();
        let stale = coordinator
            .prepare_root_journal("run", &fence, &"a".repeat(64))
            .unwrap();

        let competing_lease = coordinator.backend_mut().grant_lease(30).unwrap();
        assert!(
            coordinator
                .acquire_slot("run", "root", "successor", 0, Some(competing_lease))
                .is_err()
        );
        coordinator.backend_mut().revoke_lease(lease).unwrap();
        assert!(matches!(
            coordinator.publish_root_journal(stale),
            Err(Error::CasConflict {
                resource: "root journal publication"
            })
        ));
        assert_eq!(coordinator.root_journal_head("run").unwrap(), None);

        let successor = coordinator
            .acquire_slot("run", "root", "successor", 0, Some(competing_lease))
            .unwrap();
        let token = "b".repeat(64);
        let publication = coordinator
            .prepare_root_journal("run", &successor, &token)
            .unwrap();
        coordinator.publish_root_journal(publication).unwrap();
        assert_eq!(coordinator.root_journal_head("run").unwrap(), Some(token));
    }

    #[test]
    fn root_completion_replay_requires_the_owner_that_retired_the_slot() {
        let mut coordinator = ClusterCoordinator::new(InMemoryEtcd::default(), Default::default());
        coordinator.init_depth_quotas(&Default::default()).unwrap();
        let run =
            RunRootHeader::new("run", 0, None, format!("sha256:{}", "a".repeat(64)), 1).unwrap();
        coordinator.register_run(&run).unwrap();
        let old_lease = coordinator.backend_mut().grant_lease(30).unwrap();
        let old = coordinator
            .acquire_slot("run", "root", "old", 0, Some(old_lease))
            .unwrap();
        coordinator.backend_mut().revoke_lease(old_lease).unwrap();
        let new_lease = coordinator.backend_mut().grant_lease(30).unwrap();
        let new = coordinator
            .acquire_slot("run", "root", "new", 0, Some(new_lease))
            .unwrap();
        coordinator
            .release_owned_root_slot("run", "root", &new, "run-complete")
            .unwrap();
        let completed = coordinator.read_slot("run", "root").unwrap();
        assert!(
            coordinator
                .release_owned_root_slot("run", "root", &old, "run-complete")
                .is_err()
        );
        coordinator
            .release_owned_root_slot("run", "root", &new, "run-complete")
            .unwrap();
        assert_eq!(coordinator.read_slot("run", "root").unwrap(), completed);
    }

    #[test]
    fn backend_enforces_max_txn_ops_and_lease_revocation() {
        let mut etcd = InMemoryEtcd::default();
        let too_many_ops: Vec<TxnOp> = (0..=MAX_TXN_OPS)
            .map(|i| TxnOp::Delete {
                key: format!("/k/{i}"),
            })
            .collect();
        assert!(matches!(
            etcd.txn(TxnRequest {
                compares: vec![],
                success: too_many_ops,
                failure: vec![],
            }),
            Err(Error::TxnTooManyOps { .. })
        ));

        let lease = etcd.grant_lease(10).unwrap();
        let resp = etcd
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: "/af/v2/runs/r1/slots/s0".into(),
                    value: b"{}".to_vec(),
                    lease_id: Some(lease),
                }],
                failure: vec![],
            })
            .unwrap();
        assert!(resp.succeeded);
        assert!(etcd.get("/af/v2/runs/r1/slots/s0").unwrap().is_some());

        etcd.revoke_lease(lease).unwrap();
        assert!(etcd.get("/af/v2/runs/r1/slots/s0").unwrap().is_none());
    }

    #[test]
    fn persisted_shapes_reject_unknown_fields() {
        let bad_slot =
            r#"{"v":2,"owner":"w","epoch":1,"gen":1,"depth":0,"state":"active","extra":true}"#;
        assert!(serde_json::from_str::<SlotState>(bad_slot).is_err());

        let bad_header = r#"{"schema":"af/cluster-run-header@2","run_id":"r","depth":0,"parent_run_id":null,"pin_digest":"sha256:a","reserved_slots":1,"unknown":1}"#;
        assert!(serde_json::from_str::<RunRootHeader>(bad_header).is_err());

        let bad_budget = r#"{"min_revision_headroom":1,"min_storage_headroom_bytes":1,"compaction_trigger_lag":1,"retention_revisions":1,"extra":2}"#;
        assert!(serde_json::from_str::<MvccBudget>(bad_budget).is_err());
    }
}
