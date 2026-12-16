//! Etcd v3 MVCC compaction and revision/storage headroom budget checks.

use std::collections::BTreeSet;
use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use super::{
    Error, KEYSPACE_PREFIX, MAX_CLUSTER_ID_LEN, MVCC_GUARD_KEY, QUOTA_PREFIX, Result,
    backend::{Compare, EtcdBackend, MvccStatus, TxnOp, TxnRequest, TxnResponse},
    quota::{DEPTH_QUOTA_SCHEMA, DepthQuotaState},
    slot_locks_prefix,
};

/// Maximum retries when a mutating Txn fails solely due to contention on [`MVCC_GUARD_KEY`].
const MAX_MVCC_GUARD_RETRIES: usize = 16;

/// Serialized state of the shared Etcd MVCC headroom guard key ([`MVCC_GUARD_KEY`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MvccGuardState {
    seq: u64,
}

/// Conservative per-revision MVCC metadata overhead estimate in bytes.
pub const MVCC_REVISION_OVERHEAD_ESTIMATE_BYTES: u64 = 256;
/// Conservative per-operation MVCC index/tombstone overhead estimate in bytes.
pub const MVCC_OP_OVERHEAD_BYTES: u64 = 64;
/// Exact maximum byte length of a canonical slot ownership lock key
/// (`/af/v2/runs/<run_id>/slot_locks/<slot_id>`) given [`MAX_CLUSTER_ID_LEN`].
pub const MAX_SLOT_LOCK_KEY_BYTES: usize =
    KEYSPACE_PREFIX.len() + 1 + MAX_CLUSTER_ID_LEN + "/slot_locks/".len() + MAX_CLUSTER_ID_LEN;
/// Exact maximum serialized JSON byte length of [`super::SlotOwnershipLock`] given
/// [`MAX_CLUSTER_ID_LEN`] for `owner` (ASCII key-segment characters, no JSON escaping)
/// and `u64::MAX` / `u8::MAX` numeric fields.
pub const MAX_SLOT_LOCK_VALUE_BYTES: usize =
    r#"{"v":255,"owner":"","epoch":18446744073709551615,"depth":255,"lease_id":18446744073709551615}"#
        .len()
        + MAX_CLUSTER_ID_LEN;
/// Conservative MVCC storage overhead (bytes) reserved per active slot-ownership lease
/// that could expire concurrently (deleting its lock key without modifying [`MVCC_GUARD_KEY`]).
///
/// Accounts for per-revision metadata, per-operation tombstone overhead, the tombstone key,
/// and the retained prior lock key+value in MVCC history.
pub const MVCC_LEASE_EXPIRY_OVERHEAD_BYTES: u64 = MVCC_REVISION_OVERHEAD_ESTIMATE_BYTES
    + MVCC_OP_OVERHEAD_BYTES
    + (2 * MAX_SLOT_LOCK_KEY_BYTES + MAX_SLOT_LOCK_VALUE_BYTES) as u64;

const _: () = assert!(
    MVCC_REVISION_OVERHEAD_ESTIMATE_BYTES
        + MVCC_OP_OVERHEAD_BYTES
        + (2 * MAX_SLOT_LOCK_KEY_BYTES + MAX_SLOT_LOCK_VALUE_BYTES) as u64
        <= MVCC_LEASE_EXPIRY_OVERHEAD_BYTES
);

/// Operator-configured MVCC compaction and headroom budget for Etcd v3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MvccBudget {
    /// Minimum uncompacted revision headroom that MUST remain after a mutation.
    pub min_revision_headroom: u64,
    /// Minimum Etcd storage headroom (bytes) that MUST remain after a mutation.
    pub min_storage_headroom_bytes: u64,
    /// Uncompacted revision lag threshold at which automatic compaction triggers.
    pub compaction_trigger_lag: u64,
    /// Recent revisions retained when compacting MVCC history.
    pub retention_revisions: u64,
}

