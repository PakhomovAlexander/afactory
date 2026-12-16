#[path = "../../../fixtures/afl-store/etcd_process.rs"]
mod etcd_process;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use afl_engine::approval::Bindable;
use afl_engine::cluster::{
    BatchReceipt, ClusterCoordinator, Compare, DepthQuotaConfig, DepthQuotaTier, Error,
    EtcdBackend, FaultKind, ForBatchConfig, ForBatchProducer, HttpEtcdConfig, InMemoryEtcd,
    InMemoryEtcdConfig, MAX_COMPACT_SLICE_KEYS, MAX_COMPACTION_TXN_BYTES, MAX_ROOT_HEADER_BYTES,
    MAX_SLOT_BYTES, MAX_SUB_RECEIPTS_BYTES, MvccBudget, OwnerFence, RunRootHeader, ShardOutcome,
    SlotLifecycle, SlotState, SubReceipt, TxnOp, TxnRequest, bitmap_cas_key,
    compute_batch_item_digest, decode_roaring32, encode_roaring32, merkle, quota, receipt_key,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

fn fixture_producer(config: ForBatchConfig) -> ForBatchProducer {
    let shard_ids = (0..config.total_shards)
        .map(|idx| match config.for_batch_id.as_str() {
            "fb-large-subs" => format!(
                "shard_{:03}_{:03}_{}",
                idx / 128,
                idx % 128,
                "a".repeat(270)
            ),
            "fb-tiny" => format!("shard_{idx:03}_{}", "b".repeat(120)),
            "fb-wire-boundary" => format!(
                "shard_{:03}_{:03}_{}",
                idx / 200,
                idx % 200,
                "x".repeat(142)
            ),
            "fb-lower-limit" => format!(
                "shard_{:03}_{:03}_{}",
                idx / 180,
                idx % 180,
                "y".repeat(170)
            ),
            "out_of_order" => format!("shard_{idx}_{}", "x".repeat(4096)),
            "fb-mixed" => format!("shard_{idx}"),
            _ => format!("shard-{idx}"),
        })
        .collect();
    let mut codes: Vec<_> = [
        "ERR_DLQ",
        "CONFLICT_ERR",
        "SCHEMA_ERR",
        "TIMEOUT",
        "E_BAD",
        "E_VALID",
        "E_BAD_ROW",
        "Quarantined",
        "ERR_HTTP_DLQ",
        "WHOLE_BATCH_ERR",
        "E_BATCH_DLQ",
        "ERR_RETRY",
        "SCHEMA_MISMATCH",
        "E_CAS_CHECK",
        "E_BITMAP_CAS",
        "E_CAS_RACE",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if config.for_batch_id == "fb-subs" {
        codes.extend((2..72).map(|idx| format!("ERR_{idx}")));
    }
    if matches!(
        config.for_batch_id.as_str(),
        "fb-large-subs" | "fb-tiny" | "fb-wire-boundary" | "fb-lower-limit"
    ) {
        codes.clear();
    }
    ForBatchProducer::from_config(config, shard_ids, codes).unwrap()
}

fn workspace_root() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn test_digest(label: &str) -> String {
    compute_batch_item_digest(label.as_bytes())
}

fn new_coordinator(
    etcd_cfg: InMemoryEtcdConfig,
    mvcc_budget: MvccBudget,
    quotas: DepthQuotaConfig,
) -> ClusterCoordinator<InMemoryEtcd> {
    let backend = InMemoryEtcd::new(etcd_cfg);
    let mut coord = ClusterCoordinator::new(backend, mvcc_budget);
    coord.init_depth_quotas(&quotas).unwrap();
    coord
}

fn acquire_test_slot<B: EtcdBackend>(
    coord: &mut ClusterCoordinator<B>,
    run_id: &str,
    slot_id: &str,
    owner_id: &str,
    depth: u8,
) -> afl_engine::cluster::Result<OwnerFence> {
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    coord.acquire_slot(run_id, slot_id, owner_id, depth, Some(lease))
}

fn make_dlq_subs_with_rows(
    shard_start: u64,
    shard_end: u64,
    total_rows: u64,
    error_code: &str,
) -> Vec<SubReceipt> {
    let count = shard_end.saturating_sub(shard_start).max(1);
    let base = total_rows / count;
    let rem = total_rows % count;
    (shard_start..shard_end)
        .enumerate()
        .map(|(i, idx)| SubReceipt {
            shard_idx: idx,
            shard_id: format!("shard-{idx}"),
            row_count: base + u64::from((i as u64) < rem),
            receipt_digest: compute_batch_item_digest(format!("dlq-shard:{idx}").as_bytes()),
            is_dlq: true,
            error_code: Some(error_code.to_string()),
        })
        .collect()
}

fn make_dlq_subs(shard_start: u64, shard_end: u64, error_code: &str) -> Vec<SubReceipt> {
    make_dlq_subs_with_rows(shard_start, shard_end, 10, error_code)
}

fn make_receipt(
    batch_idx: u64,
    fence: &afl_engine::cluster::OwnerFence,
    is_dlq: bool,
    sub_receipts: Vec<SubReceipt>,
) -> BatchReceipt {
    make_receipt_with_rows(batch_idx, 10, fence, is_dlq, sub_receipts)
}

fn make_receipt_with_rows(
    batch_idx: u64,
    row_count: u64,
    fence: &afl_engine::cluster::OwnerFence,
    is_dlq: bool,
    sub_receipts: Vec<SubReceipt>,
) -> BatchReceipt {
    let payload = format!("batch:{batch_idx}:dlq:{is_dlq}:rows:{row_count}");
    let digest = compute_batch_item_digest(payload.as_bytes());
    BatchReceipt::new(
        batch_idx,
        batch_idx * 4,
        batch_idx * 4 + 4,
        row_count,
        fence,
        digest,
        is_dlq,
        sub_receipts,
    )
}

fn aggregate_outcomes(count: usize, rows: u64) -> Vec<ShardOutcome> {
    let digest = test_digest("healthy-shard");
    (0..count)
        .map(|index| ShardOutcome {
            row_count: if index == 0 { rows } else { 0 },
            receipt_digest: digest.clone(),
            is_dlq: false,
            error_code: None,
        })
        .collect()
}

// Existing coordinator fixtures describe aggregate values directly. Mint those
// aggregates through the producer while keeping malformed ranges on the raw path.
trait FixtureReceiptSubmission {
    fn record_fixture_receipt(
        &mut self,
        run: &str,
        slot: &str,
        fence: &OwnerFence,
        receipt: &BatchReceipt,
        producer: &ForBatchProducer,
    ) -> afl_engine::cluster::Result<OwnerFence>;
}

impl<B: EtcdBackend> FixtureReceiptSubmission for ClusterCoordinator<B> {
    fn record_fixture_receipt(
        &mut self,
        run: &str,
        slot: &str,
        fence: &OwnerFence,
        receipt: &BatchReceipt,
        producer: &ForBatchProducer,
    ) -> afl_engine::cluster::Result<OwnerFence> {
        let count = receipt.shard_end.saturating_sub(receipt.shard_start);
        if receipt.sub_receipts.is_empty()
            && !receipt.is_dlq
            && (1..=256).contains(&count)
            && receipt.owner_epoch == fence.owner_epoch
            && receipt.generation == fence.next_gen()
            && let Ok((current, _)) = self.read_slot(run, slot)
            && let Ok(admitted) = producer.resume(self, run, slot, &current.fence())
            && let Ok(aggregate) = admitted.aggregate_receipt(
                receipt.batch_idx,
                fence,
                receipt.receipt_digest.clone(),
                aggregate_outcomes(count as usize, receipt.row_count),
            )
            && aggregate.as_receipt().shard_start == receipt.shard_start
            && aggregate.as_receipt().shard_end == receipt.shard_end
        {
            return self.record_aggregate_receipt(run, slot, fence, &aggregate, producer);
        }
        self.record_batch_receipt(run, slot, fence, receipt, producer)
    }
}

#[test]
fn slot_size_under_1kib_and_root_header_192kib_and_sub_receipts_below_48kib() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );

    // Root header <= 192 KiB succeeds, > 192 KiB fails closed.
    let mut header = RunRootHeader::new("run-root-ok", 0, None, test_digest("pin1"), 4).unwrap();
    header
        .metadata
        .insert("blob".into(), json!("x".repeat(180 * 1024)));
    assert!(header.encode_checked().unwrap().len() <= MAX_ROOT_HEADER_BYTES);
    coord.register_run(&header).unwrap();

    let mut oversized_header =
        RunRootHeader::new("run-root-too-big", 0, None, test_digest("pin2"), 4).unwrap();
    oversized_header
        .metadata
        .insert("blob".into(), json!("x".repeat(MAX_ROOT_HEADER_BYTES)));
    assert!(matches!(
        coord.register_run(&oversized_header),
        Err(Error::RootHeaderTooLarge { .. })
    ));

    // Slot value must stay strictly < 1 KiB even at max buffer_batches = 1024.
    let fence = acquire_test_slot(&mut coord, "run-root-ok", "slot-0", "worker-a", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-max".into(),
        buffer_batches: 1024,
        batch_size: 256,
        total_shards: 1024 * 256,
        initial_frontier_digest:
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
    });
    let fence = coord
        .init_for_batch("run-root-ok", "slot-0", &fence, &producer, None)
        .unwrap();
    let (slot, _) = coord.read_slot("run-root-ok", "slot-0").unwrap();
    assert!(slot.encode_checked().unwrap().len() < MAX_SLOT_BYTES);

    // Oversized slot (>= 1024 bytes) fails closed.
    let huge_slot = SlotState {
        v: 2,
        owner: "w".repeat(1024),
        epoch: 1,
        generation: 1,
        depth: 0,
        state: SlotLifecycle::Active,
        batch: None,
    };
    assert!(matches!(
        huge_slot.encode_checked(),
        Err(Error::SlotTooLarge { .. })
    ));

    // sub_receipts[] at or above 48 KiB fails closed.
    let oversized_subs: Vec<SubReceipt> = (0..128)
        .map(|i| SubReceipt {
            shard_idx: i as u64,
            shard_id: format!("shard-{i:04}-{}", "x".repeat(500)),
            row_count: 1,
            receipt_digest: format!("sha256:{i:064x}"),
            is_dlq: false,
            error_code: None,
        })
        .collect();
    assert!(matches!(
        merkle::encode_sub_receipts_cas(&oversized_subs),
        Err(Error::SubReceiptsTooLarge { .. })
    ));
    let oversized_receipt = BatchReceipt::new(
        0,
        0,
        128,
        128,
        &fence,
        compute_batch_item_digest(b"oversized-subs"),
        false,
        oversized_subs,
    );
    assert!(matches!(
        coord.record_fixture_receipt(
            "run-root-ok",
            "slot-0",
            &fence,
            &oversized_receipt,
            &producer
        ),
        Err(Error::SubReceiptsTooLarge { .. })
    ));
}

#[test]
fn depth_partitioned_quotas_isolate_saturated_tiers_and_support_suspend_resume() {
    let quotas = DepthQuotaConfig {
        tiers: [
            DepthQuotaTier {
                active_cap: 8,
                suspended_cap: 4,
            },
            DepthQuotaTier {
                active_cap: 6,
                suspended_cap: 6,
            },
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 4,
            },
            DepthQuotaTier {
                active_cap: 2,
                suspended_cap: 2,
            },
            DepthQuotaTier {
                active_cap: 2,
                suspended_cap: 2,
            },
        ],
    };
    let mut coord = new_coordinator(InMemoryEtcdConfig::default(), MvccBudget::default(), quotas);

    // Depth > 4 is rejected.
    assert!(matches!(
        RunRootHeader::new("run-d5", 5, Some("parent".into()), test_digest("p"), 1),
        Err(Error::DepthOutOfRange { depth: 5 })
    ));

    // Saturate depth 0 active quota (8 / 8).
    let r0 = RunRootHeader::new("run-d0-a", 0, None, test_digest("p0"), 8).unwrap();
    coord.register_run(&r0).unwrap();

    // Another depth-0 run fails closed with DepthTierSaturated.
    let r0_extra = RunRootHeader::new("run-d0-b", 0, None, test_digest("p0b"), 1).unwrap();
    assert!(matches!(
        coord.register_run(&r0_extra),
        Err(Error::DepthTierSaturated {
            depth: 0,
            pool: "active",
            ..
        })
    ));

    // Depth 1..=4 remain completely unaffected by saturated depth 0!
    for depth in 1..=4u8 {
        let child = RunRootHeader::new(
            format!("run-d{depth}"),
            depth,
            Some("run-d0-a".into()),
            test_digest(&format!("p{depth}")),
            2,
        )
        .unwrap();
        coord.register_run(&child).unwrap();
    }

    // Suspending 4 slots at depth 0 frees active capacity while reserving return capacity.
    coord
        .suspend_run_slots(0, "run-d0-a", 4, &[], "op-sus-1")
        .unwrap();
    let (tier0, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(tier0.active_used(), 4);
    assert_eq!(tier0.suspended_used(), 4);

    // Suspended cap (4) is now saturated.
    assert!(matches!(
        coord.suspend_run_slots(0, "run-d0-a", 1, &[], "op-sus-sat"),
        Err(Error::DepthTierSaturated {
            depth: 0,
            pool: "suspended",
            ..
        })
    ));

    // Now depth 0 can admit another 4-slot run, then release and resume.
    let r0_c = RunRootHeader::new("run-d0-c", 0, None, test_digest("p0c"), 4).unwrap();
    coord.register_run(&r0_c).unwrap();
    coord
        .release_run_slots(0, "run-d0-c", 4, &[], "op-rel-1")
        .unwrap();
    coord
        .resume_run_slots(0, "run-d0-a", 4, "op-res-1")
        .unwrap();

    let (tier0, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(tier0.active_used(), 8);
    assert_eq!(tier0.suspended_used(), 0);
}

fn register_test_run<B: EtcdBackend>(
    coord: &mut ClusterCoordinator<B>,
    run_id: &str,
    depth: u8,
    reserved_slots: u32,
) {
    let header = RunRootHeader::new(
        run_id,
        depth,
        None,
        test_digest(&format!("pin-{run_id}")),
        reserved_slots,
    )
    .unwrap();
    coord.register_run(&header).unwrap();
}

#[test]
fn stale_owner_fencing_blocks_writes_and_compaction_after_takeover() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-fence", 0, 2);
    let lease_a = coord.backend_mut().grant_lease(30).unwrap();
    let lease_b = coord.backend_mut().grant_lease(30).unwrap();

    let fence_a = coord
        .acquire_slot("run-fence", "slot-1", "owner-a", 0, Some(lease_a))
        .unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-1".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let fence_a = coord
        .init_for_batch("run-fence", "slot-1", &fence_a, &producer, Some(lease_a))
        .unwrap();

    // Owner A writes batch 0 cleanly.
    let r0 = make_receipt(0, &fence_a, false, vec![]);
    let fence_a = coord
        .record_fixture_receipt("run-fence", "slot-1", &fence_a, &r0, &producer)
        .unwrap();

    // While Owner A's lease is live, Owner B CANNOT take over the slot!
    assert!(matches!(
        coord.takeover_slot("run-fence", "slot-1", "owner-b", Some(lease_b)),
        Err(Error::SlotAlreadyOwned { .. })
    ));

    // Once Owner A's lease expires/is revoked, Owner B takes over the slot (epoch 1 -> 2).
    coord.backend_mut().revoke_lease(lease_a).unwrap();
    let (fence_b, recovered_slot) = coord
        .takeover_slot("run-fence", "slot-1", "owner-b", Some(lease_b))
        .unwrap();
    assert_eq!(fence_b.owner_epoch, 2);
    assert_eq!(fence_b.generation, 1);
    assert_eq!(recovered_slot.batch.as_ref().unwrap().contiguous, 1);

    // Stale Owner A cannot record a receipt OR compact!
    let stale_r1 = make_receipt(1, &fence_a, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-fence", "slot-1", &fence_a, &stale_r1, &producer),
        Err(Error::StaleOwnerFence {
            expected_epoch: 2,
            actual_epoch: 1,
            ..
        })
    ));
    assert!(matches!(
        coord.compact_for_batch_slice("run-fence", "slot-1", &fence_a, Some(lease_a)),
        Err(Error::StaleOwnerFence {
            expected_epoch: 2,
            actual_epoch: 1,
            ..
        })
    ));

    // Owner B succeeds and compacts batch 0.
    let (fence_b, report) = coord
        .compact_for_batch_slice("run-fence", "slot-1", &fence_b, Some(lease_b))
        .unwrap()
        .unwrap();
    assert_eq!(report.compacted_start, 0);
    assert_eq!(report.compacted_end, 1);
    assert_eq!(report.keys_deleted, 1);
    assert_eq!(coord.live_receipt_count("run-fence", "fb-1").unwrap(), 0);
    assert_eq!(fence_b.generation, 2);
}

#[test]
fn atomic_cursor_folding_slices_64_keys_and_enforces_window_anchor() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-fold", 0, 2);
    let mut fence = acquire_test_slot(&mut coord, "run-fold", "slot-0", "owner-1", 0).unwrap();
    let buffer_batches: u16 = 256;
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "etl-main".into(),
        buffer_batches,
        batch_size: 4,
        total_shards: 406 * 4,
        initial_frontier_digest: test_digest("genesis"),
    });
    fence = coord
        .init_for_batch("run-fold", "slot-0", &fence, &producer, None)
        .unwrap();

    // Batch >= last_compacted + buffer_batches (256) is refused by window anchor.
    let outside = make_receipt(256, &fence, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-fold", "slot-0", &fence, &outside, &producer),
        Err(Error::BatchOutsideWindow {
            batch_idx: 256,
            window_start: 0,
            window_end: 256,
        })
    ));

    // Record out-of-order batches 1..150 first (batch 0 is a straggler).
    for idx in 1..150u64 {
        let is_dlq = idx % 50 == 0;
        let subs = if is_dlq {
            make_dlq_subs(idx * 4, idx * 4 + 4, "ERR_DLQ")
        } else {
            vec![]
        };
        let receipt = make_receipt(idx, &fence, is_dlq, subs);
        fence = coord
            .record_fixture_receipt("run-fold", "slot-0", &fence, &receipt, &producer)
            .unwrap();
    }
    let (slot, _) = coord.read_slot("run-fold", "slot-0").unwrap();
    assert_eq!(slot.batch.as_ref().unwrap().contiguous, 0);
    assert_eq!(slot.batch.as_ref().unwrap().last_compacted, 0);
    assert_eq!(
        coord.live_receipt_count("run-fold", "etl-main").unwrap(),
        149
    );

    // Straggler batch 0 arrives -> contiguous jumps from 0 to 150.
    let r0 = make_receipt(0, &fence, false, vec![]);
    fence = coord
        .record_fixture_receipt("run-fold", "slot-0", &fence, &r0, &producer)
        .unwrap();
    let (slot, _) = coord.read_slot("run-fold", "slot-0").unwrap();
    assert_eq!(slot.batch.as_ref().unwrap().contiguous, 150);
    assert_eq!(
        coord.live_receipt_count("run-fold", "etl-main").unwrap(),
        150
    );

    // Drain all 150 contiguous batches -> 3 atomic Txns: 64 + 64 + 22.
    let (fence, reports) = coord
        .compact_all_contiguous("run-fold", "slot-0", &fence, None)
        .unwrap();
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[0].keys_deleted, MAX_COMPACT_SLICE_KEYS);
    assert_eq!(reports[0].compacted_start, 0);
    assert_eq!(reports[0].compacted_end, 64);
    assert_eq!(reports[1].keys_deleted, MAX_COMPACT_SLICE_KEYS);
    assert_eq!(reports[1].compacted_start, 64);
    assert_eq!(reports[1].compacted_end, 128);
    assert_eq!(reports[2].keys_deleted, 22);
    assert_eq!(reports[2].compacted_start, 128);
    assert_eq!(reports[2].compacted_end, 150);

    // Live receipt keys are now 0, and window slid to [150, 406).
    assert_eq!(coord.live_receipt_count("run-fold", "etl-main").unwrap(), 0);
    let (slot, _) = coord.read_slot("run-fold", "slot-0").unwrap();
    let batch = slot.batch.as_ref().unwrap();
    assert_eq!(batch.last_compacted, 150);
    assert_eq!(batch.contiguous, 150);
    assert_eq!(batch.dlq_count, 8); // idx 50 (4 shards) and idx 100 (4 shards)

    // Already compacted batch 149 is refused; batch 256 is now inside [150, 406).
    let old = make_receipt(149, &fence, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-fold", "slot-0", &fence, &old, &producer),
        Err(Error::BatchAlreadyCompacted {
            batch_idx: 149,
            last_compacted_cursor: 150,
        })
    ));
    let newly_admitted = make_receipt(256, &fence, false, vec![]);
    let _ = coord
        .record_fixture_receipt("run-fold", "slot-0", &fence, &newly_admitted, &producer)
        .unwrap();
    assert!(
        coord.live_receipt_count("run-fold", "etl-main").unwrap() <= usize::from(buffer_batches)
    );
}

#[test]
fn mvcc_headroom_refusal_and_compaction_recovery() {
    let etcd_cfg = InMemoryEtcdConfig {
        max_uncompacted_revisions: 20,
        db_quota_bytes: 2 * 1024 * 1024,
        revision_overhead_bytes: 128,
    };
    let budget = MvccBudget {
        min_revision_headroom: 5,
        min_storage_headroom_bytes: 1024,
        compaction_trigger_lag: 10,
        retention_revisions: 2,
    };
    let mut coord = new_coordinator(etcd_cfg, budget, DepthQuotaConfig::default());
    register_test_run(&mut coord, "run-mvcc", 0, 2);

    let mut fence = acquire_test_slot(&mut coord, "run-mvcc", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-mvcc".into(),
        buffer_batches: 32,
        batch_size: 4,
        total_shards: 128,
        initial_frontier_digest: test_digest("mvcc"),
    });
    fence = coord
        .init_for_batch("run-mvcc", "slot-0", &fence, &producer, None)
        .unwrap();

    // Advance revisions until MVCC headroom refuses further writes.
    let mut next_idx = 0u64;
    let mut refused = false;
    for _ in 0..25 {
        let receipt = make_receipt(next_idx, &fence, false, vec![]);
        match coord.record_fixture_receipt("run-mvcc", "slot-0", &fence, &receipt, &producer) {
            Ok(updated) => {
                fence = updated;
                next_idx += 1;
            }
            Err(Error::MvccHeadroomExhausted { .. }) => {
                refused = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(refused, "expected MVCC revision headroom refusal");

    // Compacting MVCC reclaims revision headroom so writes succeed again.
    let compacted = coord
        .maybe_compact_mvcc()
        .unwrap()
        .expect("compaction should trigger");
    assert!(compacted.compacted_revision > 0);

    let receipt = make_receipt(next_idx, &fence, false, vec![]);
    let _ = coord
        .record_fixture_receipt("run-mvcc", "slot-0", &fence, &receipt, &producer)
        .unwrap();

    // Invalid compaction target fails closed.
    let cur = coord.backend().mvcc_status().unwrap().current_revision;
    assert!(matches!(
        coord.backend_mut().compact(cur + 10),
        Err(Error::InvalidCompactionTarget { .. })
    ));
}

#[test]
fn fault_injection_mid_drain_crash_and_timeout_after_commit_recover_deterministically() {
    // First compute the expected crash-free final frontier for 140 batches.
    let expected_frontier = {
        let mut ref_coord = new_coordinator(
            InMemoryEtcdConfig::default(),
            MvccBudget::default(),
            DepthQuotaConfig::default(),
        );
        register_test_run(&mut ref_coord, "run-crash", 0, 2);
        let mut fence =
            acquire_test_slot(&mut ref_coord, "run-crash", "slot-0", "owner-ref", 0).unwrap();
        let producer = fixture_producer(ForBatchConfig {
            for_batch_id: "fb-crash".into(),
            buffer_batches: 256,
            batch_size: 4,
            total_shards: 140 * 4,
            initial_frontier_digest: test_digest("start"),
        });
        fence = ref_coord
            .init_for_batch("run-crash", "slot-0", &fence, &producer, None)
            .unwrap();
        for idx in 0..140u64 {
            let r = make_receipt(idx, &fence, false, vec![]);
            fence = ref_coord
                .record_fixture_receipt("run-crash", "slot-0", &fence, &r, &producer)
                .unwrap();
        }
        let (_fence, reports) = ref_coord
            .compact_all_contiguous("run-crash", "slot-0", &fence, None)
            .unwrap();
        reports.last().unwrap().new_frontier.clone()
    };

    // Now run with faults:
    // Slice 1 (0..64): TimeoutAfterCommit (committed on Etcd, client crashed/timed out!)
    // Recovery owner takes over, sees cursor == 64 and 76 live keys, then
    // Slice 2 (64..128): FailBeforeCommit (no mutation on Etcd),
    // Recovery owner 3 takes over, finishes slices 2 and 3 cleanly.
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-crash", 0, 2);
    let lease1 = coord.backend_mut().grant_lease(30).unwrap();
    let mut fence = coord
        .acquire_slot("run-crash", "slot-0", "owner-1", 0, Some(lease1))
        .unwrap();
    let other_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-crash".into(),
        buffer_batches: 256,
        batch_size: 4,
        total_shards: 140 * 4,
        initial_frontier_digest: test_digest("start"),
    });
    fence = coord
        .init_for_batch("run-crash", "slot-0", &fence, &other_producer, Some(lease1))
        .unwrap();
    for idx in 0..140u64 {
        let r = make_receipt(idx, &fence, false, vec![]);
        fence = coord
            .record_fixture_receipt("run-crash", "slot-0", &fence, &r, &other_producer)
            .unwrap();
    }

    // Inject TimeoutAfterCommit on the first compaction Txn.
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.compact_all_contiguous("run-crash", "slot-0", &fence, Some(lease1)),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Simulate process crash & lease expiry: revoke lease1, drop coordinator, start fresh coordinator.
    coord.backend_mut().revoke_lease(lease1).unwrap();
    let backend = coord.into_backend();
    let mut recovered = ClusterCoordinator::new(backend, MvccBudget::default());
    let lease2 = recovered.backend_mut().grant_lease(30).unwrap();
    let (fence2, slot2) = recovered
        .recover_slot("run-crash", "slot-0", "owner-2", Some(lease2))
        .unwrap();
    assert_eq!(fence2.owner_epoch, 2);
    assert_eq!(slot2.batch.as_ref().unwrap().last_compacted, 64);
    assert_eq!(
        recovered
            .live_receipt_count("run-crash", "fb-crash")
            .unwrap(),
        76
    );

    // Inject FailBeforeCommit on slice 2 (64..128).
    recovered
        .backend_mut()
        .inject_next_txn_fault(FaultKind::FailBeforeCommit);
    assert!(matches!(
        recovered.compact_all_contiguous("run-crash", "slot-0", &fence2, Some(lease2)),
        Err(Error::BackendFault(FaultKind::FailBeforeCommit))
    ));

    // Third owner recovers cleanly after lease2 expires and completes draining 64..128 and 128..140.
    recovered.backend_mut().revoke_lease(lease2).unwrap();
    let backend = recovered.into_backend();
    let mut recovered2 = ClusterCoordinator::new(backend, MvccBudget::default());
    let lease3 = recovered2.backend_mut().grant_lease(30).unwrap();
    let (fence3, slot3) = recovered2
        .recover_slot("run-crash", "slot-0", "owner-3", Some(lease3))
        .unwrap();
    assert_eq!(fence3.owner_epoch, 3);
    assert_eq!(slot3.batch.as_ref().unwrap().last_compacted, 64);

    let (_fence3, reports) = recovered2
        .compact_all_contiguous("run-crash", "slot-0", &fence3, None)
        .unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].compacted_start, 64);
    assert_eq!(reports[0].compacted_end, 128);
    assert_eq!(reports[1].compacted_start, 128);
    assert_eq!(reports[1].compacted_end, 140);
    assert_eq!(
        recovered2
            .live_receipt_count("run-crash", "fb-crash")
            .unwrap(),
        0
    );

    // Exact deterministic frontier digest parity with crash-free execution!
    assert_eq!(reports.last().unwrap().new_frontier, expected_frontier);
}

#[test]
fn afl_crates_remain_free_of_af_telemetry_manifest_dependency() {
    let root = workspace_root();
    for crate_name in [
        "afl-engine",
        "afl-ir",
        "afl-lang",
        "afl-sim",
        "af-connector",
    ] {
        let manifest =
            std::fs::read_to_string(root.join("crates").join(crate_name).join("Cargo.toml"))
                .unwrap_or_else(|e| panic!("failed to read {crate_name}/Cargo.toml: {e}"));
        assert!(
            !manifest.contains("af-telemetry"),
            "{crate_name}/Cargo.toml must not depend on af-telemetry"
        );
    }
}

#[test]
fn slot_acquisition_enforces_run_registration_depth_and_reservation_cap() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );

    // Unregistered run is rejected.
    assert!(matches!(
        acquire_test_slot(&mut coord, "unregistered-run", "slot-0", "owner-a", 0),
        Err(Error::NotFound {
            resource: "run root header",
            ..
        })
    ));

    // Register depth-1 run with reserved_slots = 2.
    let header = RunRootHeader::new(
        "run-d1",
        1,
        Some("parent-run".into()),
        test_digest("pin-d1"),
        2,
    )
    .unwrap();
    coord.register_run(&header).unwrap();

    // Wrong depth is rejected.
    assert!(matches!(
        acquire_test_slot(&mut coord, "run-d1", "slot-0", "owner-a", 0),
        Err(Error::SlotDepthMismatch {
            expected_depth: 1,
            actual_depth: 0,
            ..
        })
    ));

    // Acquiring up to reserved_slots (2) succeeds.
    acquire_test_slot(&mut coord, "run-d1", "slot-0", "owner-a", 1).unwrap();
    acquire_test_slot(&mut coord, "run-d1", "slot-1", "owner-b", 1).unwrap();

    // Third slot exceeds reserved_slots and fails closed.
    assert!(matches!(
        acquire_test_slot(&mut coord, "run-d1", "slot-2", "owner-c", 1),
        Err(Error::SlotReservationExceeded {
            active_slots: 2,
            reserved_slots: 2,
            ..
        })
    ));

    // Suspending active quota slots reduces effective capacity for new acquisitions.
    let header2 = RunRootHeader::new("run-d0-sus", 0, None, test_digest("pin-sus"), 2).unwrap();
    coord.register_run(&header2).unwrap();
    acquire_test_slot(&mut coord, "run-d0-sus", "slot-0", "owner-a", 0).unwrap();
    coord
        .suspend_run_slots(0, "run-d0-sus", 1, &[], "op-d0-sus-1")
        .unwrap();
    assert!(matches!(
        acquire_test_slot(&mut coord, "run-d0-sus", "slot-1", "owner-b", 0),
        Err(Error::SlotReservationExceeded {
            active_slots: 1,
            reserved_slots: 1,
            ..
        })
    ));
}

#[test]
fn lease_expiry_preserves_durable_slot_state_and_fences_owner_id() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-lease", 0, 1);

    let lease_a = coord.backend_mut().grant_lease(10).unwrap();
    let fence_a = coord
        .acquire_slot("run-lease", "slot-0", "owner-a", 0, Some(lease_a))
        .unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-lease".into(),
        buffer_batches: 1024,
        batch_size: 4,
        total_shards: 4096,
        initial_frontier_digest: test_digest("init"),
    });
    let fence_a = coord
        .init_for_batch("run-lease", "slot-0", &fence_a, &producer, Some(lease_a))
        .unwrap();

    // Record batch 0, compact it, and record batch 1.
    let r0 = make_receipt(0, &fence_a, false, vec![]);
    let fence_a = coord
        .record_fixture_receipt("run-lease", "slot-0", &fence_a, &r0, &producer)
        .unwrap();
    let (fence_a, rep0) = coord
        .compact_for_batch_slice("run-lease", "slot-0", &fence_a, Some(lease_a))
        .unwrap()
        .unwrap();
    let r1 = make_receipt(1, &fence_a, false, vec![]);
    let fence_a = coord
        .record_fixture_receipt("run-lease", "slot-0", &fence_a, &r1, &producer)
        .unwrap();

    // Forged fence with wrong owner_id but matching (epoch, gen) is rejected.
    let forged_fence = OwnerFence {
        owner_id: "impostor".into(),
        owner_epoch: fence_a.owner_epoch,
        generation: fence_a.generation,
    };
    let forged_r2 = make_receipt(2, &forged_fence, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-lease", "slot-0", &forged_fence, &forged_r2, &producer),
        Err(Error::StaleOwnerFence { .. })
    ));

    // Revoke owner-a's lease (simulating TTL expiry).
    coord.backend_mut().revoke_lease(lease_a).unwrap();

    // Durable slot state MUST still exist intact with progress and < 1 KiB!
    let (durable_slot, _) = coord.read_slot("run-lease", "slot-0").unwrap();
    assert!(durable_slot.encode_checked().unwrap().len() < MAX_SLOT_BYTES);
    assert_eq!(durable_slot.epoch, 1);
    let durable_batch = durable_slot.batch.as_ref().unwrap();
    assert_eq!(durable_batch.last_compacted, 1);
    assert_eq!(durable_batch.contiguous, 2);
    assert_eq!(durable_batch.batch_size, 4);
    assert_eq!(durable_batch.frontier, rep0.new_frontier);

    // Owner A can no longer mutate after its lease expired.
    let expired_r2 = make_receipt(2, &fence_a, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-lease", "slot-0", &fence_a, &expired_r2, &producer),
        Err(Error::StaleOwnerFence { .. })
    ));

    // Reacquiring via acquire_slot after lease expiry advances monotonic epoch (1 -> 2)
    // instead of recreating epoch 1 / gen 1, and preserves durable progress.
    let lease_b = coord.backend_mut().grant_lease(10).unwrap();
    let fence_b = coord
        .acquire_slot("run-lease", "slot-0", "owner-b", 0, Some(lease_b))
        .unwrap();
    assert_eq!(fence_b.owner_id, "owner-b");
    assert_eq!(fence_b.owner_epoch, 2);
    assert_eq!(fence_b.generation, 1);

    let (slot_b, _) = coord.read_slot("run-lease", "slot-0").unwrap();
    assert_eq!(slot_b.batch.as_ref().unwrap().last_compacted, 1);
    assert_eq!(slot_b.batch.as_ref().unwrap().contiguous, 2);

    // Revoke lease_b and verify recover_slot also advances epoch (2 -> 3) cleanly.
    coord.backend_mut().revoke_lease(lease_b).unwrap();
    let lease_c = coord.backend_mut().grant_lease(10).unwrap();
    let (fence_c, slot_c) = coord
        .recover_slot("run-lease", "slot-0", "owner-c", Some(lease_c))
        .unwrap();
    assert_eq!(fence_c.owner_id, "owner-c");
    assert_eq!(fence_c.owner_epoch, 3);
    assert_eq!(fence_c.generation, 1);
    assert_eq!(slot_c.batch.as_ref().unwrap().last_compacted, 1);
    assert_eq!(slot_c.batch.as_ref().unwrap().contiguous, 2);
}

#[test]
fn for_batch_rejects_reinit_until_explicit_completion_verifies_zero_live_receipts() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-reinit", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-reinit", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-1".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 12,
        initial_frontier_digest: test_digest("init1"),
    });
    let fence = coord
        .init_for_batch("run-reinit", "slot-0", &fence, &producer, None)
        .unwrap();

    // Record batch 0.
    let r0 = make_receipt(0, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-reinit", "slot-0", &fence, &r0, &producer)
        .unwrap();

    // Reinitializing while fb-1 is active is rejected.
    assert!(matches!(
        coord.init_for_batch(
            "run-reinit",
            "slot-0",
            &fence,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-2".into(),
                buffer_batches: 16,
                batch_size: 4,
                total_shards: 12,
                initial_frontier_digest: test_digest("init2"),
            }),
            None,
        ),
        Err(Error::ActiveBatchExists { .. })
    ));

    // Completing while receipt 0 is uncompacted is rejected.
    assert!(matches!(
        coord.complete_for_batch("run-reinit", "slot-0", "fb-1", &fence, None),
        Err(Error::UncompactedReceiptsRemain {
            live_receipts: 1,
            ..
        })
    ));

    // Compact batch 0, then record out-of-order batch 2 (gap at 1).
    let (fence, _) = coord
        .compact_for_batch_slice("run-reinit", "slot-0", &fence, None)
        .unwrap()
        .unwrap();
    let r2 = make_receipt(2, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-reinit", "slot-0", &fence, &r2, &producer)
        .unwrap();

    // Out-of-order uncompacted receipt 2 still blocks completion!
    assert!(matches!(
        coord.complete_for_batch("run-reinit", "slot-0", "fb-1", &fence, None),
        Err(Error::UncompactedReceiptsRemain {
            live_receipts: 1,
            ..
        })
    ));

    // Fill gap at 1 and compact 1..3 -> now 0 live receipts.
    let r1 = make_receipt(1, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-reinit", "slot-0", &fence, &r1, &producer)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous("run-reinit", "slot-0", &fence, None)
        .unwrap();
    assert_eq!(coord.live_receipt_count("run-reinit", "fb-1").unwrap(), 0);

    // Explicit completion succeeds and returns durable completion record.
    let (fence, completed) = coord
        .complete_for_batch("run-reinit", "slot-0", "fb-1", &fence, None)
        .unwrap();
    assert_eq!(completed.for_batch_id, "fb-1");
    assert_eq!(completed.last_compacted_cursor, 3);
    assert_eq!(completed.total_rows, 30);

    // Now initializing fb-2 on the same slot succeeds cleanly.
    let _fence = coord
        .init_for_batch(
            "run-reinit",
            "slot-0",
            &fence,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-2".into(),
                buffer_batches: 16,
                batch_size: 4,
                total_shards: 12,
                initial_frontier_digest: test_digest("init2"),
            }),
            None,
        )
        .unwrap();
}

