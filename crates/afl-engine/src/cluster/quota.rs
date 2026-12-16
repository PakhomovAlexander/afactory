//! Depth-partitioned `0..=4` Etcd slot quotas.
//!
//! Each recursion depth `0..=4` has its own Etcd key `/af/v2/quotas/depth/<d>`
//! with independent `active` and `suspended` (return-capacity) caps so that
//! saturating one depth tier never starves another depth tier.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    Error, MAX_SLOTS_PER_RUN, MAX_SUBRUN_DEPTH, Result,
    backend::{Compare, EtcdBackend, TxnOp, TxnRequest},
    coordinator::RunSlotLedger,
    depth_quota_key,
    mvcc::{self, MvccBudget},
    quota_op_key, run_slot_ledger_key, validate_key_segment,
};

pub const DEPTH_QUOTA_SCHEMA: &str = "af/cluster-depth-quota@2";
pub const QUOTA_OP_SCHEMA: &str = "af/cluster-quota-op@2";

/// Type of depth-partitioned quota mutation recorded for idempotent replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaOpKind {
    ReserveActive,
    ReleaseActive,
    SuspendActive,
    ResumeSuspended,
    ReleaseSuspended,
}

/// Canonical request payload bound to an idempotent quota operation ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaOpRequest {
    pub kind: QuotaOpKind,
    pub depth: u8,
    pub run_id: String,
    pub slots: u32,
    #[serde(default)]
    pub retired_slots: Vec<String>,
}

/// Durable idempotency record persisted at `/af/v2/quota/ops/<op_id>` inside
/// the exact same Etcd Txn that mutates `/af/v2/quotas/depth/<depth>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaOpRecord {
    pub schema: String,
    pub op_id: String,
    pub request: QuotaOpRequest,
    pub resulting_tier: DepthQuotaState,
}

/// Capacity limits for a single nesting depth tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthQuotaTier {
    pub active_cap: u32,
    pub suspended_cap: u32,
}

/// Cluster-wide slot capacity partitioned across nesting depths `0..=4`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthQuotaConfig {
    pub tiers: [DepthQuotaTier; (MAX_SUBRUN_DEPTH as usize) + 1],
}

impl Default for DepthQuotaConfig {
    fn default() -> Self {
        Self {
            tiers: [
                DepthQuotaTier {
                    active_cap: 192,
                    suspended_cap: 192,
                },
                DepthQuotaTier {
                    active_cap: 96,
                    suspended_cap: 96,
                },
                DepthQuotaTier {
                    active_cap: 48,
                    suspended_cap: 48,
                },
                DepthQuotaTier {
                    active_cap: 24,
                    suspended_cap: 24,
                },
                DepthQuotaTier {
                    active_cap: 12,
                    suspended_cap: 12,
                },
            ],
        }
    }
}

impl DepthQuotaConfig {
    pub fn tier(&self, depth: u8) -> Result<DepthQuotaTier> {
        if depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthOutOfRange { depth });
        }
        Ok(self.tiers[usize::from(depth)])
    }
}

/// Persisted Etcd value at `/af/v2/quotas/depth/<depth>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthQuotaState {
    pub schema: String,
    pub depth: u8,
    pub active_cap: u32,
    pub suspended_cap: u32,
    pub active: BTreeMap<String, u32>,
    pub suspended: BTreeMap<String, u32>,
}

impl DepthQuotaState {
    pub fn new(depth: u8, tier: DepthQuotaTier) -> Result<Self> {
        if depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthOutOfRange { depth });
        }
        Ok(Self {
            schema: DEPTH_QUOTA_SCHEMA.to_string(),
            depth,
            active_cap: tier.active_cap,
            suspended_cap: tier.suspended_cap,
            active: BTreeMap::new(),
            suspended: BTreeMap::new(),
        })
    }

    pub fn active_used(&self) -> u32 {
        self.active
            .values()
            .copied()
            .fold(0u32, u32::saturating_add)
    }

    pub fn suspended_used(&self) -> u32 {
        self.suspended
            .values()
            .copied()
            .fold(0u32, u32::saturating_add)
    }

    pub fn active_available(&self) -> u32 {
        self.active_cap.saturating_sub(self.active_used())
    }

    pub fn suspended_available(&self) -> u32 {
        self.suspended_cap.saturating_sub(self.suspended_used())
    }
}