impl Default for MvccBudget {
    fn default() -> Self {
        Self {
            min_revision_headroom: 256,
            min_storage_headroom_bytes: 16 * 1024 * 1024, // 16 MiB
            compaction_trigger_lag: 512,
            retention_revisions: 64,
        }
    }
}

/// Snapshot of MVCC headroom evaluated against an [`MvccBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MvccHeadroomReport {
    pub current_revision: u64,
    pub compacted_revision: u64,
    pub uncompacted_revisions: u64,
    pub remaining_revision_headroom: u64,
    pub remaining_storage_bytes: u64,
}

impl From<MvccStatus> for MvccHeadroomReport {
    fn from(status: MvccStatus) -> Self {
        Self {
            current_revision: status.current_revision,
            compacted_revision: status.compacted_revision,
            uncompacted_revisions: status.uncompacted_revisions(),
            remaining_revision_headroom: status.remaining_revision_headroom(),
            remaining_storage_bytes: status.remaining_storage_bytes(),
        }
    }
}

/// Verify that a previously fetched [`MvccStatus`] has enough MVCC revision and storage
/// headroom for a planned mutation requiring `planned_revisions` and `planned_bytes`.
fn check_headroom_status(
    status: MvccStatus,
    budget: &MvccBudget,
    planned_revisions: u64,
    planned_bytes: u64,
) -> Result<MvccHeadroomReport> {
    let report = MvccHeadroomReport::from(status);
    let required_revisions = budget
        .min_revision_headroom
        .saturating_add(planned_revisions);
    let required_bytes = budget
        .min_storage_headroom_bytes
        .saturating_add(planned_bytes);

    if report.remaining_revision_headroom < required_revisions
        || report.remaining_storage_bytes < required_bytes
    {
        return Err(Error::MvccHeadroomExhausted {
            remaining_revisions: report.remaining_revision_headroom,
            required_revisions,
            remaining_bytes: report.remaining_storage_bytes,
            required_bytes,
        });
    }
    Ok(report)
}

/// Verify that Etcd has enough MVCC revision and storage headroom for a planned
/// mutation requiring `planned_revisions` and `planned_bytes`.
pub fn check_headroom<B: EtcdBackend>(
    backend: &B,
    budget: &MvccBudget,
    planned_revisions: u64,
    planned_bytes: u64,
) -> Result<MvccHeadroomReport> {
    let status = backend.mvcc_status()?;
    check_headroom_status(status, budget, planned_revisions, planned_bytes)
}

/// Compute a conservative `(revisions, bytes)` headroom reserve for live slot-ownership
/// leases that could expire concurrently between `mvcc_status()` and `Txn` commit
/// (deleting lock keys without modifying [`MVCC_GUARD_KEY`]).
fn lease_expiry_reserve<B: EtcdBackend>(backend: &B, ops: &[TxnOp]) -> Result<(u64, u64)> {
    let entries = backend.get_prefix(QUOTA_PREFIX)?;
    let mut active_runs = BTreeSet::new();
    for entry in entries {
        let state: DepthQuotaState =
            serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                key: entry.key.clone(),
                detail: e.to_string(),
            })?;
        if state.schema != DEPTH_QUOTA_SCHEMA {
            return Err(Error::CorruptState {
                key: entry.key,
                detail: format!("unexpected depth quota schema {:?}", state.schema),
            });
        }
        for (run_id, slots) in state.active {
            if slots > 0 {
                active_runs.insert(run_id);
            }
        }
    }
    let mut live_leases = ops
        .iter()
        .filter(|op| {
            matches!(
                op,
                TxnOp::Put {
                    lease_id: Some(_),
                    ..
                }
            )
        })
        .count() as u64;
    for run_id in active_runs {
        let prefix = slot_locks_prefix(&run_id)?;
        let locks = backend.get_prefix(&prefix)?;
        let leased_count = locks.iter().filter(|e| e.lease_id.is_some()).count() as u64;
        live_leases = live_leases.saturating_add(leased_count);
    }
    let reserve_bytes = live_leases.saturating_mul(MVCC_LEASE_EXPIRY_OVERHEAD_BYTES);
    Ok((live_leases, reserve_bytes))
}