#[test]
fn committed_batch_receipt_rejects_conflict_and_reconciles_identical_retry() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-immut", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-immut", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-immut".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-immut", "slot-0", &fence, &producer, None)
        .unwrap();

    // Commit batch 0.
    let r0 = make_receipt(0, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-immut", "slot-0", &fence, &r0, &producer)
        .unwrap();

    // Conflicting receipt for batch 0 is rejected (cannot overwrite).
    let conflicting_r0 = BatchReceipt::new(
        0,
        0,
        4,
        10,
        &fence,
        compute_batch_item_digest(b"conflicting-payload"),
        true,
        make_dlq_subs(0, 4, "CONFLICT_ERR"),
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-immut", "slot-0", &fence, &conflicting_r0, &producer),
        Err(Error::ConflictingReceipt { batch_idx: 0, .. })
    ));

    // Identical retry of batch 0 with current fence reconciles idempotently.
    let retry_r0 = make_receipt(0, &fence, false, vec![]);
    let same_fence = coord
        .record_fixture_receipt("run-immut", "slot-0", &fence, &retry_r0, &producer)
        .unwrap();
    assert_eq!(same_fence, fence);

    // TimeoutAfterCommit on batch 1 -> immediate identical retry with pre-timeout fence reconciles!
    let r1 = make_receipt(1, &fence, false, vec![]);
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.record_fixture_receipt("run-immut", "slot-0", &fence, &r1, &producer),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Retrying with conflicting content at the same pre-timeout fence fails with ConflictingReceipt.
    let conflicting_r1 = BatchReceipt::new(
        1,
        4,
        8,
        10,
        &fence,
        compute_batch_item_digest(b"tampered-batch-1"),
        false,
        vec![],
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-immut", "slot-0", &fence, &conflicting_r1, &producer),
        Err(Error::ConflictingReceipt { batch_idx: 1, .. })
    ));

    // Retrying the exact identical receipt reconciles and returns the advanced fence.
    let fence_after_retry = coord
        .record_fixture_receipt("run-immut", "slot-0", &fence, &r1, &producer)
        .unwrap();
    assert_eq!(fence_after_retry.generation, fence.next_gen());
}

#[test]
fn merkle_frontier_is_compaction_schedule_independent_and_reconstructs_manifest_ref() {
    // Part 1: Direct proof that compacting [0] then [1] yields the EXACT same frontier
    // digest and CAS Merkle tree as compacting [0, 1] together.
    let mut coord_split = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord_split, "run-m1", 0, 1);
    let mut f1 = acquire_test_slot(&mut coord_split, "run-m1", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-m".into(),
        buffer_batches: 512,
        batch_size: 4,
        total_shards: 8,
        initial_frontier_digest: test_digest("genesis"),
    });
    f1 = coord_split
        .init_for_batch("run-m1", "slot-0", &f1, &producer, None)
        .unwrap();

    // Record [0], compact [0], then record [1], compact [1].
    let r0 = make_receipt(0, &f1, false, vec![]);
    f1 = coord_split
        .record_fixture_receipt("run-m1", "slot-0", &f1, &r0, &producer)
        .unwrap();
    let (next_f1, _) = coord_split
        .compact_for_batch_slice("run-m1", "slot-0", &f1, None)
        .unwrap()
        .unwrap();
    f1 = next_f1;
    let r1 = make_receipt(1, &f1, true, make_dlq_subs(4, 8, "ERR_DLQ"));
    f1 = coord_split
        .record_fixture_receipt("run-m1", "slot-0", &f1, &r1, &producer)
        .unwrap();
    let (_f1, rep_split) = coord_split
        .compact_for_batch_slice("run-m1", "slot-0", &f1, None)
        .unwrap()
        .unwrap();

    // Coordinator 2: record [0] and [1], then compact [0, 1] together in one slice.
    let mut coord_together = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord_together, "run-m2", 0, 1);
    let mut f2 = acquire_test_slot(&mut coord_together, "run-m2", "slot-0", "owner-2", 0).unwrap();
    let other_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-m".into(),
        buffer_batches: 512,
        batch_size: 4,
        total_shards: 8,
        initial_frontier_digest: test_digest("genesis"),
    });
    f2 = coord_together
        .init_for_batch("run-m2", "slot-0", &f2, &other_producer, None)
        .unwrap();
    let r0b = make_receipt(0, &f2, false, vec![]);
    f2 = coord_together
        .record_fixture_receipt("run-m2", "slot-0", &f2, &r0b, &other_producer)
        .unwrap();
    let r1b = make_receipt(1, &f2, true, make_dlq_subs(4, 8, "ERR_DLQ"));
    f2 = coord_together
        .record_fixture_receipt("run-m2", "slot-0", &f2, &r1b, &other_producer)
        .unwrap();
    let (_f2, rep_together) = coord_together
        .compact_for_batch_slice("run-m2", "slot-0", &f2, None)
        .unwrap()
        .unwrap();

    assert_eq!(rep_split.new_frontier, rep_together.new_frontier);

    // Part 2: Cross the 256-ary fanout boundary (270 batches) with completely different
    // compaction schedules and verify identical frontier digest, leaf reconstruction,
    // and valid Bindable::ManifestRef.
    let total_batches: u64 = 270;
    let mut coord_a = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord_a, "run-270a", 0, 1);
    let mut fa = acquire_test_slot(&mut coord_a, "run-270a", "slot-0", "owner-a", 0).unwrap();
    let other_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-270".into(),
        buffer_batches: 512,
        batch_size: 4,
        total_shards: total_batches * 4,
        initial_frontier_digest: test_digest("genesis"),
    });
    fa = coord_a
        .init_for_batch("run-270a", "slot-0", &fa, &other_producer, None)
        .unwrap();

    // Schedule A: compact at irregular boundaries (1, 2, 17, 63, 255, 256, 257, 270).
    let trigger_points = [1u64, 2, 17, 63, 255, 256, 257, total_batches];
    let mut next_trigger = 0usize;
    for idx in 0..total_batches {
        let is_dlq = idx % 37 == 0;
        let subs = if is_dlq {
            make_dlq_subs(idx * 4, idx * 4 + 4, "ERR_DLQ")
        } else {
            vec![]
        };
        let r = make_receipt(idx, &fa, is_dlq, subs);
        fa = coord_a
            .record_fixture_receipt("run-270a", "slot-0", &fa, &r, &other_producer)
            .unwrap();
        if idx + 1 == trigger_points[next_trigger] {
            let (updated, _) = coord_a
                .compact_all_contiguous("run-270a", "slot-0", &fa, None)
                .unwrap();
            fa = updated;
            next_trigger += 1;
        }
    }

    // Schedule B: record all 270 batches, then compact in full 64-key slices.
    let mut coord_b = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord_b, "run-270b", 0, 1);
    let mut fb = acquire_test_slot(&mut coord_b, "run-270b", "slot-0", "owner-b", 0).unwrap();
    let other_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-270".into(),
        buffer_batches: 512,
        batch_size: 4,
        total_shards: total_batches * 4,
        initial_frontier_digest: test_digest("genesis"),
    });
    fb = coord_b
        .init_for_batch("run-270b", "slot-0", &fb, &other_producer, None)
        .unwrap();
    for idx in 0..total_batches {
        let is_dlq = idx % 37 == 0;
        let subs = if is_dlq {
            make_dlq_subs(idx * 4, idx * 4 + 4, "ERR_DLQ")
        } else {
            vec![]
        };
        let r = make_receipt(idx, &fb, is_dlq, subs);
        fb = coord_b
            .record_fixture_receipt("run-270b", "slot-0", &fb, &r, &other_producer)
            .unwrap();
    }
    let (_fb, _) = coord_b
        .compact_all_contiguous("run-270b", "slot-0", &fb, None)
        .unwrap();

    let frontier_a = coord_a
        .read_slot("run-270a", "slot-0")
        .unwrap()
        .0
        .batch
        .unwrap()
        .frontier;
    let frontier_b = coord_b
        .read_slot("run-270b", "slot-0")
        .unwrap()
        .0
        .batch
        .unwrap()
        .frontier;
    assert_eq!(frontier_a, frontier_b);

    // Reconstruct full leaf sequence and ManifestRef from CAS.
    let leaves_a = coord_a.reconstruct_merkle_leaves(&frontier_a).unwrap();
    let leaves_b = coord_b.reconstruct_merkle_leaves(&frontier_b).unwrap();
    assert_eq!(leaves_a.len(), total_batches as usize);
    assert_eq!(leaves_a, leaves_b);

    let dlq_batches = (0..total_batches).filter(|idx| idx % 37 == 0).count() as u64;
    let admitted_batches = total_batches - dlq_batches;

    let manifest_a = coord_a.build_manifest_ref(&frontier_a).unwrap();
    let manifest_b = coord_b.build_manifest_ref(&frontier_b).unwrap();
    assert_eq!(manifest_a, manifest_b);
    assert_eq!(manifest_a.digest, frontier_a);
    assert_eq!(manifest_a.rows, (admitted_batches * 10) as i64);
    assert_eq!(manifest_a.shard_count, (admitted_batches * 4) as i64);
    let admitted_bitmap = coord_a
        .load_roaring_bitmap(&manifest_a.roaring_bitmap_digest)
        .unwrap();
    assert_eq!(manifest_a.shard_count as usize, admitted_bitmap.len());

    let dlq_manifest_a = coord_a.build_dlq_manifest_ref(&frontier_a).unwrap();
    let dlq_manifest_b = coord_b.build_dlq_manifest_ref(&frontier_b).unwrap();
    assert_eq!(dlq_manifest_a, dlq_manifest_b);
    assert_eq!(dlq_manifest_a.digest, frontier_a);
    assert_eq!(dlq_manifest_a.rows, (dlq_batches * 10) as i64);
    assert_eq!(dlq_manifest_a.shard_count, (dlq_batches * 4) as i64);
    let dlq_bitmap = coord_a
        .load_roaring_bitmap(&dlq_manifest_a.roaring_bitmap_digest)
        .unwrap();
    assert_eq!(dlq_manifest_a.shard_count as usize, dlq_bitmap.len());
    assert_eq!(
        manifest_a.shard_count + dlq_manifest_a.shard_count,
        (total_batches * 4) as i64
    );
    assert!(Bindable::ManifestRef(manifest_a).signing_bytes().is_ok());
    assert!(
        Bindable::ManifestRef(dlq_manifest_a)
            .signing_bytes()
            .is_ok()
    );
}

#[test]
fn mvcc_headroom_enforced_on_quota_init_and_accounts_for_keys_history_and_overhead() {
    // Tight storage quota causes init_depth_quotas to fail closed without partial init.
    let tight_etcd = InMemoryEtcd::new(InMemoryEtcdConfig {
        max_uncompacted_revisions: 100,
        db_quota_bytes: 1200,
        revision_overhead_bytes: 128,
    });
    let tight_budget = MvccBudget {
        min_revision_headroom: 5,
        min_storage_headroom_bytes: 512,
        compaction_trigger_lag: 50,
        retention_revisions: 5,
    };
    let mut tight_coord = ClusterCoordinator::new(tight_etcd, tight_budget);
    assert!(matches!(
        tight_coord.init_depth_quotas(&DepthQuotaConfig::default()),
        Err(Error::MvccHeadroomExhausted { .. })
    ));
    assert!(quota::read_tier(tight_coord.backend(), 0).is_err());

    // Registering a run checks exact serialized header + quota + ledger + prior history + overhead.
    let mut coord = new_coordinator(
        InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 6_000,
            revision_overhead_bytes: 128,
        },
        MvccBudget {
            min_revision_headroom: 5,
            min_storage_headroom_bytes: 1_000,
            compaction_trigger_lag: 50,
            retention_revisions: 5,
        },
        DepthQuotaConfig::default(),
    );
    let mut header = RunRootHeader::new("run-tight", 0, None, test_digest("tight"), 1).unwrap();
    header
        .metadata
        .insert("pad".into(), json!("x".repeat(3_500)));
    assert!(matches!(
        coord.register_run(&header),
        Err(Error::MvccHeadroomExhausted { .. })
    ));

    // Quota mutation helpers (suspend/resume/release) also enforce MVCC headroom.
    let small_header = RunRootHeader::new("run-small", 0, None, test_digest("small"), 2).unwrap();
    coord.register_run(&small_header).unwrap();

    // Exhaust revision headroom via tight budget on a second coordinator wrapping same backend.
    let backend = coord.into_backend();
    let status = backend.mvcc_status().unwrap();
    let exact_rev_budget = MvccBudget {
        min_revision_headroom: status.remaining_revision_headroom(),
        min_storage_headroom_bytes: 0,
        compaction_trigger_lag: 50,
        retention_revisions: 5,
    };
    let mut rev_tight_coord = ClusterCoordinator::new(backend, exact_rev_budget);
    assert!(matches!(
        rev_tight_coord.suspend_run_slots(0, "run-small", 1, &[], "op-tight-sus"),
        Err(Error::MvccHeadroomExhausted { .. })
    ));
    assert!(matches!(
        rev_tight_coord.release_run_slots(0, "run-small", 1, &[], "op-tight-rel"),
        Err(Error::MvccHeadroomExhausted { .. })
    ));
}

#[test]
fn configured_batch_size_enforced_on_receipt_admission() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-bsize", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-bsize", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-bsize".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-bsize", "slot-0", &fence, &producer, None)
        .unwrap();

    // Persisted batch_size is stored on the durable slot.
    let (slot, _) = coord.read_slot("run-bsize", "slot-0").unwrap();
    assert_eq!(slot.batch.as_ref().unwrap().batch_size, 4);

    // Receipt with 4 shards (== batch_size) succeeds.
    let ok_receipt = BatchReceipt::new(
        0,
        0,
        4,
        10,
        &fence,
        compute_batch_item_digest(b"ok-4"),
        false,
        vec![],
    );
    let fence = coord
        .record_fixture_receipt("run-bsize", "slot-0", &fence, &ok_receipt, &producer)
        .unwrap();

    // Receipt with 5 shards (> batch_size 4, even though <= global max 256) is rejected.
    let too_many_shards = BatchReceipt::new(
        1,
        4,
        9,
        10,
        &fence,
        compute_batch_item_digest(b"too-many-shards"),
        false,
        vec![],
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-bsize", "slot-0", &fence, &too_many_shards, &producer),
        Err(Error::BatchSizeExceeded {
            batch_idx: 1,
            actual: 5,
            max: 4,
        })
    ));

    // Receipt with 5 sub_receipts (> batch_size 4) is also rejected.
    let subs: Vec<SubReceipt> = (0..5)
        .map(|i| SubReceipt {
            shard_idx: 4 + i as u64,
            shard_id: format!("s-{i}"),
            row_count: 2,
            receipt_digest: format!("sha256:{i:064x}"),
            is_dlq: false,
            error_code: None,
        })
        .collect();
    let too_many_subs = BatchReceipt::new(
        1,
        4,
        9,
        10,
        &fence,
        compute_batch_item_digest(b"too-many-subs"),
        false,
        subs,
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-bsize", "slot-0", &fence, &too_many_subs, &producer),
        Err(Error::BatchSizeExceeded {
            batch_idx: 1,
            actual: 5,
            max: 4,
        })
    ));
}

// ============================================================================
// Finding 1: Real persistent HttpEtcdV3Backend over Etcd v3 HTTP/JSON API
// ============================================================================

struct MockEtcdV3Server {
    endpoint: String,
    state: Arc<Mutex<InMemoryEtcd>>,
    drop_next_txn_reply: Arc<std::sync::atomic::AtomicBool>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockEtcdV3Server {
    fn start() -> Self {
        Self::start_with_state(Arc::new(Mutex::new(InMemoryEtcd::default())))
    }

    fn start_with_state(state: Arc<Mutex<InMemoryEtcd>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local mock etcd");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let state_bg = Arc::clone(&state);
        let drop_next_txn_reply = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_bg = Arc::clone(&drop_next_txn_reply);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !shutdown_bg.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        handle_mock_etcd_http_conn(&mut stream, &state_bg, &drop_bg);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            endpoint: format!("http://{addr}"),
            state,
            drop_next_txn_reply,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockEtcdV3Server {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn mock_parse_u64(v: &Value, field: &str) -> u64 {
    match v.get(field) {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn mock_decode_b64_str(v: &Value, field: &str) -> Option<String> {
    let s = v.get(field)?.as_str()?;
    let bytes = BASE64.decode(s).ok()?;
    String::from_utf8(bytes).ok()
}

fn mock_decode_b64_bytes(v: &Value, field: &str) -> Vec<u8> {
    v.get(field)
        .and_then(Value::as_str)
        .and_then(|s| BASE64.decode(s).ok())
        .unwrap_or_default()
}

fn handle_mock_etcd_http_conn(
    stream: &mut std::net::TcpStream,
    state: &Arc<Mutex<InMemoryEtcd>>,
    drop_next_txn_reply: &Arc<std::sync::atomic::AtomicBool>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let req_json: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));

    let Some((status, resp_json)) = mock_etcd_reply(&path, &req_json, state, drop_next_txn_reply)
    else {
        return;
    };

    let resp_bytes = serde_json::to_vec(&resp_json).unwrap();
    let status_text = if status == 200 { "OK" } else { "ERROR" };
    let header = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&resp_bytes);
    let _ = stream.flush();
}

fn mock_etcd_reply(
    path: &str,
    req_json: &Value,
    state: &Mutex<InMemoryEtcd>,
    drop_next_txn_reply: &std::sync::atomic::AtomicBool,
) -> Option<(u16, Value)> {
    let mut etcd = state.lock().unwrap();
    let reply = match path {
        "/v3/kv/range" => {
            let count_only = req_json
                .get("count_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status_now = etcd.mvcc_status().unwrap();
            if count_only {
                (
                    200,
                    json!({
                        "header": { "revision": status_now.current_revision.to_string() },
                        "count": status_now.live_key_count.to_string(),
                    }),
                )
            } else if req_json.get("range_end").is_some() {
                let raw_key = mock_decode_b64_bytes(req_json, "key");
                let raw_end = mock_decode_b64_bytes(req_json, "range_end");
                let mut entries = etcd.get_prefix("").unwrap();
                entries.retain(|entry| {
                    entry.key.as_bytes() >= raw_key.as_slice()
                        && (raw_end == [0u8] || entry.key.as_bytes() < raw_end.as_slice())
                });
                let limit = mock_parse_u64(req_json, "limit") as usize;
                let more = limit > 0 && entries.len() > limit;
                if more {
                    entries.truncate(limit);
                }
                let keys_only = req_json["keys_only"] == true;
                let kvs: Vec<Value> = entries
                    .into_iter()
                    .map(|e| {
                        json!({
                            "key": BASE64.encode(e.key.as_bytes()),
                            "value": BASE64.encode(if keys_only { &[][..] } else { &e.value }),
                            "create_revision": e.create_revision.to_string(),
                            "mod_revision": e.mod_revision.to_string(),
                            "version": e.version.to_string(),
                            "lease": e.lease_id.unwrap_or(0).to_string(),
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "header": { "revision": status_now.current_revision.to_string() },
                        "kvs": kvs,
                        "count": kvs.len().to_string(),
                        "more": more,
                    }),
                )
            } else {
                let key = mock_decode_b64_str(req_json, "key").unwrap_or_default();
                let kvs: Vec<Value> = etcd
                    .get(&key)
                    .unwrap()
                    .into_iter()
                    .map(|e| {
                        json!({
                            "key": BASE64.encode(e.key.as_bytes()),
                            "value": BASE64.encode(&e.value),
                            "create_revision": e.create_revision.to_string(),
                            "mod_revision": e.mod_revision.to_string(),
                            "version": e.version.to_string(),
                            "lease": e.lease_id.unwrap_or(0).to_string(),
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "header": { "revision": status_now.current_revision.to_string() },
                        "kvs": kvs,
                        "count": kvs.len().to_string(),
                    }),
                )
            }
        }
        "/v3/kv/txn" => {
            let compares: Vec<Compare> = req_json
                .get("compare")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| {
                            let key = mock_decode_b64_str(c, "key").unwrap_or_default();
                            match c.get("target").and_then(Value::as_str).unwrap_or("") {
                                "VALUE" => Compare::ValueEqual {
                                    key,
                                    value: mock_decode_b64_bytes(c, "value"),
                                },
                                "MOD" => {
                                    if c.get("result").and_then(Value::as_str) == Some("LESS")
                                        && c.get("range_end").is_some()
                                    {
                                        Compare::KeyspaceModRevisionLess {
                                            mod_revision: mock_parse_u64(c, "mod_revision"),
                                        }
                                    } else {
                                        Compare::ModRevisionEqual {
                                            key,
                                            mod_revision: mock_parse_u64(c, "mod_revision"),
                                        }
                                    }
                                }
                                "CREATE" if c.get("range_end").is_some() => {
                                    assert_eq!(c["result"], "EQUAL");
                                    assert_eq!(c["create_revision"], "0");
                                    let batch = key.strip_suffix('/').expect("receipt prefix");
                                    assert_eq!(
                                        mock_decode_b64_bytes(c, "range_end"),
                                        format!("{batch}0").into_bytes()
                                    );
                                    Compare::PrefixEmpty { prefix: key }
                                }
                                "CREATE" => Compare::CreateRevisionEqual {
                                    key,
                                    create_revision: mock_parse_u64(c, "create_revision"),
                                },
                                "VERSION" => Compare::VersionEqual {
                                    key,
                                    version: mock_parse_u64(c, "version"),
                                },
                                other => panic!("unexpected compare target {other}"),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            let parse_ops = |field: &str| -> Vec<TxnOp> {
                req_json
                    .get(field)
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|op| {
                                if let Some(put) = op.get("request_put") {
                                    let lease = mock_parse_u64(put, "lease");
                                    TxnOp::Put {
                                        key: mock_decode_b64_str(put, "key").unwrap_or_default(),
                                        value: mock_decode_b64_bytes(put, "value"),
                                        lease_id: (lease != 0).then_some(lease),
                                    }
                                } else if let Some(del) = op.get("request_delete_range") {
                                    TxnOp::Delete {
                                        key: mock_decode_b64_str(del, "key").unwrap_or_default(),
                                    }
                                } else {
                                    panic!("unexpected txn op {op}");
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };

            let req = TxnRequest {
                compares,
                success: parse_ops("success"),
                failure: parse_ops("failure"),
            };
            let result = etcd.txn(req);
            if drop_next_txn_reply.swap(false, std::sync::atomic::Ordering::SeqCst) {
                // Commit happened on server; drop TCP connection before writing HTTP reply.
                return None;
            }
            match result {
                Ok(resp) => (
                    200,
                    json!({
                        "header": { "revision": resp.revision.to_string() },
                        "succeeded": resp.succeeded,
                    }),
                ),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        "/v3/kv/compaction" => {
            let rev = mock_parse_u64(req_json, "revision");
            match etcd.compact(rev) {
                Ok(st) => (
                    200,
                    json!({
                        "header": { "revision": st.current_revision.to_string() },
                    }),
                ),
                Err(Error::InvalidCompactionTarget {
                    target, compacted, ..
                }) if target < compacted => (
                    400,
                    json!({ "error": "etcdserver: mvcc: required revision has been compacted" }),
                ),
                Err(Error::InvalidCompactionTarget {
                    target, current, ..
                }) if target > current => (
                    400,
                    json!({ "error": "etcdserver: mvcc: required revision is a future revision" }),
                ),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        "/v3/lease/grant" => {
            let ttl = mock_parse_u64(req_json, "TTL");
            match etcd.grant_lease(ttl) {
                Ok(id) => (
                    200,
                    json!({
                        "ID": id.to_string(),
                        "TTL": ttl.to_string(),
                    }),
                ),
                Err(e) => (400, json!({ "error": e.to_string() })),
            }
        }
        "/v3/lease/keepalive" => {
            let id = mock_parse_u64(req_json, "ID");
            match etcd.keepalive_lease(id) {
                Ok(ttl) => (
                    200,
                    json!({
                        "result": {
                            "ID": id.to_string(),
                            "TTL": ttl.to_string(),
                        }
                    }),
                ),
                Err(e) => (
                    404,
                    json!({ "message": format!("requested lease not found: {e}") }),
                ),
            }
        }
        "/v3/lease/revoke" => {
            let id = mock_parse_u64(req_json, "ID");
            match etcd.revoke_lease(id) {
                Ok(()) => (200, json!({ "header": {} })),
                Err(e) => (
                    404,
                    json!({ "message": format!("requested lease not found: {e}") }),
                ),
            }
        }
        "/v3/maintenance/status" => {
            let st = etcd.mvcc_status().unwrap();
            // Standard Etcd v3 /v3/maintenance/status does NOT include `compacted_revision`.
            (
                200,
                json!({
                    "header": { "revision": st.current_revision.to_string() },
                    "dbSize": st.db_size_bytes.to_string(),
                }),
            )
        }
        _ => (404, json!({ "error": format!("unknown path {path}") })),
    };

    Some(reply)
}

#[test]
fn http_etcd_v3_backend_persists_across_independent_clients_and_restart() {
    let server = MockEtcdV3Server::start();

    // Client 1 connects over real TCP HTTP/JSON, writes state, builds manifest, completes batch.
    let (expected_frontier, expected_bitmap_digest, lease_id) = {
        let mut client1 = ClusterCoordinator::connect_etcd(
            vec![server.endpoint.clone()],
            HttpEtcdConfig::default(),
        )
        .unwrap();
        client1
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        let header = RunRootHeader::new("run-http-1", 0, None, test_digest("http-pin"), 2).unwrap();
        client1.register_run(&header).unwrap();

        let lease_id = client1.backend_mut().grant_lease(30).unwrap();
        assert_eq!(client1.backend_mut().keepalive_lease(lease_id).unwrap(), 30);

        let fence = client1
            .acquire_slot("run-http-1", "slot-0", "worker-http-1", 0, Some(lease_id))
            .unwrap();
        let producer = fixture_producer(ForBatchConfig {
            for_batch_id: "fb-http".into(),
            buffer_batches: 32,
            batch_size: 4,
            total_shards: 8,
            initial_frontier_digest: test_digest("genesis"),
        });
        let fence = client1
            .init_for_batch("run-http-1", "slot-0", &fence, &producer, Some(lease_id))
            .unwrap();

        let r0 = make_receipt_with_rows(0, 42, &fence, false, vec![]);
        let fence = client1
            .record_fixture_receipt("run-http-1", "slot-0", &fence, &r0, &producer)
            .unwrap();
        let r1 = make_receipt_with_rows(
            1,
            58,
            &fence,
            true,
            make_dlq_subs_with_rows(4, 8, 58, "ERR_HTTP_DLQ"),
        );
        let fence = client1
            .record_fixture_receipt("run-http-1", "slot-0", &fence, &r1, &producer)
            .unwrap();
        let (fence, reports) = client1
            .compact_all_contiguous("run-http-1", "slot-0", &fence, Some(lease_id))
            .unwrap();
        let frontier = reports.last().unwrap().new_frontier.clone();

        let manifest = client1.build_manifest_ref(&frontier).unwrap();
        assert_eq!(manifest.rows, 42);
        assert_eq!(manifest.shard_count, 4);
        let admitted_bitmap = client1
            .load_roaring_bitmap(&manifest.roaring_bitmap_digest)
            .unwrap();
        assert_eq!(admitted_bitmap, vec![0, 1, 2, 3]);
        assert_eq!(manifest.shard_count as usize, admitted_bitmap.len());

        let dlq_manifest = client1.build_dlq_manifest_ref(&frontier).unwrap();
        assert_eq!(dlq_manifest.rows, 58);
        assert_eq!(dlq_manifest.shard_count, 4);
        let dlq_bitmap = client1
            .load_roaring_bitmap(&dlq_manifest.roaring_bitmap_digest)
            .unwrap();
        assert_eq!(dlq_bitmap, vec![4, 5, 6, 7]);
        assert_eq!(dlq_manifest.shard_count as usize, dlq_bitmap.len());

        let (_fence, completed) = client1
            .complete_for_batch("run-http-1", "slot-0", "fb-http", &fence, Some(lease_id))
            .unwrap();
        assert_eq!(completed.frontier, frontier);
        assert_eq!(completed.total_rows, 100);
        assert_eq!(completed.dlq_count, 4);

        (frontier, manifest.roaring_bitmap_digest, lease_id)
    };
    // Client 1 is now dropped (simulating process restart).

    // Independent Client 2 connects to the same Etcd v3 HTTP server and observes all durable state!
    let mut client2 =
        ClusterCoordinator::connect_etcd(vec![server.endpoint.clone()], HttpEtcdConfig::default())
            .unwrap();
    let header = client2
        .get_run_header("run-http-1")
        .unwrap()
        .expect("header persisted");
    assert_eq!(header.pin_digest, test_digest("http-pin"));

    let completed = client2
        .get_completed_batch("run-http-1", "fb-http")
        .unwrap()
        .expect("completed batch persisted");
    assert_eq!(completed.frontier, expected_frontier);
    assert_eq!(completed.total_rows, 100);
    assert_eq!(completed.dlq_count, 4);

    let leaves = client2
        .reconstruct_merkle_leaves(&expected_frontier)
        .unwrap();
    assert_eq!(leaves.len(), 2);
    assert_eq!(leaves[0].row_count, 42);
    assert_eq!(leaves[1].row_count, 58);

    // Non-DLQ shards are [0, 1, 2, 3]; batch 1 (shards 4..8) was DLQ.
    let decoded_shards = client2
        .load_roaring_bitmap(&expected_bitmap_digest)
        .unwrap();
    assert_eq!(decoded_shards, vec![0, 1, 2, 3]);

    // Compaction and lease revocation also work over HTTP.
    let status_before = client2.backend().mvcc_status().unwrap();
    assert!(status_before.current_revision > 1);
    let status_after = client2
        .backend_mut()
        .compact(status_before.current_revision - 1)
        .unwrap();
    assert_eq!(
        status_after.compacted_revision,
        status_before.current_revision - 1
    );
    client2.backend_mut().revoke_lease(lease_id).unwrap();
    assert!(matches!(
        client2.backend_mut().keepalive_lease(lease_id),
        Err(Error::UnknownLease { .. })
    ));
}

// ============================================================================
// Finding 2: Atomic slot retirement & fencing on suspend_run_slots / release_run_slots
// ============================================================================

#[test]
fn suspend_and_release_atomically_fence_retired_slots_and_refuse_unfenced_capacity_reduction() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-retire", 0, 2);

    let fence0 = acquire_test_slot(&mut coord, "run-retire", "slot-0", "owner-0", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-retire".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let fence0 = coord
        .init_for_batch("run-retire", "slot-0", &fence0, &producer, None)
        .unwrap();
    let fence1 = acquire_test_slot(&mut coord, "run-retire", "slot-1", "owner-1", 0).unwrap();

    // Refuses to suspend or release capacity while 2 active slots remain unfenced.
    assert!(matches!(
        coord.suspend_run_slots(0, "run-retire", 1, &[], "op-sus-refuse"),
        Err(Error::ActiveSlotsRemain {
            active_slots: 2,
            remaining_quota: 1,
            ..
        })
    ));
    assert!(matches!(
        coord.release_run_slots(0, "run-retire", 1, &[], "op-rel-refuse"),
        Err(Error::ActiveSlotsRemain {
            active_slots: 2,
            remaining_quota: 1,
            ..
        })
    ));

    // Atomically suspend 1 slot while retiring & fencing `slot-0`.
    coord
        .suspend_run_slots(0, "run-retire", 1, &["slot-0"], "op-sus-0")
        .unwrap();
    let (slot0, _) = coord.read_slot("run-retire", "slot-0").unwrap();
    assert_eq!(slot0.epoch, 2);
    assert_eq!(slot0.state, SlotLifecycle::Suspended);

    // Old fence for `slot-0` CANNOT write after suspend!
    let stale_r0 = make_receipt(0, &fence0, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-retire", "slot-0", &fence0, &stale_r0, &producer),
        Err(Error::StaleOwnerFence { .. })
    ));

    // Atomically release remaining 1 slot while retiring & fencing `slot-1`.
    coord
        .release_run_slots(0, "run-retire", 1, &["slot-1"], "op-rel-1")
        .unwrap();
    let (slot1, _) = coord.read_slot("run-retire", "slot-1").unwrap();
    assert_eq!(slot1.epoch, 2);
    assert_eq!(slot1.state, SlotLifecycle::Completed);

    // Old fence for `slot-1` CANNOT write after release!
    assert!(matches!(
        coord.init_for_batch(
            "run-retire",
            "slot-1",
            &fence1,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-stale".into(),
                buffer_batches: 16,
                batch_size: 4,
                total_shards: 64,
                initial_frontier_digest: test_digest("init"),
            }),
            None,
        ),
        Err(Error::StaleOwnerFence { .. })
    ));

    let (tier0, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(tier0.active_used(), 0);
    assert_eq!(tier0.suspended_used(), 1);
}

// ============================================================================
// Finding 3: Idempotent quota mutations surviving TimeoutAfterCommit
// ============================================================================

#[test]
fn quota_mutations_and_coordinator_wrappers_recover_idempotently_after_timeout_after_commit() {
    let mut etcd = InMemoryEtcd::default();
    quota::init_tiers(&mut etcd, &DepthQuotaConfig::default()).unwrap();

    // 1. reserve_active with TimeoutAfterCommit -> retry does NOT double-reserve.
    etcd.inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        quota::reserve_active(&mut etcd, 0, "run-q", 4, "q-op-reserve"),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let tier = quota::reserve_active(&mut etcd, 0, "run-q", 4, "q-op-reserve").unwrap();
    assert_eq!(tier.active.get("run-q").copied(), Some(4));

    // Reusing the same op_id with a different payload fails with ConflictingQuotaOp.
    assert!(matches!(
        quota::reserve_active(&mut etcd, 0, "run-q", 2, "q-op-reserve"),
        Err(Error::ConflictingQuotaOp { .. })
    ));

    // 2. Coordinator wrappers (suspend_run_slots / resume_run_slots / release_run_slots /
    //    release_suspended_run_slots) reconcile idempotently after TimeoutAfterCommit!
    let mut coord = ClusterCoordinator::new(etcd, MvccBudget::default());
    register_test_run(&mut coord, "run-cw", 0, 2);
    let _fence0 = acquire_test_slot(&mut coord, "run-cw", "slot-0", "owner-0", 0).unwrap();

    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.suspend_run_slots(0, "run-cw", 1, &["slot-0"], "cw-sus"),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    coord
        .suspend_run_slots(0, "run-cw", 1, &["slot-0"], "cw-sus")
        .unwrap();
    // Conflicting retired_slots on same op_id fails closed.
    assert!(matches!(
        coord.suspend_run_slots(0, "run-cw", 1, &[], "cw-sus"),
        Err(Error::ConflictingQuotaOp { .. })
    ));

    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.resume_run_slots(0, "run-cw", 1, "cw-res"),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    coord.resume_run_slots(0, "run-cw", 1, "cw-res").unwrap();

    // 3. Direct resume_slots and release_suspended also reconcile idempotently.
    coord
        .suspend_run_slots(0, "run-cw", 1, &[], "cw-sus-2")
        .unwrap();
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        quota::release_suspended(coord.backend_mut(), 0, "run-cw", 1, "q-op-release-sus"),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let tier =
        quota::release_suspended(coord.backend_mut(), 0, "run-cw", 1, "q-op-release-sus").unwrap();
    assert_eq!(tier.suspended.get("run-cw").copied(), None);

    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.release_run_slots(0, "run-cw", 1, &[], "cw-rel"),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    coord
        .release_run_slots(0, "run-cw", 1, &[], "cw-rel")
        .unwrap();
    let (tier0, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(tier0.active.get("run-cw").copied(), None);
}

// ============================================================================
// Finding 4: Two slots in the same run cannot claim the same for_batch_id
// ============================================================================

#[test]
fn two_slots_in_same_run_cannot_claim_same_for_batch_id() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-claim", 0, 2);

    let fence0 = acquire_test_slot(&mut coord, "run-claim", "slot-0", "owner-0", 0).unwrap();
    let fence1 = acquire_test_slot(&mut coord, "run-claim", "slot-1", "owner-1", 0).unwrap();

    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-shared".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 4,
        initial_frontier_digest: test_digest("init"),
    });

    let fence0 = coord
        .init_for_batch("run-claim", "slot-0", &fence0, &producer, None)
        .unwrap();

    // Second slot in the same run CANNOT claim "fb-shared" while active!
    assert!(matches!(
        coord.init_for_batch("run-claim", "slot-1", &fence1, &producer, None),
        Err(Error::AlreadyExists {
            resource: "for_batch claim",
            ..
        })
    ));

    // Process and compact the single expected batch, then complete "fb-shared".
    let r0 = make_receipt(0, &fence0, false, vec![]);
    let fence0 = coord
        .record_fixture_receipt("run-claim", "slot-0", &fence0, &r0, &producer)
        .unwrap();
    let (fence0, _) = coord
        .compact_all_contiguous("run-claim", "slot-0", &fence0, None)
        .unwrap();

    // Even after slot-0 completes "fb-shared", slot-1 STILL cannot reuse that namespace!
    let (_fence0, _completed) = coord
        .complete_for_batch("run-claim", "slot-0", "fb-shared", &fence0, None)
        .unwrap();
    assert!(matches!(
        coord.init_for_batch("run-claim", "slot-1", &fence1, &producer, None),
        Err(Error::AlreadyExists {
            resource: "for_batch claim",
            ..
        })
    ));
}

// ============================================================================
// Finding 5: Compaction preserves sub_receipts in CAS & counts DLQ shards accurately
// ============================================================================

#[test]
fn compaction_persists_sub_receipts_in_cas_and_counts_dlq_shards_accurately() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-subs", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-subs", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-subs".into(),
        buffer_batches: 128,
        batch_size: 4,
        total_shards: 72 * 4,
        initial_frontier_digest: test_digest("init"),
    });
    let mut fence = coord
        .init_for_batch("run-subs", "slot-0", &fence, &producer, None)
        .unwrap();

    // Rejects sub_receipts with gap (only 3 sub_receipts for [0, 4)).
    let gapped_subs: Vec<SubReceipt> = (0..3)
        .map(|i| SubReceipt {
            shard_idx: i,
            shard_id: format!("shard-{i}"),
            row_count: if i == 0 { 4 } else { 3 },
            receipt_digest: format!("sha256:{i:064x}"),
            is_dlq: false,
            error_code: None,
        })
        .collect();
    let bad_gap = make_receipt_with_rows(0, 10, &fence, false, gapped_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-subs", "slot-0", &fence, &bad_gap, &producer),
        Err(Error::Invalid(_))
    ));

    // Rejects sub_receipts with overlap (duplicate shard_idx 1).
    let overlap_subs = vec![
        SubReceipt {
            shard_idx: 0,
            shard_id: "shard-0".into(),
            row_count: 2,
            receipt_digest: format!("sha256:{:064x}", 0u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 1,
            shard_id: "shard-1a".into(),
            row_count: 3,
            receipt_digest: format!("sha256:{:064x}", 1u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 1,
            shard_id: "shard-1b".into(),
            row_count: 3,
            receipt_digest: format!("sha256:{:064x}", 2u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 3,
            shard_id: "shard-3".into(),
            row_count: 2,
            receipt_digest: format!("sha256:{:064x}", 3u64),
            is_dlq: false,
            error_code: None,
        },
    ];
    let bad_overlap = make_receipt_with_rows(0, 10, &fence, false, overlap_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-subs", "slot-0", &fence, &bad_overlap, &producer),
        Err(Error::Invalid(_))
    ));

    // Batch 0: whole-batch DLQ with complete per-shard metadata covering 4 shards -> dlq_shards == 4!
    let r0_subs = make_dlq_subs_with_rows(0, 4, 0, "WHOLE_BATCH_ERR");
    let r0 = make_receipt_with_rows(0, 0, &fence, true, r0_subs.clone());
    fence = coord
        .record_fixture_receipt("run-subs", "slot-0", &fence, &r0, &producer)
        .unwrap();

    // Batch 1: 4 shards [4, 8) with explicit sub_receipts: 2 DLQ with error codes, 2 OK.
    let expected_subs = vec![
        SubReceipt {
            shard_idx: 4,
            shard_id: "shard-4".into(),
            row_count: 10,
            receipt_digest: format!("sha256:{:064x}", 4u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 5,
            shard_id: "shard-5".into(),
            row_count: 5,
            receipt_digest: format!("sha256:{:064x}", 5u64),
            is_dlq: true,
            error_code: Some("SCHEMA_ERR".into()),
        },
        SubReceipt {
            shard_idx: 6,
            shard_id: "shard-6".into(),
            row_count: 7,
            receipt_digest: format!("sha256:{:064x}", 6u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 7,
            shard_id: "shard-7".into(),
            row_count: 3,
            receipt_digest: format!("sha256:{:064x}", 7u64),
            is_dlq: true,
            error_code: Some("TIMEOUT".into()),
        },
    ];
    let r1 = make_receipt_with_rows(1, 25, &fence, false, expected_subs.clone());
    fence = coord
        .record_fixture_receipt("run-subs", "slot-0", &fence, &r1, &producer)
        .unwrap();

    // Compact both batches and verify live receipt keys are deleted.
    let (mut fence, reports) = coord
        .compact_all_contiguous("run-subs", "slot-0", &fence, None)
        .unwrap();
    assert_eq!(coord.live_receipt_count("run-subs", "fb-subs").unwrap(), 0);
    assert_eq!(reports[0].dlq_added, 6); // 4 from batch 0 + 2 from batch 1
    assert_eq!(reports[0].rows_added, 25);

    let frontier = reports[0].new_frontier.clone();
    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    assert_eq!(leaves[0].dlq_shards, 4);
    let r0_sub_digest = leaves[0]
        .sub_receipts_digest
        .as_deref()
        .expect("DLQ batch 0 sub_receipts persisted in CAS");
    assert_eq!(coord.load_sub_receipts(r0_sub_digest).unwrap(), r0_subs);
    assert_eq!(leaves[1].dlq_shards, 2);
    let sub_digest = leaves[1]
        .sub_receipts_digest
        .as_deref()
        .expect("sub_receipts persisted in CAS");
    let recovered_subs = coord.load_sub_receipts(sub_digest).unwrap();
    assert_eq!(recovered_subs, expected_subs);

    // Also verify 70 batches each with unique sub_receipts drain cleanly without exceeding MAX_TXN_OPS.
    for idx in 2..72u64 {
        let base = idx * 4;
        let subs: Vec<SubReceipt> = (0..4)
            .map(|o| SubReceipt {
                shard_idx: base + o,
                shard_id: format!("shard-{}", base + o),
                row_count: 3,
                receipt_digest: format!("sha256:{:064x}", base + o),
                is_dlq: o == 3,
                error_code: (o == 3).then(|| format!("ERR_{idx}")),
            })
            .collect();
        let r = make_receipt_with_rows(idx, 12, &fence, false, subs);
        fence = coord
            .record_fixture_receipt("run-subs", "slot-0", &fence, &r, &producer)
            .unwrap();
    }
    let (_fence, drain_reports) = coord
        .compact_all_contiguous("run-subs", "slot-0", &fence, None)
        .unwrap();
    assert!(drain_reports.len() >= 2);
    assert_eq!(coord.live_receipt_count("run-subs", "fb-subs").unwrap(), 0);
}

// ============================================================================
// Finding 6: complete_for_batch persists durable record & reconciles TimeoutAfterCommit
// ============================================================================

#[test]
fn complete_for_batch_persists_durable_record_and_reconciles_timeout_after_commit() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-comp", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-comp", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-durable".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 8,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-comp", "slot-0", &fence, &producer, None)
        .unwrap();

    let r0 = make_receipt_with_rows(0, 111, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-comp", "slot-0", &fence, &r0, &producer)
        .unwrap();
    let r1 = make_receipt_with_rows(
        1,
        222,
        &fence,
        true,
        make_dlq_subs_with_rows(4, 8, 222, "ERR_DLQ"),
    );
    let fence = coord
        .record_fixture_receipt("run-comp", "slot-0", &fence, &r1, &producer)
        .unwrap();
    let (fence, reports) = coord
        .compact_all_contiguous("run-comp", "slot-0", &fence, None)
        .unwrap();
    let expected_frontier = reports.last().unwrap().new_frontier.clone();

    // Inject TimeoutAfterCommit on complete_for_batch!
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.complete_for_batch("run-comp", "slot-0", "fb-durable", &fence, None),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Slot batch is already cleared, yet durable completion record is preserved!
    let (slot_after_timeout, _) = coord.read_slot("run-comp", "slot-0").unwrap();
    assert!(slot_after_timeout.batch.is_none());

    // Retrying complete_for_batch with the pre-timeout fence reconciles cleanly!
    let (fence_after_retry, record) = coord
        .complete_for_batch("run-comp", "slot-0", "fb-durable", &fence, None)
        .unwrap();
    assert_eq!(fence_after_retry.generation, fence.next_gen());
    assert_eq!(record.for_batch_id, "fb-durable");
    assert_eq!(record.slot_id, "slot-0");
    assert_eq!(record.frontier, expected_frontier);
    assert_eq!(record.last_compacted_cursor, 2);
    assert_eq!(record.dlq_count, 4);
    assert_eq!(record.total_rows, 333);

    // Durable completion record remains readable even after starting a new for_batch on the slot.
    let _fence2 = coord
        .init_for_batch(
            "run-comp",
            "slot-0",
            &fence_after_retry,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-next".into(),
                buffer_batches: 16,
                batch_size: 4,
                total_shards: 8,
                initial_frontier_digest: test_digest("init2"),
            }),
            None,
        )
        .unwrap();
    let persisted = coord
        .get_completed_batch("run-comp", "fb-durable")
        .unwrap()
        .expect("durable completion record must survive slot reuse");
    assert_eq!(persisted, record);
}

// ============================================================================
// Finding 7: Real Roaring32 CAS bitmap & summed row_count in ManifestRef
// ============================================================================

#[test]
fn manifest_ref_persists_real_roaring32_bitmap_in_cas_and_uses_summed_row_count() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-roaring", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-roaring", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-roaring".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 12,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-roaring", "slot-0", &fence, &producer, None)
        .unwrap();

    // Batch 0: shards [0, 4), all OK, 100 rows -> admitted: 0, 1, 2, 3
    let r0 = make_receipt_with_rows(0, 100, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-roaring", "slot-0", &fence, &r0, &producer)
        .unwrap();
    // Batch 1: shards [4, 8), full DLQ, 0 rows -> admitted: none
    let r1 = make_receipt_with_rows(
        1,
        0,
        &fence,
        true,
        make_dlq_subs_with_rows(4, 8, 0, "E_BATCH_DLQ"),
    );
    let fence = coord
        .record_fixture_receipt("run-roaring", "slot-0", &fence, &r1, &producer)
        .unwrap();
    // Batch 2: shards [8, 12), sub_receipts: 8 OK (100 rows), 9 DLQ (30 rows), 10 OK (100 rows),
    // 11 DLQ (20 rows), 250 total rows -> admitted: 8, 10 (200 rows); DLQ: 9, 11 (50 rows)
    let subs2 = vec![
        SubReceipt {
            shard_idx: 8,
            shard_id: "shard-8".into(),
            row_count: 100,
            receipt_digest: format!("sha256:{:064x}", 8u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 9,
            shard_id: "shard-9".into(),
            row_count: 30,
            receipt_digest: format!("sha256:{:064x}", 9u64),
            is_dlq: true,
            error_code: Some("E_BAD".into()),
        },
        SubReceipt {
            shard_idx: 10,
            shard_id: "shard-10".into(),
            row_count: 100,
            receipt_digest: format!("sha256:{:064x}", 10u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 11,
            shard_id: "shard-11".into(),
            row_count: 20,
            receipt_digest: format!("sha256:{:064x}", 11u64),
            is_dlq: true,
            error_code: Some("E_BAD".into()),
        },
    ];
    let r2 = make_receipt_with_rows(2, 250, &fence, false, subs2);
    let fence = coord
        .record_fixture_receipt("run-roaring", "slot-0", &fence, &r2, &producer)
        .unwrap();

    let (_fence, reports) = coord
        .compact_all_contiguous("run-roaring", "slot-0", &fence, None)
        .unwrap();
    let frontier = reports.last().unwrap().new_frontier.clone();

    let manifest = coord.build_manifest_ref(&frontier).unwrap();
    // Rows equals summed admitted_rows (100 + 200 = 300), NOT total rows including DLQ (350)!
    assert_eq!(manifest.rows, 300);
    // shard_count strictly matches admitted non-DLQ shards (6), NOT total shards including DLQ (12)!
    assert_eq!(manifest.shard_count, 6);

    // Raw Roaring32 bytes are persisted in CAS at /af/v2/cas/bitmap/<roaring_bitmap_digest>,
    // and SHA-256(raw_bytes) == roaring_bitmap_digest.
    let cas_key = bitmap_cas_key(&manifest.roaring_bitmap_digest).unwrap();
    let raw_entry = coord
        .backend()
        .get(&cas_key)
        .unwrap()
        .expect("roaring32 bitmap persisted in CAS");
    let mut hasher = Sha256::new();
    hasher.update(&raw_entry.value);
    let actual_hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        manifest.roaring_bitmap_digest,
        format!("sha256:{actual_hex}")
    );

    // Decoding the CAS bitmap recovers the exact admitted non-DLQ shard indices,
    // and shard_count == decoded.len()!
    let decoded = coord
        .load_roaring_bitmap(&manifest.roaring_bitmap_digest)
        .unwrap();
    assert_eq!(decoded, vec![0, 1, 2, 3, 8, 10]);
    assert_eq!(manifest.shard_count as usize, decoded.len());

    // Build the corresponding DLQ quarantine ManifestRef and verify its bitmap & shard_count!
    let dlq_manifest = coord.build_dlq_manifest_ref(&frontier).unwrap();
    assert_eq!(dlq_manifest.digest, frontier);
    assert_eq!(dlq_manifest.shard_count, 6);
    assert_eq!(dlq_manifest.rows, 50);
    let dlq_cas_key = bitmap_cas_key(&dlq_manifest.roaring_bitmap_digest).unwrap();
    let dlq_raw = coord
        .backend()
        .get(&dlq_cas_key)
        .unwrap()
        .expect("DLQ roaring32 bitmap persisted in CAS");
    let mut dlq_hasher = Sha256::new();
    dlq_hasher.update(&dlq_raw.value);
    let dlq_hex: String = dlq_hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        dlq_manifest.roaring_bitmap_digest,
        format!("sha256:{dlq_hex}")
    );
    let dlq_decoded = coord
        .load_roaring_bitmap(&dlq_manifest.roaring_bitmap_digest)
        .unwrap();
    assert_eq!(dlq_decoded, vec![4, 5, 6, 7, 9, 11]);
    assert_eq!(dlq_manifest.shard_count as usize, dlq_decoded.len());
    assert_eq!(manifest.shard_count + dlq_manifest.shard_count, 12);

    // Also verify Roaring32 bitmap container (> 4096 values in a container) + multi-container round-trip.
    let mut dense: Vec<u32> = (0..5000u32).collect();
    dense.push(70_000);
    dense.push(131_072);
    let encoded = encode_roaring32(&dense);
    assert_eq!(decode_roaring32(&encoded).unwrap(), dense);
}

// ============================================================================
// Review 04 Finding 1: takeover_slot / recover_slot / read_active_lock reject non-Active slots
// ============================================================================

#[test]
fn takeover_and_recover_reject_retired_slots_and_non_active_fenced_writes() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-lifecycle", 0, 2);

    let _fence0 = acquire_test_slot(&mut coord, "run-lifecycle", "slot-0", "owner-0", 0).unwrap();
    let _fence1 = acquire_test_slot(&mut coord, "run-lifecycle", "slot-1", "owner-1", 0).unwrap();

    // Suspend slot-0 (Suspended) and release slot-1 (Completed).
    coord
        .suspend_run_slots(0, "run-lifecycle", 1, &["slot-0"], "op-lc-sus")
        .unwrap();
    coord
        .release_run_slots(0, "run-lifecycle", 1, &["slot-1"], "op-lc-rel")
        .unwrap();

    // Neither takeover_slot nor recover_slot may revive Suspended or Completed slots!
    let lease_new = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.takeover_slot("run-lifecycle", "slot-0", "owner-new", Some(lease_new)),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Suspended,
            ..
        })
    ));
    assert!(matches!(
        coord.recover_slot("run-lifecycle", "slot-0", "owner-new", Some(lease_new)),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Suspended,
            ..
        })
    ));
    assert!(matches!(
        coord.takeover_slot("run-lifecycle", "slot-1", "owner-new", Some(lease_new)),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Completed,
            ..
        })
    ));
    assert!(matches!(
        coord.recover_slot("run-lifecycle", "slot-1", "owner-new", Some(lease_new)),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Completed,
            ..
        })
    ));

    // Verify read_active_lock rejects a non-Active slot even when lock owner/epoch still match.
    register_test_run(&mut coord, "run-nonactive-lock", 0, 1);
    let fence =
        acquire_test_slot(&mut coord, "run-nonactive-lock", "slot-0", "owner-a", 0).unwrap();
    let s_key = afl_engine::cluster::slot_key("run-nonactive-lock", "slot-0").unwrap();
    let (mut slot, mod_rev) = coord.read_slot("run-nonactive-lock", "slot-0").unwrap();
    slot.state = SlotLifecycle::Suspended;
    let slot_bytes = slot.encode_checked().unwrap();
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![Compare::ModRevisionEqual {
                key: s_key.clone(),
                mod_revision: mod_rev,
            }],
            success: vec![TxnOp::Put {
                key: s_key,
                value: slot_bytes,
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    assert!(matches!(
        coord.init_for_batch(
            "run-nonactive-lock",
            "slot-0",
            &fence,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-nonactive".into(),
                buffer_batches: 8,
                batch_size: 4,
                total_shards: 32,
                initial_frontier_digest: test_digest("init"),
            }),
            None,
        ),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Suspended,
            ..
        })
    ));
}