fn decode_tier(key: &str, depth: u8, bytes: &[u8]) -> Result<DepthQuotaState> {
    let state: DepthQuotaState =
        serde_json::from_slice(bytes).map_err(|e| Error::CorruptState {
            key: key.to_string(),
            detail: e.to_string(),
        })?;
    if state.schema != DEPTH_QUOTA_SCHEMA || state.depth != depth {
        return Err(Error::CorruptState {
            key: key.to_string(),
            detail: "schema or depth mismatch".to_string(),
        });
    }
    Ok(state)
}

fn validate_existing_tier(
    key: &str,
    depth: u8,
    bytes: &[u8],
    expected: DepthQuotaTier,
) -> Result<()> {
    let existing = decode_tier(key, depth, bytes)?;
    if existing.active_cap != expected.active_cap
        || existing.suspended_cap != expected.suspended_cap
    {
        return Err(Error::QuotaConfigMismatch {
            depth,
            persisted_active_cap: existing.active_cap,
            persisted_suspended_cap: existing.suspended_cap,
            requested_active_cap: expected.active_cap,
            requested_suspended_cap: expected.suspended_cap,
        });
    }
    Ok(())
}

/// Initialize all depth quota tiers `0..=4` if not yet present in Etcd, enforcing
/// MVCC revision and storage headroom against `budget`.
///
/// Any already-persisted tier is validated for schema, depth, `active_cap`, and
/// `suspended_cap` against `config` before any missing tier is written; mismatched
/// persisted limits fail closed with [`Error::QuotaConfigMismatch`].
pub fn init_tiers_with_budget<B: EtcdBackend>(
    backend: &mut B,
    config: &DepthQuotaConfig,
    budget: &MvccBudget,
) -> Result<()> {
    let mut pending: Vec<(u8, String, DepthQuotaTier, Vec<u8>)> = Vec::new();
    for depth in 0..=MAX_SUBRUN_DEPTH {
        let key = depth_quota_key(depth)?;
        let expected_tier = config.tier(depth)?;
        if let Some(entry) = backend.get(&key)? {
            validate_existing_tier(&key, depth, &entry.value, expected_tier)?;
            continue;
        }
        let state = DepthQuotaState::new(depth, expected_tier)?;
        let bytes = serde_json::to_vec(&state).map_err(|e| Error::CorruptState {
            key: key.clone(),
            detail: e.to_string(),
        })?;
        pending.push((depth, key, expected_tier, bytes));
    }
    if pending.is_empty() {
        return Ok(());
    }

    // Check total headroom across all uninitialized tiers upfront so we never leave
    // quota initialization half-applied on headroom exhaustion.
    let mut total_planned_bytes = 0u64;
    for (_, key, _, bytes) in &pending {
        let op = TxnOp::Put {
            key: key.clone(),
            value: bytes.clone(),
            lease_id: None,
        };
        total_planned_bytes =
            total_planned_bytes.saturating_add(mvcc::estimate_txn_storage_bytes(backend, &[op])?);
    }
    mvcc::check_headroom(backend, budget, pending.len() as u64, total_planned_bytes)?;

    for (depth, key, expected_tier, bytes) in pending {
        let success = vec![TxnOp::Put {
            key: key.clone(),
            value: bytes,
            lease_id: None,
        }];
        let resp = mvcc::execute_guarded_txn(
            backend,
            budget,
            TxnRequest {
                compares: vec![Compare::CreateRevisionEqual {
                    key: key.clone(),
                    create_revision: 0,
                }],
                success,
                failure: vec![],
            },
        )?;
        if !resp.succeeded {
            if let Some(entry) = backend.get(&key)? {
                validate_existing_tier(&key, depth, &entry.value, expected_tier)?;
                continue;
            }
            return Err(Error::CasConflict {
                resource: "depth quota init",
            });
        }
    }
    Ok(())
}

/// Initialize all depth quota tiers `0..=4` if not yet present in Etcd using the default
/// [`MvccBudget`].
pub fn init_tiers<B: EtcdBackend>(backend: &mut B, config: &DepthQuotaConfig) -> Result<()> {
    init_tiers_with_budget(backend, config, &MvccBudget::default())
}