/// Compute a conservative upper bound on the Etcd v3 MVCC storage impact (in bytes)
/// of a transaction's operations, accounting for:
/// - per-revision metadata overhead,
/// - per-operation index/tombstone overhead,
/// - all key lengths and serialized new value lengths,
/// - all prior MVCC key+value entries retained in history on overwrite or deletion.
pub fn estimate_txn_storage_bytes<B: EtcdBackend>(backend: &B, ops: &[TxnOp]) -> Result<u64> {
    let mut total = MVCC_REVISION_OVERHEAD_ESTIMATE_BYTES;
    for op in ops {
        total = total.saturating_add(MVCC_OP_OVERHEAD_BYTES);
        match op {
            TxnOp::Put { key, value, .. } => {
                total = total.saturating_add((key.len() + value.len()) as u64);
                if let Some(prev) = backend.get(key)? {
                    total = total.saturating_add((prev.key.len() + prev.value.len()) as u64);
                }
            }
            TxnOp::Delete { key } => {
                total = total.saturating_add(key.len() as u64);
                if let Some(prev) = backend.get(key)? {
                    total = total.saturating_add((prev.key.len() + prev.value.len()) as u64);
                }
            }
        }
    }
    Ok(total)
}

/// Verify that Etcd has enough MVCC revision and storage headroom for a transaction
/// whose exact serialized `ops` have already been constructed, including conservative
/// reserve for any active slot-ownership leases that could expire concurrently.
pub fn check_txn_headroom<B: EtcdBackend>(
    backend: &B,
    budget: &MvccBudget,
    ops: &[TxnOp],
) -> Result<MvccHeadroomReport> {
    let (lease_revs, lease_bytes) = lease_expiry_reserve(backend, ops)?;
    let planned_revisions = 1u64.saturating_add(lease_revs);
    let planned_bytes = estimate_txn_storage_bytes(backend, ops)?.saturating_add(lease_bytes);
    check_headroom(backend, budget, planned_revisions, planned_bytes)
}

/// Conservative upper bound on the extra HTTP/JSON wire bytes added to a [`TxnRequest`]
/// when guarded atomically by [`MVCC_GUARD_KEY`] and the keyspace-wide revision guard.
pub fn guarded_txn_wire_overhead_bytes() -> usize {
    let compare = Compare::ModRevisionEqual {
        key: MVCC_GUARD_KEY.to_string(),
        mod_revision: u64::MAX,
    };
    let rev_compare = Compare::ClusterRevisionEqual { revision: u64::MAX };
    let op = TxnOp::Put {
        key: MVCC_GUARD_KEY.to_string(),
        value: br#"{"seq":18446744073709551615}"#.to_vec(),
        lease_id: None,
    };
    compare.encoded_bytes_estimate()
        + rev_compare.encoded_bytes_estimate()
        + op.encoded_bytes_estimate()
        + 16
}

fn read_mvcc_guard<B: EtcdBackend>(backend: &B) -> Result<(Option<u64>, u64)> {
    match backend.get(MVCC_GUARD_KEY)? {
        Some(entry) => {
            let state: MvccGuardState =
                serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
                    key: MVCC_GUARD_KEY.to_string(),
                    detail: e.to_string(),
                })?;
            Ok((Some(entry.mod_revision), state.seq))
        }
        None => Ok((None, 0)),
    }
}