// ============================================================================
// Review 04 Finding 3: HttpEtcdV3Backend does NOT replay mutating RPCs after send
// ============================================================================

#[test]
fn http_etcd_v3_backend_returns_timeout_after_commit_without_replaying_txn_across_endpoints() {
    let shared_state = Arc::new(Mutex::new(InMemoryEtcd::default()));
    let server1 = MockEtcdV3Server::start_with_state(Arc::clone(&shared_state));
    let server2 = MockEtcdV3Server::start_with_state(Arc::clone(&shared_state));

    let mut coord = ClusterCoordinator::connect_etcd(
        vec![server1.endpoint.clone(), server2.endpoint.clone()],
        HttpEtcdConfig::default(),
    )
    .unwrap();
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();

    // Server 1 commits the register_run Txn and drops the TCP connection before replying.
    // HttpEtcdV3Backend MUST NOT replay the mutating Txn to server 2 (which would return
    // AlreadyExists); it MUST return Error::BackendFault(FaultKind::TimeoutAfterCommit).
    server1
        .drop_next_txn_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let header = RunRootHeader::new("run-http-noreplay", 0, None, test_digest("pin"), 2).unwrap();
    assert!(matches!(
        coord.register_run(&header),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    // Verify the Txn actually committed on the server!
    assert_eq!(
        coord
            .get_run_header("run-http-noreplay")
            .unwrap()
            .expect("header committed on server1")
            .pin_digest,
        test_digest("pin")
    );

    // Same for record_batch_receipt: returns TimeoutAfterCommit, and caller retry reconciles!
    let fence =
        acquire_test_slot(&mut coord, "run-http-noreplay", "slot-0", "worker-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-noreplay".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-http-noreplay", "slot-0", &fence, &producer, None)
        .unwrap();
    let r0 = make_receipt(0, &fence, false, vec![]);
    server1
        .drop_next_txn_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        coord.record_fixture_receipt("run-http-noreplay", "slot-0", &fence, &r0, &producer),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let reconciled_fence = coord
        .record_fixture_receipt("run-http-noreplay", "slot-0", &fence, &r0, &producer)
        .unwrap();
    assert_eq!(reconciled_fence.generation, fence.next_gen());

    // Conversely, when endpoint 1 fails BEFORE connect (connection refused), mutating RPCs
    // safely fail over to endpoint 2!
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);
    let mut failover_coord = ClusterCoordinator::connect_etcd(
        vec![format!("http://{dead_addr}"), server2.endpoint.clone()],
        HttpEtcdConfig::default(),
    )
    .unwrap();
    let header2 = RunRootHeader::new("run-http-failover", 0, None, test_digest("pin2"), 1).unwrap();
    failover_coord.register_run(&header2).unwrap();
    assert!(
        failover_coord
            .get_run_header("run-http-failover")
            .unwrap()
            .is_some()
    );
}

// ============================================================================
// Review 04 Finding 4: Persistent compaction watermark survives HttpEtcdV3Backend restart
// ============================================================================

#[test]
fn http_etcd_v3_backend_persists_compaction_watermark_across_restart_without_nonstandard_status() {
    let server = MockEtcdV3Server::start();

    let tight_budget = MvccBudget {
        min_revision_headroom: 4,
        min_storage_headroom_bytes: 1024,
        compaction_trigger_lag: 6,
        retention_revisions: 2,
    };
    let http_cfg = HttpEtcdConfig {
        max_uncompacted_revisions: 24,
        mvcc_budget: tight_budget,
        ..HttpEtcdConfig::default()
    };

    // Client 1 creates several revisions and compacts.
    let expected_compacted = {
        let mut client1 =
            ClusterCoordinator::connect_etcd(vec![server.endpoint.clone()], http_cfg.clone())
                .unwrap();
        client1
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        for i in 0..4 {
            let h =
                RunRootHeader::new(format!("run-wm-{i}"), 0, None, test_digest("wm"), 1).unwrap();
            client1.register_run(&h).unwrap();
        }
        let compacted_status = client1
            .maybe_compact_mvcc()
            .unwrap()
            .expect("lag exceeded trigger, compaction must run");
        assert!(compacted_status.compacted_revision > 0);
        // Durable watermark key must exist in Etcd.
        assert!(
            client1
                .backend()
                .get(afl_engine::cluster::COMPACTION_WATERMARK_KEY)
                .unwrap()
                .is_some()
        );
        compacted_status.compacted_revision
    };
    // Client 1 dropped (process restart).

    // Client 2 connects against standard Etcd /v3/maintenance/status (NO compacted_revision field!)
    // and MUST recover compacted_revision and valid MVCC headroom from the durable watermark key.
    let mut client2 =
        ClusterCoordinator::connect_etcd(vec![server.endpoint.clone()], http_cfg.clone()).unwrap();
    let status2 = client2.backend().mvcc_status().unwrap();
    assert_eq!(status2.compacted_revision, expected_compacted);
    assert!(
        status2.uncompacted_revisions() < http_cfg.max_uncompacted_revisions,
        "restarted client must retain MVCC revision headroom"
    );
    client2.check_mvcc_headroom(1, 0).unwrap();

    // Also verify compact() cleanly handles Etcd returning "required revision has been compacted"
    // when another client already compacted further ahead.
    let server_cur = server
        .state
        .lock()
        .unwrap()
        .mvcc_status()
        .unwrap()
        .current_revision;
    server.state.lock().unwrap().compact(server_cur).unwrap();
    // Client 2 only knows `expected_compacted` (< server_cur), so calling compact(expected_compacted + 1)
    // hits Etcd's already-compacted error and must succeed cleanly while advancing the watermark.
    let target = expected_compacted + 1;
    assert!(target <= server_cur);
    let after_already = client2.backend_mut().compact(target).unwrap();
    assert!(after_already.compacted_revision >= target);
}

// ============================================================================
// Review 05 Finding 1: acquire_slot rejects Completed/Suspended slots even with
// unused active quota; explicit resume_suspended_slot transitions Suspended -> Active
// ============================================================================

#[test]
fn acquire_slot_rejects_completed_and_suspended_slots_even_with_unused_quota() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    // Reserve 3 active slots so retiring 2 still leaves 1 unused active quota!
    register_test_run(&mut coord, "run-no-revive", 0, 3);

    let _fence0 = acquire_test_slot(&mut coord, "run-no-revive", "slot-0", "owner-0", 0).unwrap();
    let _fence1 = acquire_test_slot(&mut coord, "run-no-revive", "slot-1", "owner-1", 0).unwrap();

    // Suspend slot-0 (Suspended) and release slot-1 (Completed).
    // Active quota is now 1 while active_slots == 0 (unused active quota available!).
    coord
        .suspend_run_slots(0, "run-no-revive", 1, &["slot-0"], "op-nr-sus")
        .unwrap();
    coord
        .release_run_slots(0, "run-no-revive", 1, &["slot-1"], "op-nr-rel")
        .unwrap();

    // acquire_slot MUST reject both Suspended and Completed slots even with unused active quota.
    assert!(matches!(
        acquire_test_slot(&mut coord, "run-no-revive", "slot-0", "owner-new", 0),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Suspended,
            ..
        })
    ));
    assert!(matches!(
        acquire_test_slot(&mut coord, "run-no-revive", "slot-1", "owner-new", 0),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Completed,
            ..
        })
    ));

    // Explicit resume_suspended_slot rejects Completed slots.
    let lease_res = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.resume_suspended_slot("run-no-revive", "slot-1", "owner-new", 0, Some(lease_res)),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Completed,
            ..
        })
    ));

    // Explicit resume_suspended_slot transitions Suspended -> Active and bumps epoch.
    let (resumed_fence, resumed_slot) = coord
        .resume_suspended_slot(
            "run-no-revive",
            "slot-0",
            "owner-resumed",
            0,
            Some(lease_res),
        )
        .unwrap();
    assert_eq!(resumed_slot.state, SlotLifecycle::Active);
    assert_eq!(resumed_slot.owner, "owner-resumed");
    assert_eq!(resumed_fence.owner_epoch, 3);

    // Calling resume_suspended_slot from another owner while live lock is held is rejected.
    let lease_other = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.resume_suspended_slot(
            "run-no-revive",
            "slot-0",
            "owner-other",
            0,
            Some(lease_other)
        ),
        Err(Error::SlotAlreadyOwned { .. })
    ));

    // Even after the lock expires, resume_suspended_slot rejects an already-Active slot.
    coord.backend_mut().revoke_lease(lease_res).unwrap();
    assert!(matches!(
        coord.resume_suspended_slot(
            "run-no-revive",
            "slot-0",
            "owner-other",
            0,
            Some(lease_other)
        ),
        Err(Error::InvalidSlotState {
            state: SlotLifecycle::Active,
            ..
        })
    ));
}

// ============================================================================
// Review 05 Finding 2: HttpEtcdV3Backend::mvcc_status fails closed on missing
// or malformed dbSize / header.revision
// ============================================================================

#[test]
fn http_etcd_mvcc_status_fails_closed_on_missing_or_malformed_fields() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let malformed_payloads = [
        // Missing dbSize
        r#"{"header":{"revision":"10"}}"#,
        // Non-numeric dbSize
        r#"{"header":{"revision":"10"},"dbSize":"not-a-number"}"#,
        // Negative dbSize
        r#"{"header":{"revision":"10"},"dbSize":-5}"#,
        // Missing header.revision
        r#"{"header":{},"dbSize":"1024"}"#,
        // Malformed header.revision
        r#"{"header":{"revision":"abc"},"dbSize":"1024"}"#,
        // Missing header object altogether
        r#"{"dbSize":"1024"}"#,
    ];

    for payload in malformed_payloads {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = payload.to_string();

        let handle = std::thread::spawn(move || {
            // mvcc_status() calls /v3/kv/range (before), then /v3/maintenance/status.
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        break;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("");
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line == "\r\n" || line == "\n" {
                            break;
                        }
                        line.clear();
                    }
                    let resp_body = if path == "/v3/kv/range" {
                        r#"{"header":{"revision":"10"},"count":"1"}"#
                    } else {
                        body.as_str()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }
        });

        let err = afl_engine::cluster::HttpEtcdV3Backend::connect(
            vec![format!("http://{addr}")],
            HttpEtcdConfig::default(),
        )
        .expect_err(&format!("expected failure for payload: {payload}"));
        assert!(
            matches!(
                err,
                Error::InvalidBackendResponse {
                    endpoint: "/v3/maintenance/status",
                    ..
                }
            ),
            "unexpected error for payload {payload}: {err:?}"
        );
        let _ = handle.join();
    }

    // Also verify an already-connected backend's `mvcc_status()` fails closed when a
    // subsequent `/v3/maintenance/status` response omits `dbSize`!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        // connect() calls:
        //   1. /v3/kv/range (before) -> rev 10
        //   2. /v3/maintenance/status -> rev 10, dbSize 4096
        //   3. /v3/kv/range (after) -> rev 10
        //   4. /v3/kv/range (compaction watermark) -> rev 10
        // explicit mvcc_status() calls:
        //   5. /v3/kv/range (before) -> rev 11
        //   6. /v3/maintenance/status -> missing dbSize!
        let responses = [
            r#"{"header":{"revision":"10"},"count":"1"}"#,
            r#"{"header":{"revision":"10"},"dbSize":"4096"}"#,
            r#"{"header":{"revision":"10"},"count":"1"}"#,
            r#"{"header":{"revision":"10"}}"#,
            r#"{"header":{"revision":"11"},"count":"1"}"#,
            r#"{"header":{"revision":"11"}}"#,
        ];
        for body in responses {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        }
    });

    let backend = afl_engine::cluster::HttpEtcdV3Backend::connect(
        vec![format!("http://{addr}")],
        HttpEtcdConfig::default(),
    )
    .unwrap();
    let err = backend
        .mvcc_status()
        .expect_err("mvcc_status must fail closed on missing dbSize");
    assert!(
        matches!(
            err,
            Error::InvalidBackendResponse {
                endpoint: "/v3/maintenance/status",
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    let _ = handle.join();
}

// ============================================================================
// Review 06 Finding 1: takeover_slot / recover_slot cannot overwrite live lease lock
// ============================================================================

#[test]
fn takeover_and_recover_reject_live_lease_and_succeed_after_lease_revocation() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-live-lock", 0, 1);

    let lease_a = coord.backend_mut().grant_lease(30).unwrap();
    let lease_b = coord.backend_mut().grant_lease(30).unwrap();

    let fence_a = coord
        .acquire_slot("run-live-lock", "slot-0", "owner-a", 0, Some(lease_a))
        .unwrap();

    // While owner A's lease is live, both takeover_slot and recover_slot MUST fail closed!
    assert!(matches!(
        coord.takeover_slot("run-live-lock", "slot-0", "owner-b", Some(lease_b)),
        Err(Error::SlotAlreadyOwned { .. })
    ));
    assert!(matches!(
        coord.recover_slot("run-live-lock", "slot-0", "owner-b", Some(lease_b)),
        Err(Error::SlotAlreadyOwned { .. })
    ));

    // Owner A's fence remains completely valid while its lease is active.
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-live".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 8,
        initial_frontier_digest: test_digest("init"),
    });
    let fence_a = coord
        .init_for_batch(
            "run-live-lock",
            "slot-0",
            &fence_a,
            &producer,
            Some(lease_a),
        )
        .unwrap();
    let r0 = make_receipt(0, &fence_a, false, vec![]);
    let _fence_a = coord
        .record_fixture_receipt("run-live-lock", "slot-0", &fence_a, &r0, &producer)
        .unwrap();

    // Once owner A's lease is revoked/expired, owner B can take over cleanly!
    coord.backend_mut().revoke_lease(lease_a).unwrap();
    let (fence_b, slot_b) = coord
        .takeover_slot("run-live-lock", "slot-0", "owner-b", Some(lease_b))
        .unwrap();
    assert_eq!(fence_b.owner_id, "owner-b");
    assert_eq!(fence_b.owner_epoch, 2);
    assert_eq!(fence_b.generation, 1);
    assert_eq!(slot_b.batch.as_ref().unwrap().contiguous, 1);

    // While owner B's lease is live, owner C cannot recover_slot until lease_b expires.
    let lease_c = coord.backend_mut().grant_lease(30).unwrap();
    assert!(matches!(
        coord.recover_slot("run-live-lock", "slot-0", "owner-c", Some(lease_c)),
        Err(Error::SlotAlreadyOwned { .. })
    ));
    coord.backend_mut().revoke_lease(lease_b).unwrap();
    let (fence_c, _) = coord
        .recover_slot("run-live-lock", "slot-0", "owner-c", Some(lease_c))
        .unwrap();
    assert_eq!(fence_c.owner_id, "owner-c");
    assert_eq!(fence_c.owner_epoch, 3);
}

// ============================================================================
// Review 06 Finding 2: record_batch_receipt binds batch_idx to exact shard range
// ============================================================================

#[test]
fn record_batch_receipt_enforces_exact_shard_range_and_partial_final_batch() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-range", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-range", "slot-0", "owner-1", 0).unwrap();

    // total_shards = 10, batch_size = 4 -> expected_total_batches = 3:
    // batch 0: [0, 4), batch 1: [4, 8), batch 2: [8, 10) (partial final batch).
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-range".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 10,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-range", "slot-0", &fence, &producer, None)
        .unwrap();

    // Batch 0 with exact [0, 4) succeeds.
    let r0 = make_receipt(0, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-range", "slot-0", &fence, &r0, &producer)
        .unwrap();

    // Overlapping [0, 4) on batch 1 is rejected!
    let overlap_r1 = BatchReceipt::new(
        1,
        0,
        4,
        10,
        &fence,
        compute_batch_item_digest(b"overlap"),
        false,
        vec![],
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-range", "slot-0", &fence, &overlap_r1, &producer),
        Err(Error::ShardRangeMismatch {
            batch_idx: 1,
            expected_start: 4,
            expected_end: 8,
            actual_start: 0,
            actual_end: 4,
        })
    ));

    // Skipped/gapped [8, 12) on batch 1 is rejected!
    let skipped_r1 = BatchReceipt::new(
        1,
        8,
        12,
        10,
        &fence,
        compute_batch_item_digest(b"skipped"),
        false,
        vec![],
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-range", "slot-0", &fence, &skipped_r1, &producer),
        Err(Error::ShardRangeMismatch {
            batch_idx: 1,
            expected_start: 4,
            expected_end: 8,
            actual_start: 8,
            actual_end: 12,
        })
    ));

    // Batch 1 with exact [4, 8) succeeds.
    let r1 = make_receipt(1, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-range", "slot-0", &fence, &r1, &producer)
        .unwrap();

    // Final partial batch 2 with full [8, 12) instead of [8, 10) is rejected!
    let overshot_r2 = BatchReceipt::new(
        2,
        8,
        12,
        10,
        &fence,
        compute_batch_item_digest(b"overshot"),
        false,
        vec![],
    );
    assert!(matches!(
        coord.record_fixture_receipt("run-range", "slot-0", &fence, &overshot_r2, &producer),
        Err(Error::ShardRangeMismatch {
            batch_idx: 2,
            expected_start: 8,
            expected_end: 10,
            actual_start: 8,
            actual_end: 12,
        })
    ));

    // Exact partial final batch 2 [8, 10) succeeds!
    let exact_r2 = BatchReceipt::new(
        2,
        8,
        10,
        5,
        &fence,
        compute_batch_item_digest(b"exact-partial"),
        false,
        vec![],
    );
    let fence = coord
        .record_fixture_receipt("run-range", "slot-0", &fence, &exact_r2, &producer)
        .unwrap();

    // Batch 3 (>= expected_total_batches = 3) is rejected!
    let oob_r3 = make_receipt(3, &fence, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-range", "slot-0", &fence, &oob_r3, &producer),
        Err(Error::BatchOutOfRange {
            batch_idx: 3,
            expected_total_batches: 3,
        })
    ));
}

// ============================================================================
// Review 06 Finding 3: complete_for_batch refuses premature completion
// ============================================================================