/// Read the persisted quota state and its Etcd `mod_revision` for `depth`.
pub fn read_tier<B: EtcdBackend>(backend: &B, depth: u8) -> Result<(DepthQuotaState, u64)> {
    let key = depth_quota_key(depth)?;
    let entry = backend.get(&key)?.ok_or_else(|| Error::NotFound {
        resource: "depth quota tier",
        key: key.clone(),
    })?;
    let state = decode_tier(&key, depth, &entry.value)?;
    Ok((state, entry.mod_revision))
}

/// Read a durable idempotent quota operation record at `/af/v2/quota/ops/<op_id>`.
pub fn read_quota_op<B: EtcdBackend>(backend: &B, op_id: &str) -> Result<Option<QuotaOpRecord>> {
    let key = quota_op_key(op_id)?;
    let Some(entry) = backend.get(&key)? else {
        return Ok(None);
    };
    let record: QuotaOpRecord =
        serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
            key: key.clone(),
            detail: e.to_string(),
        })?;
    if record.schema != QUOTA_OP_SCHEMA || record.op_id != op_id {
        return Err(Error::CorruptState {
            key,
            detail: "quota op schema or op_id mismatch".to_string(),
        });
    }
    Ok(Some(record))
}

/// Reconcile an existing idempotency record at `/af/v2/quota/ops/<op_id>`.
///
/// Returns `Ok(Some(tier))` if already committed with the exact same request payload,
/// `Err(Error::ConflictingQuotaOp)` if committed with a different payload, or `Ok(None)`
/// if not yet committed.
pub(crate) fn check_idempotent_op<B: EtcdBackend>(
    backend: &B,
    op_id: &str,
    expected: &QuotaOpRequest,
) -> Result<Option<DepthQuotaState>> {
    let Some(record) = read_quota_op(backend, op_id)? else {
        return Ok(None);
    };
    if record.request == *expected {
        Ok(Some(record.resulting_tier))
    } else {
        Err(Error::ConflictingQuotaOp {
            op_id: op_id.to_string(),
        })
    }
}

fn verify_no_active_slots_in_ledger<B: EtcdBackend>(
    backend: &B,
    run_id: &str,
    remaining_quota: u32,
) -> Result<Compare> {
    let ledger_key = run_slot_ledger_key(run_id)?;
    let Some(entry) = backend.get(&ledger_key)? else {
        return Ok(Compare::CreateRevisionEqual {
            key: ledger_key,
            create_revision: 0,
        });
    };
    let ledger: RunSlotLedger =
        serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
            key: ledger_key.clone(),
            detail: e.to_string(),
        })?;
    if !ledger.active_slots.is_empty() {
        return Err(Error::ActiveSlotsRemain {
            run_id: run_id.to_string(),
            active_slots: ledger.active_slots.len() as u32,
            remaining_quota,
        });
    }
    Ok(Compare::ModRevisionEqual {
        key: ledger_key,
        mod_revision: entry.mod_revision,
    })
}

#[allow(clippy::too_many_arguments)]
fn commit_tier_with_op<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    expected_mod_rev: u64,
    state: &DepthQuotaState,
    op_id: &str,
    request: &QuotaOpRequest,
    budget: &MvccBudget,
    extra_compares: Vec<Compare>,
) -> Result<DepthQuotaState> {
    let key = depth_quota_key(depth)?;
    let op_key = quota_op_key(op_id)?;
    let tier_bytes = serde_json::to_vec(state).map_err(|e| Error::CorruptState {
        key: key.clone(),
        detail: e.to_string(),
    })?;
    let record = QuotaOpRecord {
        schema: QUOTA_OP_SCHEMA.to_string(),
        op_id: op_id.to_string(),
        request: request.clone(),
        resulting_tier: state.clone(),
    };
    let op_bytes = serde_json::to_vec(&record).map_err(|e| Error::CorruptState {
        key: op_key.clone(),
        detail: e.to_string(),
    })?;

    let success = vec![
        TxnOp::Put {
            key: key.clone(),
            value: tier_bytes,
            lease_id: None,
        },
        TxnOp::Put {
            key: op_key.clone(),
            value: op_bytes,
            lease_id: None,
        },
    ];
    let mut compares = Vec::with_capacity(2 + extra_compares.len());
    compares.push(Compare::ModRevisionEqual {
        key,
        mod_revision: expected_mod_rev,
    });
    compares.push(Compare::CreateRevisionEqual {
        key: op_key,
        create_revision: 0,
    });
    compares.extend(extra_compares);
    let resp = mvcc::execute_guarded_txn(
        backend,
        budget,
        TxnRequest {
            compares,
            success,
            failure: vec![],
        },
    )?;
    if !resp.succeeded {
        if let Some(existing) = check_idempotent_op(backend, op_id, request)? {
            return Ok(existing);
        }
        return Err(Error::CasConflict {
            resource: "depth quota tier",
        });
    }
    Ok(state.clone())
}