fn build_guard_clause(guard_mod_rev: Option<u64>, next_seq: u64) -> Result<(Compare, TxnOp)> {
    let compare = match guard_mod_rev {
        Some(mod_revision) => Compare::ModRevisionEqual {
            key: MVCC_GUARD_KEY.to_string(),
            mod_revision,
        },
        None => Compare::CreateRevisionEqual {
            key: MVCC_GUARD_KEY.to_string(),
            create_revision: 0,
        },
    };
    let value =
        serde_json::to_vec(&MvccGuardState { seq: next_seq }).map_err(|e| Error::CorruptState {
            key: MVCC_GUARD_KEY.to_string(),
            detail: e.to_string(),
        })?;
    let op = TxnOp::Put {
        key: MVCC_GUARD_KEY.to_string(),
        value,
        lease_id: None,
    };
    Ok((compare, op))
}

/// Atomically enforce MVCC revision and storage headroom inside the Etcd `Txn` itself
/// by serializing mutations through [`MVCC_GUARD_KEY`].
///
/// Ordering invariant:
/// 1. Read [`MVCC_GUARD_KEY`] (`mod_revision`) BEFORE reading `mvcc_status()`.
/// 2. Attach `ModRevisionEqual(MVCC_GUARD_KEY, observed)` (or `CreateRevisionEqual(0)`)
///    and a `Put(MVCC_GUARD_KEY, seq + 1)` to the same atomic `TxnRequest`.
/// 3. Verify MVCC revision and storage headroom (including the guard `Put` and its prior
///    history) against `budget`.
/// 4. Submit the single atomic `TxnRequest`.
///
/// If a concurrent coordinator commits between step 1 and step 4, [`MVCC_GUARD_KEY`]'s
/// `mod_revision` advances and this `Txn` fails without committing or advancing the
/// revision. On guard contention, we re-read [`MVCC_GUARD_KEY`] and re-evaluate headroom;
/// if remaining headroom can no longer fit this mutation, we return
/// [`Error::MvccHeadroomExhausted`] without breaching the configured floor.
///
/// Because the guard update lives inside the exact same atomic Etcd `Txn` as the caller's
/// mutation, ambiguous outcomes (`TimeoutAfterCommit`) never leak a budget reservation:
/// either both committed or neither did, and caller idempotency reconciles the outcome.
///
/// The revision floor assumes a dedicated Etcd cluster fenced to the AFL protocol.
/// A successful commit reports revision drift to stderr without changing its outcome.
pub fn execute_guarded_txn<B: EtcdBackend>(
    backend: &mut B,
    budget: &MvccBudget,
    req: TxnRequest,
) -> Result<TxnResponse> {
    execute_guarded_txn_bounded(backend, budget, req, None)
}