#[test]
fn complete_for_batch_refuses_premature_completion_until_all_batches_compacted() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-premature", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-premature", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-premature".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 10, // expected_total_batches = 3
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-premature", "slot-0", &fence, &producer, None)
        .unwrap();

    // Fails at cursor 0 (zero batches processed).
    assert!(matches!(
        coord.complete_for_batch("run-premature", "slot-0", "fb-premature", &fence, None),
        Err(Error::IncompleteForBatch {
            last_compacted: 0,
            expected_total_batches: 3,
            ..
        })
    ));

    // Record and compact batch 0 only (cursor 1 of 3) -> still fails!
    let r0 = make_receipt(0, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-premature", "slot-0", &fence, &r0, &producer)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous("run-premature", "slot-0", &fence, None)
        .unwrap();
    assert!(matches!(
        coord.complete_for_batch("run-premature", "slot-0", "fb-premature", &fence, None),
        Err(Error::IncompleteForBatch {
            last_compacted: 1,
            expected_total_batches: 3,
            ..
        })
    ));

    // Record and compact remaining batches 1 ([4,8)) and 2 ([8,10)) -> now succeeds!
    let r1 = make_receipt(1, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-premature", "slot-0", &fence, &r1, &producer)
        .unwrap();
    let r2 = BatchReceipt::new(
        2,
        8,
        10,
        5,
        &fence,
        compute_batch_item_digest(b"final-partial"),
        false,
        vec![],
    );
    let fence = coord
        .record_fixture_receipt("run-premature", "slot-0", &fence, &r2, &producer)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous("run-premature", "slot-0", &fence, None)
        .unwrap();

    let (_fence, completed) = coord
        .complete_for_batch("run-premature", "slot-0", "fb-premature", &fence, None)
        .unwrap();
    assert_eq!(completed.last_compacted_cursor, 3);
    assert_eq!(completed.total_rows, 25);
}

// ============================================================================
// Review 06 Finding 4: TimeoutAfterCommit retry reconciliation on init_for_batch
// and compact_for_batch_slice with the original pre-timeout fence
// ============================================================================

#[test]
fn init_for_batch_and_compact_slice_reconcile_timeout_after_commit_with_original_fence() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-retry", 0, 1);

    let initial_fence = acquire_test_slot(&mut coord, "run-retry", "slot-0", "owner-1", 0).unwrap();

    let cfg = ForBatchConfig {
        for_batch_id: "fb-retry".into(),
        buffer_batches: 16,
        batch_size: 4,
        total_shards: 12,
        initial_frontier_digest: test_digest("init"),
    };

    let producer = fixture_producer(cfg.clone());

    // 1. Inject TimeoutAfterCommit on init_for_batch.
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.init_for_batch("run-retry", "slot-0", &initial_fence, &producer, None),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Retrying with a conflicting config at the original fence MUST fail!
    let mut conflicting_cfg = cfg.clone();
    conflicting_cfg.total_shards = 16;
    assert!(matches!(
        coord.init_for_batch(
            "run-retry",
            "slot-0",
            &initial_fence,
            &fixture_producer(conflicting_cfg),
            None
        ),
        Err(Error::Invalid(_))
    ));

    // Retrying with the EXACT same config and original fence reconciles idempotently!
    let fence = coord
        .init_for_batch("run-retry", "slot-0", &initial_fence, &producer, None)
        .unwrap();
    assert_eq!(fence.generation, initial_fence.next_gen());

    // Record batches 0 and 1.
    let r0 = make_receipt_with_rows(0, 100, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-retry", "slot-0", &fence, &r0, &producer)
        .unwrap();
    let r1 = make_receipt_with_rows(
        1,
        50,
        &fence,
        true,
        make_dlq_subs_with_rows(4, 8, 50, "ERR_RETRY"),
    );
    let pre_compact_fence = coord
        .record_fixture_receipt("run-retry", "slot-0", &fence, &r1, &producer)
        .unwrap();

    // 2. Inject TimeoutAfterCommit on compact_for_batch_slice.
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.compact_for_batch_slice("run-retry", "slot-0", &pre_compact_fence, None),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Retrying compact_for_batch_slice with the ORIGINAL pre_compact_fence reconciles idempotently!
    let (post_compact_fence, report) = coord
        .compact_for_batch_slice("run-retry", "slot-0", &pre_compact_fence, None)
        .unwrap()
        .expect("reconciled compaction report");
    assert_eq!(post_compact_fence.generation, pre_compact_fence.next_gen());
    assert_eq!(report.compacted_start, 0);
    assert_eq!(report.compacted_end, 2);
    assert_eq!(report.keys_deleted, 2);
    assert_eq!(report.dlq_added, 4);
    assert_eq!(report.rows_added, 150);

    // Calling compact_for_batch_slice again with the advanced fence returns Ok(None).
    assert!(
        coord
            .compact_for_batch_slice("run-retry", "slot-0", &post_compact_fence, None)
            .unwrap()
            .is_none()
    );

    // Slot continues normally: record batch 2, compact, and complete.
    let r2 = make_receipt_with_rows(2, 25, &post_compact_fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-retry", "slot-0", &post_compact_fence, &r2, &producer)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous("run-retry", "slot-0", &fence, None)
        .unwrap();
    let (_fence, completed) = coord
        .complete_for_batch("run-retry", "slot-0", "fb-retry", &fence, None)
        .unwrap();
    assert_eq!(completed.last_compacted_cursor, 3);
    assert_eq!(completed.total_rows, 175);
    assert_eq!(completed.dlq_count, 4);
}

// ============================================================================
// Review 06 Finding 5: DLQ receipts must carry complete per-shard metadata
// ============================================================================

#[test]
fn dlq_receipts_require_complete_per_shard_metadata_and_error_codes() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-dlq-meta", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-dlq-meta", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-dlq-meta".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 4,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-dlq-meta", "slot-0", &fence, &producer, None)
        .unwrap();

    // 1. is_dlq == true with empty sub_receipts is rejected before admission!
    let empty_dlq = make_receipt(0, &fence, true, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &empty_dlq, &producer),
        Err(Error::Invalid(_))
    ));

    // 2. is_dlq == true with sub_receipts where NO shard is marked is_dlq is rejected!
    let no_dlq_flag_subs: Vec<SubReceipt> = (0..4)
        .map(|i| SubReceipt {
            shard_idx: i,
            shard_id: format!("shard-{i}"),
            row_count: if i < 2 { 3 } else { 2 },
            receipt_digest: format!("sha256:{i:064x}"),
            is_dlq: false,
            error_code: None,
        })
        .collect();
    let no_dlq_flag = make_receipt(0, &fence, true, no_dlq_flag_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &no_dlq_flag, &producer),
        Err(Error::Invalid(_))
    ));

    // 3. Quarantined sub_receipt with error_code == None is rejected!
    let mut missing_err_subs = make_dlq_subs(0, 4, "E_BAD");
    missing_err_subs[2].error_code = None;
    let missing_err = make_receipt(0, &fence, false, missing_err_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &missing_err, &producer),
        Err(Error::Invalid(_))
    ));

    // 4. Quarantined sub_receipt with empty/whitespace error_code is rejected!
    let mut empty_err_subs = make_dlq_subs(0, 4, "E_BAD");
    empty_err_subs[1].error_code = Some("   ".into());
    let empty_err = make_receipt(0, &fence, true, empty_err_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &empty_err, &producer),
        Err(Error::Invalid(_))
    ));

    // 5. Quarantined sub_receipt with empty shard_id is rejected!
    let mut empty_id_subs = make_dlq_subs(0, 4, "E_BAD");
    empty_id_subs[0].shard_id = String::new();
    let empty_id = make_receipt(0, &fence, true, empty_id_subs);
    assert!(matches!(
        coord.record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &empty_id, &producer),
        Err(Error::Invalid(_))
    ));

    // 6. Valid per-shard DLQ sub_receipts are admitted, compacted, and reconstruct cleanly!
    let valid_subs = make_dlq_subs_with_rows(0, 4, 0, "SCHEMA_MISMATCH");
    let valid_dlq = make_receipt_with_rows(0, 0, &fence, true, valid_subs.clone());
    let fence = coord
        .record_fixture_receipt("run-dlq-meta", "slot-0", &fence, &valid_dlq, &producer)
        .unwrap();
    let (_fence, reports) = coord
        .compact_all_contiguous("run-dlq-meta", "slot-0", &fence, None)
        .unwrap();
    let frontier = reports.last().unwrap().new_frontier.clone();
    let dlq_manifest = coord.build_dlq_manifest_ref(&frontier).unwrap();
    assert_eq!(dlq_manifest.shard_count, 4);
    assert_eq!(
        coord
            .load_roaring_bitmap(&dlq_manifest.roaring_bitmap_digest)
            .unwrap(),
        vec![0, 1, 2, 3]
    );
    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    let stored_subs = coord
        .load_sub_receipts(leaves[0].sub_receipts_digest.as_deref().unwrap())
        .unwrap();
    assert_eq!(stored_subs, valid_subs);
}

// ============================================================================
// Review 07 Finding 1: Ownership locks require a valid live lease (lease_id > 0)
// ============================================================================

#[test]
fn slot_ownership_requires_valid_live_lease_on_acquire_takeover_recover_and_resume() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-req-lease", 0, 2);

    // acquire_slot rejects lease_id: None and lease_id: Some(0).
    assert!(matches!(
        coord.acquire_slot("run-req-lease", "slot-0", "owner-a", 0, None),
        Err(Error::InvalidLease(_))
    ));
    assert!(matches!(
        coord.acquire_slot("run-req-lease", "slot-0", "owner-a", 0, Some(0)),
        Err(Error::InvalidLease(_))
    ));

    // Grant a real lease, acquire slot-0, then revoke lease so failover is eligible.
    let lease_a = coord.backend_mut().grant_lease(60).unwrap();
    let fence_a = coord
        .acquire_slot("run-req-lease", "slot-0", "owner-a", 0, Some(lease_a))
        .unwrap();
    assert_eq!(fence_a.owner_epoch, 1);
    coord.backend_mut().revoke_lease(lease_a).unwrap();

    // takeover_slot and recover_slot reject None and Some(0).
    assert!(matches!(
        coord.takeover_slot("run-req-lease", "slot-0", "owner-b", None),
        Err(Error::InvalidLease(_))
    ));
    assert!(matches!(
        coord.takeover_slot("run-req-lease", "slot-0", "owner-b", Some(0)),
        Err(Error::InvalidLease(_))
    ));
    assert!(matches!(
        coord.recover_slot("run-req-lease", "slot-0", "owner-b", None),
        Err(Error::InvalidLease(_))
    ));
    assert!(matches!(
        coord.recover_slot("run-req-lease", "slot-0", "owner-b", Some(0)),
        Err(Error::InvalidLease(_))
    ));

    // Takeover succeeds with a real lease, then suspend slot-0.
    let lease_b = coord.backend_mut().grant_lease(60).unwrap();
    let (fence_b, _) = coord
        .takeover_slot("run-req-lease", "slot-0", "owner-b", Some(lease_b))
        .unwrap();
    assert_eq!(fence_b.owner_epoch, 2);
    coord
        .suspend_run_slots(0, "run-req-lease", 1, &["slot-0"], "op-req-sus")
        .unwrap();

    // resume_suspended_slot rejects None and Some(0).
    assert!(matches!(
        coord.resume_suspended_slot("run-req-lease", "slot-0", "owner-c", 0, None),
        Err(Error::InvalidLease(_))
    ));
    assert!(matches!(
        coord.resume_suspended_slot("run-req-lease", "slot-0", "owner-c", 0, Some(0)),
        Err(Error::InvalidLease(_))
    ));
}

// ============================================================================
// Review 07 Finding 2: TimeoutAfterCommit on acquire / takeover / resume reconciles
// ============================================================================

#[test]
fn timeout_after_commit_reconciles_idempotently_on_acquire_takeover_and_resume() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-tac-lock", 0, 2);

    // 1. TimeoutAfterCommit on acquire_slot -> idempotent retry returns committed fence.
    let lease_a = coord.backend_mut().grant_lease(60).unwrap();
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.acquire_slot("run-tac-lock", "slot-0", "owner-a", 0, Some(lease_a)),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let fence_a = coord
        .acquire_slot("run-tac-lock", "slot-0", "owner-a", 0, Some(lease_a))
        .unwrap();
    assert_eq!(fence_a.owner_id, "owner-a");
    assert_eq!(fence_a.owner_epoch, 1);
    assert_eq!(fence_a.generation, 1);

    // Conflicting owner or conflicting lease on acquire_slot MUST fail with SlotAlreadyOwned.
    let lease_other = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.acquire_slot(
            "run-tac-lock",
            "slot-0",
            "owner-other",
            0,
            Some(lease_other)
        ),
        Err(Error::SlotAlreadyOwned { .. })
    ));
    assert!(matches!(
        coord.acquire_slot("run-tac-lock", "slot-0", "owner-a", 0, Some(lease_other)),
        Err(Error::SlotAlreadyOwned { .. })
    ));

    // 2. TimeoutAfterCommit on takeover_slot -> idempotent retry returns committed fence & slot.
    coord.backend_mut().revoke_lease(lease_a).unwrap();
    let lease_b = coord.backend_mut().grant_lease(60).unwrap();
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.takeover_slot("run-tac-lock", "slot-0", "owner-b", Some(lease_b)),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let (fence_b, slot_b) = coord
        .takeover_slot("run-tac-lock", "slot-0", "owner-b", Some(lease_b))
        .unwrap();
    assert_eq!(fence_b.owner_id, "owner-b");
    assert_eq!(fence_b.owner_epoch, 2);
    assert_eq!(slot_b.state, SlotLifecycle::Active);

    // Conflicting owner or lease on takeover_slot MUST fail with SlotAlreadyOwned.
    assert!(matches!(
        coord.takeover_slot("run-tac-lock", "slot-0", "owner-other", Some(lease_other)),
        Err(Error::SlotAlreadyOwned { .. })
    ));
    assert!(matches!(
        coord.takeover_slot("run-tac-lock", "slot-0", "owner-b", Some(lease_other)),
        Err(Error::SlotAlreadyOwned { .. })
    ));

    // 3. TimeoutAfterCommit on resume_suspended_slot -> idempotent retry returns committed fence & slot.
    coord
        .suspend_run_slots(0, "run-tac-lock", 1, &["slot-0"], "op-tac-sus")
        .unwrap();
    let lease_c = coord.backend_mut().grant_lease(60).unwrap();
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.resume_suspended_slot("run-tac-lock", "slot-0", "owner-c", 0, Some(lease_c)),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let (fence_c, slot_c) = coord
        .resume_suspended_slot("run-tac-lock", "slot-0", "owner-c", 0, Some(lease_c))
        .unwrap();
    assert_eq!(fence_c.owner_id, "owner-c");
    assert_eq!(fence_c.owner_epoch, 4);
    assert_eq!(slot_c.state, SlotLifecycle::Active);

    // Conflicting owner or lease on resume_suspended_slot MUST fail with SlotAlreadyOwned.
    assert!(matches!(
        coord.resume_suspended_slot(
            "run-tac-lock",
            "slot-0",
            "owner-other",
            0,
            Some(lease_other)
        ),
        Err(Error::SlotAlreadyOwned { .. })
    ));
    assert!(matches!(
        coord.resume_suspended_slot("run-tac-lock", "slot-0", "owner-c", 0, Some(lease_other)),
        Err(Error::SlotAlreadyOwned { .. })
    ));
}

// ============================================================================
// Review 07 Finding 3: Compaction verifies existing CAS entries & guards them
// ============================================================================

#[test]
fn compaction_verifies_existing_cas_entries_and_fails_closed_without_deleting_receipts() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-corrupt-cas", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-corrupt-cas", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-cas".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 4,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-corrupt-cas", "slot-0", &fence, &producer, None)
        .unwrap();

    let subs = make_dlq_subs_with_rows(0, 4, 0, "E_CAS_CHECK");
    let receipt = make_receipt_with_rows(0, 0, &fence, true, subs.clone());
    let fence = coord
        .record_fixture_receipt("run-corrupt-cas", "slot-0", &fence, &receipt, &producer)
        .unwrap();

    // Inject corrupt bytes at the exact sub-receipt CAS key before compaction.
    let persisted = merkle::encode_sub_receipts_cas(&subs).unwrap();
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: persisted.key.clone(),
                value: b"corrupt-sub-receipts-bytes".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    // Compaction MUST fail closed with Error::CorruptCasEntry and MUST NOT delete the receipt!
    assert!(matches!(
        coord.compact_for_batch_slice("run-corrupt-cas", "slot-0", &fence, None),
        Err(Error::CorruptCasEntry { ref key, .. }) if key == &persisted.key
    ));
    let r_key = receipt_key("run-corrupt-cas", "fb-cas", 0).unwrap();
    assert!(
        coord.backend().get(&r_key).unwrap().is_some(),
        "batch receipt must remain intact when sub-receipt CAS verification fails"
    );
    let (slot, _) = coord.read_slot("run-corrupt-cas", "slot-0").unwrap();
    assert_eq!(slot.batch.as_ref().unwrap().last_compacted, 0);

    // Restore valid sub-receipt CAS bytes, then inject corrupt bytes at the Merkle node CAS key.
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: persisted.key.clone(),
                value: persisted.bytes.clone(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    let (leaf, _) = afl_engine::cluster::MerkleLeafEntry::from_receipt(&receipt).unwrap();
    let (_, merkle_nodes) = merkle::append_leaves(coord.backend(), None, 0, vec![leaf]).unwrap();
    let merkle_key = merkle_nodes[0].key.clone();
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: merkle_key.clone(),
                value: b"corrupt-merkle-node".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    assert!(matches!(
        coord.compact_for_batch_slice("run-corrupt-cas", "slot-0", &fence, None),
        Err(Error::CorruptCasEntry { ref key, .. }) if key == &merkle_key
    ));
    assert!(
        coord.backend().get(&r_key).unwrap().is_some(),
        "batch receipt must remain intact when Merkle node CAS verification fails"
    );

    // Restore valid Merkle node bytes -> compaction succeeds cleanly!
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: merkle_key,
                value: merkle_nodes[0].bytes.clone(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    let (_next_fence, report) = coord
        .compact_for_batch_slice("run-corrupt-cas", "slot-0", &fence, None)
        .unwrap()
        .expect("compaction succeeds once CAS entries match canonical bytes");
    assert_eq!(report.keys_deleted, 1);
    assert!(coord.backend().get(&r_key).unwrap().is_none());
}

// ============================================================================
// Review 07 Finding 4: Strict AFL Identifier & sha256:<64 hex> validation
// ============================================================================

#[test]
fn dlq_metadata_and_receipt_digests_reject_malformed_identifiers_and_non_sha256_digests() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-strict-meta", 0, 1);

    let fence = acquire_test_slot(&mut coord, "run-strict-meta", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-strict".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 4,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-strict-meta", "slot-0", &fence, &producer, None)
        .unwrap();

    // 1. Batch-level receipt_digest rejects short hex, uppercase hex, non-hex, and missing prefix.
    for bad_digest in [
        "sha256:abc",
        &format!("sha256:{}", "A".repeat(64)),
        &format!("sha256:{}", "g".repeat(64)),
        &"a".repeat(64),
        "md5:0000000000000000000000000000000000000000000000000000000000000000",
    ] {
        let bad = BatchReceipt::new(0, 0, 4, 10, &fence, bad_digest, false, vec![]);
        assert!(
            matches!(
                coord.record_fixture_receipt("run-strict-meta", "slot-0", &fence, &bad, &producer),
                Err(Error::Invalid(_))
            ),
            "expected invalid batch receipt_digest {bad_digest:?} to be rejected"
        );
    }

    // 2. Sub-receipt shard_id rejects spaces, control chars, and leading digits.
    for bad_shard_id in ["shard 0", "shard\t0", "shard\n0", "0-shard", "-shard"] {
        let mut subs = make_dlq_subs(0, 4, "E_VALID");
        subs[0].shard_id = bad_shard_id.into();
        let bad = make_receipt(0, &fence, true, subs);
        assert!(
            matches!(
                coord.record_fixture_receipt("run-strict-meta", "slot-0", &fence, &bad, &producer),
                Err(Error::Invalid(_))
            ),
            "expected invalid shard_id {bad_shard_id:?} to be rejected"
        );
    }

    // 3. Sub-receipt DLQ error_code rejects spaces, control chars, and leading digits.
    for bad_error_code in ["ERR CODE", "ERR\nCODE", "ERR\x00CODE", "123_ERR", "-ERR"] {
        let mut subs = make_dlq_subs(0, 4, "E_VALID");
        subs[1].error_code = Some(bad_error_code.into());
        let bad = make_receipt(0, &fence, true, subs);
        assert!(
            matches!(
                coord.record_fixture_receipt("run-strict-meta", "slot-0", &fence, &bad, &producer),
                Err(Error::Invalid(_))
            ),
            "expected invalid error_code {bad_error_code:?} to be rejected"
        );
    }

    // 4. Sub-receipt receipt_digest rejects malformed non-64-hex digests.
    for bad_sub_digest in [
        "sha256:abc",
        &format!("sha256:{}", "F".repeat(64)),
        "sha256:not-hex-at-all",
        "",
    ] {
        let mut subs = make_dlq_subs(0, 4, "E_VALID");
        subs[2].receipt_digest = bad_sub_digest.into();
        let bad = make_receipt(0, &fence, true, subs);
        assert!(
            matches!(
                coord.record_fixture_receipt("run-strict-meta", "slot-0", &fence, &bad, &producer),
                Err(Error::Invalid(_))
            ),
            "expected invalid sub_receipt receipt_digest {bad_sub_digest:?} to be rejected"
        );
    }
}

// ============================================================================
// Review 08 Finding 1: persist_roaring_bitmap verifies existing CAS bytes
// ============================================================================

#[test]
fn build_manifest_and_dlq_manifest_reject_corrupt_existing_bitmap_cas_entry() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-corrupt-bitmap", 0, 1);

    let fence =
        acquire_test_slot(&mut coord, "run-corrupt-bitmap", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-bitmap-cas".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 8,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-corrupt-bitmap", "slot-0", &fence, &producer, None)
        .unwrap();

    // Batch 0: 4 admitted shards (0..4).
    let r0 = make_receipt_with_rows(0, 12, &fence, false, vec![]);
    let fence = coord
        .record_fixture_receipt("run-corrupt-bitmap", "slot-0", &fence, &r0, &producer)
        .unwrap();

    // Batch 1: 4 DLQ shards (4..8).
    let subs1 = make_dlq_subs_with_rows(4, 8, 0, "E_BITMAP_CAS");
    let r1 = make_receipt_with_rows(1, 0, &fence, true, subs1);
    let fence = coord
        .record_fixture_receipt("run-corrupt-bitmap", "slot-0", &fence, &r1, &producer)
        .unwrap();

    let (_fence, reports) = coord
        .compact_all_contiguous("run-corrupt-bitmap", "slot-0", &fence, None)
        .unwrap();
    let frontier = reports.last().unwrap().new_frontier.clone();

    // Inject corrupt bytes at the admitted bitmap CAS key.
    let admitted_bytes = encode_roaring32(&[0, 1, 2, 3]);
    let admitted_digest = merkle::compute_bitmap_digest(&admitted_bytes);
    let admitted_key = bitmap_cas_key(&admitted_digest).unwrap();
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: admitted_key.clone(),
                value: b"corrupt-admitted-bitmap-bytes".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    assert!(matches!(
        coord.build_manifest_ref(&frontier),
        Err(Error::CorruptCasEntry { ref key, .. }) if key == &admitted_key
    ));

    // Restore canonical admitted bitmap bytes -> build_manifest_ref succeeds.
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: admitted_key,
                value: admitted_bytes,
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);
    let manifest = coord.build_manifest_ref(&frontier).unwrap();
    assert_eq!(manifest.shard_count, 4);
    assert_eq!(manifest.roaring_bitmap_digest, admitted_digest);

    // Inject corrupt bytes at the DLQ bitmap CAS key.
    let dlq_bytes = encode_roaring32(&[4, 5, 6, 7]);
    let dlq_digest = merkle::compute_bitmap_digest(&dlq_bytes);
    let dlq_key = bitmap_cas_key(&dlq_digest).unwrap();
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: dlq_key.clone(),
                value: b"corrupt-dlq-bitmap-bytes".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    assert!(matches!(
        coord.build_dlq_manifest_ref(&frontier),
        Err(Error::CorruptCasEntry { ref key, .. }) if key == &dlq_key
    ));

    // Restore canonical DLQ bitmap bytes -> build_dlq_manifest_ref succeeds.
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: dlq_key,
                value: dlq_bytes,
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);
    let dlq_manifest = coord.build_dlq_manifest_ref(&frontier).unwrap();
    assert_eq!(dlq_manifest.shard_count, 4);
    assert_eq!(dlq_manifest.roaring_bitmap_digest, dlq_digest);
}

// ============================================================================
// Review 08 Finding 2: Strict sha256 validation on pin_digest & initial_frontier_digest
// ============================================================================

#[test]
fn run_root_header_and_init_for_batch_reject_malformed_sha256_digests() {
    let bad_digests = [
        "".to_string(),
        "sha256:init".to_string(),
        "sha256:pin".to_string(),
        "sha256:abc".to_string(),
        format!("sha256:{}", "A".repeat(64)),
        format!("sha256:{}", "g".repeat(64)),
        "a".repeat(64),
        format!("md5:{}", "0".repeat(64)),
    ];

    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );

    // 1. RunRootHeader::new and RunRootHeader::encode_checked / register_run reject bad pin_digest.
    for bad in &bad_digests {
        assert!(
            matches!(
                RunRootHeader::new("run-bad-pin", 0, None, bad.clone(), 1),
                Err(Error::Invalid("pin_digest"))
            ),
            "RunRootHeader::new must reject malformed pin_digest {bad:?}"
        );

        let mut mutated =
            RunRootHeader::new("run-bad-pin", 0, None, test_digest("valid-pin"), 1).unwrap();
        mutated.pin_digest = bad.clone();
        assert!(
            matches!(mutated.encode_checked(), Err(Error::Invalid("pin_digest"))),
            "RunRootHeader::encode_checked must reject malformed pin_digest {bad:?}"
        );
        assert!(
            matches!(
                coord.register_run(&mutated),
                Err(Error::Invalid("pin_digest"))
            ),
            "register_run must reject malformed pin_digest {bad:?}"
        );
    }

    // 2. init_for_batch rejects malformed initial_frontier_digest.
    register_test_run(&mut coord, "run-bad-frontier", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-bad-frontier", "slot-0", "owner-1", 0).unwrap();
    for bad in &bad_digests {
        assert!(
            matches!(
                coord.init_for_batch(
                    "run-bad-frontier",
                    "slot-0",
                    &fence,
                    &fixture_producer(ForBatchConfig {
                        for_batch_id: "fb-bad-frontier".into(),
                        buffer_batches: 8,
                        batch_size: 4,
                        total_shards: 4,
                        initial_frontier_digest: bad.clone(),
                    }),
                    None,
                ),
                Err(Error::Invalid("initial_frontier_digest"))
            ),
            "init_for_batch must reject malformed initial_frontier_digest {bad:?}"
        );
    }
}

// ============================================================================
// Review 08 Finding 3: Compaction guards new Merkle & sub-receipt CAS keys with CreateRevisionEqual(0)
// ============================================================================

struct InjectOnTxnBackend {
    inner: InMemoryEtcd,
    race_target: Option<(String, Vec<u8>)>,
    race_trigger: Option<String>,
}

impl EtcdBackend for InjectOnTxnBackend {
    fn get(&self, key: &str) -> afl_engine::cluster::Result<Option<afl_engine::cluster::KvEntry>> {
        self.inner.get(key)
    }

    fn get_prefix(
        &self,
        prefix: &str,
    ) -> afl_engine::cluster::Result<Vec<afl_engine::cluster::KvEntry>> {
        self.inner.get_prefix(prefix)
    }

    fn txn(
        &mut self,
        req: TxnRequest,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::TxnResponse> {
        if let Some((ref target_key, _)) = self.race_target {
            let trigger = self.race_trigger.as_ref().unwrap_or(target_key);
            let writes_target = req
                .success
                .iter()
                .any(|op| matches!(op, TxnOp::Put { key, .. } if key == trigger));
            if writes_target {
                let (key, value) = self.race_target.take().unwrap();
                let injected = self.inner.txn(TxnRequest {
                    compares: vec![],
                    success: vec![TxnOp::Put {
                        key,
                        value,
                        lease_id: None,
                    }],
                    failure: vec![],
                })?;
                assert!(injected.succeeded);
            }
        }
        self.inner.txn(req)
    }

    fn compact(
        &mut self,
        revision: u64,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.compact(revision)
    }

    fn mvcc_status(&self) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.mvcc_status()
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.grant_lease(ttl_secs)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.keepalive_lease(lease_id)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<()> {
        self.inner.revoke_lease(lease_id)
    }
}

#[test]
fn compaction_guards_new_cas_keys_with_create_revision_zero_against_concurrent_creation() {
    let backend = InjectOnTxnBackend {
        inner: InMemoryEtcd::new(InMemoryEtcdConfig::default()),
        race_target: None,
        race_trigger: None,
    };
    let mut coord = ClusterCoordinator::new(backend, MvccBudget::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();

    let header =
        RunRootHeader::new("run-cas-race", 0, None, test_digest("pin-cas-race"), 1).unwrap();
    coord.register_run(&header).unwrap();

    let fence = acquire_test_slot(&mut coord, "run-cas-race", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-cas-race".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 4,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-cas-race", "slot-0", &fence, &producer, None)
        .unwrap();

    let subs = make_dlq_subs_with_rows(0, 4, 0, "E_CAS_RACE");
    let receipt = make_receipt_with_rows(0, 0, &fence, true, subs.clone());
    let fence = coord
        .record_fixture_receipt("run-cas-race", "slot-0", &fence, &receipt, &producer)
        .unwrap();

    let persisted_subs = merkle::encode_sub_receipts_cas(&subs).unwrap();
    let (leaf, _) = afl_engine::cluster::MerkleLeafEntry::from_receipt(&receipt).unwrap();
    let (_, merkle_nodes) = merkle::append_leaves(coord.backend(), None, 0, vec![leaf]).unwrap();
    let merkle_key = merkle_nodes[0].key.clone();
    let r_key = receipt_key("run-cas-race", "fb-cas-race", 0).unwrap();

    // Case A: Concurrent writer creates the sub-receipt CAS key between get() and txn().
    let conflicting_sub = b"concurrent-corrupt-sub-cas".to_vec();
    coord.backend_mut().race_target = Some((persisted_subs.key.clone(), conflicting_sub.clone()));
    assert!(matches!(
        coord.compact_for_batch_slice("run-cas-race", "slot-0", &fence, None),
        Err(Error::CasConflict { .. })
    ));
    // Conflicting CAS value was NOT silently overwritten, and receipt was NOT deleted.
    assert_eq!(
        coord
            .backend()
            .get(&persisted_subs.key)
            .unwrap()
            .unwrap()
            .value,
        conflicting_sub
    );
    assert!(coord.backend().get(&r_key).unwrap().is_some());

    // Restore canonical sub-receipt CAS bytes so we can test the Merkle node CAS race.
    let resp = coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: persisted_subs.key.clone(),
                value: persisted_subs.bytes.clone(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(resp.succeeded);

    // Case B: Concurrent writer creates the Merkle node CAS key between get() and txn().
    let conflicting_merkle = b"concurrent-corrupt-merkle-cas".to_vec();
    coord.backend_mut().race_target = Some((merkle_key.clone(), conflicting_merkle.clone()));
    assert!(matches!(
        coord.compact_for_batch_slice("run-cas-race", "slot-0", &fence, None),
        Err(Error::CasConflict { .. })
    ));
    assert_eq!(
        coord.backend().get(&merkle_key).unwrap().unwrap().value,
        conflicting_merkle
    );
    assert!(coord.backend().get(&r_key).unwrap().is_some());
    let (slot, _) = coord.read_slot("run-cas-race", "slot-0").unwrap();
    assert_eq!(slot.batch.as_ref().unwrap().last_compacted, 0);
}

// ============================================================================
// Review 08 Finding 4: for_batch_id validated strictly as AFL Identifier
// ============================================================================

#[test]
fn for_batch_id_rejects_leading_digits_colons_and_invalid_identifiers() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-bad-fbid", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-bad-fbid", "slot-0", "owner-1", 0).unwrap();

    for bad_id in ["1batch", "0_fb", "a:b", "fb:1", "-fb", ".fb", "", "fb 1"] {
        assert!(
            matches!(
                coord.init_for_batch(
                    "run-bad-fbid",
                    "slot-0",
                    &fence,
                    &fixture_producer(ForBatchConfig {
                        for_batch_id: bad_id.into(),
                        buffer_batches: 8,
                        batch_size: 4,
                        total_shards: 4,
                        initial_frontier_digest: test_digest("init"),
                    }),
                    None,
                ),
                Err(Error::Invalid("for_batch_id"))
            ),
            "init_for_batch must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                coord.get_completed_batch("run-bad-fbid", bad_id),
                Err(Error::Invalid("for_batch_id"))
            ),
            "get_completed_batch must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                coord.complete_for_batch("run-bad-fbid", "slot-0", bad_id, &fence, None),
                Err(Error::Invalid("for_batch_id"))
            ),
            "complete_for_batch must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                coord.live_receipt_count("run-bad-fbid", bad_id),
                Err(Error::Invalid("for_batch_id"))
            ),
            "live_receipt_count must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                afl_engine::cluster::batch_claim_key("run-bad-fbid", bad_id),
                Err(Error::Invalid("for_batch_id"))
            ),
            "batch_claim_key must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                afl_engine::cluster::completed_batch_key("run-bad-fbid", bad_id),
                Err(Error::Invalid("for_batch_id"))
            ),
            "completed_batch_key must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                receipt_key("run-bad-fbid", bad_id, 0),
                Err(Error::Invalid("for_batch_id"))
            ),
            "receipt_key must reject invalid for_batch_id {bad_id:?}"
        );
        assert!(
            matches!(
                afl_engine::cluster::receipts_prefix("run-bad-fbid", bad_id),
                Err(Error::Invalid("for_batch_id"))
            ),
            "receipts_prefix must reject invalid for_batch_id {bad_id:?}"
        );
    }
}

// ============================================================================
// Review 09 Finding 1: Compaction slices stay under max_txn_request_bytes (1 MiB default)
// ============================================================================

#[test]
fn compaction_splits_slices_under_max_txn_request_bytes_and_rejects_oversized_single_receipt() {
    // Validating max_txn_request_bytes == 0 fails closed.
    assert!(matches!(
        ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
            .with_max_txn_request_bytes(0),
        Err(Error::Invalid(_))
    ));

    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    assert_eq!(coord.max_txn_request_bytes(), MAX_COMPACTION_TXN_BYTES);

    register_test_run(&mut coord, "run-txn-bytes", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-txn-bytes", "slot-0", "owner-1", 0).unwrap();
    let batch_count = 30u64;
    let shards_per_batch = 128u64;
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-large-subs".into(),
        buffer_batches: 64,
        batch_size: shards_per_batch as u32,
        total_shards: batch_count * shards_per_batch,
        initial_frontier_digest: test_digest("init"),
    });
    let mut fence = coord
        .init_for_batch("run-txn-bytes", "slot-0", &fence, &producer, None)
        .unwrap();

    // Build 30 receipts each with ~44 KiB of unique sub_receipts[],
    // totaling ~1.3 MiB across the 30 receipts (> 1 MiB default max_txn_request_bytes).
    for batch_idx in 0..batch_count {
        let start = batch_idx * shards_per_batch;
        let subs: Vec<SubReceipt> = (0..shards_per_batch)
            .map(|o| {
                let shard_idx = start + o;
                SubReceipt {
                    shard_idx,
                    shard_id: format!("shard_{batch_idx:03}_{o:03}_{}", "a".repeat(270)),
                    row_count: 2,
                    receipt_digest: compute_batch_item_digest(
                        format!("large-sub:{batch_idx}:{o}").as_bytes(),
                    ),
                    is_dlq: false,
                    error_code: None,
                }
            })
            .collect();
        let sub_bytes = merkle::encode_sub_receipts_cas(&subs).unwrap().bytes.len();
        assert!(
            (42 * 1024..=MAX_SUB_RECEIPTS_BYTES).contains(&sub_bytes),
            "expected ~44 KiB sub_receipts payload, got {sub_bytes} bytes"
        );
        let receipt = BatchReceipt::new(
            batch_idx,
            start,
            start + shards_per_batch,
            shards_per_batch * 2,
            &fence,
            compute_batch_item_digest(format!("large-batch:{batch_idx}").as_bytes()),
            false,
            subs,
        );
        fence = coord
            .record_fixture_receipt("run-txn-bytes", "slot-0", &fence, &receipt, &producer)
            .unwrap();
    }

    // Compaction splits cleanly across >= 2 slices without ever exceeding max_txn_request_bytes!
    let (_fence, reports) = coord
        .compact_all_contiguous("run-txn-bytes", "slot-0", &fence, None)
        .unwrap();
    assert!(
        reports.len() >= 2,
        "expected 30 x ~44 KiB receipts to split across >= 2 slices under 1 MiB budget, got {} slice(s)",
        reports.len()
    );
    assert_eq!(
        coord
            .live_receipt_count("run-txn-bytes", "fb-large-subs")
            .unwrap(),
        0
    );
    assert!(
        coord.backend().max_txn_request_bytes_seen() <= MAX_COMPACTION_TXN_BYTES,
        "observed Txn request of {} bytes exceeded limit {}",
        coord.backend().max_txn_request_bytes_seen(),
        MAX_COMPACTION_TXN_BYTES
    );

    let frontier = reports.last().unwrap().new_frontier.clone();
    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    assert_eq!(leaves.len(), batch_count as usize);

    // If even 1 single receipt cannot fit under max_txn_request_bytes, return Error::TxnRequestTooLarge
    // and leave the receipt intact.
    let mut tiny_coord = ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
        .with_max_txn_request_bytes(4096)
        .unwrap();
    tiny_coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    register_test_run(&mut tiny_coord, "run-txn-tiny", 0, 1);
    let tfence =
        acquire_test_slot(&mut tiny_coord, "run-txn-tiny", "slot-0", "owner-1", 0).unwrap();
    let tiny_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-tiny".into(),
        buffer_batches: 8,
        batch_size: 64,
        total_shards: 64,
        initial_frontier_digest: test_digest("init"),
    });
    let tfence = tiny_coord
        .init_for_batch("run-txn-tiny", "slot-0", &tfence, &tiny_producer, None)
        .unwrap();
    let big_subs: Vec<SubReceipt> = (0..64u64)
        .map(|i| SubReceipt {
            shard_idx: i,
            shard_id: format!("shard_{i:03}_{}", "b".repeat(120)),
            row_count: 1,
            receipt_digest: format!("sha256:{i:064x}"),
            is_dlq: false,
            error_code: None,
        })
        .collect();
    let big_receipt = BatchReceipt::new(
        0,
        0,
        64,
        64,
        &tfence,
        compute_batch_item_digest(b"single-too-big"),
        false,
        big_subs,
    );
    let tfence = tiny_coord
        .record_fixture_receipt(
            "run-txn-tiny",
            "slot-0",
            &tfence,
            &big_receipt,
            &tiny_producer,
        )
        .unwrap();
    assert!(matches!(
        tiny_coord.compact_for_batch_slice("run-txn-tiny", "slot-0", &tfence, None),
        Err(Error::TxnRequestTooLarge { actual, max: 4096 }) if actual > 4096
    ));
    assert_eq!(
        tiny_coord
            .live_receipt_count("run-txn-tiny", "fb-tiny")
            .unwrap(),
        1
    );
}

// ============================================================================
// Review 09 Finding 2: Mixed batches preserve per-outcome row counts in output vs DLQ manifests
// ============================================================================