/// Atomically reserve `slots` active slots for `run_id` at nesting `depth` (`0..=4`),
/// recording durable idempotency state at `/af/v2/quota/ops/<op_id>` and enforcing
/// MVCC headroom against `budget`.
pub fn reserve_active_with_budget<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
    budget: &MvccBudget,
) -> Result<DepthQuotaState> {
    validate_key_segment("run_id", run_id)?;
    let _ = quota_op_key(op_id)?;
    if slots == 0 || slots > MAX_SLOTS_PER_RUN {
        return Err(Error::Invalid("reserved_slots (must be 1..=48)"));
    }
    let req = QuotaOpRequest {
        kind: QuotaOpKind::ReserveActive,
        depth,
        run_id: run_id.to_string(),
        slots,
        retired_slots: Vec::new(),
    };
    if let Some(recorded) = check_idempotent_op(backend, op_id, &req)? {
        return Ok(recorded);
    }

    let (mut state, mod_rev) = read_tier(backend, depth)?;
    let current_active = state.active.get(run_id).copied().unwrap_or(0);
    let current_suspended = state.suspended.get(run_id).copied().unwrap_or(0);
    if current_active
        .saturating_add(current_suspended)
        .saturating_add(slots)
        > MAX_SLOTS_PER_RUN
    {
        return Err(Error::Invalid("per-run slot reservation exceeds 48"));
    }
    let available = state.active_available();
    if slots > available {
        return Err(Error::DepthTierSaturated {
            depth,
            pool: "active",
            requested: slots,
            available,
            cap: state.active_cap,
        });
    }
    *state.active.entry(run_id.to_string()).or_insert(0) += slots;
    commit_tier_with_op(
        backend,
        depth,
        mod_rev,
        &state,
        op_id,
        &req,
        budget,
        Vec::new(),
    )
}

/// Atomically reserve `slots` active slots for `run_id` at nesting `depth` (`0..=4`).
pub fn reserve_active<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
) -> Result<DepthQuotaState> {
    reserve_active_with_budget(backend, depth, run_id, slots, op_id, &MvccBudget::default())
}

/// Atomically move `slots` from `active` to `suspended` return-capacity for `run_id`,
/// recording durable idempotency state at `/af/v2/quota/ops/<op_id>` and enforcing
/// MVCC headroom against `budget`.
///
/// Restricted to `pub(crate)`: external callers must use
/// [`ClusterCoordinator::suspend_run_slots`](super::ClusterCoordinator::suspend_run_slots)
/// so owned slots are retired atomically with active quota reduction.
#[allow(dead_code)]
pub(crate) fn suspend_slots_with_budget<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
    budget: &MvccBudget,
) -> Result<DepthQuotaState> {
    validate_key_segment("run_id", run_id)?;
    let _ = quota_op_key(op_id)?;
    if slots == 0 {
        return Err(Error::Invalid("slots must be > 0"));
    }
    let req = QuotaOpRequest {
        kind: QuotaOpKind::SuspendActive,
        depth,
        run_id: run_id.to_string(),
        slots,
        retired_slots: Vec::new(),
    };
    if let Some(recorded) = check_idempotent_op(backend, op_id, &req)? {
        return Ok(recorded);
    }

    let (mut state, mod_rev) = read_tier(backend, depth)?;
    let active_held = state.active.get(run_id).copied().unwrap_or(0);
    if active_held < slots {
        return Err(Error::Invalid("cannot suspend more active slots than held"));
    }
    let ledger_compare = verify_no_active_slots_in_ledger(backend, run_id, active_held - slots)?;
    let available = state.suspended_available();
    if slots > available {
        return Err(Error::DepthTierSaturated {
            depth,
            pool: "suspended",
            requested: slots,
            available,
            cap: state.suspended_cap,
        });
    }
    if active_held == slots {
        state.active.remove(run_id);
    } else {
        state.active.insert(run_id.to_string(), active_held - slots);
    }
    *state.suspended.entry(run_id.to_string()).or_insert(0) += slots;
    commit_tier_with_op(
        backend,
        depth,
        mod_rev,
        &state,
        op_id,
        &req,
        budget,
        vec![ledger_compare],
    )
}