/// Same as [`execute_guarded_txn`], additionally enforcing that the exact serialized
/// HTTP/JSON wire payload of the guarded [`TxnRequest`] does not exceed
/// `max_txn_request_bytes` when provided.
pub fn execute_guarded_txn_bounded<B: EtcdBackend>(
    backend: &mut B,
    budget: &MvccBudget,
    req: TxnRequest,
    max_txn_request_bytes: Option<usize>,
) -> Result<TxnResponse> {
    if !req.failure.is_empty() {
        return Err(Error::Invalid(
            "guarded transaction failure branch must be read-only",
        ));
    }
    for _ in 0..MAX_MVCC_GUARD_RETRIES {
        // Read the guard before status so an old observation can never be
        // paired with a newer guard revision.
        let (guard_mod_rev, guard_seq) = read_mvcc_guard(backend)?;
        let (guard_compare, guard_op) =
            build_guard_clause(guard_mod_rev, guard_seq.saturating_add(1))?;

        let mut guarded_req = req.clone();
        guarded_req.compares.push(guard_compare);
        guarded_req.success.push(guard_op);

        // The backend rechecks the revision after these supporting reads.
        // Observe it first so the recheck also covers changes while collecting
        // current leases and the prior values of affected keys.
        let status = backend.mvcc_status()?;
        let observed_rev = status.current_revision;
        let (lease_revs, lease_bytes) = lease_expiry_reserve(backend, &guarded_req.success)?;
        let planned_revisions = 1u64.saturating_add(lease_revs);
        let planned_bytes =
            estimate_txn_storage_bytes(backend, &guarded_req.success)?.saturating_add(lease_bytes);

        // HTTP Etcd checks again before the CAS and checks live key
        // modification revisions in the transaction itself.
        guarded_req.compares.push(Compare::ClusterRevisionEqual {
            revision: observed_rev,
        });

        if let Some(max_bytes) = max_txn_request_bytes {
            let actual = guarded_req.to_http_json_bytes()?.len();
            if actual > max_bytes {
                return Err(Error::TxnRequestTooLarge {
                    actual,
                    max: max_bytes,
                });
            }
        }

        check_headroom_status(status, budget, planned_revisions, planned_bytes)?;

        let resp = backend.txn_bounded(guarded_req, max_txn_request_bytes)?;
        if resp.succeeded {
            let expected = observed_rev.saturating_add(1);
            if resp.revision > expected {
                // The write already committed. Reporting drift must never turn it into a
                // failed write, including when stderr is closed.
                let _ = writeln!(
                    io::stderr().lock(),
                    "AFL Etcd post-commit revision drift: expected {expected}, committed at {}; reserved {lease_revs} revision(s) for AFL lease expiry",
                    resp.revision,
                );
            }
            return Ok(resp);
        }

        // Check whether MVCC_GUARD_KEY changed (concurrent coordinator commit) OR
        // Etcd's cluster revision advanced beyond `observed_rev`. If neither occurred,
        // one of the caller's own compares failed (or a fault was injected); return directly.
        let (latest_guard_mod_rev, _) = read_mvcc_guard(backend)?;
        if latest_guard_mod_rev == guard_mod_rev && resp.revision <= observed_rev {
            return Ok(resp);
        }
    }

    // Final headroom check after exhausting guard-contention retries so headroom
    // exhaustion is surfaced accurately rather than masked as a generic CasConflict.
    let (guard_mod_rev, guard_seq) = read_mvcc_guard(backend)?;
    let (_, guard_op) = build_guard_clause(guard_mod_rev, guard_seq.saturating_add(1))?;
    let mut ops = req.success;
    ops.push(guard_op);
    check_txn_headroom(backend, budget, &ops)?;

    Err(Error::CasConflict {
        resource: "mvcc headroom guard",
    })
}