#[test]
fn mixed_batch_preserves_per_outcome_row_counts_in_output_and_dlq_manifests() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-mixed-rows", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-mixed-rows", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-mixed".into(),
        buffer_batches: 8,
        batch_size: 2,
        total_shards: 2,
        initial_frontier_digest: test_digest("init"),
    });
    let fence = coord
        .init_for_batch("run-mixed-rows", "slot-0", &fence, &producer, None)
        .unwrap();

    // Mismatched sub_receipt row_count sum (10 + 20 != 99) is rejected!
    let mismatched_subs = vec![
        SubReceipt {
            shard_idx: 0,
            shard_id: "shard_0".into(),
            row_count: 10,
            receipt_digest: format!("sha256:{:064x}", 10u64),
            is_dlq: false,
            error_code: None,
        },
        SubReceipt {
            shard_idx: 1,
            shard_id: "shard_1".into(),
            row_count: 20,
            receipt_digest: format!("sha256:{:064x}", 20u64),
            is_dlq: true,
            error_code: Some("E_BAD_ROW".into()),
        },
    ];
    let bad_sum_receipt = BatchReceipt::new(
        0,
        0,
        2,
        99,
        &fence,
        compute_batch_item_digest(b"mixed-bad-sum"),
        true,
        mismatched_subs.clone(),
    );
    assert!(matches!(
        coord.record_fixture_receipt(
            "run-mixed-rows",
            "slot-0",
            &fence,
            &bad_sum_receipt,
            &producer
        ),
        Err(Error::Invalid(_))
    ));

    // Mixed batch: shard 0 succeeded with 10 rows, shard 1 quarantined with 20 rows (total 30).
    let mixed_receipt = BatchReceipt::new(
        0,
        0,
        2,
        30,
        &fence,
        compute_batch_item_digest(b"mixed-ok"),
        true,
        mismatched_subs,
    );
    let fence = coord
        .record_fixture_receipt(
            "run-mixed-rows",
            "slot-0",
            &fence,
            &mixed_receipt,
            &producer,
        )
        .unwrap();

    let (_fence, reports) = coord
        .compact_all_contiguous("run-mixed-rows", "slot-0", &fence, None)
        .unwrap();
    let frontier = reports.last().unwrap().new_frontier.clone();

    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].row_count, 30);
    assert_eq!(leaves[0].admitted_rows, 10);
    assert_eq!(leaves[0].dlq_rows, 20);

    let output_manifest = coord.build_manifest_ref(&frontier).unwrap();
    assert_eq!(output_manifest.shard_count, 1);
    assert_eq!(output_manifest.rows, 10);
    assert_eq!(
        coord
            .load_roaring_bitmap(&output_manifest.roaring_bitmap_digest)
            .unwrap(),
        vec![0]
    );

    let dlq_manifest = coord.build_dlq_manifest_ref(&frontier).unwrap();
    assert_eq!(dlq_manifest.shard_count, 1);
    assert_eq!(dlq_manifest.rows, 20);
    assert_eq!(
        coord
            .load_roaring_bitmap(&dlq_manifest.roaring_bitmap_digest)
            .unwrap(),
        vec![1]
    );
}

// ============================================================================
// Review 10 Finding 1: Empty input manifests (total_shards == 0)
// ============================================================================

#[test]
fn empty_input_manifest_initializes_recovers_and_completes_with_canonical_empty_merkle_frontier() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-empty-manifest", 0, 1);

    let lease1 = coord.backend_mut().grant_lease(60).unwrap();
    let fence1 = coord
        .acquire_slot("run-empty-manifest", "slot-0", "owner-1", 0, Some(lease1))
        .unwrap();

    let canonical_empty_root = afl_engine::cluster::empty_merkle_root().unwrap();

    // Inject TimeoutAfterCommit on init_for_batch to verify idempotent reconciliation
    // for zero-shard batches as well.
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-empty-0".into(),
        buffer_batches: 8,
        batch_size: 4,
        total_shards: 0,
        initial_frontier_digest: test_digest("caller-placeholder"),
    });
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.init_for_batch("run-empty-manifest", "slot-0", &fence1, &producer, None),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let fence1 = coord
        .init_for_batch("run-empty-manifest", "slot-0", &fence1, &producer, None)
        .unwrap();

    // Slot frontier must be the canonical durable empty Merkle root digest.
    let (slot_after_init, _) = coord.read_slot("run-empty-manifest", "slot-0").unwrap();
    let active_batch = slot_after_init.batch.as_ref().unwrap();
    assert_eq!(active_batch.total_shards, 0);
    assert_eq!(active_batch.expected_total_batches(), 0);
    assert_eq!(active_batch.frontier, canonical_empty_root.digest);

    // No receipts can be dispatched for a zero-shard batch.
    let bogus_receipt = make_receipt(0, &fence1, false, vec![]);
    assert!(matches!(
        coord.record_fixture_receipt(
            "run-empty-manifest",
            "slot-0",
            &fence1,
            &bogus_receipt,
            &producer
        ),
        Err(Error::BatchOutOfRange {
            batch_idx: 0,
            expected_total_batches: 0
        })
    ));

    // Compaction is a clean no-op.
    assert!(
        coord
            .compact_for_batch_slice("run-empty-manifest", "slot-0", &fence1, None)
            .unwrap()
            .is_none()
    );

    // Crash owner-1 and recover on owner-2 before completion.
    coord.backend_mut().revoke_lease(lease1).unwrap();
    let lease2 = coord.backend_mut().grant_lease(60).unwrap();
    let (fence2, recovered_slot) = coord
        .recover_slot("run-empty-manifest", "slot-0", "owner-2", Some(lease2))
        .unwrap();
    let recovered_batch = recovered_slot.batch.as_ref().unwrap();
    assert_eq!(recovered_batch.id, "fb-empty-0");
    assert_eq!(recovered_batch.total_shards, 0);
    assert_eq!(recovered_batch.last_compacted, 0);
    assert_eq!(recovered_batch.contiguous, 0);
    assert_eq!(recovered_batch.frontier, canonical_empty_root.digest);

    // Complete the zero-shard batch on the recovered owner without dispatching any receipts.
    let (fence2, completed) = coord
        .complete_for_batch("run-empty-manifest", "slot-0", "fb-empty-0", &fence2, None)
        .unwrap();
    assert_eq!(completed.frontier, canonical_empty_root.digest);
    assert_eq!(completed.last_compacted_cursor, 0);
    assert_eq!(completed.dlq_count, 0);
    assert_eq!(completed.total_rows, 0);
    assert_eq!(
        coord
            .get_completed_batch("run-empty-manifest", "fb-empty-0")
            .unwrap(),
        Some(completed.clone())
    );

    // Merkle frontier is durable and reconstructs to an empty leaf list.
    let leaves = coord
        .reconstruct_merkle_leaves(&completed.frontier)
        .unwrap();
    assert!(leaves.is_empty());

    // Both output and DLQ manifests are valid empty ManifestRefs with durable empty Roaring32 bitmaps.
    let output_manifest = coord.build_manifest_ref(&completed.frontier).unwrap();
    assert_eq!(output_manifest.digest, canonical_empty_root.digest);
    assert_eq!(output_manifest.shard_count, 0);
    assert_eq!(output_manifest.rows, 0);
    assert!(
        coord
            .load_roaring_bitmap(&output_manifest.roaring_bitmap_digest)
            .unwrap()
            .is_empty()
    );

    let dlq_manifest = coord.build_dlq_manifest_ref(&completed.frontier).unwrap();
    assert_eq!(dlq_manifest.digest, canonical_empty_root.digest);
    assert_eq!(dlq_manifest.shard_count, 0);
    assert_eq!(dlq_manifest.rows, 0);
    assert!(
        coord
            .load_roaring_bitmap(&dlq_manifest.roaring_bitmap_digest)
            .unwrap()
            .is_empty()
    );

    // A subsequent empty for_batch on the same slot reuses the existing canonical empty CAS node.
    let fence2 = coord
        .init_for_batch(
            "run-empty-manifest",
            "slot-0",
            &fence2,
            &fixture_producer(ForBatchConfig {
                for_batch_id: "fb-empty-1".into(),
                buffer_batches: 8,
                batch_size: 4,
                total_shards: 0,
                initial_frontier_digest: canonical_empty_root.digest.clone(),
            }),
            None,
        )
        .unwrap();
    let (_fence2, completed2) = coord
        .complete_for_batch("run-empty-manifest", "slot-0", "fb-empty-1", &fence2, None)
        .unwrap();
    assert_eq!(completed2.frontier, canonical_empty_root.digest);
}

// ============================================================================
// Review 10 Finding 2: HTTP/JSON base64 wire payload stays within 1 MiB budget
// ============================================================================

struct WireSizeRecordingBackend {
    inner: InMemoryEtcd,
    txn_wire_sizes: Vec<usize>,
}

impl WireSizeRecordingBackend {
    fn new() -> Self {
        Self {
            inner: InMemoryEtcd::new(InMemoryEtcdConfig::default()),
            txn_wire_sizes: Vec::new(),
        }
    }
}

impl EtcdBackend for WireSizeRecordingBackend {
    fn get(&self, key: &str) -> afl_engine::cluster::Result<Option<afl_engine::cluster::KvEntry>> {
        self.inner.get(key)
    }

    fn get_prefix(
        &self,
        prefix: &str,
    ) -> afl_engine::cluster::Result<Vec<afl_engine::cluster::KvEntry>> {
        self.inner.get_prefix(prefix)
    }

    fn txn(
        &mut self,
        req: afl_engine::cluster::TxnRequest,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::TxnResponse> {
        let wire_bytes = req.to_http_json_bytes()?;
        self.txn_wire_sizes.push(wire_bytes.len());
        self.inner.txn(req)
    }

    fn compact(
        &mut self,
        revision: u64,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.compact(revision)
    }

    fn mvcc_status(&self) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.mvcc_status()
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.grant_lease(ttl_secs)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.keepalive_lease(lease_id)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<()> {
        self.inner.revoke_lease(lease_id)
    }
}

#[test]
fn compaction_enforces_exact_http_json_wire_payload_under_1mib_with_base64_expansion() {
    let mut coord = ClusterCoordinator::new(WireSizeRecordingBackend::new(), MvccBudget::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    let header = RunRootHeader::new("run-http-wire", 0, None, test_digest("pin"), 1).unwrap();
    coord.register_run(&header).unwrap();

    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let fence = coord
        .acquire_slot("run-http-wire", "slot-0", "owner-1", 0, Some(lease))
        .unwrap();

    // 20 receipts x ~43 KiB raw sub_receipts each:
    // Raw sum is ~860 KiB (< 1 MiB), which would slip past raw-byte estimates,
    // while HTTP/JSON base64 expansion pushes the combined wire payload above 1.1 MiB (> 1 MiB).
    let batch_size = 200u32;
    let batch_count = 20u64;
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-wire-boundary".into(),
        buffer_batches: 64,
        batch_size,
        total_shards: batch_count * u64::from(batch_size),
        initial_frontier_digest: test_digest("init"),
    });
    let mut fence = coord
        .init_for_batch("run-http-wire", "slot-0", &fence, &producer, None)
        .unwrap();

    for batch_idx in 0..batch_count {
        let start = batch_idx * u64::from(batch_size);
        let subs: Vec<SubReceipt> = (0..u64::from(batch_size))
            .map(|offset| {
                let shard_idx = start + offset;
                SubReceipt {
                    shard_idx,
                    shard_id: format!("shard_{batch_idx:03}_{offset:03}_{}", "x".repeat(142)),
                    row_count: 1,
                    receipt_digest: format!("sha256:{shard_idx:064x}"),
                    is_dlq: false,
                    error_code: None,
                }
            })
            .collect();
        let raw_sub_len = merkle::encode_sub_receipts_cas(&subs).unwrap().bytes.len();
        assert!(
            (40_000..=MAX_SUB_RECEIPTS_BYTES).contains(&raw_sub_len),
            "expected ~43 KiB raw sub_receipts payload, got {raw_sub_len}"
        );
        let receipt = BatchReceipt::new(
            batch_idx,
            start,
            start + u64::from(batch_size),
            u64::from(batch_size),
            &fence,
            compute_batch_item_digest(format!("wire-batch-{batch_idx}").as_bytes()),
            false,
            subs,
        );
        fence = coord
            .record_fixture_receipt("run-http-wire", "slot-0", &fence, &receipt, &producer)
            .unwrap();
    }

    let txn_count_before = coord.backend().txn_wire_sizes.len();
    let (_fence, reports) = coord
        .compact_all_contiguous("run-http-wire", "slot-0", &fence, None)
        .unwrap();

    assert!(
        reports.len() >= 2,
        "20 x ~43 KiB receipts (>1 MiB base64 JSON) must split into >= 2 compaction slices, got {}",
        reports.len()
    );

    let compaction_wire_sizes = &coord.backend().txn_wire_sizes[txn_count_before..];
    assert_eq!(compaction_wire_sizes.len(), reports.len());
    let max_wire_bytes = compaction_wire_sizes.iter().copied().max().unwrap();
    assert!(
        max_wire_bytes <= MAX_COMPACTION_TXN_BYTES,
        "actual serialized HTTP/JSON Txn wire payload {max_wire_bytes} exceeded 1 MiB limit {MAX_COMPACTION_TXN_BYTES}"
    );
    assert!(
        max_wire_bytes > 700_000,
        "expected compaction slice near the 1 MiB boundary, got {max_wire_bytes} bytes"
    );
    assert_eq!(
        coord.backend().inner.max_txn_request_bytes_seen(),
        max_wire_bytes
    );

    let frontier = reports.last().unwrap().new_frontier.clone();
    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    assert_eq!(leaves.len(), batch_count as usize);
}

// ============================================================================
// Review 10 Finding 3: Compaction byte budget cannot be raised above 1 MiB
// ============================================================================

#[test]
fn with_max_txn_request_bytes_rejects_above_1mib_and_retains_lower_limits() {
    assert!(matches!(
        ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
            .with_max_txn_request_bytes(0),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
            .with_max_txn_request_bytes(MAX_COMPACTION_TXN_BYTES + 1),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
            .with_max_txn_request_bytes(usize::MAX),
        Err(Error::Invalid(_))
    ));

    let at_cap = ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default())
        .with_max_txn_request_bytes(MAX_COMPACTION_TXN_BYTES)
        .unwrap();
    assert_eq!(at_cap.max_txn_request_bytes(), MAX_COMPACTION_TXN_BYTES);

    // Lower custom limit remains supported and is strictly enforced on the HTTP/JSON wire payload.
    let lower_limit = 256 * 1024;
    let mut coord = ClusterCoordinator::new(WireSizeRecordingBackend::new(), MvccBudget::default())
        .with_max_txn_request_bytes(lower_limit)
        .unwrap();
    assert_eq!(coord.max_txn_request_bytes(), lower_limit);

    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    let header = RunRootHeader::new("run-lower-limit", 0, None, test_digest("pin"), 1).unwrap();
    coord.register_run(&header).unwrap();

    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let fence = coord
        .acquire_slot("run-lower-limit", "slot-0", "owner-1", 0, Some(lease))
        .unwrap();

    let batch_size = 180u32;
    let batch_count = 10u64;
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-lower-limit".into(),
        buffer_batches: 32,
        batch_size,
        total_shards: batch_count * u64::from(batch_size),
        initial_frontier_digest: test_digest("init"),
    });
    let mut fence = coord
        .init_for_batch("run-lower-limit", "slot-0", &fence, &producer, None)
        .unwrap();

    for batch_idx in 0..batch_count {
        let start = batch_idx * u64::from(batch_size);
        let subs: Vec<SubReceipt> = (0..u64::from(batch_size))
            .map(|offset| {
                let shard_idx = start + offset;
                SubReceipt {
                    shard_idx,
                    shard_id: format!("shard_{batch_idx:03}_{offset:03}_{}", "y".repeat(170)),
                    row_count: 1,
                    receipt_digest: format!("sha256:{shard_idx:064x}"),
                    is_dlq: false,
                    error_code: None,
                }
            })
            .collect();
        let receipt = BatchReceipt::new(
            batch_idx,
            start,
            start + u64::from(batch_size),
            u64::from(batch_size),
            &fence,
            compute_batch_item_digest(format!("lower-limit-{batch_idx}").as_bytes()),
            false,
            subs,
        );
        fence = coord
            .record_fixture_receipt("run-lower-limit", "slot-0", &fence, &receipt, &producer)
            .unwrap();
    }

    let txn_count_before = coord.backend().txn_wire_sizes.len();
    let (_fence, reports) = coord
        .compact_all_contiguous("run-lower-limit", "slot-0", &fence, None)
        .unwrap();
    assert!(
        reports.len() >= 3,
        "expected >= 3 slices under 256 KiB wire limit, got {}",
        reports.len()
    );
    for &wire_bytes in &coord.backend().txn_wire_sizes[txn_count_before..] {
        assert!(
            wire_bytes <= lower_limit,
            "wire payload {wire_bytes} exceeded configured lower limit {lower_limit}"
        );
    }

    let frontier = reports.last().unwrap().new_frontier.clone();
    let leaves = coord.reconstruct_merkle_leaves(&frontier).unwrap();
    assert_eq!(leaves.len(), batch_count as usize);
}

// ============================================================================
// Review 11 Finding 1: register_run reconciles TimeoutAfterCommit even at tier
// capacity and rejects conflicting headers
// ============================================================================

#[test]
fn register_run_reconciles_timeout_after_commit_at_tier_capacity_and_rejects_conflict() {
    let quotas = DepthQuotaConfig {
        tiers: [
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 2,
            },
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 2,
            },
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 2,
            },
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 2,
            },
            DepthQuotaTier {
                active_cap: 4,
                suspended_cap: 2,
            },
        ],
    };
    let mut coord = new_coordinator(InMemoryEtcdConfig::default(), MvccBudget::default(), quotas);

    // Registering a 4-slot run saturates depth tier 0 (4 / 4 active slots).
    let header =
        RunRootHeader::new("run-timeout-cap", 0, None, test_digest("pin-orig"), 4).unwrap();
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.register_run(&header),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    // Confirm the Txn committed and depth tier 0 is now at full capacity (0 available).
    let (tier_after_timeout, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(tier_after_timeout.active_available(), 0);
    assert_eq!(
        tier_after_timeout.active.get("run-timeout-cap").copied(),
        Some(4)
    );
    let commits_after_timeout = coord.backend().txn_commits();

    // Exact retry MUST reconcile idempotently and return Ok(()) even though tier 0 is saturated,
    // without issuing another committing Txn or double-charging quota.
    coord.register_run(&header).unwrap();
    assert_eq!(coord.backend().txn_commits(), commits_after_timeout);
    let (tier_after_retry, _) = quota::read_tier(coord.backend(), 0).unwrap();
    assert_eq!(
        tier_after_retry.active.get("run-timeout-cap").copied(),
        Some(4)
    );
    assert_eq!(tier_after_retry.active_available(), 0);

    // Conflicting headers for the same run_id MUST be rejected with AlreadyExists (not
    // DepthTierSaturated), whether pin_digest, reserved_slots, or metadata differ.
    let conflict_pin =
        RunRootHeader::new("run-timeout-cap", 0, None, test_digest("pin-other"), 4).unwrap();
    assert!(matches!(
        coord.register_run(&conflict_pin),
        Err(Error::AlreadyExists {
            resource: "run root header",
            ..
        })
    ));

    let conflict_slots =
        RunRootHeader::new("run-timeout-cap", 0, None, test_digest("pin-orig"), 2).unwrap();
    assert!(matches!(
        coord.register_run(&conflict_slots),
        Err(Error::AlreadyExists {
            resource: "run root header",
            ..
        })
    ));

    let mut conflict_meta = header.clone();
    conflict_meta
        .metadata
        .insert("extra".into(), json!("different"));
    assert!(matches!(
        coord.register_run(&conflict_meta),
        Err(Error::AlreadyExists {
            resource: "run root header",
            ..
        })
    ));

    // A genuinely new run at saturated depth 0 still fails closed with DepthTierSaturated.
    let unrelated = RunRootHeader::new("run-other-d0", 0, None, test_digest("pin-new"), 1).unwrap();
    assert!(matches!(
        coord.register_run(&unrelated),
        Err(Error::DepthTierSaturated {
            depth: 0,
            pool: "active",
            requested: 1,
            available: 0,
            cap: 4,
        })
    ));
}

// ============================================================================
// Review 11 Finding 2: Large Roaring32 bitmaps persist in bounded CAS chunks
// strictly under the 1 MiB HTTP/JSON wire cap and reconstruct identically
// ============================================================================

struct WireCapEnforcingBackend {
    inner: InMemoryEtcd,
    max_wire_bytes: usize,
    max_wire_bytes_seen: usize,
    wire_cap_violations: usize,
}

impl WireCapEnforcingBackend {
    fn new(max_wire_bytes: usize) -> Self {
        Self {
            inner: InMemoryEtcd::default(),
            max_wire_bytes,
            max_wire_bytes_seen: 0,
            wire_cap_violations: 0,
        }
    }
}

impl EtcdBackend for WireCapEnforcingBackend {
    fn get(&self, key: &str) -> afl_engine::cluster::Result<Option<afl_engine::cluster::KvEntry>> {
        self.inner.get(key)
    }

    fn get_prefix(
        &self,
        prefix: &str,
    ) -> afl_engine::cluster::Result<Vec<afl_engine::cluster::KvEntry>> {
        self.inner.get_prefix(prefix)
    }

    fn txn(
        &mut self,
        req: TxnRequest,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::TxnResponse> {
        let wire_bytes = req.to_http_json_bytes()?.len();
        self.max_wire_bytes_seen = self.max_wire_bytes_seen.max(wire_bytes);
        if wire_bytes > self.max_wire_bytes {
            self.wire_cap_violations += 1;
            return Err(Error::TxnRequestTooLarge {
                actual: wire_bytes,
                max: self.max_wire_bytes,
            });
        }
        self.inner.txn(req)
    }

    fn compact(
        &mut self,
        revision: u64,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.compact(revision)
    }

    fn mvcc_status(&self) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.mvcc_status()
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.grant_lease(ttl_secs)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.keepalive_lease(lease_id)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<()> {
        self.inner.revoke_lease(lease_id)
    }
}

#[test]
fn large_roaring_bitmap_persists_in_bounded_chunks_under_wire_cap_and_reconstructs_identically() {
    // 105 dense bitmap containers (each > 4096 elements => 8192 bytes each) yields ~841 KiB raw
    // Roaring32 bytes, which expands to ~1.12 MiB in base64 JSON (> 1 MiB MAX_COMPACTION_TXN_BYTES).
    let containers = 105u32;
    let elems_per_container = 4097u32;
    let mut shards = Vec::with_capacity((containers * elems_per_container) as usize);
    for hi in 0..containers {
        let base = hi << 16;
        for lo in 0..elems_per_container {
            shards.push(base | lo);
        }
    }

    let raw_bytes = encode_roaring32(&shards);
    assert!(
        raw_bytes.len() > 800 * 1024,
        "expected >800 KiB raw bitmap, got {} bytes",
        raw_bytes.len()
    );
    let b64_len = raw_bytes.len().div_ceil(3) * 4;
    assert!(
        b64_len > MAX_COMPACTION_TXN_BYTES,
        "expected base64 payload ({b64_len}) to exceed 1 MiB ({MAX_COMPACTION_TXN_BYTES})"
    );
    let expected_digest = merkle::compute_bitmap_digest(&raw_bytes);

    let mut backend = WireCapEnforcingBackend::new(MAX_COMPACTION_TXN_BYTES);
    let budget = MvccBudget::default();

    let digest =
        merkle::persist_roaring_bitmap(&mut backend, &shards, &budget, MAX_COMPACTION_TXN_BYTES)
            .unwrap();
    assert_eq!(digest, expected_digest);
    assert_eq!(backend.wire_cap_violations, 0);
    assert!(
        backend.max_wire_bytes_seen <= MAX_COMPACTION_TXN_BYTES,
        "wire bytes {} exceeded cap {}",
        backend.max_wire_bytes_seen,
        MAX_COMPACTION_TXN_BYTES
    );

    // Must have persisted across multiple bounded CAS chunks.
    let chunk_entries = backend
        .get_prefix(afl_engine::cluster::BITMAP_CHUNK_CAS_PREFIX)
        .unwrap();
    assert!(
        chunk_entries.len() >= 2,
        "expected >= 2 bitmap chunks, got {}",
        chunk_entries.len()
    );

    // Reconstructing via load_roaring_bitmap must verify all chunks + overall digest and
    // return the exact original shard indices.
    let decoded = merkle::load_roaring_bitmap(&backend, &digest).unwrap();
    assert_eq!(decoded, shards);

    // Re-persisting the same large bitmap is idempotent and issues zero new commits.
    let commits_before = backend.inner.txn_commits();
    let digest_again =
        merkle::persist_roaring_bitmap(&mut backend, &shards, &budget, MAX_COMPACTION_TXN_BYTES)
            .unwrap();
    assert_eq!(digest_again, expected_digest);
    assert_eq!(backend.inner.txn_commits(), commits_before);

    // Corrupting any persisted chunk must fail closed on load and on re-persist.
    let first_chunk_key = chunk_entries[0].key.clone();
    backend
        .inner
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: first_chunk_key.clone(),
                value: b"corrupted-chunk-bytes".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(matches!(
        merkle::load_roaring_bitmap(&backend, &digest),
        Err(Error::CorruptState { ref key, .. }) if key == &first_chunk_key
    ));
    assert!(matches!(
        merkle::persist_roaring_bitmap(&mut backend, &shards, &budget, MAX_COMPACTION_TXN_BYTES),
        Err(Error::CorruptCasEntry { .. })
    ));
}

// ============================================================================
// Review 11 Finding 3: Concurrent coordinators cannot consume the same reserved
// MVCC revision or storage headroom floor
// ============================================================================

#[derive(Clone)]
struct SharedBarrierEtcd {
    inner: std::sync::Arc<std::sync::Mutex<InMemoryEtcd>>,
    status_barrier: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<std::sync::Barrier>>>>,
}

impl SharedBarrierEtcd {
    fn new(inner: InMemoryEtcd) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(inner)),
            status_barrier: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn arm_status_barrier(&self, parties: usize) {
        *self.status_barrier.lock().unwrap() =
            Some(std::sync::Arc::new(std::sync::Barrier::new(parties)));
    }
}

impl EtcdBackend for SharedBarrierEtcd {
    fn get(&self, key: &str) -> afl_engine::cluster::Result<Option<afl_engine::cluster::KvEntry>> {
        self.inner.lock().unwrap().get(key)
    }

    fn get_prefix(
        &self,
        prefix: &str,
    ) -> afl_engine::cluster::Result<Vec<afl_engine::cluster::KvEntry>> {
        self.inner.lock().unwrap().get_prefix(prefix)
    }

    fn txn(
        &mut self,
        req: TxnRequest,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::TxnResponse> {
        self.inner.lock().unwrap().txn(req)
    }

    fn compact(
        &mut self,
        revision: u64,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.lock().unwrap().compact(revision)
    }

    fn mvcc_status(&self) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        let status = self.inner.lock().unwrap().mvcc_status()?;
        // Synchronize concurrent coordinators right after reading mvcc_status() (one-shot barrier)
        // so both deterministically observe the exact same pre-mutation headroom before either
        // submits its Txn.
        let barrier = { self.status_barrier.lock().unwrap().clone() };
        if let Some(b) = barrier
            && b.wait().is_leader()
        {
            *self.status_barrier.lock().unwrap() = None;
        }
        Ok(status)
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.lock().unwrap().grant_lease(ttl_secs)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.lock().unwrap().keepalive_lease(lease_id)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<()> {
        self.inner.lock().unwrap().revoke_lease(lease_id)
    }
}

#[test]
fn concurrent_coordinators_cannot_breach_mvcc_headroom_floor_for_revisions_or_storage() {
    // --- Subtest A: Revision headroom fits ONLY 1 mutation above min_revision_headroom ---
    {
        let shared = SharedBarrierEtcd::new(InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 64 * 1024 * 1024,
            revision_overhead_bytes: 128,
        }));
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut init_coord = ClusterCoordinator::new(shared.clone(), init_budget);
        init_coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();

        let status = shared.mvcc_status().unwrap();
        let remaining_revs = status.remaining_revision_headroom();
        assert!(remaining_revs >= 2);
        // Leave headroom for strictly ONE mutation above min_revision_headroom.
        let min_rev_floor = remaining_revs - 1;
        let tight_rev_budget = MvccBudget {
            min_revision_headroom: min_rev_floor,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };

        shared.arm_status_barrier(2);
        let shared_a = shared.clone();
        let shared_b = shared.clone();

        let t_a = std::thread::spawn(move || {
            let mut c = ClusterCoordinator::new(shared_a, tight_rev_budget);
            let h = RunRootHeader::new("run-rev-race-a", 0, None, test_digest("rev-a"), 1).unwrap();
            c.register_run(&h)
        });
        let t_b = std::thread::spawn(move || {
            let mut c = ClusterCoordinator::new(shared_b, tight_rev_budget);
            let h = RunRootHeader::new("run-rev-race-b", 1, None, test_digest("rev-b"), 1).unwrap();
            c.register_run(&h)
        });

        let res_a = t_a.join().unwrap();
        let res_b = t_b.join().unwrap();

        let ok_count = usize::from(res_a.is_ok()) + usize::from(res_b.is_ok());
        let exhausted_count =
            usize::from(matches!(res_a, Err(Error::MvccHeadroomExhausted { .. })))
                + usize::from(matches!(res_b, Err(Error::MvccHeadroomExhausted { .. })));
        assert_eq!(
            ok_count, 1,
            "exactly 1 coordinator must commit (res_a={res_a:?}, res_b={res_b:?})"
        );
        assert_eq!(
            exhausted_count, 1,
            "second coordinator must be rejected with MvccHeadroomExhausted (res_a={res_a:?}, res_b={res_b:?})"
        );

        let final_status = shared.mvcc_status().unwrap();
        assert!(
            final_status.remaining_revision_headroom() >= min_rev_floor,
            "revision headroom floor breached: remaining={} < floor={}",
            final_status.remaining_revision_headroom(),
            min_rev_floor
        );
        let check_coord = ClusterCoordinator::new(shared, tight_rev_budget);
        let persisted = usize::from(
            check_coord
                .get_run_header("run-rev-race-a")
                .unwrap()
                .is_some(),
        ) + usize::from(
            check_coord
                .get_run_header("run-rev-race-b")
                .unwrap()
                .is_some(),
        );
        assert_eq!(persisted, 1);
    }

    // --- Subtest B: Storage headroom fits ONLY 1 mutation above min_storage_headroom_bytes ---
    {
        let shared = SharedBarrierEtcd::new(InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 1000,
            db_quota_bytes: 64 * 1024,
            revision_overhead_bytes: 128,
        }));
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut init_coord = ClusterCoordinator::new(shared.clone(), init_budget);
        init_coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();

        let mut header_a =
            RunRootHeader::new("run-stor-race-a", 0, None, test_digest("stor-a"), 1).unwrap();
        header_a
            .metadata
            .insert("pad".into(), json!("a".repeat(8 * 1024)));
        let mut header_b =
            RunRootHeader::new("run-stor-race-b", 1, None, test_digest("stor-b"), 1).unwrap();
        header_b
            .metadata
            .insert("pad".into(), json!("b".repeat(8 * 1024)));

        // Each padded registration consumes ~9 KiB of storage. Leave ~12 KiB above the floor so
        // 1 registration fits cleanly, while 2 (~18 KiB) would breach the floor.
        let status = shared.mvcc_status().unwrap();
        let min_storage_floor = status.remaining_storage_bytes() - (12 * 1024);
        let tight_stor_budget = MvccBudget {
            min_revision_headroom: 5,
            min_storage_headroom_bytes: min_storage_floor,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };

        shared.arm_status_barrier(2);
        let shared_a = shared.clone();
        let shared_b = shared.clone();

        let t_a = std::thread::spawn(move || {
            let mut c = ClusterCoordinator::new(shared_a, tight_stor_budget);
            c.register_run(&header_a)
        });
        let t_b = std::thread::spawn(move || {
            let mut c = ClusterCoordinator::new(shared_b, tight_stor_budget);
            c.register_run(&header_b)
        });

        let res_a = t_a.join().unwrap();
        let res_b = t_b.join().unwrap();

        let ok_count = usize::from(res_a.is_ok()) + usize::from(res_b.is_ok());
        let exhausted_count =
            usize::from(matches!(res_a, Err(Error::MvccHeadroomExhausted { .. })))
                + usize::from(matches!(res_b, Err(Error::MvccHeadroomExhausted { .. })));
        assert_eq!(
            ok_count, 1,
            "exactly 1 coordinator must commit (res_a={res_a:?}, res_b={res_b:?})"
        );
        assert_eq!(
            exhausted_count, 1,
            "second coordinator must be rejected with MvccHeadroomExhausted (res_a={res_a:?}, res_b={res_b:?})"
        );

        let final_status = shared.mvcc_status().unwrap();
        assert!(
            final_status.remaining_storage_bytes() >= min_storage_floor,
            "storage headroom floor breached: remaining={} < floor={}",
            final_status.remaining_storage_bytes(),
            min_storage_floor
        );
        let check_coord = ClusterCoordinator::new(shared, tight_stor_budget);
        let persisted = usize::from(
            check_coord
                .get_run_header("run-stor-race-a")
                .unwrap()
                .is_some(),
        ) + usize::from(
            check_coord
                .get_run_header("run-stor-race-b")
                .unwrap()
                .is_some(),
        );
        assert_eq!(persisted, 1);
    }
}

// ============================================================================
// Review 12 Finding 2: Compaction rejects u64 row_count overflow without
// committing the transaction or deleting receipts
// ============================================================================

#[test]
fn compaction_rejects_u64_row_count_overflow_without_committing_or_deleting_receipts() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-row-ovf", 0, 2);

    // Case A: Single compaction slice of two receipts whose row_counts sum > u64::MAX.
    let fence_a = acquire_test_slot(&mut coord, "run-row-ovf", "slot-a", "owner-a", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-ovf-slice".into(),
        buffer_batches: 8,
        batch_size: 2,
        total_shards: 4,
        initial_frontier_digest: test_digest("init-a"),
    });
    let fence_a = coord
        .init_for_batch("run-row-ovf", "slot-a", &fence_a, &producer, None)
        .unwrap();
    let r0 = BatchReceipt::new(
        0,
        0,
        2,
        u64::MAX - 5,
        &fence_a,
        compute_batch_item_digest(b"ovf-a-0"),
        false,
        vec![],
    );
    let fence_a = coord
        .record_fixture_receipt("run-row-ovf", "slot-a", &fence_a, &r0, &producer)
        .unwrap();
    let r1 = BatchReceipt::new(
        1,
        2,
        4,
        10,
        &fence_a,
        compute_batch_item_digest(b"ovf-a-1"),
        false,
        vec![],
    );
    let fence_a = coord
        .record_fixture_receipt("run-row-ovf", "slot-a", &fence_a, &r1, &producer)
        .unwrap();

    assert!(matches!(
        coord.compact_for_batch_slice("run-row-ovf", "slot-a", &fence_a, None),
        Err(Error::Invalid("compaction row_count overflow"))
    ));
    // Both receipts MUST remain intact and slot cursor/rows unchanged.
    assert_eq!(
        coord
            .live_receipt_count("run-row-ovf", "fb-ovf-slice")
            .unwrap(),
        2
    );
    let (slot_a, _) = coord.read_slot("run-row-ovf", "slot-a").unwrap();
    let batch_a = slot_a.batch.unwrap();
    assert_eq!(batch_a.last_compacted, 0);
    assert_eq!(batch_a.rows, 0);

    // Case B: Cumulative overflow across two separate compactions.
    let fence_b = acquire_test_slot(&mut coord, "run-row-ovf", "slot-b", "owner-b", 0).unwrap();
    let cumulative_producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-ovf-cum".into(),
        buffer_batches: 8,
        batch_size: 2,
        total_shards: 4,
        initial_frontier_digest: test_digest("init-b"),
    });
    let fence_b = coord
        .init_for_batch(
            "run-row-ovf",
            "slot-b",
            &fence_b,
            &cumulative_producer,
            None,
        )
        .unwrap();
    let rb0 = BatchReceipt::new(
        0,
        0,
        2,
        u64::MAX - 5,
        &fence_b,
        compute_batch_item_digest(b"ovf-b-0"),
        false,
        vec![],
    );
    let fence_b = coord
        .record_fixture_receipt(
            "run-row-ovf",
            "slot-b",
            &fence_b,
            &rb0,
            &cumulative_producer,
        )
        .unwrap();
    let (fence_b, report0) = coord
        .compact_for_batch_slice("run-row-ovf", "slot-b", &fence_b, None)
        .unwrap()
        .unwrap();
    assert_eq!(report0.keys_deleted, 1);

    let rb1 = BatchReceipt::new(
        1,
        2,
        4,
        10,
        &fence_b,
        compute_batch_item_digest(b"ovf-b-1"),
        false,
        vec![],
    );
    let fence_b = coord
        .record_fixture_receipt(
            "run-row-ovf",
            "slot-b",
            &fence_b,
            &rb1,
            &cumulative_producer,
        )
        .unwrap();

    assert!(matches!(
        coord.compact_for_batch_slice("run-row-ovf", "slot-b", &fence_b, None),
        Err(Error::Invalid("cumulative row_count overflow"))
    ));
    // Receipt 1 MUST remain intact and cumulative rows unchanged at u64::MAX - 5.
    assert_eq!(
        coord
            .live_receipt_count("run-row-ovf", "fb-ovf-cum")
            .unwrap(),
        1
    );
    let (slot_b, _) = coord.read_slot("run-row-ovf", "slot-b").unwrap();
    let batch_b = slot_b.batch.unwrap();
    assert_eq!(batch_b.last_compacted, 1);
    assert_eq!(batch_b.rows, u64::MAX - 5);
}

// ============================================================================
// Review 12 Finding 3: release_run_slots refuses a slot with an active batch
// while succeeding once the batch is completed
// ============================================================================