/// Atomically move `slots` from `active` to `suspended` return-capacity for `run_id`.
#[allow(dead_code)]
pub(crate) fn suspend_slots<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
) -> Result<DepthQuotaState> {
    suspend_slots_with_budget(backend, depth, run_id, slots, op_id, &MvccBudget::default())
}

/// Atomically move `slots` from `suspended` back to `active` for `run_id`,
/// recording durable idempotency state at `/af/v2/quota/ops/<op_id>` and enforcing
/// MVCC headroom against `budget`.
pub fn resume_slots_with_budget<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
    budget: &MvccBudget,
) -> Result<DepthQuotaState> {
    validate_key_segment("run_id", run_id)?;
    let _ = quota_op_key(op_id)?;
    if slots == 0 {
        return Err(Error::Invalid("slots must be > 0"));
    }
    let req = QuotaOpRequest {
        kind: QuotaOpKind::ResumeSuspended,
        depth,
        run_id: run_id.to_string(),
        slots,
        retired_slots: Vec::new(),
    };
    if let Some(recorded) = check_idempotent_op(backend, op_id, &req)? {
        return Ok(recorded);
    }

    let (mut state, mod_rev) = read_tier(backend, depth)?;
    let active_held = state.active.get(run_id).copied().unwrap_or(0);
    let suspended_held = state.suspended.get(run_id).copied().unwrap_or(0);
    if suspended_held < slots {
        return Err(Error::Invalid(
            "cannot resume more suspended slots than held",
        ));
    }
    if active_held.saturating_add(suspended_held) > MAX_SLOTS_PER_RUN
        || active_held.saturating_add(slots) > MAX_SLOTS_PER_RUN
    {
        return Err(Error::Invalid("per-run slot reservation exceeds 48"));
    }
    let available = state.active_available();
    if slots > available {
        return Err(Error::DepthTierSaturated {
            depth,
            pool: "active",
            requested: slots,
            available,
            cap: state.active_cap,
        });
    }
    if suspended_held == slots {
        state.suspended.remove(run_id);
    } else {
        state
            .suspended
            .insert(run_id.to_string(), suspended_held - slots);
    }
    *state.active.entry(run_id.to_string()).or_insert(0) += slots;
    commit_tier_with_op(
        backend,
        depth,
        mod_rev,
        &state,
        op_id,
        &req,
        budget,
        Vec::new(),
    )
}

/// Atomically move `slots` from `suspended` back to `active` for `run_id`.
pub fn resume_slots<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
) -> Result<DepthQuotaState> {
    resume_slots_with_budget(backend, depth, run_id, slots, op_id, &MvccBudget::default())
}

/// Atomically release `slots` active slots held by `run_id` at `depth`,
/// recording durable idempotency state at `/af/v2/quota/ops/<op_id>` and enforcing
/// MVCC headroom against `budget`.
///
/// Restricted to `pub(crate)`: external callers must use
/// [`ClusterCoordinator::release_run_slots`](super::ClusterCoordinator::release_run_slots)
/// so owned slots are retired atomically with active quota reduction.
#[allow(dead_code)]
pub(crate) fn release_active_with_budget<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
    budget: &MvccBudget,
) -> Result<DepthQuotaState> {
    validate_key_segment("run_id", run_id)?;
    let _ = quota_op_key(op_id)?;
    if slots == 0 {
        return Err(Error::Invalid("slots must be > 0"));
    }
    let req = QuotaOpRequest {
        kind: QuotaOpKind::ReleaseActive,
        depth,
        run_id: run_id.to_string(),
        slots,
        retired_slots: Vec::new(),
    };
    if let Some(recorded) = check_idempotent_op(backend, op_id, &req)? {
        return Ok(recorded);
    }

    let (mut state, mod_rev) = read_tier(backend, depth)?;
    let held = state.active.get(run_id).copied().unwrap_or(0);
    if held < slots {
        return Err(Error::Invalid("cannot release more active slots than held"));
    }
    let ledger_compare = verify_no_active_slots_in_ledger(backend, run_id, held - slots)?;
    if held == slots {
        state.active.remove(run_id);
    } else {
        state.active.insert(run_id.to_string(), held - slots);
    }
    commit_tier_with_op(
        backend,
        depth,
        mod_rev,
        &state,
        op_id,
        &req,
        budget,
        vec![ledger_compare],
    )
}