/// Compact Etcd MVCC history if uncompacted lag has reached `compaction_trigger_lag`.
/// Returns `Ok(Some(status))` when compaction ran, or `Ok(None)` if not needed.
pub fn compact_if_needed<B: EtcdBackend>(
    backend: &mut B,
    budget: &MvccBudget,
) -> Result<Option<MvccStatus>> {
    let status = backend.mvcc_status()?;
    if status.uncompacted_revisions() < budget.compaction_trigger_lag {
        return Ok(None);
    }
    let target = status
        .current_revision
        .saturating_sub(budget.retention_revisions);
    if target <= status.compacted_revision {
        return Ok(None);
    }
    backend.compact(target).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use serde_json::{Value, json};

    use crate::cluster::{
        DepthQuotaConfig, HttpEtcdV3Backend, InMemoryEtcd, RunRootHeader, SlotOwnershipLock,
        depth_quota_key, slot_key, slot_lock_key,
    };

    const RESERVE_RUN: &str = "reserve-run";

    fn active_quota_range() -> Value {
        let mut quota = DepthQuotaState::new(0, DepthQuotaConfig::default().tiers[0]).unwrap();
        quota.active.insert(RESERVE_RUN.into(), 1);
        json!({
            "count": "1",
            "kvs": [{
                "key": BASE64.encode(depth_quota_key(0).unwrap()),
                "value": BASE64.encode(serde_json::to_vec(&quota).unwrap()),
            }],
        })
    }

    fn reserve_http_backend(quota: Value, locks: Value) -> HttpEtcdV3Backend {
        let lock_prefix = slot_locks_prefix(RESERVE_RUN).unwrap();
        HttpEtcdV3Backend::connect_with_transport(Default::default(), move |path, bytes, read| {
            assert!(
                read,
                "a rejected reserve must never send a mutation: {path}"
            );
            let request: Value = serde_json::from_slice(bytes).unwrap();
            let response = match path {
                "/v3/maintenance/status" => json!({"header": {"revision": "1"}, "dbSize": "1"}),
                "/v3/kv/range" if request["count_only"] == true => {
                    json!({"header": {"revision": "1"}})
                }
                "/v3/kv/range" => {
                    let key = BASE64.decode(request["key"].as_str().unwrap()).unwrap();
                    match std::str::from_utf8(&key).unwrap() {
                        QUOTA_PREFIX => quota.clone(),
                        key if key == lock_prefix => locks.clone(),
                        super::super::COMPACTION_WATERMARK_KEY | MVCC_GUARD_KEY => json!({}),
                        key => panic!("unexpected range read for {key}"),
                    }
                }
                _ => panic!("unexpected Etcd request: {path}"),
            };
            Ok(response)
        })
        .unwrap()
    }

    #[test]
    fn http_prefix_ranges_preserve_empty_and_complete_lease_reserves() {
        let lock = slot_lock_key(RESERVE_RUN, "leased").unwrap();
        let unleased = slot_lock_key(RESERVE_RUN, "unleased").unwrap();
        for empty in [json!({}), json!({"count": 0, "kvs": [], "more": false})] {
            let backend = reserve_http_backend(empty.clone(), empty.clone());
            assert_eq!(lease_expiry_reserve(&backend, &[]).unwrap(), (0, 0));
            let backend = reserve_http_backend(active_quota_range(), empty);
            assert_eq!(lease_expiry_reserve(&backend, &[]).unwrap(), (0, 0));
        }
        for locks in [
            json!({
                "count": 2,
                "more": false,
                "kvs": [
                    {"key": BASE64.encode(&lock), "lease": "-7"},
                    {"key": BASE64.encode(&unleased), "lease": "0"},
                ],
            }),
            json!({
                "kvs": [
                    {"key": BASE64.encode(&lock), "lease": -7},
                    {"key": BASE64.encode(&unleased)},
                ],
            }),
        ] {
            let backend = reserve_http_backend(active_quota_range(), locks);
            assert_eq!(
                lease_expiry_reserve(&backend, &[]).unwrap(),
                (1, MVCC_LEASE_EXPIRY_OVERHEAD_BYTES),
            );
        }
    }

    #[test]
    fn malformed_http_prefix_ranges_refuse_guarded_mutations() {
        let lock_key = BASE64.encode(slot_lock_key(RESERVE_RUN, "leased").unwrap());
        let row = json!({"key": lock_key, "lease": "7"});
        let malformed_locks = [
            ("non-object", json!([])),
            ("missing rows", json!({"count": "1"})),
            ("null rows", json!({"count": "1", "kvs": null})),
            ("non-array rows", json!({"count": "1", "kvs": {}})),
            ("empty rows", json!({"count": "1", "kvs": []})),
            ("incomplete page", json!({"kvs": [row], "more": true})),
            (
                "invalid continuation",
                json!({"kvs": [row], "more": "false"}),
            ),
            ("null continuation", json!({"kvs": [row], "more": null})),
            ("nonnumeric count", json!({"kvs": [row], "count": "one"})),
            ("negative count", json!({"kvs": [row], "count": -1})),
            ("wrong count", json!({"kvs": [row], "count": "0"})),
            (
                "foreign key",
                json!({"kvs": [{"key": BASE64.encode("/foreign")}]}),
            ),
            ("duplicate key", json!({"kvs": [row, row], "count": "2"})),
            ("bad row", json!({"kvs": [null]})),
            (
                "bad lease",
                json!({"kvs": [{"key": lock_key, "lease": null}]}),
            ),
        ];
        let cases = std::iter::once(("missing quota rows", json!({"count": "1"}), json!({})))
            .chain(malformed_locks.map(|(name, locks)| (name, active_quota_range(), locks)));
        for (name, quota, locks) in cases {
            let mut backend = reserve_http_backend(quota, locks);
            assert!(lease_expiry_reserve(&backend, &[]).is_err(), "{name}");
            let result = execute_guarded_txn(
                &mut backend,
                &MvccBudget::default(),
                TxnRequest {
                    compares: vec![],
                    success: vec![TxnOp::Put {
                        key: "/af/v2/test/protected".into(),
                        value: vec![1],
                        lease_id: None,
                    }],
                    failure: vec![],
                },
            );
            assert!(result.is_err(), "{name}: {result:?}");
        }
    }

    #[test]
    fn lease_expiry_byte_reserve_strictly_bounds_maximal_lock_size_and_rejects_overlong_ids() {
        let max_run_id = "r".repeat(MAX_CLUSTER_ID_LEN);
        let max_slot_id = "s".repeat(MAX_CLUSTER_ID_LEN);
        let max_owner_id = "o".repeat(MAX_CLUSTER_ID_LEN);

        // Maximal-length identifiers are accepted.
        let lock_key = slot_lock_key(&max_run_id, &max_slot_id).unwrap();
        assert_eq!(lock_key.len(), MAX_SLOT_LOCK_KEY_BYTES);

        let max_lock = SlotOwnershipLock {
            v: u8::MAX,
            owner: max_owner_id.clone(),
            epoch: u64::MAX,
            depth: u8::MAX,
            lease_id: u64::MAX,
        };
        let lock_value = serde_json::to_vec(&max_lock).unwrap();
        assert_eq!(lock_value.len(), MAX_SLOT_LOCK_VALUE_BYTES);

        // Put the maximal lock in InMemoryEtcd and verify estimated delete storage cost
        // is strictly within MVCC_LEASE_EXPIRY_OVERHEAD_BYTES.
        let mut etcd = InMemoryEtcd::default();
        let lease = etcd.grant_lease(60).unwrap();
        etcd.txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key: lock_key.clone(),
                value: lock_value.clone(),
                lease_id: Some(lease),
            }],
            failure: vec![],
        })
        .unwrap();

        let delete_estimate =
            estimate_txn_storage_bytes(&etcd, &[TxnOp::Delete { key: lock_key }]).unwrap();
        assert!(
            delete_estimate <= MVCC_LEASE_EXPIRY_OVERHEAD_BYTES,
            "maximal lock delete estimate {delete_estimate} exceeds reserve {MVCC_LEASE_EXPIRY_OVERHEAD_BYTES}"
        );

        // Overlong run_id, slot_id, and owner_id (MAX_CLUSTER_ID_LEN + 1) MUST be rejected.
        let overlong_run = "r".repeat(MAX_CLUSTER_ID_LEN + 1);
        let overlong_slot = "s".repeat(MAX_CLUSTER_ID_LEN + 1);
        assert!(matches!(
            slot_lock_key(&overlong_run, "slot-0"),
            Err(Error::InvalidKeySegment { kind: "run_id", .. })
        ));
        assert!(matches!(
            slot_lock_key("run-0", &overlong_slot),
            Err(Error::InvalidKeySegment {
                kind: "slot_id",
                ..
            })
        ));
        assert!(matches!(
            slot_key("run-0", &overlong_slot),
            Err(Error::InvalidKeySegment {
                kind: "slot_id",
                ..
            })
        ));
        assert!(matches!(
            RunRootHeader::new(
                &overlong_run,
                0,
                None,
                "sha256:".to_string() + &"a".repeat(64),
                1
            ),
            Err(Error::InvalidKeySegment { kind: "run_id", .. })
        ));
    }
}