#[test]
fn release_run_slots_refuses_active_batch_and_succeeds_after_completion() {
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-rel-batch", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-rel-batch", "slot-0", "owner-1", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: "fb-active".into(),
        buffer_batches: 4,
        batch_size: 2,
        total_shards: 2,
        initial_frontier_digest: test_digest("init-rel"),
    });
    let fence = coord
        .init_for_batch("run-rel-batch", "slot-0", &fence, &producer, None)
        .unwrap();

    // Releasing the slot while fb-active is still active MUST fail.
    assert!(matches!(
        coord.release_run_slots(0, "run-rel-batch", 1, &["slot-0"], "op-rel-blocked"),
        Err(Error::ActiveBatchExists {
            ref slot_id,
            ref for_batch_id,
        }) if slot_id == "slot-0" && for_batch_id == "fb-active"
    ));
    let (slot, _) = coord.read_slot("run-rel-batch", "slot-0").unwrap();
    assert_eq!(slot.state, SlotLifecycle::Active);
    assert!(slot.batch.is_some());

    // Record, compact, and complete the batch.
    let receipt = BatchReceipt::new(
        0,
        0,
        2,
        12,
        &fence,
        compute_batch_item_digest(b"rel-b0"),
        false,
        vec![],
    );
    let fence = coord
        .record_fixture_receipt("run-rel-batch", "slot-0", &fence, &receipt, &producer)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous("run-rel-batch", "slot-0", &fence, None)
        .unwrap();
    let (_fence, _completed) = coord
        .complete_for_batch("run-rel-batch", "slot-0", "fb-active", &fence, None)
        .unwrap();

    // Now that slot.batch is cleared, release_run_slots MUST succeed.
    coord
        .release_run_slots(0, "run-rel-batch", 1, &["slot-0"], "op-rel-ok")
        .unwrap();
    let (slot, _) = coord.read_slot("run-rel-batch", "slot-0").unwrap();
    assert_eq!(slot.state, SlotLifecycle::Completed);
    assert!(slot.batch.is_none());
}

// ============================================================================
// Review 12 Finding 4: Streaming Merkle traversal and RoaringBitmap construction
// produces identical manifests/DLQs with bounded peak leaf buffering
// ============================================================================

#[test]
fn streaming_manifest_construction_matches_batch_results_with_bounded_working_set() {
    use afl_engine::cluster::{
        MERKLE_FANOUT, MerkleLeafEntry, decode_roaring32, encode_roaring32, load_roaring_bitmap,
        merkle, visit_leaves,
    };

    let mut etcd = InMemoryEtcd::default();
    let budget = MvccBudget::default();

    // Build a multi-level Merkle tree with 600 leaves (> 2 * MERKLE_FANOUT = 512)
    // and 10 shards per leaf = 6,000 shards total (crossing the 4,096 Roaring32
    // Array -> Bitmap container threshold) with mixed admitted + DLQ leaves.
    let total_batches: u64 = 600;
    let shards_per_batch: u64 = 10;
    let mut leaves = Vec::with_capacity(total_batches as usize);
    let mut expected_admitted: Vec<u32> = Vec::new();
    let mut expected_dlq: Vec<u32> = Vec::new();
    let mut expected_admitted_rows: u64 = 0;
    let mut expected_dlq_rows: u64 = 0;

    let mut sub_puts = Vec::new();
    for b in 0..total_batches {
        let shard_start = b * shards_per_batch;
        let shard_end = shard_start + shards_per_batch;
        if b % 15 == 0 {
            // Mixed leaf with sub_receipts: first 8 shards admitted, last 2 quarantined.
            let mut subs = Vec::new();
            let mut batch_admitted_rows = 0u64;
            let mut batch_dlq_rows = 0u64;
            for s in shard_start..shard_end {
                let is_dlq = s >= shard_end - 2;
                let rc = if is_dlq { 3 } else { 7 };
                if is_dlq {
                    expected_dlq.push(s as u32);
                    batch_dlq_rows += rc;
                } else {
                    expected_admitted.push(s as u32);
                    batch_admitted_rows += rc;
                }
                subs.push(SubReceipt {
                    shard_idx: s,
                    shard_id: format!("shard_{s}"),
                    row_count: rc,
                    receipt_digest: format!("sha256:{:064x}", s + 1),
                    is_dlq,
                    error_code: is_dlq.then(|| "E_DLQ".into()),
                });
            }
            expected_admitted_rows += batch_admitted_rows;
            expected_dlq_rows += batch_dlq_rows;

            let receipt = BatchReceipt::new(
                b,
                shard_start,
                shard_end,
                batch_admitted_rows + batch_dlq_rows,
                &OwnerFence {
                    owner_id: "owner-stream".into(),
                    owner_epoch: 1,
                    generation: 1,
                },
                compute_batch_item_digest(format!("mixed-{b}").as_bytes()),
                true,
                subs,
            );
            let (leaf, persisted_subs) = MerkleLeafEntry::from_receipt(&receipt).unwrap();
            if let Some(ps) = persisted_subs {
                sub_puts.push(TxnOp::Put {
                    key: ps.key,
                    value: ps.bytes,
                    lease_id: None,
                });
            }
            leaves.push(leaf);
        } else {
            // Pure admitted leaf (no sub_receipts).
            for s in shard_start..shard_end {
                expected_admitted.push(s as u32);
            }
            let rc = 50u64;
            expected_admitted_rows += rc;
            let receipt = BatchReceipt::new(
                b,
                shard_start,
                shard_end,
                rc,
                &OwnerFence {
                    owner_id: "owner-stream".into(),
                    owner_epoch: 1,
                    generation: 1,
                },
                compute_batch_item_digest(format!("ok-{b}").as_bytes()),
                false,
                vec![],
            );
            let (leaf, _) = MerkleLeafEntry::from_receipt(&receipt).unwrap();
            leaves.push(leaf);
        }
    }

    // Persist sub_receipts CAS entries in chunks under MAX_TXN_OPS.
    for chunk in sub_puts.chunks(64) {
        etcd.txn(TxnRequest {
            compares: vec![],
            success: chunk.to_vec(),
            failure: vec![],
        })
        .unwrap();
    }

    let (root_digest, nodes) = merkle::append_leaves(&etcd, None, 0, leaves).unwrap();
    for chunk in nodes.chunks(64) {
        let ops: Vec<TxnOp> = chunk
            .iter()
            .map(|n| TxnOp::Put {
                key: n.key.clone(),
                value: n.bytes.clone(),
                lease_id: None,
            })
            .collect();
        etcd.txn(TxnRequest {
            compares: vec![],
            success: ops,
            failure: vec![],
        })
        .unwrap();
    }

    // Verify incremental DFS traversal bounds: O(tree_height) stack and <= MERKLE_FANOUT leaf buffer.
    let mut visited_count = 0u64;
    let stats = visit_leaves(&etcd, &root_digest, |leaf| {
        assert_eq!(leaf.batch_idx, visited_count);
        visited_count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(stats.leaves_visited, total_batches);
    assert_eq!(stats.peak_stack_depth, 1);
    assert!(
        stats.peak_leaf_buffer <= MERKLE_FANOUT,
        "peak leaf buffer {} exceeded MERKLE_FANOUT ({MERKLE_FANOUT})",
        stats.peak_leaf_buffer
    );
    assert_eq!(stats.peak_leaf_buffer, MERKLE_FANOUT);

    // Build both output and DLQ manifests via streaming traversal.
    let out_ref = merkle::build_manifest_ref_with_limit(
        &mut etcd,
        &root_digest,
        &budget,
        afl_engine::cluster::MAX_COMPACTION_TXN_BYTES,
    )
    .unwrap();
    let dlq_ref = merkle::build_dlq_manifest_ref_with_limit(
        &mut etcd,
        &root_digest,
        &budget,
        afl_engine::cluster::MAX_COMPACTION_TXN_BYTES,
    )
    .unwrap();

    assert_eq!(out_ref.shard_count, expected_admitted.len() as i64);
    assert_eq!(out_ref.rows, expected_admitted_rows as i64);
    assert_eq!(dlq_ref.shard_count, expected_dlq.len() as i64);
    assert_eq!(dlq_ref.rows, expected_dlq_rows as i64);

    // Verify persisted bitmaps match exact expected sets and bit-for-bit Roaring32 digests.
    let decoded_out = load_roaring_bitmap(&etcd, &out_ref.roaring_bitmap_digest).unwrap();
    assert_eq!(decoded_out, expected_admitted);
    let expected_out_bytes = encode_roaring32(&expected_admitted);
    assert_eq!(
        out_ref.roaring_bitmap_digest,
        merkle::compute_bitmap_digest(&expected_out_bytes)
    );
    assert_eq!(
        decode_roaring32(&expected_out_bytes).unwrap(),
        expected_admitted
    );

    let decoded_dlq = load_roaring_bitmap(&etcd, &dlq_ref.roaring_bitmap_digest).unwrap();
    assert_eq!(decoded_dlq, expected_dlq);
    let expected_dlq_bytes = encode_roaring32(&expected_dlq);
    assert_eq!(
        dlq_ref.roaring_bitmap_digest,
        merkle::compute_bitmap_digest(&expected_dlq_bytes)
    );
}

// ============================================================================
// Review 12 Finding 5: init_for_batch rejects total_shards > u32::MAX + 1
// ============================================================================

#[test]
fn init_for_batch_rejects_total_shards_exceeding_roaring32_limit() {
    use afl_engine::cluster::MAX_ROARING32_SHARDS;

    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    register_test_run(&mut coord, "run-r32-limit", 0, 1);
    let fence = acquire_test_slot(&mut coord, "run-r32-limit", "slot-0", "owner-1", 0).unwrap();

    let config = |total_shards| ForBatchConfig {
        for_batch_id: "fb-too-large".into(),
        buffer_batches: 8,
        batch_size: 256,
        total_shards,
        initial_frontier_digest: test_digest("init-r32"),
    };
    for invalid_total in [MAX_ROARING32_SHARDS + 1, u64::MAX] {
        assert!(matches!(
            ForBatchProducer::from_config(config(invalid_total), vec![], vec![]),
            Err(Error::Invalid(
                "total_shards exceeds Roaring32 representable limit (u32::MAX + 1)"
            ))
        ));
    }
    assert!(matches!(
        ForBatchProducer::from_config(config(MAX_ROARING32_SHARDS), vec![], vec![]),
        Err(Error::Invalid(
            "ordered shard inventory must match total_shards"
        ))
    ));
    assert!(
        coord
            .read_slot("run-r32-limit", "slot-0")
            .unwrap()
            .0
            .batch
            .is_none()
    );
    coord
        .check_slot_fence("run-r32-limit", "slot-0", &fence)
        .unwrap();
}

// ============================================================================
// Review 13 Finding 1: MVCC admission preserves headroom floor under concurrent
// non-guard writes and slot-ownership lease expirations
// ============================================================================

type MvccStatusHook = Box<dyn FnOnce(&mut InMemoryEtcd) + Send>;

struct NonGuardHookEtcd {
    inner: std::sync::Arc<std::sync::Mutex<InMemoryEtcd>>,
    on_mvcc_status: std::sync::Arc<std::sync::Mutex<Option<MvccStatusHook>>>,
}

impl NonGuardHookEtcd {
    fn new(inner: InMemoryEtcd) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(inner)),
            on_mvcc_status: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn arm_after_mvcc_status<F: FnOnce(&mut InMemoryEtcd) + Send + 'static>(&self, f: F) {
        *self.on_mvcc_status.lock().unwrap() = Some(Box::new(f));
    }
}

impl EtcdBackend for NonGuardHookEtcd {
    fn get(&self, key: &str) -> afl_engine::cluster::Result<Option<afl_engine::cluster::KvEntry>> {
        self.inner.lock().unwrap().get(key)
    }

    fn get_prefix(
        &self,
        prefix: &str,
    ) -> afl_engine::cluster::Result<Vec<afl_engine::cluster::KvEntry>> {
        self.inner.lock().unwrap().get_prefix(prefix)
    }

    fn txn(
        &mut self,
        req: TxnRequest,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::TxnResponse> {
        self.inner.lock().unwrap().txn(req)
    }

    fn compact(
        &mut self,
        revision: u64,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        self.inner.lock().unwrap().compact(revision)
    }

    fn mvcc_status(&self) -> afl_engine::cluster::Result<afl_engine::cluster::MvccStatus> {
        let status = self.inner.lock().unwrap().mvcc_status()?;
        let hook = self.on_mvcc_status.lock().unwrap().take();
        if let Some(f) = hook {
            let mut guard = self.inner.lock().unwrap();
            f(&mut guard);
        }
        Ok(status)
    }

    fn grant_lease(&mut self, ttl_secs: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.lock().unwrap().grant_lease(ttl_secs)
    }

    fn keepalive_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<u64> {
        self.inner.lock().unwrap().keepalive_lease(lease_id)
    }

    fn revoke_lease(&mut self, lease_id: u64) -> afl_engine::cluster::Result<()> {
        self.inner.lock().unwrap().revoke_lease(lease_id)
    }
}

#[test]
fn mvcc_admission_preserves_floor_under_concurrent_non_guard_writes_and_lease_expiry() {
    // --- Subtest A: Unrelated non-guard Put between mvcc_status() and txn() ---
    {
        let hooked = NonGuardHookEtcd::new(InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 64 * 1024 * 1024,
            revision_overhead_bytes: 128,
        }));
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut init_coord = ClusterCoordinator::new(hooked, init_budget);
        init_coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        let hooked = init_coord.into_backend();

        let status = hooked.mvcc_status().unwrap();
        let remaining_revs = status.remaining_revision_headroom();
        assert!(remaining_revs >= 2);
        // Leave headroom for strictly 1 revision above min_rev_floor.
        let min_rev_floor = remaining_revs - 1;
        let tight_budget = MvccBudget {
            min_revision_headroom: min_rev_floor,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };

        // Inject an unrelated writer Put that advances Etcd revision WITHOUT modifying
        // MVCC_GUARD_KEY right between mvcc_status() and txn().
        hooked.arm_after_mvcc_status(|etcd| {
            let resp = etcd
                .txn(TxnRequest {
                    compares: vec![],
                    success: vec![TxnOp::Put {
                        key: "/external/unrelated/writer".to_string(),
                        value: b"non-guard-write".to_vec(),
                        lease_id: None,
                    }],
                    failure: vec![],
                })
                .unwrap();
            assert!(resp.succeeded);
        });

        let mut coord = ClusterCoordinator::new(hooked, tight_budget);
        let header =
            RunRootHeader::new("run-non-guard-race", 0, None, test_digest("ng-race"), 1).unwrap();
        assert!(matches!(
            coord.register_run(&header),
            Err(Error::MvccHeadroomExhausted { .. })
        ));

        let final_status = coord.backend().mvcc_status().unwrap();
        assert!(
            final_status.remaining_revision_headroom() >= min_rev_floor,
            "revision headroom floor breached after non-guard write: remaining={} < floor={}",
            final_status.remaining_revision_headroom(),
            min_rev_floor
        );
        assert!(
            coord
                .get_run_header("run-non-guard-race")
                .unwrap()
                .is_none()
        );
    }

    // --- Subtest B: Slot-ownership lease expiry between mvcc_status() and txn() ---
    {
        let hooked = NonGuardHookEtcd::new(InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 64 * 1024,
            revision_overhead_bytes: 128,
        }));
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut coord = ClusterCoordinator::new(hooked, init_budget);
        coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        let run_a = RunRootHeader::new("run-lease-a", 0, None, test_digest("la"), 1).unwrap();
        coord.register_run(&run_a).unwrap();
        let lease_a = coord.backend_mut().grant_lease(60).unwrap();
        let _fence = coord
            .acquire_slot("run-lease-a", "slot-0", "owner-a", 0, Some(lease_a))
            .unwrap();
        let hooked = coord.into_backend();

        let status = hooked.mvcc_status().unwrap();
        let remaining_revs = status.remaining_revision_headroom();
        assert!(remaining_revs >= 3);

        // With 1 active leased slot, leaving only 1 revision above min_rev_floor MUST refuse
        // admission upfront because a concurrent lease expiry + Txn would breach the floor.
        let too_tight_floor = remaining_revs - 1;
        let too_tight_budget = MvccBudget {
            min_revision_headroom: too_tight_floor,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut tight_coord = ClusterCoordinator::new(hooked, too_tight_budget);
        let run_b = RunRootHeader::new("run-lease-b", 1, None, test_digest("lb"), 1).unwrap();
        assert!(matches!(
            tight_coord.register_run(&run_b),
            Err(Error::MvccHeadroomExhausted { .. })
        ));
        let hooked = tight_coord.into_backend();

        // Leaving 2 revisions above min_rev_floor (1 for Txn + 1 for the active lease expiry)
        // admits the Txn and STILL preserves the floor even when the lease expires right
        // between mvcc_status() and txn().
        let safe_floor = remaining_revs - 2;
        let safe_storage_floor = status.remaining_storage_bytes() - 8192;
        let safe_budget = MvccBudget {
            min_revision_headroom: safe_floor,
            min_storage_headroom_bytes: safe_storage_floor,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        hooked.arm_after_mvcc_status(move |etcd| {
            etcd.revoke_lease(lease_a).unwrap();
        });
        let mut safe_coord = ClusterCoordinator::new(hooked, safe_budget);
        safe_coord.register_run(&run_b).unwrap();

        let final_status = safe_coord.backend().mvcc_status().unwrap();
        assert!(
            final_status.remaining_revision_headroom() >= safe_floor,
            "revision headroom floor breached after concurrent lease expiry: remaining={} < floor={}",
            final_status.remaining_revision_headroom(),
            safe_floor
        );
        assert!(
            final_status.remaining_storage_bytes() >= safe_storage_floor,
            "storage headroom floor breached after concurrent lease expiry: remaining={} < floor={}",
            final_status.remaining_storage_bytes(),
            safe_storage_floor
        );
    }
}

// ============================================================================
// Review 13 Finding 2: Quota initialization validates persisted limits on restart
// or partial init and fails closed on mismatch
// ============================================================================

#[test]
fn init_depth_quotas_rejects_mismatched_persisted_limits_and_is_idempotent_on_match() {
    use afl_engine::cluster::depth_quota_key;

    let config_a = DepthQuotaConfig::default();
    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        config_a.clone(),
    );

    // Re-initializing with the exact same DepthQuotaConfig succeeds idempotently.
    coord.init_depth_quotas(&config_a).unwrap();

    // Changing active_cap on any tier fails closed with QuotaConfigMismatch.
    let mut config_diff_active = config_a.clone();
    config_diff_active.tiers[2].active_cap += 1;
    assert!(matches!(
        coord.init_depth_quotas(&config_diff_active),
        Err(Error::QuotaConfigMismatch {
            depth: 2,
            persisted_active_cap: 48,
            requested_active_cap: 49,
            ..
        })
    ));

    // Changing suspended_cap on any tier fails closed with QuotaConfigMismatch.
    let mut config_diff_suspended = config_a.clone();
    config_diff_suspended.tiers[4].suspended_cap = 99;
    assert!(matches!(
        coord.init_depth_quotas(&config_diff_suspended),
        Err(Error::QuotaConfigMismatch {
            depth: 4,
            persisted_suspended_cap: 12,
            requested_suspended_cap: 99,
            ..
        })
    ));

    // Partial-init: when depth 0 already exists with config_a and depths 1..=4 are missing,
    // initializing with a mismatched depth-0 config fails closed WITHOUT writing depths 1..=4.
    let mut partial_etcd = InMemoryEtcd::default();
    let tier0 = afl_engine::cluster::DepthQuotaState::new(0, config_a.tiers[0]).unwrap();
    partial_etcd
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: depth_quota_key(0).unwrap(),
                value: serde_json::to_vec(&tier0).unwrap(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    let mut partial_coord = ClusterCoordinator::new(partial_etcd, MvccBudget::default());
    let mut mismatched_d0 = config_a.clone();
    mismatched_d0.tiers[0].active_cap = 10;
    assert!(matches!(
        partial_coord.init_depth_quotas(&mismatched_d0),
        Err(Error::QuotaConfigMismatch { depth: 0, .. })
    ));
    for d in 1..=4 {
        assert!(
            partial_coord
                .backend()
                .get(&depth_quota_key(d).unwrap())
                .unwrap()
                .is_none(),
            "depth {d} must not be initialized when depth 0 mismatches"
        );
    }
    // Initializing partial state with the matching config completes cleanly.
    partial_coord.init_depth_quotas(&config_a).unwrap();
    for d in 0..=4 {
        let (state, _) = quota::read_tier(partial_coord.backend(), d).unwrap();
        assert_eq!(state.active_cap, config_a.tiers[usize::from(d)].active_cap);
        assert_eq!(
            state.suspended_cap,
            config_a.tiers[usize::from(d)].suspended_cap
        );
    }
}

// ============================================================================
// Review 13 Finding 3: Persisted run-header reads validate schema, run_id, and
// header invariants on every read path
// ============================================================================

#[test]
fn run_header_reads_reject_unsupported_schema_mismatched_run_id_and_invalid_invariants() {
    use afl_engine::cluster::run_header_key;

    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );
    let valid_header =
        RunRootHeader::new("run-hdr-val", 0, None, test_digest("hdr-val"), 2).unwrap();
    coord.register_run(&valid_header).unwrap();

    let header_key = run_header_key("run-hdr-val").unwrap();
    let inject_header = |coord: &mut ClusterCoordinator<InMemoryEtcd>, value: serde_json::Value| {
        coord
            .backend_mut()
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: header_key.clone(),
                    value: serde_json::to_vec(&value).unwrap(),
                    lease_id: None,
                }],
                failure: vec![],
            })
            .unwrap();
    };

    // Case 1: Unsupported schema version (`af/cluster-run-header@1`).
    inject_header(
        &mut coord,
        json!({
            "schema": "af/cluster-run-header@1",
            "run_id": "run-hdr-val",
            "depth": 0,
            "parent_run_id": null,
            "pin_digest": test_digest("hdr-val"),
            "reserved_slots": 2,
            "metadata": {}
        }),
    );
    assert!(matches!(
        coord.get_run_header("run-hdr-val"),
        Err(Error::CorruptState { .. })
    ));
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.acquire_slot("run-hdr-val", "slot-0", "owner-1", 0, Some(lease)),
        Err(Error::CorruptState { .. })
    ));
    assert!(matches!(
        coord.register_run(&valid_header),
        Err(Error::CorruptState { .. })
    ));

    // Case 2: Mismatched `run_id` inside header payload.
    inject_header(
        &mut coord,
        json!({
            "schema": "af/cluster-run-header@2",
            "run_id": "different-run-id",
            "depth": 0,
            "parent_run_id": null,
            "pin_digest": test_digest("hdr-val"),
            "reserved_slots": 2,
            "metadata": {}
        }),
    );
    assert!(matches!(
        coord.get_run_header("run-hdr-val"),
        Err(Error::CorruptState { .. })
    ));
    assert!(matches!(
        coord.acquire_slot("run-hdr-val", "slot-0", "owner-1", 0, Some(lease)),
        Err(Error::CorruptState { .. })
    ));

    // Case 3: Out-of-range depth (> 4), out-of-range reserved_slots (> 48 or 0), and
    // depth 0 with parent_run_id all fail closed.
    for bad_payload in [
        json!({
            "schema": "af/cluster-run-header@2",
            "run_id": "run-hdr-val",
            "depth": 5,
            "parent_run_id": null,
            "pin_digest": test_digest("hdr-val"),
            "reserved_slots": 2,
            "metadata": {}
        }),
        json!({
            "schema": "af/cluster-run-header@2",
            "run_id": "run-hdr-val",
            "depth": 0,
            "parent_run_id": null,
            "pin_digest": test_digest("hdr-val"),
            "reserved_slots": 49,
            "metadata": {}
        }),
        json!({
            "schema": "af/cluster-run-header@2",
            "run_id": "run-hdr-val",
            "depth": 0,
            "parent_run_id": "parent-1",
            "pin_digest": test_digest("hdr-val"),
            "reserved_slots": 2,
            "metadata": {}
        }),
    ] {
        inject_header(&mut coord, bad_payload);
        assert!(matches!(
            coord.get_run_header("run-hdr-val"),
            Err(Error::CorruptState { .. })
        ));
        assert!(matches!(
            coord.acquire_slot("run-hdr-val", "slot-0", "owner-1", 0, Some(lease)),
            Err(Error::CorruptState { .. })
        ));
    }
}

// ============================================================================
// Review 14 Finding 1: HttpEtcdV3Backend::mvcc_status refuses torn snapshots
// when a large non-guarded write lands between maintenance/status and range
// ============================================================================

#[test]
fn http_etcd_mvcc_status_retries_torn_snapshot_and_refuses_when_storage_floor_crossed() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut initial_etcd = InMemoryEtcd::new(InMemoryEtcdConfig {
        max_uncompacted_revisions: 100,
        db_quota_bytes: 64 * 1024,
        revision_overhead_bytes: 128,
    });
    // Seed depth quota tiers so `register_run` reaches `execute_guarded_txn` / `mvcc_status()`.
    let quota_cfg = DepthQuotaConfig::default();
    for depth in 0..=4u8 {
        let tier_state =
            afl_engine::cluster::DepthQuotaState::new(depth, quota_cfg.tiers[usize::from(depth)])
                .unwrap();
        initial_etcd
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: afl_engine::cluster::depth_quota_key(depth).unwrap(),
                    value: serde_json::to_vec(&tier_state).unwrap(),
                    lease_id: None,
                }],
                failure: vec![],
            })
            .unwrap();
    }
    let etcd_state = Arc::new(Mutex::new(initial_etcd));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local mock etcd");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown);
    let state_bg = Arc::clone(&etcd_state);
    let arm_large_write_after_maint = Arc::new(AtomicBool::new(false));
    let arm_bg = Arc::clone(&arm_large_write_after_maint);
    let maint_calls = Arc::new(AtomicUsize::new(0));
    let maint_calls_bg = Arc::clone(&maint_calls);
    let drop_dummy = Arc::new(AtomicBool::new(false));

    let handle = thread::spawn(move || {
        while !shutdown_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 && reader.read_exact(&mut body).is_err() {
                        continue;
                    }
                    let req_json: Value =
                        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));

                    if path == "/v3/maintenance/status" {
                        maint_calls_bg.fetch_add(1, Ordering::SeqCst);
                        let resp_body = {
                            let etcd = state_bg.lock().unwrap();
                            let st = etcd.mvcc_status().unwrap();
                            serde_json::to_vec(&json!({
                                "header": { "revision": st.current_revision.to_string() },
                                "dbSize": st.db_size_bytes.to_string(),
                            }))
                            .unwrap()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&resp_body);
                        let _ = stream.flush();

                        // Inject a large non-guarded write strictly AFTER /v3/maintenance/status
                        // returns and BEFORE the trailing /v3/kv/range call!
                        if arm_bg.swap(false, Ordering::SeqCst) {
                            let mut etcd = state_bg.lock().unwrap();
                            let big_resp = etcd
                                .txn(TxnRequest {
                                    compares: vec![],
                                    success: vec![TxnOp::Put {
                                        key: "/external/large-blob".to_string(),
                                        value: vec![b'X'; 56 * 1024],
                                        lease_id: None,
                                    }],
                                    failure: vec![],
                                })
                                .unwrap();
                            assert!(big_resp.succeeded);
                        }
                    } else {
                        // Replay the already-read request through a small inline dispatcher.
                        let _ = &drop_dummy;
                        let etcd = state_bg.lock().unwrap();
                        let status_now = etcd.mvcc_status().unwrap();
                        let resp_json = match path.as_str() {
                            "/v3/kv/range" => {
                                if req_json
                                    .get("count_only")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                                {
                                    json!({
                                        "header": { "revision": status_now.current_revision.to_string() },
                                        "count": status_now.live_key_count.to_string(),
                                    })
                                } else if req_json.get("range_end").is_some() {
                                    let raw_key = mock_decode_b64_bytes(&req_json, "key");
                                    let raw_end = mock_decode_b64_bytes(&req_json, "range_end");
                                    let entries = if raw_key == [0u8] && raw_end == [0u8] {
                                        etcd.get_prefix("").unwrap()
                                    } else {
                                        let prefix = String::from_utf8(raw_key).unwrap_or_default();
                                        etcd.get_prefix(&prefix).unwrap()
                                    };
                                    let kvs: Vec<Value> = entries
                                        .into_iter()
                                        .map(|e| {
                                            json!({
                                                "key": BASE64.encode(e.key.as_bytes()),
                                                "value": BASE64.encode(&e.value),
                                                "create_revision": e.create_revision.to_string(),
                                                "mod_revision": e.mod_revision.to_string(),
                                                "version": e.version.to_string(),
                                                "lease": e.lease_id.unwrap_or(0).to_string(),
                                            })
                                        })
                                        .collect();
                                    json!({
                                        "header": { "revision": status_now.current_revision.to_string() },
                                        "kvs": kvs,
                                        "count": kvs.len().to_string(),
                                    })
                                } else {
                                    let key =
                                        mock_decode_b64_str(&req_json, "key").unwrap_or_default();
                                    let kvs: Vec<Value> = etcd
                                        .get(&key)
                                        .unwrap()
                                        .into_iter()
                                        .map(|e| {
                                            json!({
                                                "key": BASE64.encode(e.key.as_bytes()),
                                                "value": BASE64.encode(&e.value),
                                                "create_revision": e.create_revision.to_string(),
                                                "mod_revision": e.mod_revision.to_string(),
                                                "version": e.version.to_string(),
                                                "lease": e.lease_id.unwrap_or(0).to_string(),
                                            })
                                        })
                                        .collect();
                                    json!({
                                        "header": { "revision": status_now.current_revision.to_string() },
                                        "kvs": kvs,
                                        "count": kvs.len().to_string(),
                                    })
                                }
                            }
                            "/v3/kv/txn" => {
                                // Should never be reached once the torn snapshot retries and sees
                                // the 56 KiB write crossed the 12 KiB storage headroom floor!
                                panic!(
                                    "guarded txn must not be submitted after storage floor is crossed"
                                );
                            }
                            other => panic!("unexpected mock path {other}"),
                        };
                        let resp_body = serde_json::to_vec(&resp_json).unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&resp_body);
                        let _ = stream.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });

    let cfg = HttpEtcdConfig {
        max_uncompacted_revisions: 100,
        db_quota_bytes: 64 * 1024,
        mvcc_budget: MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 12 * 1024,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        },
        ..HttpEtcdConfig::default()
    };
    let mut coord = ClusterCoordinator::connect_etcd(vec![format!("http://{addr}")], cfg).unwrap();

    // Arm the 56 KiB non-guarded write to fire right between /v3/maintenance/status and the
    // trailing /v3/kv/range inside mvcc_status(). With a 64 KiB quota and 12 KiB storage floor,
    // stale dbSize (~0) would have wrongly admitted register_run, whereas the retried consistent
    // snapshot sees dbSize >= 56 KiB and MUST refuse with MvccHeadroomExhausted!
    let before_maint = maint_calls.load(Ordering::SeqCst);
    arm_large_write_after_maint.store(true, Ordering::SeqCst);

    let header = RunRootHeader::new("run-torn-snap", 0, None, test_digest("torn"), 1).unwrap();
    let res = coord.register_run(&header);
    assert!(
        matches!(res, Err(Error::MvccHeadroomExhausted { .. })),
        "expected MvccHeadroomExhausted after torn snapshot retry, got: {res:?}"
    );
    assert!(
        maint_calls.load(Ordering::SeqCst) >= before_maint + 2,
        "mvcc_status must retry after observing a torn snapshot"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
}

// ============================================================================
// Review 14 Finding 2: Overlong run_id / slot_id / owner_id are rejected and
// maximal-length lock lease expiry stays strictly within the byte reserve
// ============================================================================

#[test]
fn overlong_run_slot_and_owner_ids_rejected_and_lock_reserve_bounded() {
    use afl_engine::cluster::{
        MAX_CLUSTER_ID_LEN, MAX_SLOT_LOCK_KEY_BYTES, MAX_SLOT_LOCK_VALUE_BYTES,
        MVCC_LEASE_EXPIRY_OVERHEAD_BYTES, slot_lock_key,
    };

    let mut coord = new_coordinator(
        InMemoryEtcdConfig::default(),
        MvccBudget::default(),
        DepthQuotaConfig::default(),
    );

    let overlong_run = "r".repeat(MAX_CLUSTER_ID_LEN + 1);
    let overlong_slot = "s".repeat(MAX_CLUSTER_ID_LEN + 1);
    let overlong_owner = "o".repeat(MAX_CLUSTER_ID_LEN + 1);

    assert!(matches!(
        RunRootHeader::new(&overlong_run, 0, None, test_digest("overlong"), 1),
        Err(Error::InvalidKeySegment { kind: "run_id", .. })
    ));

    let max_run = "r".repeat(MAX_CLUSTER_ID_LEN);
    let max_slot = "s".repeat(MAX_CLUSTER_ID_LEN);
    let max_owner = "o".repeat(MAX_CLUSTER_ID_LEN);
    let header = RunRootHeader::new(&max_run, 0, None, test_digest("maxlen"), 1).unwrap();
    coord.register_run(&header).unwrap();

    let lease = coord.backend_mut().grant_lease(60).unwrap();
    assert!(matches!(
        coord.acquire_slot(&max_run, &overlong_slot, &max_owner, 0, Some(lease)),
        Err(Error::InvalidKeySegment {
            kind: "slot_id",
            ..
        })
    ));
    assert!(matches!(
        coord.acquire_slot(&max_run, &max_slot, &overlong_owner, 0, Some(lease)),
        Err(Error::InvalidKeySegment {
            kind: "owner_id",
            ..
        })
    ));

    // Maximal-length run_id, slot_id, and owner_id succeed and stay within the static reserve.
    let _fence = coord
        .acquire_slot(&max_run, &max_slot, &max_owner, 0, Some(lease))
        .unwrap();
    let lock_key = slot_lock_key(&max_run, &max_slot).unwrap();
    let lock_entry = coord.backend().get(&lock_key).unwrap().unwrap();
    assert!(lock_entry.key.len() <= MAX_SLOT_LOCK_KEY_BYTES);
    assert!(lock_entry.value.len() <= MAX_SLOT_LOCK_VALUE_BYTES);

    let before_revoke = coord.backend().mvcc_status().unwrap();
    coord.backend_mut().revoke_lease(lease).unwrap();
    let after_revoke = coord.backend().mvcc_status().unwrap();
    let actual_delta_bytes = after_revoke
        .db_size_bytes
        .saturating_sub(before_revoke.db_size_bytes);
    assert!(
        actual_delta_bytes <= MVCC_LEASE_EXPIRY_OVERHEAD_BYTES,
        "actual lease-expiry storage delta {actual_delta_bytes} exceeded reserve {MVCC_LEASE_EXPIRY_OVERHEAD_BYTES}"
    );
}

// ============================================================================
// Review 14 Finding 3: Revision guard catches concurrent non-guard Deletes
// between mvcc_status() and txn() and strictly preserves min_revision_headroom
// ============================================================================

#[test]
fn mvcc_revision_guard_catches_concurrent_delete_and_preserves_headroom_floor() {
    // --- Subtest A: Tight headroom (1 revision above floor) + concurrent Delete -> REFUSED ---
    {
        let mut raw = InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 64 * 1024 * 1024,
            revision_overhead_bytes: 128,
        });
        // Seed an external key that a non-guard deleter will delete mid-flight.
        raw.txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: "/external/ephemeral-key".to_string(),
                value: b"to-be-deleted".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();

        let hooked = NonGuardHookEtcd::new(raw);
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut init_coord = ClusterCoordinator::new(hooked, init_budget);
        init_coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        let hooked = init_coord.into_backend();

        let status = hooked.mvcc_status().unwrap();
        let remaining_revs = status.remaining_revision_headroom();
        assert!(remaining_revs >= 2);
        // Leave headroom for strictly 1 revision above min_rev_floor.
        let min_rev_floor = remaining_revs - 1;
        let tight_budget = MvccBudget {
            min_revision_headroom: min_rev_floor,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };

        // Inject a concurrent non-guard DELETE of `/external/ephemeral-key` right between
        // mvcc_status() and txn(). Unlike a Put, this leaves NO live key with a newer
        // mod_revision; ClusterRevisionEqual MUST still catch it and prevent breaching the floor!
        hooked.arm_after_mvcc_status(|etcd| {
            let resp = etcd
                .txn(TxnRequest {
                    compares: vec![],
                    success: vec![TxnOp::Delete {
                        key: "/external/ephemeral-key".to_string(),
                    }],
                    failure: vec![],
                })
                .unwrap();
            assert!(resp.succeeded);
        });

        let mut coord = ClusterCoordinator::new(hooked, tight_budget);
        let header =
            RunRootHeader::new("run-del-race", 0, None, test_digest("del-race"), 1).unwrap();
        assert!(matches!(
            coord.register_run(&header),
            Err(Error::MvccHeadroomExhausted { .. })
        ));

        let final_status = coord.backend().mvcc_status().unwrap();
        assert!(
            final_status.remaining_revision_headroom() >= min_rev_floor,
            "revision headroom floor breached after concurrent delete: remaining={} < floor={}",
            final_status.remaining_revision_headroom(),
            min_rev_floor
        );
        assert!(
            coord.get_run_header("run-del-race").unwrap().is_none(),
            "register_run must not have committed when concurrent delete exhausted headroom"
        );
    }

    // --- Subtest B: Sufficient headroom (2 revisions above floor) + concurrent Delete -> RETRIES & SUCCEEDS ---
    {
        let mut raw = InMemoryEtcd::new(InMemoryEtcdConfig {
            max_uncompacted_revisions: 100,
            db_quota_bytes: 64 * 1024 * 1024,
            revision_overhead_bytes: 128,
        });
        raw.txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: "/external/ephemeral-key-2".to_string(),
                value: b"to-be-deleted".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();

        let hooked = NonGuardHookEtcd::new(raw);
        let init_budget = MvccBudget {
            min_revision_headroom: 1,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };
        let mut init_coord = ClusterCoordinator::new(hooked, init_budget);
        init_coord
            .init_depth_quotas(&DepthQuotaConfig::default())
            .unwrap();
        let hooked = init_coord.into_backend();

        let status = hooked.mvcc_status().unwrap();
        let remaining_revs = status.remaining_revision_headroom();
        assert!(remaining_revs >= 3);
        let safe_floor = remaining_revs - 2;
        let safe_budget = MvccBudget {
            min_revision_headroom: safe_floor,
            min_storage_headroom_bytes: 0,
            compaction_trigger_lag: 500,
            retention_revisions: 10,
        };

        hooked.arm_after_mvcc_status(|etcd| {
            let resp = etcd
                .txn(TxnRequest {
                    compares: vec![],
                    success: vec![TxnOp::Delete {
                        key: "/external/ephemeral-key-2".to_string(),
                    }],
                    failure: vec![],
                })
                .unwrap();
            assert!(resp.succeeded);
        });

        let mut coord = ClusterCoordinator::new(hooked, safe_budget);
        let header =
            RunRootHeader::new("run-del-retry", 0, None, test_digest("del-retry"), 1).unwrap();
        coord.register_run(&header).unwrap();

        let final_status = coord.backend().mvcc_status().unwrap();
        assert!(final_status.remaining_revision_headroom() >= safe_floor);
        assert!(coord.get_run_header("run-del-retry").unwrap().is_some());
    }
}