/// Atomically release `slots` active slots held by `run_id` at `depth`.
#[allow(dead_code)]
pub(crate) fn release_active<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
) -> Result<DepthQuotaState> {
    release_active_with_budget(backend, depth, run_id, slots, op_id, &MvccBudget::default())
}

/// Atomically release `slots` suspended slots held by `run_id` at `depth`,
/// recording durable idempotency state at `/af/v2/quota/ops/<op_id>` and enforcing
/// MVCC headroom against `budget`.
pub fn release_suspended_with_budget<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
    budget: &MvccBudget,
) -> Result<DepthQuotaState> {
    validate_key_segment("run_id", run_id)?;
    let _ = quota_op_key(op_id)?;
    if slots == 0 {
        return Err(Error::Invalid("slots must be > 0"));
    }
    let req = QuotaOpRequest {
        kind: QuotaOpKind::ReleaseSuspended,
        depth,
        run_id: run_id.to_string(),
        slots,
        retired_slots: Vec::new(),
    };
    if let Some(recorded) = check_idempotent_op(backend, op_id, &req)? {
        return Ok(recorded);
    }

    let (mut state, mod_rev) = read_tier(backend, depth)?;
    let held = state.suspended.get(run_id).copied().unwrap_or(0);
    if held < slots {
        return Err(Error::Invalid(
            "cannot release more suspended slots than held",
        ));
    }
    if held == slots {
        state.suspended.remove(run_id);
    } else {
        state.suspended.insert(run_id.to_string(), held - slots);
    }
    commit_tier_with_op(
        backend,
        depth,
        mod_rev,
        &state,
        op_id,
        &req,
        budget,
        Vec::new(),
    )
}