fn exercise_large_http_coordinator(
    connect: impl Fn(HttpEtcdConfig) -> afl_engine::cluster::HttpEtcdV3Backend + Sync,
) {
    use afl_engine::cluster::{BITMAP_CHUNK_CAS_PREFIX, SUB_RECEIPTS_CAS_PREFIX};

    let mut coord = ClusterCoordinator::new(connect(Default::default()), MvccBudget::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    let run = "large-http-run";
    let slot = "root";
    let batch = "out_of_order";
    let count = 140;
    register_test_run(&mut coord, run, 0, 1);
    let fence = acquire_test_slot(&mut coord, run, slot, "first", 0).unwrap();
    let producer = fixture_producer(ForBatchConfig {
        for_batch_id: batch.into(),
        buffer_batches: 1024,
        batch_size: 1,
        total_shards: count,
        initial_frontier_digest: merkle::empty_merkle_root().unwrap().digest,
    });
    let mut fence = coord
        .init_for_batch(run, slot, &fence, &producer, None)
        .unwrap();
    // Fill the HTTP compare budget out of order and keep a credit for index 0.
    let receipt = |idx, fence: &OwnerFence| {
        let mut subs = make_dlq_subs_with_rows(idx, idx + 1, 1, "Quarantined");
        subs[0].shard_id = format!("shard_{idx}_{}", "x".repeat(4096));
        BatchReceipt::new(
            idx,
            idx,
            idx + 1,
            1,
            fence,
            test_digest(&format!("batch-{idx}")),
            true,
            subs,
        )
    };
    for idx in 1..57 {
        fence = coord
            .record_fixture_receipt(run, slot, &fence, &receipt(idx, &fence), &producer)
            .unwrap();
    }
    let slot_key = afl_engine::cluster::slot_key(run, slot).unwrap();
    let before = coord.backend().get(&slot_key).unwrap();
    let revision = coord.backend().mvcc_status().unwrap().current_revision;
    let admitted = producer.resume(&coord, run, slot, &fence).unwrap();
    assert!(matches!(
        admitted.shards(&mut coord, &fence, 57),
        Err(Error::BatchReceiptBackpressure {
            batch_idx: 57,
            contiguous: 0
        })
    ));
    assert!(matches!(
        coord.record_fixture_receipt(run, slot, &fence, &receipt(57, &fence), &producer),
        Err(Error::BatchReceiptBackpressure {
            batch_idx: 57,
            contiguous: 0
        })
    ));
    assert_eq!(
        coord.backend().mvcc_status().unwrap().current_revision,
        revision
    );
    assert_eq!(coord.backend().get(&slot_key).unwrap(), before);
    assert_eq!(admitted.shards(&mut coord, &fence, 0).unwrap().len(), 1);
    fence = coord
        .record_fixture_receipt(run, slot, &fence, &receipt(0, &fence), &producer)
        .unwrap();
    assert_eq!(coord.live_receipt_count(run, batch).unwrap(), 57);
    let lock = coord
        .backend()
        .get(&afl_engine::cluster::slot_lock_key(run, slot).unwrap())
        .unwrap()
        .unwrap();
    coord
        .backend_mut()
        .revoke_lease(lock.lease_id.unwrap())
        .unwrap();
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let (successor, _) = coord
        .recover_slot(run, slot, "successor", Some(lease))
        .unwrap();
    assert!(coord.check_slot_fence(run, slot, &fence).is_err());
    let (mut fence, reports) = coord
        .compact_all_contiguous(run, slot, &successor, None)
        .unwrap();
    assert_eq!(
        reports
            .iter()
            .map(|report| report.keys_deleted)
            .sum::<usize>(),
        57
    );
    let mut deleted = 57;
    for idx in 57..count {
        fence = coord
            .record_fixture_receipt(run, slot, &fence, &receipt(idx, &fence), &producer)
            .unwrap();
        if idx == 113 || idx + 1 == count {
            let (next, reports) = coord
                .compact_all_contiguous(run, slot, &fence, None)
                .unwrap();
            fence = next;
            deleted += reports
                .iter()
                .map(|report| report.keys_deleted)
                .sum::<usize>();
        }
    }
    assert_eq!(deleted, count as usize);
    let (_, completed) = coord
        .complete_for_batch(run, slot, batch, &fence, None)
        .unwrap();
    assert_eq!(completed.last_compacted_cursor, count);
    assert_eq!(completed.dlq_count, count);
    assert_eq!(completed.total_rows, count);
    assert_eq!(coord.live_receipt_count(run, batch).unwrap(), 0);
    assert_eq!(
        coord
            .backend()
            .get_prefix(SUB_RECEIPTS_CAS_PREFIX)
            .unwrap()
            .len(),
        count as usize
    );

    let budget = MvccBudget::default();
    let indices: Vec<_> = (0..10_000).map(|i| i * 3).collect();
    let digest =
        merkle::persist_roaring_bitmap(coord.backend_mut(), &indices, &budget, 4096).unwrap();
    assert!(
        coord
            .backend()
            .get_prefix(BITMAP_CHUNK_CAS_PREFIX)
            .unwrap()
            .len()
            > 1
    );
    assert_eq!(coord.load_roaring_bitmap(&digest).unwrap(), indices);

    let status = coord.backend().mvcc_status().unwrap();
    // Leave room for one write and one slot-lock expiry. Both threads use an
    // independent HTTP backend and distinct keys, so only the shared guard can
    // serialize their revision admissions.
    let floor = status.remaining_revision_headroom() - 2;
    let tight = MvccBudget {
        min_revision_headroom: floor,
        ..budget
    };
    let barrier = std::sync::Barrier::new(2);
    let results = thread::scope(|scope| {
        let results = ["one", "two"].map(|suffix| {
            let connect = &connect;
            let barrier = &barrier;
            scope.spawn(move || {
                let mut backend = connect(Default::default());
                barrier.wait();
                afl_engine::cluster::execute_guarded_txn(
                    &mut backend,
                    &tight,
                    TxnRequest {
                        compares: vec![],
                        success: vec![TxnOp::Put {
                            key: format!("/af/v2/test/{suffix}"),
                            value: suffix.as_bytes().to_vec(),
                            lease_id: None,
                        }],
                        failure: vec![],
                    },
                )
            })
        });
        results.map(|result| result.join().unwrap())
    });
    assert_eq!(
        results
            .iter()
            .filter(|r| r.as_ref().is_ok_and(|r| r.succeeded))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(Error::MvccHeadroomExhausted { .. })))
            .count(),
        1
    );
}

#[test]
fn http_etcd_guard_and_bitmap_chunks_work_with_large_live_keyspace() {
    use std::sync::atomic::AtomicBool;

    let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
    let connect = |config| {
        let state = Arc::clone(&state);
        afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
            config,
            move |path, body, _| {
                let body = serde_json::from_slice(body).unwrap();
                let (status, response) =
                    mock_etcd_reply(path, &body, &state, &AtomicBool::new(false)).unwrap();
                assert_eq!(status, 200, "{path}: {response}");
                Ok(response)
            },
        )
        .unwrap()
    };
    exercise_large_http_coordinator(connect);
    exercise_maximum_admitted_sub_receipts(ClusterCoordinator::new(
        connect(Default::default()),
        Default::default(),
    ));
}

#[test]
fn http_etcd_guard_reserves_for_lease_expiry_after_revision_observation() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
    let expiring = Arc::new(AtomicU64::new(0));
    let backend = {
        let state = Arc::clone(&state);
        let expiring = Arc::clone(&expiring);
        afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
            Default::default(),
            move |path, bytes, _| {
                let body: Value = serde_json::from_slice(bytes).unwrap();
                if path == "/v3/kv/txn" {
                    let lease = expiring.swap(0, Ordering::SeqCst);
                    if lease != 0 {
                        // This happens after the backend's final revision read
                        // and immediately before Etcd compares and applies the Txn.
                        state.lock().unwrap().revoke_lease(lease).unwrap();
                    }
                    assert_eq!(
                        body["compare"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|compare| compare.get("range_end").is_some())
                            .count(),
                        1
                    );
                }
                let (status, response) =
                    mock_etcd_reply(path, &body, &state, &false.into()).unwrap();
                assert_eq!(status, 200, "{path}: {response}");
                Ok(response)
            },
        )
        .unwrap()
    };
    let mut coord = ClusterCoordinator::new(backend, MvccBudget::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    let (run, slot) = ("expiring-http-run", "root");
    register_test_run(&mut coord, run, 0, 1);
    let lease = coord.backend_mut().grant_lease(30).unwrap();
    let fence = coord
        .acquire_slot(run, slot, "owner", 0, Some(lease))
        .unwrap();
    let status = coord.backend().mvcc_status().unwrap();
    let floor = status.remaining_revision_headroom() - 2;
    let budget = MvccBudget {
        min_revision_headroom: floor,
        ..MvccBudget::default()
    };
    expiring.store(lease, Ordering::SeqCst);
    let result = afl_engine::cluster::execute_guarded_txn(
        coord.backend_mut(),
        &budget,
        TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: "/af/v2/test/after-expiry".into(),
                value: b"committed".to_vec(),
                lease_id: None,
            }],
            failure: vec![],
        },
    )
    .unwrap();
    assert!(result.succeeded);
    assert_eq!(
        coord
            .backend()
            .mvcc_status()
            .unwrap()
            .remaining_revision_headroom(),
        floor
    );
    assert!(coord.check_slot_fence(run, slot, &fence).is_err());
}

#[test]
fn http_etcd_guard_reports_post_commit_revision_drift() {
    const CHILD: &str = "AFL_TEST_ETCD_REVISION_DRIFT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "http_etcd_guard_reports_post_commit_revision_drift",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(
            stderr
                .matches("AFL Etcd post-commit revision drift:")
                .count(),
            1
        );
        assert!(
            stderr.contains(
                "expected 3, committed at 4; reserved 0 revision(s) for AFL lease expiry"
            )
        );
        return;
    }

    const FOREIGN_KEY: &str = "/foreign/key";
    const AFL_KEY: &str = "/af/v2/test/drift";
    let request = TxnRequest {
        compares: vec![],
        success: vec![TxnOp::Put {
            key: AFL_KEY.into(),
            value: b"committed".to_vec(),
            lease_id: None,
        }],
        failure: vec![],
    };
    for (foreign_delete, room) in [(false, 0), (false, 1), (true, 1)] {
        let mut initial = InMemoryEtcd::default();
        initial
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: if foreign_delete {
                        FOREIGN_KEY
                    } else {
                        "/af/v2/test/seed"
                    }
                    .into(),
                    value: vec![0],
                    lease_id: None,
                }],
                failure: vec![],
            })
            .unwrap();
        let state = Arc::new(Mutex::new(initial));
        let transport_state = Arc::clone(&state);
        let mut backend = afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
            Default::default(),
            move |path, bytes, _| {
                let body = serde_json::from_slice(bytes).unwrap();
                if path == "/v3/kv/txn" && foreign_delete {
                    transport_state
                        .lock()
                        .unwrap()
                        .txn(TxnRequest {
                            compares: vec![],
                            success: vec![TxnOp::Delete {
                                key: FOREIGN_KEY.into(),
                            }],
                            failure: vec![],
                        })
                        .unwrap();
                }
                let (status, response) =
                    mock_etcd_reply(path, &body, &transport_state, &false.into()).unwrap();
                assert_eq!(status, 200, "{path}: {response}");
                Ok(response)
            },
        )
        .unwrap();
        let before = backend.mvcc_status().unwrap();
        let budget = MvccBudget {
            min_revision_headroom: before.remaining_revision_headroom() - room,
            ..Default::default()
        };
        let result =
            afl_engine::cluster::execute_guarded_txn(&mut backend, &budget, request.clone());
        let after = backend.mvcc_status().unwrap();
        if room == 0 {
            assert!(matches!(result, Err(Error::MvccHeadroomExhausted { .. })));
            assert_eq!(after.current_revision, before.current_revision);
            assert!(backend.get(AFL_KEY).unwrap().is_none());
        } else {
            let committed = result.unwrap();
            assert!(committed.succeeded);
            assert_eq!(
                committed.revision,
                before.current_revision + 1 + u64::from(foreign_delete)
            );
            assert_eq!(backend.get(AFL_KEY).unwrap().unwrap().value, b"committed");
            assert_eq!(
                after.remaining_revision_headroom(),
                budget.min_revision_headroom - u64::from(foreign_delete),
            );
        }
    }
}

#[test]
fn http_etcd_guard_refuses_external_live_write_at_commit_boundary() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let state = InMemoryEtcd::default();
    let floor = state.mvcc_status().unwrap().remaining_revision_headroom() - 1;
    let state = Mutex::new(state);
    let interfere = AtomicBool::new(true);
    let mut backend = afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
        Default::default(),
        move |path, bytes, _| {
            let body = serde_json::from_slice(bytes).unwrap();
            if path == "/v3/kv/txn" && interfere.swap(false, Ordering::SeqCst) {
                state
                    .lock()
                    .unwrap()
                    .txn(TxnRequest {
                        compares: vec![],
                        success: vec![TxnOp::Put {
                            key: "/external/writer".into(),
                            value: vec![0],
                            lease_id: None,
                        }],
                        failure: vec![],
                    })
                    .unwrap();
            }
            let (status, response) =
                mock_etcd_reply(path, &body, &state, &AtomicBool::new(false)).unwrap();
            assert_eq!(status, 200, "{path}: {response}");
            Ok(response)
        },
    )
    .unwrap();
    let budget = MvccBudget {
        min_revision_headroom: floor,
        ..Default::default()
    };
    let result = afl_engine::cluster::execute_guarded_txn(
        &mut backend,
        &budget,
        TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: "/af/v2/protected".into(),
                value: vec![1],
                lease_id: None,
            }],
            failure: vec![],
        },
    );
    assert!(matches!(result, Err(Error::MvccHeadroomExhausted { .. })));
    assert!(backend.get("/external/writer").unwrap().is_some());
    assert!(backend.get("/af/v2/protected").unwrap().is_none());
}

#[test]
fn http_receipt_key_pages_stay_at_one_revision_during_concurrent_changes() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let prefix = "/af/v2/runs/example/receipts/batches/";
    let mut snapshot = InMemoryEtcd::default();
    for index in 0..140 {
        snapshot
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: format!("{prefix}{index}"),
                    value: vec![0; 4096],
                    lease_id: None,
                }],
                failure: vec![],
            })
            .unwrap();
    }
    let revision = snapshot.mvcc_status().unwrap().current_revision;
    let live = Mutex::new(snapshot.clone());
    let snapshot = Mutex::new(snapshot);
    let pages = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&pages);
    let backend = afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
        Default::default(),
        move |path, bytes, _| {
            let body: Value = serde_json::from_slice(bytes).unwrap();
            let response = if body["keys_only"] == true {
                let page = seen.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    mock_parse_u64(&body, "revision"),
                    if page == 0 { 0 } else { revision }
                );
                if page == 1 {
                    live.lock()
                        .unwrap()
                        .txn(TxnRequest {
                            compares: vec![],
                            success: vec![
                                TxnOp::Delete {
                                    key: format!("{prefix}99"),
                                },
                                TxnOp::Put {
                                    key: format!("{prefix}200"),
                                    value: vec![1; 4096],
                                    lease_id: None,
                                },
                            ],
                            failure: vec![],
                        })
                        .unwrap();
                }
                let (_, mut response) =
                    mock_etcd_reply(path, &body, &snapshot, &AtomicBool::new(false)).unwrap();
                // Historical reads can report the current header revision.
                let current = live.lock().unwrap().mvcc_status().unwrap().current_revision;
                response["header"]["revision"] = json!(current.to_string());
                assert!(serde_json::to_vec(&response).unwrap().len() < 512 * 1024);
                response
            } else {
                mock_etcd_reply(path, &body, &live, &AtomicBool::new(false))
                    .unwrap()
                    .1
            };
            Ok(response)
        },
    )
    .unwrap();
    let coordinator = ClusterCoordinator::new(backend, Default::default());
    let mut expected: Vec<_> = (0..140).map(|index| format!("{prefix}{index}")).collect();
    expected.sort();
    assert_eq!(
        coordinator.backend().get_prefix_keys(prefix, 140).unwrap(),
        expected
    );
    assert_eq!(pages.load(Ordering::SeqCst), 3);
    assert!(
        coordinator
            .backend()
            .get(&format!("{prefix}99"))
            .unwrap()
            .is_none()
    );
    assert!(
        coordinator
            .backend()
            .get(&format!("{prefix}200"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn receipt_windows_reject_noncanonical_index_keys() {
    let mut coord = ClusterCoordinator::new(InMemoryEtcd::default(), MvccBudget::default());
    let key = "/af/v2/runs/example/receipts/batches/01";
    coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: key.into(),
                value: vec![],
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    assert!(matches!(
        coord.live_receipt_count("example", "batches"),
        Err(Error::CorruptState { key: actual, .. }) if actual == key
    ));
}

#[test]
fn real_etcd_guard_and_bitmap_chunks_work_with_large_live_keyspace() {
    let Some(etcd) = etcd_process::EtcdProcess::start() else {
        return;
    };
    exercise_large_http_coordinator(|config| {
        afl_engine::cluster::HttpEtcdV3Backend::connect(vec![etcd.endpoint.clone()], config)
            .unwrap()
    });
    let backend = afl_engine::cluster::HttpEtcdV3Backend::connect(
        vec![etcd.endpoint.clone()],
        Default::default(),
    )
    .unwrap();
    exercise_maximum_admitted_sub_receipts(ClusterCoordinator::new(backend, Default::default()));
}

#[test]
fn maximum_admitted_sub_receipts_commit_and_decode_without_loss() {
    exercise_maximum_admitted_sub_receipts(ClusterCoordinator::new(
        InMemoryEtcd::default(),
        Default::default(),
    ));
}

#[test]
fn producer_rejects_four_byte_code_before_batch_admission() {
    let mut coord = new_coordinator(Default::default(), Default::default(), Default::default());
    let (run, slot) = ("preflight-overflow", "root");
    register_test_run(&mut coord, run, 0, 1);
    let fence = acquire_test_slot(&mut coord, run, slot, "owner", 0).unwrap();
    let before = coord.read_slot(run, slot).unwrap();
    let revision = coord.backend().mvcc_status().unwrap().current_revision;
    let producer = ForBatchProducer::new(
        "overflow".into(),
        1,
        256,
        merkle::empty_merkle_root().unwrap().digest,
        (0..256).map(|index| format!("s{index:0127x}")).collect(),
        vec!["E_Q".into(), "E_QX".into()],
    )
    .unwrap();
    // The longer DLQ alternative must be reserved even if the first code fits.
    assert!(matches!(
        producer.admit(&mut coord, run, slot, &fence),
        Err(Error::Invalid(
            "for_batch shard IDs and permitted error codes exceed sub_receipt identifier allowance"
        ))
    ));
    assert!(matches!(
        coord.init_for_batch(run, slot, &fence, &producer, None),
        Err(Error::Invalid(
            "for_batch shard IDs and permitted error codes exceed sub_receipt identifier allowance"
        ))
    ));
    assert_eq!(coord.read_slot(run, slot).unwrap(), before);
    assert!(before.0.batch.is_none());
    coord.check_slot_fence(run, slot, &fence).unwrap();
    assert_eq!(
        coord.backend().mvcc_status().unwrap().current_revision,
        revision
    );
    assert_eq!(coord.live_receipt_count(run, "overflow").unwrap(), 0);
    assert!(
        coord
            .get_completed_batch(run, "overflow")
            .unwrap()
            .is_none()
    );
}

#[test]
fn producer_admits_smaller_and_final_partial_batches_with_four_byte_code() {
    for (width, full_id_bytes) in [(4, 128), (256, 127)] {
        let mut coord = new_coordinator(Default::default(), Default::default(), Default::default());
        let (run, slot, batch_id) = ("partial-receipt", "root", "partial");
        register_test_run(&mut coord, run, 0, 1);
        let fence = acquire_test_slot(&mut coord, run, slot, "owner", 0).unwrap();
        let digits = full_id_bytes - 1;
        let mut shard_ids: Vec<_> = (0..width)
            .map(|index| format!("s{index:0digits$x}"))
            .collect();
        let last = format!("s{width:0127x}");
        shard_ids.push(last.clone());
        let producer = ForBatchProducer::new(
            batch_id.into(),
            2,
            width,
            merkle::empty_merkle_root().unwrap().digest,
            shard_ids,
            vec!["E_QX".into()],
        )
        .unwrap();
        let (admitted, fence) = producer.admit(&mut coord, run, slot, &fence).unwrap();
        let work = admitted.shards(&mut coord, &fence, 0).unwrap();
        assert_eq!(work.len(), width as usize);
        assert!(work.iter().all(|id| id.len() == full_id_bytes));
        let healthy: Vec<_> = work
            .iter()
            .map(|id| ShardOutcome {
                row_count: 1,
                receipt_digest: test_digest(id),
                is_dlq: false,
                error_code: None,
            })
            .collect();
        let mut overflow = healthy.clone();
        overflow[0].row_count = u64::MAX;
        assert!(matches!(
            admitted.receipt(0, &fence, test_digest("overflow"), overflow),
            Err(Error::Invalid("sub_receipts row_count sum overflow"))
        ));
        let receipt = admitted
            .receipt(0, &fence, test_digest("healthy"), healthy)
            .unwrap();
        assert!(!receipt.is_dlq);
        assert!(
            receipt
                .sub_receipts
                .iter()
                .all(|sub| sub.error_code.is_none())
        );
        let fence = coord
            .record_batch_receipt(run, slot, &fence, &receipt, &producer)
            .unwrap();
        assert_eq!(
            admitted.shards(&mut coord, &fence, 1).unwrap(),
            std::slice::from_ref(&last)
        );
        let dlq = admitted
            .receipt(
                1,
                &fence,
                test_digest("partial"),
                vec![ShardOutcome {
                    row_count: 0,
                    receipt_digest: test_digest(&last),
                    is_dlq: true,
                    error_code: Some(0),
                }],
            )
            .unwrap();
        let fence = coord
            .record_batch_receipt(run, slot, &fence, &dlq, &producer)
            .unwrap();
        let (_, reports) = coord
            .compact_all_contiguous(run, slot, &fence, None)
            .unwrap();
        let leaves = coord
            .reconstruct_merkle_leaves(&reports[0].new_frontier)
            .unwrap();
        assert_eq!(leaves.len(), 2);
        for (leaf, receipt) in leaves.iter().zip([receipt, dlq]) {
            let digest = leaf.sub_receipts_digest.as_deref().unwrap();
            assert_eq!(
                coord.load_sub_receipts(digest).unwrap(),
                receipt.sub_receipts
            );
        }
    }
}

fn exercise_maximum_admitted_sub_receipts<B: EtcdBackend>(mut coord: ClusterCoordinator<B>) {
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    let (run, slot) = ("maximum-receipt", "root");
    register_test_run(&mut coord, run, 0, 1);
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let fence = coord
        .acquire_slot(run, slot, "owner", 0, Some(lease))
        .unwrap();
    let shard_ids: Vec<_> = (0..256).map(|index| format!("s{index:0127x}")).collect();
    let producer = ForBatchProducer::new(
        "maximum".into(),
        1,
        256,
        merkle::empty_merkle_root().unwrap().digest,
        shard_ids.clone(),
        vec!["E_Q".into()],
    )
    .unwrap();
    let (admitted, fence) = producer.admit(&mut coord, run, slot, &fence).unwrap();
    let work = admitted.shards(&mut coord, &fence, 0).unwrap();
    assert_eq!(work, shard_ids);
    let outcomes: Vec<_> = work
        .iter()
        .enumerate()
        .map(|(index, id)| ShardOutcome {
            row_count: u64::MAX / 256 + u64::from(index < 255),
            receipt_digest: test_digest(id),
            is_dlq: true,
            error_code: Some(0),
        })
        .collect();
    let receipt = admitted
        .receipt(0, &fence, test_digest("maximum"), outcomes.clone())
        .unwrap();
    assert_eq!(receipt.row_count, u64::MAX);
    let expected: Vec<_> = shard_ids
        .into_iter()
        .zip(outcomes)
        .enumerate()
        .map(|(index, (shard_id, outcome))| SubReceipt {
            shard_idx: index as u64,
            shard_id,
            row_count: outcome.row_count,
            receipt_digest: outcome.receipt_digest,
            is_dlq: true,
            error_code: Some("E_Q".into()),
        })
        .collect();
    assert_eq!(receipt.sub_receipts, expected);
    let mut oversized = receipt.clone();
    oversized.sub_receipts[0].shard_id.push('a');
    let oversized_wire = serde_json::to_value(&oversized).unwrap();
    assert!(
        serde_json::from_value::<BatchReceipt>(oversized_wire)
            .unwrap_err()
            .to_string()
            .contains("combined sub_receipt identifier bytes exceed batch allowance")
    );
    assert!(matches!(
        oversized.validate_and_encode(),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        merkle::encode_sub_receipts_cas(&oversized.sub_receipts),
        Err(Error::Invalid(_))
    ));
    let key = receipt_key(run, "maximum", 0).unwrap();
    assert!(matches!(
        coord.record_batch_receipt(run, slot, &fence, &oversized, &producer),
        Err(Error::Invalid(_))
    ));
    assert!(coord.backend().get(&key).unwrap().is_none());
    coord.check_slot_fence(run, slot, &fence).unwrap();

    let encoded = receipt.validate_and_encode().unwrap();
    let fence = coord
        .record_batch_receipt(run, slot, &fence, &receipt, &producer)
        .unwrap();
    let stored = coord.backend().get(&key).unwrap().unwrap().value;
    assert_eq!(stored, encoded);
    assert_eq!(
        serde_json::from_slice::<BatchReceipt>(&stored).unwrap(),
        receipt
    );
    let batch: Value = serde_json::from_slice(&stored).unwrap();
    let schema: Value =
        serde_json::from_str(include_str!("../../../schemas/afl-batch-item-v4.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&batch));
    let mut obsolete = batch.clone();
    obsolete["schema"] = json!("afl/batch-item@3");
    assert!(!validator.is_valid(&obsolete));
    assert!(
        serde_json::from_value::<BatchReceipt>(obsolete)
            .unwrap()
            .validate_and_encode()
            .is_err()
    );

    let budget = *coord.mvcc_budget();
    let mut recovered = ClusterCoordinator::new(coord.into_backend(), budget);
    recovered.backend_mut().revoke_lease(lease).unwrap();
    let successor_lease = recovered.backend_mut().grant_lease(60).unwrap();
    let (successor, recovered_slot) = recovered
        .recover_slot(run, slot, "successor", Some(successor_lease))
        .unwrap();
    assert_eq!(successor.owner_epoch, fence.owner_epoch + 1);
    assert_eq!(recovered_slot.batch.unwrap().contiguous, 1);
    let fresh = ForBatchProducer::new(
        "maximum".into(),
        1,
        256,
        merkle::empty_merkle_root().unwrap().digest,
        expected.iter().map(|sub| sub.shard_id.clone()).collect(),
        vec!["E_Q".into()],
    )
    .unwrap();
    let resumed = fresh.resume(&recovered, run, slot, &successor).unwrap();
    assert!(resumed.shards(&mut recovered, &successor, 0).is_err());
    let (fence, reports) = recovered
        .compact_all_contiguous(run, slot, &successor, None)
        .unwrap();
    let (_, completed) = recovered
        .complete_for_batch(run, slot, "maximum", &fence, None)
        .unwrap();
    assert_eq!(completed.frontier, reports[0].new_frontier);
    let coord = ClusterCoordinator::new(recovered.into_backend(), budget);
    let completed = coord.get_completed_batch(run, "maximum").unwrap().unwrap();
    assert_eq!(completed.last_compacted_cursor, 1);
    assert_eq!(completed.dlq_count, 256);
    assert_eq!(completed.total_rows, u64::MAX);
    let leaves = coord
        .reconstruct_merkle_leaves(&completed.frontier)
        .unwrap();
    let digest = leaves[0].sub_receipts_digest.as_deref().unwrap();
    let key = afl_engine::cluster::sub_receipts_cas_key(digest).unwrap();
    let stored = coord.backend().get(&key).unwrap().unwrap().value;
    assert!((MAX_SUB_RECEIPTS_BYTES - 256..=MAX_SUB_RECEIPTS_BYTES).contains(&stored.len()));
    assert_eq!(
        serde_json::from_slice::<Value>(&stored).unwrap(),
        batch["sub_receipts"]
    );
    assert_eq!(coord.load_sub_receipts(digest).unwrap(), expected);
}

#[test]
fn batch_admission_retry_requires_exact_inventory_and_code_domain() {
    let mut coord = new_coordinator(Default::default(), Default::default(), Default::default());
    let (run, slot, batch_id) = ("bound-retry", "root", "inventory");
    register_test_run(&mut coord, run, 0, 1);
    let original = acquire_test_slot(&mut coord, run, slot, "owner", 0).unwrap();
    let ids: Vec<_> = (0..4).map(|idx| format!("shard-{idx}")).collect();
    let codes = vec!["E_A".to_owned(), "E_B".to_owned()];
    let frontier = merkle::empty_merkle_root().unwrap().digest;
    let producer = |ids, codes| {
        ForBatchProducer::new(batch_id.into(), 2, 4, frontier.clone(), ids, codes).unwrap()
    };
    let exact = producer(ids.clone(), codes.clone());
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        exact.admit(&mut coord, run, slot, &original),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));

    let before = coord.read_slot(run, slot).unwrap();
    let revision = coord.backend().mvcc_status().unwrap().current_revision;
    let key = afl_engine::cluster::batch_claim_key(run, batch_id).unwrap();
    let claim_entry = coord.backend().get(&key).unwrap().unwrap();
    let claim: afl_engine::cluster::ForBatchClaim =
        serde_json::from_slice(&claim_entry.value).unwrap();
    let schema: Value = serde_json::from_str(include_str!(
        "../../../schemas/af-cluster-batch-claim-v5.json"
    ))
    .unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let claim_json = serde_json::to_value(&claim).unwrap();
    assert!(validator.is_valid(&claim_json));
    let mut obsolete = claim_json.clone();
    obsolete["schema"] = json!("af/cluster-batch-claim@4");
    assert!(!validator.is_valid(&obsolete));
    let mut unbound = claim_json;
    unbound
        .as_object_mut()
        .unwrap()
        .remove("receipt_contract_digest");
    assert!(!validator.is_valid(&unbound));
    assert!(serde_json::from_value::<afl_engine::cluster::ForBatchClaim>(unbound).is_err());

    let mut different_id = ids.clone();
    different_id[0] = "other-0".into();
    let mut different_order = ids.clone();
    different_order.swap(0, 1);
    let mut different_bound = ids.clone();
    different_bound[0].push('x');
    let substitutions = [
        producer(different_id, codes.clone()),
        producer(different_order, codes.clone()),
        producer(ids.clone(), vec!["E_C".into(), "E_B".into()]),
        producer(ids.clone(), vec!["E_B".into(), "E_A".into()]),
        producer(different_bound, codes.clone()),
        producer(ids.clone(), vec!["E_A".into(), "E_LONG".into()]),
    ];
    for substitution in &substitutions {
        assert!(matches!(
            coord.init_for_batch(run, slot, &original, substitution, None),
            Err(Error::Invalid(
                "for_batch receipt contract differs from admitted inventory"
            ))
        ));
    }
    let config = ForBatchConfig {
        for_batch_id: batch_id.into(),
        buffer_batches: 2,
        batch_size: 4,
        total_shards: 3,
        initial_frontier_digest: frontier.clone(),
    };
    assert!(matches!(
        ForBatchProducer::from_config(config, ids.clone(), codes.clone()),
        Err(Error::Invalid(
            "ordered shard inventory must match total_shards"
        ))
    ));
    // Reconstruct the same producer from immutable inputs, without relying on
    // state in the producer object that issued the transaction.
    let exact = producer(ids.clone(), codes.clone());
    let (admitted, fence) = exact.admit(&mut coord, run, slot, &original).unwrap();
    assert_eq!(fence, before.0.fence());
    assert_eq!(coord.read_slot(run, slot).unwrap(), before);
    assert_eq!(
        coord.backend().mvcc_status().unwrap().current_revision,
        revision
    );
    assert_eq!(
        coord.backend().get(&key).unwrap().unwrap().value,
        claim_entry.value
    );
    assert_eq!(coord.live_receipt_count(run, batch_id).unwrap(), 0);
    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        admitted.shards(&mut coord, &fence, 0),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let reserved_entry = coord.backend().get(&key).unwrap().unwrap();
    assert_eq!(admitted.shards(&mut coord, &fence, 0).unwrap(), ids);
    assert_eq!(coord.backend().get(&key).unwrap().unwrap(), reserved_entry);
    let reserved_claim: Value = serde_json::from_slice(&reserved_entry.value).unwrap();
    assert!(validator.is_valid(&reserved_claim));
    assert_eq!(reserved_claim["reserved_receipts"], json!([0]));
    let mut without_reservations = reserved_claim;
    without_reservations
        .as_object_mut()
        .unwrap()
        .remove("reserved_receipts");
    assert!(!validator.is_valid(&without_reservations));
    assert!(
        serde_json::from_value::<afl_engine::cluster::ForBatchClaim>(without_reservations).is_err()
    );
    let revision = revision + 1;

    let dlq = make_receipt(0, &fence, true, make_dlq_subs(0, 4, "E_A"));
    let mut missing = dlq.clone();
    missing.sub_receipts[0].error_code = None;
    let mut unknown = dlq.clone();
    unknown.sub_receipts[0].error_code = Some("E_C".into());
    let mut foreign = dlq.clone();
    foreign.sub_receipts[0].shard_id = "other-0".into();
    for (bad, reason) in [
        (missing, "DLQ sub_receipt must carry valid error_code"),
        (unknown, "undeclared for_batch error code"),
        (
            foreign,
            "receipt shard ID does not match admitted inventory",
        ),
    ] {
        assert!(matches!(
            coord.record_batch_receipt(run, slot, &fence, &bad, &exact),
            Err(Error::Invalid(actual)) if actual == reason
        ));
    }
    let (mut foreign_coord, foreign_fence) = {
        let mut foreign_coord =
            new_coordinator(Default::default(), Default::default(), Default::default());
        register_test_run(&mut foreign_coord, run, 0, 1);
        let original = acquire_test_slot(&mut foreign_coord, run, slot, "owner", 0).unwrap();
        let (_, foreign_fence) = substitutions[0]
            .admit(&mut foreign_coord, run, slot, &original)
            .unwrap();
        (foreign_coord, foreign_fence)
    };
    assert_eq!(foreign_fence, fence);
    let digest = test_digest("ordinary");
    let foreign_handle = substitutions[0]
        .resume(&foreign_coord, run, slot, &foreign_fence)
        .unwrap();
    assert_ne!(
        foreign_handle
            .shards(&mut foreign_coord, &foreign_fence, 0)
            .unwrap(),
        admitted.shards(&mut coord, &fence, 0).unwrap(),
    );
    let foreign = foreign_handle
        .aggregate_receipt(0, &foreign_fence, digest.clone(), aggregate_outcomes(4, 10))
        .unwrap();
    let ordinary = admitted
        .aggregate_receipt(0, &fence, digest.clone(), aggregate_outcomes(4, 10))
        .unwrap();
    let mut foreign_json = serde_json::to_value(foreign.as_receipt()).unwrap();
    let ordinary_json = serde_json::to_value(ordinary.as_receipt()).unwrap();
    let batch_schema: Value =
        serde_json::from_str(include_str!("../../../schemas/afl-batch-item-v4.json")).unwrap();
    let batch_validator = jsonschema::validator_for(&batch_schema).unwrap();
    assert!(batch_validator.is_valid(&ordinary_json));
    assert!(batch_validator.is_valid(&foreign_json));
    foreign_coord
        .record_aggregate_receipt(run, slot, &foreign_fence, &foreign, &substitutions[0])
        .unwrap();

    let original_keys = coord.backend().get_prefix("/").unwrap();
    assert!(matches!(
        coord.record_aggregate_receipt(run, slot, &fence, &foreign, &exact),
        Err(Error::Invalid(
            "aggregate receipt lacks matching producer evidence"
        ))
    ));
    assert!(matches!(
        coord.record_aggregate_receipt(run, slot, &fence, &ordinary, &substitutions[0]),
        Err(Error::Invalid(
            "for_batch receipt contract differs from admitted inventory"
        ))
    ));
    let mut coded_outcomes = aggregate_outcomes(4, 10);
    coded_outcomes[0].error_code = Some(0);
    assert!(matches!(
        admitted.aggregate_receipt(0, &fence, digest.clone(), coded_outcomes),
        Err(Error::Invalid(
            "aggregate receipt requires healthy shard outcomes"
        ))
    ));
    foreign_json["aggregate_contract_digest"] = ordinary_json["aggregate_contract_digest"].clone();
    assert_eq!(foreign_json, ordinary_json);
    let forged: BatchReceipt = serde_json::from_value(foreign_json.clone()).unwrap();
    assert!(matches!(
        coord.record_batch_receipt(run, slot, &fence, &forged, &exact),
        Err(Error::Invalid(
            "aggregate receipt lacks matching producer evidence"
        ))
    ));
    foreign_json
        .as_object_mut()
        .unwrap()
        .remove("aggregate_contract_digest");
    assert!(!batch_validator.is_valid(&foreign_json));
    let missing: BatchReceipt = serde_json::from_value(foreign_json).unwrap();
    assert!(missing.validate_and_encode().is_err());
    assert!(matches!(
        coord.record_batch_receipt(run, slot, &fence, &missing, &exact),
        Err(Error::Invalid(
            "aggregate receipt lacks matching producer evidence"
        ))
    ));
    assert_eq!(coord.backend().get_prefix("/").unwrap(), original_keys);
    coord.check_slot_fence(run, slot, &fence).unwrap();
    assert_eq!(coord.live_receipt_count(run, batch_id).unwrap(), 0);
    assert_eq!(coord.read_slot(run, slot).unwrap(), before);
    assert_eq!(
        coord.backend().mvcc_status().unwrap().current_revision,
        revision
    );

    coord
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        coord.record_aggregate_receipt(run, slot, &fence, &ordinary, &exact),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let advanced = coord
        .record_aggregate_receipt(run, slot, &fence, &ordinary, &exact)
        .unwrap();
    assert_eq!(coord.read_slot(run, slot).unwrap().0.fence(), advanced);
    let bytes = coord.backend().get(&key).unwrap().unwrap().value;
    let committed_claim: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(validator.is_valid(&committed_claim));
    assert_eq!(committed_claim["reserved_receipts"], json!([]));
    assert_eq!(
        committed_claim["live_receipt_digests"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let conflict = admitted
        .aggregate_receipt(0, &fence, digest, aggregate_outcomes(4, 11))
        .unwrap();
    assert!(matches!(
        coord.record_aggregate_receipt(run, slot, &fence, &conflict, &exact),
        Err(Error::ConflictingReceipt { batch_idx: 0, .. })
    ));
}

#[test]
fn fresh_batch_producer_recovers_completed_prefix_and_finishes_partial_batch() {
    let mut coord = new_coordinator(Default::default(), Default::default(), Default::default());
    let (run, slot, batch_id) = ("bound-recovery", "root", "inventory");
    register_test_run(&mut coord, run, 0, 1);
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let original = coord
        .acquire_slot(run, slot, "old", 0, Some(lease))
        .unwrap();
    let ids: Vec<_> = (0..9).map(|idx| format!("shard-{idx}")).collect();
    let frontier = merkle::empty_merkle_root().unwrap().digest;
    let producer = |ids, code: &str| {
        ForBatchProducer::new(
            batch_id.into(),
            2,
            4,
            frontier.clone(),
            ids,
            vec![code.into()],
        )
        .unwrap()
    };
    let old = producer(ids.clone(), "E_A");
    let (old_handle, fence) = old.admit(&mut coord, run, slot, &original).unwrap();
    let claim_key = afl_engine::cluster::batch_claim_key(run, batch_id).unwrap();
    let claim: afl_engine::cluster::ForBatchClaim =
        serde_json::from_slice(&coord.backend().get(&claim_key).unwrap().unwrap().value).unwrap();
    let outcomes = |work: &[String], quarantined: bool| {
        work.iter()
            .map(|id| ShardOutcome {
                row_count: 1,
                receipt_digest: test_digest(id),
                is_dlq: quarantined,
                error_code: quarantined.then_some(0),
            })
            .collect()
    };
    let first = old_handle
        .receipt(
            0,
            &fence,
            test_digest("first"),
            outcomes(old_handle.shards(&mut coord, &fence, 0).unwrap(), true),
        )
        .unwrap();
    let fence = coord
        .record_batch_receipt(run, slot, &fence, &first, &old)
        .unwrap();
    let (fence, _) = coord
        .compact_all_contiguous(run, slot, &fence, None)
        .unwrap();
    let second = old_handle
        .receipt(
            1,
            &fence,
            test_digest("second"),
            outcomes(old_handle.shards(&mut coord, &fence, 1).unwrap(), false),
        )
        .unwrap();
    let fence = coord
        .record_batch_receipt(run, slot, &fence, &second, &old)
        .unwrap();

    let mut recovered = ClusterCoordinator::new(coord.into_backend(), Default::default());
    recovered.backend_mut().revoke_lease(lease).unwrap();
    let lease = recovered.backend_mut().grant_lease(60).unwrap();
    let (successor, slot_state) = recovered
        .recover_slot(run, slot, "new", Some(lease))
        .unwrap();
    assert_eq!(successor.owner_epoch, fence.owner_epoch + 1);
    let progress = slot_state.batch.unwrap();
    assert_eq!((progress.last_compacted, progress.contiguous), (1, 2));
    let before = recovered.read_slot(run, slot).unwrap();
    let revision = recovered.backend().mvcc_status().unwrap().current_revision;

    let mut substitute = ids.clone();
    substitute[8] = "other-8".into();
    for bad in [producer(substitute, "E_A"), producer(ids.clone(), "E_B")] {
        assert!(bad.resume(&recovered, run, slot, &successor).is_err());
    }
    assert!(old_handle.shards(&mut recovered, &fence, 2).is_err());
    assert!(old_handle.shards(&mut recovered, &successor, 2).is_err());
    assert!(matches!(
        recovered.record_batch_receipt(run, slot, &fence, &second, &old),
        Err(Error::StaleOwnerFence { .. })
    ));

    let fresh = producer(ids.clone(), "E_A");
    let resumed = fresh.resume(&recovered, run, slot, &successor).unwrap();
    assert!(matches!(
        resumed.shards(&mut recovered, &successor, 0),
        Err(Error::BatchAlreadyCompacted { .. })
    ));
    assert!(resumed.shards(&mut recovered, &successor, 1).is_err());
    assert_eq!(recovered.read_slot(run, slot).unwrap(), before);
    assert_eq!(
        recovered.backend().mvcc_status().unwrap().current_revision,
        revision
    );

    let work = resumed.shards(&mut recovered, &successor, 2).unwrap();
    assert_eq!(work, &ids[8..]);
    let last = resumed
        .aggregate_receipt(2, &successor, test_digest("last"), outcomes(work, false))
        .unwrap();
    assert_eq!(
        (last.as_receipt().shard_start, last.as_receipt().shard_end),
        (8, 9)
    );
    recovered
        .backend_mut()
        .inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
    assert!(matches!(
        recovered.record_aggregate_receipt(run, slot, &successor, &last, &fresh),
        Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
    ));
    let fence = recovered
        .record_aggregate_receipt(run, slot, &successor, &last, &fresh)
        .unwrap();
    let (fence, _) = recovered
        .compact_all_contiguous(run, slot, &fence, None)
        .unwrap();
    let (closed_fence, completed) = recovered
        .complete_for_batch(run, slot, batch_id, &fence, None)
        .unwrap();
    let revision = recovered.backend().mvcc_status().unwrap().current_revision;
    let (retry_fence, retry) = recovered
        .complete_for_batch(run, slot, batch_id, &fence, None)
        .unwrap();
    assert_eq!((retry_fence, retry), (closed_fence, completed.clone()));
    assert_eq!(
        recovered.backend().mvcc_status().unwrap().current_revision,
        revision
    );
    assert_eq!(
        recovered.get_completed_batch(run, batch_id).unwrap(),
        Some(completed.clone())
    );
    assert_eq!(
        (
            completed.last_compacted_cursor,
            completed.total_rows,
            completed.dlq_count
        ),
        (3, 9, 4)
    );

    let closed_claim: afl_engine::cluster::ForBatchClaim =
        serde_json::from_slice(&recovered.backend().get(&claim_key).unwrap().unwrap().value)
            .unwrap();
    assert_eq!(
        closed_claim.status,
        afl_engine::cluster::BatchClaimStatus::Completed
    );
    assert_eq!(
        closed_claim.receipt_contract_digest,
        claim.receipt_contract_digest
    );

    let leaves = recovered
        .reconstruct_merkle_leaves(&completed.frontier)
        .unwrap();
    assert_eq!(leaves.len(), 3);
    for (leaf, receipt) in leaves.iter().zip([&first, &second, last.as_receipt()]) {
        assert_eq!(
            *leaf,
            merkle::MerkleLeafEntry::from_receipt(receipt).unwrap().0
        );
        if let Some(digest) = leaf.sub_receipts_digest.as_deref() {
            assert_eq!(
                recovered.load_sub_receipts(digest).unwrap(),
                receipt.sub_receipts
            );
        } else {
            assert_eq!(leaf.batch_idx, 2);
            assert!(!leaf.is_dlq);
            assert!(receipt.sub_receipts.is_empty());
        }
    }
}

#[test]
fn stored_receipt_substitutions_block_recovery_compaction_and_replay() {
    let (run, slot, batch_id) = ("stored-evidence", "root", "inventory");
    let producer = |first: &str| {
        ForBatchProducer::new(
            batch_id.into(),
            2,
            1,
            merkle::empty_merkle_root().unwrap().digest,
            vec![first.into(), "shard-1".into()],
            vec!["E_A".into()],
        )
        .unwrap()
    };
    let exact = producer("shard-0");
    let foreign = producer("other-0");

    for case in ["shard ID", "code", "aggregate", "CAS content"] {
        let mut coordinator =
            new_coordinator(Default::default(), Default::default(), Default::default());
        register_test_run(&mut coordinator, run, 0, 1);
        let lease = coordinator.backend_mut().grant_lease(60).unwrap();
        let fence = coordinator
            .acquire_slot(run, slot, "owner", 0, Some(lease))
            .unwrap();
        let (admitted, fence) = exact.admit(&mut coordinator, run, slot, &fence).unwrap();
        let label = test_digest("batch");
        let mut injected_cas = None;

        let (committed, substituted, next_fence) = if case == "aggregate" {
            let original = admitted
                .aggregate_receipt(0, &fence, label.clone(), aggregate_outcomes(1, 10))
                .unwrap();
            let mut other =
                new_coordinator(Default::default(), Default::default(), Default::default());
            register_test_run(&mut other, run, 0, 1);
            let initial = acquire_test_slot(&mut other, run, slot, "owner", 0).unwrap();
            let (foreign, foreign_fence) = foreign.admit(&mut other, run, slot, &initial).unwrap();
            assert_eq!(foreign_fence, fence);
            let substitute = foreign
                .aggregate_receipt(0, &foreign_fence, label, aggregate_outcomes(1, 10))
                .unwrap();
            let next = coordinator
                .record_aggregate_receipt(run, slot, &fence, &original, &exact)
                .unwrap();
            (
                original.as_receipt().clone(),
                substitute.as_receipt().clone(),
                next,
            )
        } else {
            let original = admitted
                .receipt(
                    0,
                    &fence,
                    label,
                    vec![ShardOutcome {
                        row_count: 10,
                        receipt_digest: test_digest("shard"),
                        is_dlq: true,
                        error_code: Some(0),
                    }],
                )
                .unwrap();
            let mut substitute = original.clone();
            if case == "shard ID" {
                substitute.sub_receipts[0].shard_id = "other-0".into();
            } else {
                substitute.sub_receipts[0].error_code = Some("E_B".into());
            }
            let next = coordinator
                .record_batch_receipt(run, slot, &fence, &original, &exact)
                .unwrap();
            let mut payload = merkle::encode_sub_receipts_cas(&substitute.sub_receipts).unwrap();
            if case == "CAS content" {
                payload.key = merkle::encode_sub_receipts_cas(&original.sub_receipts)
                    .unwrap()
                    .key;
            }
            injected_cas = Some(payload);
            (original, substitute, next)
        };
        assert_eq!(committed.batch_idx, substituted.batch_idx);
        assert_eq!(committed.shard_start, substituted.shard_start);
        assert_eq!(committed.shard_end, substituted.shard_end);
        assert_eq!(committed.generation, substituted.generation);
        assert_eq!(committed.owner_epoch, substituted.owner_epoch);
        assert_eq!(committed.receipt_digest, substituted.receipt_digest);
        assert_eq!(committed.row_count, substituted.row_count);

        let key = receipt_key(run, batch_id, 0).unwrap();
        let bytes = substituted.validate_and_encode().unwrap();
        assert_ne!(bytes, committed.validate_and_encode().unwrap());
        assert_eq!(
            serde_json::from_slice::<BatchReceipt>(&bytes).unwrap(),
            substituted
        );
        let mut success = Vec::new();
        if case != "CAS content" {
            assert!(
                coordinator
                    .backend_mut()
                    .txn(TxnRequest {
                        compares: vec![],
                        success: vec![TxnOp::Delete { key: key.clone() }],
                        failure: vec![],
                    })
                    .unwrap()
                    .succeeded
            );
            success.push(TxnOp::Put {
                key: key.clone(),
                value: bytes,
                lease_id: None,
            });
        }
        if let Some(cas) = &injected_cas {
            success.push(TxnOp::Put {
                key: cas.key.clone(),
                value: cas.bytes.clone(),
                lease_id: None,
            });
        }
        assert!(
            coordinator
                .backend_mut()
                .txn(TxnRequest {
                    compares: vec![],
                    success,
                    failure: vec![],
                })
                .unwrap()
                .succeeded
        );
        let before = coordinator.backend().get_prefix("/").unwrap();
        let revision = coordinator
            .backend()
            .mvcc_status()
            .unwrap()
            .current_revision;
        let is_refusal = |error| match error {
            Error::CorruptState { key: actual, .. } if case != "CAS content" => actual == key,
            Error::CorruptCasEntry { key: actual, .. } if case == "CAS content" => {
                actual == injected_cas.as_ref().unwrap().key
            }
            _ => false,
        };
        assert!(
            is_refusal(
                coordinator
                    .compact_for_batch_slice(run, slot, &next_fence, None)
                    .unwrap_err()
            ),
            "{case}"
        );
        let duplicate = if case == "aggregate" {
            let original = admitted
                .aggregate_receipt(
                    0,
                    &fence,
                    committed.receipt_digest.clone(),
                    aggregate_outcomes(1, 10),
                )
                .unwrap();
            coordinator.record_aggregate_receipt(run, slot, &fence, &original, &exact)
        } else {
            coordinator.record_batch_receipt(run, slot, &fence, &committed, &exact)
        };
        assert!(is_refusal(duplicate.unwrap_err()), "{case}");
        assert_eq!(coordinator.backend().get_prefix("/").unwrap(), before);
        assert_eq!(
            coordinator
                .backend()
                .mvcc_status()
                .unwrap()
                .current_revision,
            revision
        );
        coordinator
            .check_slot_fence(run, slot, &next_fence)
            .unwrap();

        let mut recovered = ClusterCoordinator::new(coordinator.into_backend(), Default::default());
        recovered.backend_mut().revoke_lease(lease).unwrap();
        let successor_lease = recovered.backend_mut().grant_lease(60).unwrap();
        let before = recovered.backend().get_prefix("/").unwrap();
        let revision = recovered.backend().mvcc_status().unwrap().current_revision;
        assert!(
            is_refusal(
                recovered
                    .recover_slot(run, slot, "successor", Some(successor_lease))
                    .unwrap_err()
            ),
            "{case}"
        );
        assert_eq!(recovered.backend().get_prefix("/").unwrap(), before);
        assert_eq!(
            recovered.backend().mvcc_status().unwrap().current_revision,
            revision
        );
        let slot = recovered.read_slot(run, slot).unwrap().0;
        assert_eq!(slot.fence(), next_fence);
        let progress = slot.batch.unwrap();
        assert_eq!(
            (progress.last_compacted, progress.contiguous, progress.rows),
            (0, 1, 0)
        );
        assert_eq!(recovered.live_receipt_count(run, batch_id).unwrap(), 1);
    }
}

#[test]
fn receipt_window_race_cannot_publish_compaction_or_successor_progress() {
    let (run, slot, batch_id) = ("receipt-race", "root", "inventory");
    let producer = ForBatchProducer::new(
        batch_id.into(),
        3,
        1,
        merkle::empty_merkle_root().unwrap().digest,
        vec!["shard-0".into(), "shard-1".into(), "shard-2".into()],
        vec![],
    )
    .unwrap();
    let backend = InjectOnTxnBackend {
        inner: InMemoryEtcd::default(),
        race_target: None,
        race_trigger: Some(afl_engine::cluster::slot_key(run, slot).unwrap()),
    };
    let mut coord = ClusterCoordinator::new(backend, Default::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    register_test_run(&mut coord, run, 0, 1);
    let owner_lease = coord.backend_mut().grant_lease(60).unwrap();
    let fence = coord
        .acquire_slot(run, slot, "owner", 0, Some(owner_lease))
        .unwrap();
    let (admitted, fence) = producer.admit(&mut coord, run, slot, &fence).unwrap();
    let first = admitted
        .aggregate_receipt(0, &fence, test_digest("first"), aggregate_outcomes(1, 1))
        .unwrap();
    let fence = coord
        .record_aggregate_receipt(run, slot, &fence, &first, &producer)
        .unwrap();
    let last = admitted
        .aggregate_receipt(2, &fence, test_digest("last"), aggregate_outcomes(1, 1))
        .unwrap();
    let fence = coord
        .record_aggregate_receipt(run, slot, &fence, &last, &producer)
        .unwrap();

    // Batch 2 is live but outside the contiguous slice about to be folded.
    let key = receipt_key(run, batch_id, 2).unwrap();
    let mut changed = last.as_receipt().clone();
    changed.row_count = 2;
    let changed = changed.validate_and_encode().unwrap();
    let original = last.as_receipt().validate_and_encode().unwrap();
    let neighbors = |coord: &ClusterCoordinator<InjectOnTxnBackend>| {
        let mut entries = coord.backend().get_prefix("/").unwrap();
        entries.retain(|entry| entry.key != key);
        entries
    };
    let before = neighbors(&coord);
    coord.backend_mut().race_target = Some((key.clone(), changed.clone()));
    assert!(matches!(
        coord.compact_for_batch_slice(run, slot, &fence, None),
        Err(Error::CasConflict { .. })
    ));
    assert_eq!(neighbors(&coord), before);
    assert_eq!(coord.backend().get(&key).unwrap().unwrap().value, changed);

    coord
        .backend_mut()
        .txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: key.clone(),
                value: original,
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
    coord.backend_mut().revoke_lease(owner_lease).unwrap();
    let successor = coord.backend_mut().grant_lease(60).unwrap();
    let before = neighbors(&coord);
    coord.backend_mut().race_target = Some((key.clone(), changed));
    assert!(matches!(
        coord.recover_slot(run, slot, "successor", Some(successor)),
        Err(Error::CasConflict { .. })
    ));
    assert_eq!(neighbors(&coord), before);
    assert_eq!(coord.read_slot(run, slot).unwrap().0.fence(), fence);
}

#[test]
fn http_receipt_deletion_cannot_publish_takeover() {
    exercise_http_receipt_deletion(HttpReceiptMutation::Takeover, false);
}

#[test]
fn http_receipt_deletion_cannot_publish_compaction() {
    exercise_http_receipt_deletion(HttpReceiptMutation::Compact, false);
}

#[test]
fn http_receipt_deletion_cannot_publish_another_receipt() {
    exercise_http_receipt_deletion(HttpReceiptMutation::Commit, false);
}

#[test]
fn http_receipt_deletion_of_sub_receipt_cas_cannot_publish_compaction() {
    exercise_http_receipt_deletion(HttpReceiptMutation::Compact, true);
}

#[derive(Debug)]
enum HttpReceiptMutation {
    Takeover,
    Compact,
    Commit,
}

fn exercise_http_receipt_deletion(operation: HttpReceiptMutation, delete_cas: bool) {
    let (run, slot, batch) = ("receipt-delete", "root", "inventory");
    let outcomes = || aggregate_outcomes(1, 1);
    let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
    let armed = Arc::new(Mutex::new(None::<String>));
    let backend = {
        let state = Arc::clone(&state);
        let armed = Arc::clone(&armed);
        afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
            Default::default(),
            move |path, bytes, _| {
                let body: Value = serde_json::from_slice(bytes).unwrap();
                if path == "/v3/kv/txn"
                    && let Some(victim) = armed.lock().unwrap().take()
                {
                    // Delete validated content after the client's final revision observation.
                    let mut etcd = state.lock().unwrap();
                    assert!(etcd.get(&victim).unwrap().is_some());
                    etcd.txn(TxnRequest {
                        compares: vec![],
                        success: vec![TxnOp::Delete { key: victim }],
                        failure: vec![],
                    })
                    .unwrap();
                }
                let (status, response) =
                    mock_etcd_reply(path, &body, &state, &false.into()).unwrap();
                assert_eq!(status, 200, "{path}: {response}");
                Ok(response)
            },
        )
        .unwrap()
    };
    let mut coord = ClusterCoordinator::new(backend, Default::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    register_test_run(&mut coord, run, 0, 1);
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let fence = coord
        .acquire_slot(run, slot, "owner", 0, Some(lease))
        .unwrap();
    let producer = ForBatchProducer::new(
        batch.into(),
        3,
        1,
        merkle::empty_merkle_root().unwrap().digest,
        (0..3).map(|idx| format!("shard-{idx}")).collect(),
        vec![],
    )
    .unwrap();
    let (admitted, mut fence) = producer.admit(&mut coord, run, slot, &fence).unwrap();
    let first = admitted
        .aggregate_receipt(0, &fence, test_digest("first"), outcomes())
        .unwrap();
    fence = coord
        .record_aggregate_receipt(run, slot, &fence, &first, &producer)
        .unwrap();
    let last = admitted
        .receipt(2, &fence, test_digest("last"), outcomes())
        .unwrap();
    fence = coord
        .record_batch_receipt(run, slot, &fence, &last, &producer)
        .unwrap();
    let victim = if delete_cas {
        let payload = merkle::encode_sub_receipts_cas(&last.sub_receipts).unwrap();
        state
            .lock()
            .unwrap()
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key: payload.key.clone(),
                    value: payload.bytes,
                    lease_id: None,
                }],
                failure: vec![],
            })
            .unwrap();
        payload.key
    } else {
        receipt_key(run, batch, 2).unwrap()
    };
    // The compaction slice ends at the gap at index 1, leaving victim 2 outside it.
    let middle = admitted
        .aggregate_receipt(1, &fence, test_digest("middle"), aggregate_outcomes(1, 1))
        .unwrap();
    let successor = if matches!(operation, HttpReceiptMutation::Takeover) {
        coord.backend_mut().revoke_lease(lease).unwrap();
        Some(coord.backend_mut().grant_lease(60).unwrap())
    } else {
        None
    };
    let mut fresh = ClusterCoordinator::new(coord.into_backend(), Default::default());
    let (mut expected, revision) = {
        let etcd = state.lock().unwrap();
        (
            etcd.get_prefix("/").unwrap(),
            etcd.mvcc_status().unwrap().current_revision,
        )
    };
    expected.retain(|entry| entry.key != victim);
    *armed.lock().unwrap() = Some(victim);
    let result = match operation {
        HttpReceiptMutation::Takeover => fresh
            .recover_slot(run, slot, "successor", successor)
            .map(|_| ()),
        HttpReceiptMutation::Compact => fresh
            .compact_for_batch_slice(run, slot, &fence, None)
            .map(|_| ()),
        HttpReceiptMutation::Commit => fresh
            .record_aggregate_receipt(run, slot, &fence, &middle, &producer)
            .map(|_| ()),
    };
    assert!(
        armed.lock().unwrap().is_none(),
        "the race must reach transaction submission"
    );
    assert!(
        matches!(result, Err(Error::CasConflict { .. })),
        "{operation:?}: {result:?}"
    );
    let etcd = state.lock().unwrap();
    assert_eq!(etcd.get_prefix("/").unwrap(), expected);
    assert_eq!(etcd.mvcc_status().unwrap().current_revision, revision + 1);
}

#[test]
fn http_receipt_dispatch_reserves_credits_before_any_outcome() {
    let (run, slot, batch) = ("admission", "root", "inventory");
    let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
    let (mut coord, producer, fence) = http_receipt_admission_fixture(&state, 58, |_, _, _, _| {});
    let admitted = producer.resume(&coord, run, slot, &fence).unwrap();
    for idx in 1..57 {
        assert_eq!(admitted.shards(&mut coord, &fence, idx).unwrap().len(), 1);
    }
    let before = receipt_keyspace_snapshot(&state);
    assert!(matches!(
        admitted.shards(&mut coord, &fence, 57),
        Err(Error::BatchReceiptBackpressure {
            batch_idx: 57,
            contiguous: 0
        })
    ));
    assert_eq!(receipt_keyspace_snapshot(&state), before);
    assert_eq!(coord.live_receipt_count(run, batch).unwrap(), 0);

    // Cancel before outcome collection, then reuse that credit. A delayed
    // cancellation with the old fence cannot release the new dispatch.
    let cancelled = admitted.cancel_dispatch(&mut coord, &fence, 56).unwrap();
    admitted.shards(&mut coord, &cancelled, 56).unwrap();
    let before = receipt_keyspace_snapshot(&state);
    assert!(admitted.cancel_dispatch(&mut coord, &fence, 56).is_err());
    assert_eq!(receipt_keyspace_snapshot(&state), before);
    admitted.shards(&mut coord, &cancelled, 0).unwrap();
    let unreserved = admitted
        .aggregate_receipt(
            57,
            &cancelled,
            test_digest("unreserved"),
            aggregate_outcomes(1, 1),
        )
        .unwrap();
    let before = receipt_keyspace_snapshot(&state);
    assert!(matches!(
        coord.record_aggregate_receipt(run, slot, &cancelled, &unreserved, &producer),
        Err(Error::BatchReceiptBackpressure {
            batch_idx: 57,
            contiguous: 0
        })
    ));
    assert_eq!(receipt_keyspace_snapshot(&state), before);

    let mut outcomes: Vec<_> = (0..57).map(|idx| aggregate_outcomes(1, idx + 1)).collect();
    let first = admitted
        .aggregate_receipt(56, &cancelled, test_digest("56"), outcomes.pop().unwrap())
        .unwrap();
    let fence = coord
        .record_aggregate_receipt(run, slot, &cancelled, &first, &producer)
        .unwrap();

    // Recover with one committed out-of-order receipt and all other credits
    // held. Commit the saved outcomes without opening new work.
    let lease = coord
        .backend()
        .get(&afl_engine::cluster::slot_lock_key(run, slot).unwrap())
        .unwrap()
        .unwrap()
        .lease_id
        .unwrap();
    coord.backend_mut().revoke_lease(lease).unwrap();
    let lease = coord.backend_mut().grant_lease(60).unwrap();
    let mut coord = ClusterCoordinator::new(coord.into_backend(), Default::default());
    let (mut successor, _) = coord
        .recover_slot(run, slot, "successor", Some(lease))
        .unwrap();
    let fresh = http_receipt_producer(58);
    let resumed = fresh.resume(&coord, run, slot, &successor).unwrap();
    let before = receipt_keyspace_snapshot(&state);
    assert!(admitted.shards(&mut coord, &fence, 1).is_err());
    assert!(matches!(
        resumed.shards(&mut coord, &successor, 57),
        Err(Error::BatchReceiptBackpressure { .. })
    ));
    assert_eq!(receipt_keyspace_snapshot(&state), before);
    for (idx, outcome) in outcomes.into_iter().enumerate().rev() {
        let receipt = resumed
            .aggregate_receipt(
                idx as u64,
                &successor,
                test_digest(&idx.to_string()),
                outcome,
            )
            .unwrap();
        successor = coord
            .record_aggregate_receipt(run, slot, &successor, &receipt, &fresh)
            .unwrap();
    }
    let (successor, reports) = coord
        .compact_all_contiguous(run, slot, &successor, None)
        .unwrap();
    assert_eq!(reports.iter().map(|r| r.keys_deleted).sum::<usize>(), 57);
    resumed.shards(&mut coord, &successor, 57).unwrap();
    let receipt = resumed
        .aggregate_receipt(57, &successor, test_digest("57"), aggregate_outcomes(1, 58))
        .unwrap();
    let successor = coord
        .record_aggregate_receipt(run, slot, &successor, &receipt, &fresh)
        .unwrap();
    let (successor, _) = coord
        .compact_all_contiguous(run, slot, &successor, None)
        .unwrap();
    let (_, completed) = coord
        .complete_for_batch(run, slot, batch, &successor, None)
        .unwrap();
    assert_eq!(completed.total_rows, (1..=58).sum::<u64>());
    let leaves = coord
        .reconstruct_merkle_leaves(&completed.frontier)
        .unwrap();
    assert_eq!(leaves.len(), 58);
    for (idx, leaf) in leaves.iter().enumerate() {
        assert_eq!(leaf.receipt_digest, test_digest(&idx.to_string()));
    }
}

#[test]
fn http_receipt_commit_refuses_existing_inconsistent_cas() {
    for before_commit in [false, true] {
        let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
        let armed = Arc::new(Mutex::new(None));
        let (mut coord, producer, fence) = http_receipt_admission_fixture(&state, 1, {
            let armed = Arc::clone(&armed);
            move |before, path, _, state| {
                if before
                    && path == "/v3/kv/txn"
                    && let Some((key, bytes)) = armed.lock().unwrap().take()
                {
                    external_receipt_put(state, key, bytes);
                }
            }
        });
        let admitted = producer
            .resume(&coord, "admission", "root", &fence)
            .unwrap();
        admitted.shards(&mut coord, &fence, 0).unwrap();
        let receipt = admitted
            .receipt(0, &fence, test_digest("batch"), aggregate_outcomes(1, 1))
            .unwrap();
        let key = merkle::encode_sub_receipts_cas(&receipt.sub_receipts)
            .unwrap()
            .key;
        let mut changed = receipt.sub_receipts.clone();
        changed[0].shard_id = "foreign".into();
        let foreign = merkle::encode_sub_receipts_cas(&changed).unwrap().bytes;
        if before_commit {
            *armed.lock().unwrap() = Some((key.clone(), foreign.clone()));
        } else {
            external_receipt_put(&state, key.clone(), foreign.clone());
        }
        let before = receipt_keyspace_snapshot(&state);
        let result = coord.record_batch_receipt("admission", "root", &fence, &receipt, &producer);
        if before_commit {
            assert!(matches!(result, Err(Error::CasConflict { .. })));
            assert!(armed.lock().unwrap().is_none());
            assert_only_external_receipt_put(&state, before, &key, &foreign);
        } else {
            assert!(matches!(result, Err(Error::CorruptCasEntry { .. })));
            assert_eq!(receipt_keyspace_snapshot(&state), before);
        }
    }
}

#[test]
fn http_receipt_completion_guards_empty_prefix_observation() {
    for at_submit in [false, true] {
        let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
        let armed = Arc::new(Mutex::new(None));
        let (mut coord, producer, fence) = http_receipt_admission_fixture(&state, 1, {
            let armed = Arc::clone(&armed);
            move |before, path, body, state| {
                let inject = if at_submit {
                    before && path == "/v3/kv/txn"
                } else {
                    !before && path == "/v3/kv/range" && body["keys_only"] == true
                };
                if inject && let Some((key, bytes)) = armed.lock().unwrap().take() {
                    external_receipt_put(state, key, bytes);
                }
            }
        });
        let admitted = producer
            .resume(&coord, "admission", "root", &fence)
            .unwrap();
        admitted.shards(&mut coord, &fence, 0).unwrap();
        let receipt = admitted
            .receipt(0, &fence, test_digest("batch"), aggregate_outcomes(1, 1))
            .unwrap();
        let fence = coord
            .record_batch_receipt("admission", "root", &fence, &receipt, &producer)
            .unwrap();
        let key = receipt_key("admission", "inventory", 0).unwrap();
        let bytes = coord.backend().get(&key).unwrap().unwrap().value;
        let (fence, _) = coord
            .compact_all_contiguous("admission", "root", &fence, None)
            .unwrap();
        let before = receipt_keyspace_snapshot(&state);
        *armed.lock().unwrap() = Some((key.clone(), bytes.clone()));
        assert!(matches!(
            coord.complete_for_batch("admission", "root", "inventory", &fence, None),
            Err(Error::CasConflict { .. })
        ));
        assert!(armed.lock().unwrap().is_none());
        assert_only_external_receipt_put(&state, before, &key, &bytes);
    }
}

#[test]
fn http_receipt_initialization_guards_empty_prefix_observation() {
    for injected_batch in [None, Some("inventory-extra"), Some("inventory")] {
        let state = Arc::new(Mutex::new(InMemoryEtcd::default()));
        let key = injected_batch.map(|batch| receipt_key("admission", batch, 0).unwrap());
        let bytes = b"foreign receipt".to_vec();
        let armed = Arc::new(Mutex::new(None));
        let (mut coord, fence) = http_receipt_slot_fixture(&state, {
            let armed = Arc::clone(&armed);
            move |before, path, body, state| {
                if !before
                    && path == "/v3/kv/range"
                    && body["keys_only"] == true
                    && let Some((key, bytes)) = armed.lock().unwrap().take()
                {
                    external_receipt_put(state, key, bytes);
                }
            }
        });
        let producer = http_receipt_producer(1);
        let before = receipt_keyspace_snapshot(&state);
        *armed.lock().unwrap() = key.clone().map(|key| (key, bytes.clone()));
        let result = producer.admit(&mut coord, "admission", "root", &fence);
        assert!(armed.lock().unwrap().is_none());
        if injected_batch == Some("inventory") {
            assert!(matches!(result, Err(Error::CasConflict { .. })));
            assert_only_external_receipt_put(&state, before, &key.unwrap(), &bytes);
            coord.check_slot_fence("admission", "root", &fence).unwrap();
        } else {
            let (_, advanced) = result.unwrap();
            assert_eq!(advanced.generation, fence.next_gen());
            producer
                .resume(&coord, "admission", "root", &advanced)
                .unwrap();
            if let Some(key) = key {
                assert_eq!(coord.backend().get(&key).unwrap().unwrap().value, bytes);
            }
        }
    }
}

fn http_receipt_admission_fixture(
    state: &Arc<Mutex<InMemoryEtcd>>,
    count: u16,
    hook: impl Fn(bool, &str, &Value, &Arc<Mutex<InMemoryEtcd>>) + Send + Sync + 'static,
) -> (
    ClusterCoordinator<afl_engine::cluster::HttpEtcdV3Backend>,
    ForBatchProducer,
    OwnerFence,
) {
    let (mut coord, fence) = http_receipt_slot_fixture(state, hook);
    let producer = http_receipt_producer(count);
    let (_, fence) = producer
        .admit(&mut coord, "admission", "root", &fence)
        .unwrap();
    (coord, producer, fence)
}

fn http_receipt_slot_fixture(
    state: &Arc<Mutex<InMemoryEtcd>>,
    hook: impl Fn(bool, &str, &Value, &Arc<Mutex<InMemoryEtcd>>) + Send + Sync + 'static,
) -> (
    ClusterCoordinator<afl_engine::cluster::HttpEtcdV3Backend>,
    OwnerFence,
) {
    let state = Arc::clone(state);
    let backend = afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
        Default::default(),
        move |path, bytes, _| {
            let body: Value = serde_json::from_slice(bytes).unwrap();
            hook(true, path, &body, &state);
            let (status, response) = mock_etcd_reply(path, &body, &state, &false.into()).unwrap();
            assert_eq!(status, 200, "{path}: {response}");
            hook(false, path, &body, &state);
            Ok(response)
        },
    )
    .unwrap();
    let mut coord = ClusterCoordinator::new(backend, Default::default());
    coord
        .init_depth_quotas(&DepthQuotaConfig::default())
        .unwrap();
    register_test_run(&mut coord, "admission", 0, 1);
    let fence = acquire_test_slot(&mut coord, "admission", "root", "owner", 0).unwrap();
    (coord, fence)
}
fn http_receipt_producer(count: u16) -> ForBatchProducer {
    ForBatchProducer::new(
        "inventory".into(),
        count,
        1,
        merkle::empty_merkle_root().unwrap().digest,
        (0..count).map(|idx| format!("shard-{idx}")).collect(),
        vec![],
    )
    .unwrap()
}

fn external_receipt_put(state: &Mutex<InMemoryEtcd>, key: String, value: Vec<u8>) {
    assert!(
        state
            .lock()
            .unwrap()
            .txn(TxnRequest {
                compares: vec![],
                success: vec![TxnOp::Put {
                    key,
                    value,
                    lease_id: None
                }],
                failure: vec![],
            })
            .unwrap()
            .succeeded
    );
}

fn receipt_keyspace_snapshot(
    state: &Mutex<InMemoryEtcd>,
) -> (Vec<afl_engine::cluster::KvEntry>, u64) {
    let etcd = state.lock().unwrap();
    (
        etcd.get_prefix("/").unwrap(),
        etcd.mvcc_status().unwrap().current_revision,
    )
}

fn assert_only_external_receipt_put(
    state: &Mutex<InMemoryEtcd>,
    (before, revision): (Vec<afl_engine::cluster::KvEntry>, u64),
    key: &str,
    bytes: &[u8],
) {
    let (mut after, after_revision) = receipt_keyspace_snapshot(state);
    let inserted = after.remove(after.iter().position(|entry| entry.key == key).unwrap());
    assert_eq!(inserted.value, bytes);
    assert_eq!(after, before);
    assert_eq!(after_revision, revision + 1);
}