/// Atomically release `slots` suspended slots held by `run_id` at `depth`.
pub fn release_suspended<B: EtcdBackend>(
    backend: &mut B,
    depth: u8,
    run_id: &str,
    slots: u32,
    op_id: &str,
) -> Result<DepthQuotaState> {
    release_suspended_with_budget(backend, depth, run_id, slots, op_id, &MvccBudget::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{ClusterCoordinator, FaultKind, InMemoryEtcd, RunRootHeader};

    #[test]
    fn internal_suspend_and_release_active_reconcile_timeout_after_commit_and_reject_active_ledger()
    {
        let mut etcd = InMemoryEtcd::default();
        init_tiers(&mut etcd, &DepthQuotaConfig::default()).unwrap();

        // Without any RunSlotLedger, internal suspend_slots and release_active reconcile idempotently.
        reserve_active(&mut etcd, 0, "run-q-int", 4, "int-reserve").unwrap();

        etcd.inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
        assert!(matches!(
            suspend_slots(&mut etcd, 0, "run-q-int", 3, "int-suspend"),
            Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
        ));
        let tier = suspend_slots(&mut etcd, 0, "run-q-int", 3, "int-suspend").unwrap();
        assert_eq!(tier.active.get("run-q-int").copied(), Some(1));
        assert_eq!(tier.suspended.get("run-q-int").copied(), Some(3));

        resume_slots(&mut etcd, 0, "run-q-int", 2, "int-resume").unwrap();

        etcd.inject_next_txn_fault(FaultKind::TimeoutAfterCommit);
        assert!(matches!(
            release_active(&mut etcd, 0, "run-q-int", 3, "int-release"),
            Err(Error::BackendFault(FaultKind::TimeoutAfterCommit))
        ));
        let tier = release_active(&mut etcd, 0, "run-q-int", 3, "int-release").unwrap();
        assert_eq!(tier.active.get("run-q-int").copied(), None);

        // When a RunSlotLedger has active slots, direct suspend_slots / release_active MUST refuse!
        let mut coord = ClusterCoordinator::new(etcd, MvccBudget::default());
        let header = RunRootHeader::new(
            "run-with-slot",
            0,
            None,
            "sha256:0000000000000000000000000000000000000000000000000000000000000001",
            2,
        )
        .unwrap();
        coord.register_run(&header).unwrap();
        let lease = coord.backend_mut().grant_lease(60).unwrap();
        let _fence = coord
            .acquire_slot("run-with-slot", "slot-0", "owner-0", 0, Some(lease))
            .unwrap();

        assert!(matches!(
            suspend_slots(coord.backend_mut(), 0, "run-with-slot", 1, "bypass-sus"),
            Err(Error::ActiveSlotsRemain {
                active_slots: 1,
                remaining_quota: 1,
                ..
            })
        ));
        assert!(matches!(
            release_active(coord.backend_mut(), 0, "run-with-slot", 1, "bypass-rel"),
            Err(Error::ActiveSlotsRemain {
                active_slots: 1,
                remaining_quota: 1,
                ..
            })
        ));
    }

    #[test]
    fn suspend_reserve_and_resume_strictly_enforce_max_slots_per_run() {
        let mut etcd = InMemoryEtcd::default();
        let cfg = DepthQuotaConfig {
            tiers: [
                DepthQuotaTier {
                    active_cap: 128,
                    suspended_cap: 128,
                },
                DepthQuotaTier {
                    active_cap: 128,
                    suspended_cap: 128,
                },
                DepthQuotaTier {
                    active_cap: 128,
                    suspended_cap: 128,
                },
                DepthQuotaTier {
                    active_cap: 128,
                    suspended_cap: 128,
                },
                DepthQuotaTier {
                    active_cap: 128,
                    suspended_cap: 128,
                },
            ],
        };
        init_tiers(&mut etcd, &cfg).unwrap();

        // Reserve 48, suspend all 48.
        reserve_active(&mut etcd, 0, "run-cap", MAX_SLOTS_PER_RUN, "op-res-48").unwrap();
        suspend_slots(&mut etcd, 0, "run-cap", MAX_SLOTS_PER_RUN, "op-sus-48").unwrap();

        // Attempting to reserve even 1 more active slot (or 48) while 48 are suspended MUST fail.
        assert!(matches!(
            reserve_active(&mut etcd, 0, "run-cap", 1, "op-res-extra-1"),
            Err(Error::Invalid("per-run slot reservation exceeds 48"))
        ));
        assert!(matches!(
            reserve_active(
                &mut etcd,
                0,
                "run-cap",
                MAX_SLOTS_PER_RUN,
                "op-res-extra-48"
            ),
            Err(Error::Invalid("per-run slot reservation exceeds 48"))
        ));

        // Resuming the 48 suspended slots succeeds and stays at 48.
        let tier =
            resume_slots(&mut etcd, 0, "run-cap", MAX_SLOTS_PER_RUN, "op-resume-48").unwrap();
        assert_eq!(tier.active.get("run-cap").copied(), Some(MAX_SLOTS_PER_RUN));
        assert_eq!(tier.suspended.get("run-cap").copied(), None);

        // Even if persisted quota state somehow already has active + suspended > 48,
        // resume_slots MUST refuse to exceed MAX_SLOTS_PER_RUN.
        let key = depth_quota_key(0).unwrap();
        let (mut corrupted, _) = read_tier(&etcd, 0).unwrap();
        corrupted
            .active
            .insert("run-cap".to_string(), MAX_SLOTS_PER_RUN);
        corrupted
            .suspended
            .insert("run-cap".to_string(), MAX_SLOTS_PER_RUN);
        etcd.txn(TxnRequest {
            compares: vec![],
            success: vec![TxnOp::Put {
                key,
                value: serde_json::to_vec(&corrupted).unwrap(),
                lease_id: None,
            }],
            failure: vec![],
        })
        .unwrap();
        assert!(matches!(
            resume_slots(&mut etcd, 0, "run-cap", 1, "op-resume-overflow-1"),
            Err(Error::Invalid("per-run slot reservation exceeds 48"))
        ));
        assert!(matches!(
            resume_slots(
                &mut etcd,
                0,
                "run-cap",
                MAX_SLOTS_PER_RUN,
                "op-resume-overflow-48"
            ),
            Err(Error::Invalid("per-run slot reservation exceeds 48"))
        ));
    }
}
