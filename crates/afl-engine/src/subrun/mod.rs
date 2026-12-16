//! Stage 7B recursive subrun coordination (`@std/control@1.spawn_subrun@1`).
//!
//! Enforces:
//! - Hard nesting depth ceiling `0..=4` (`MAX_SUBRUN_DEPTH == 4`; depth `5` refused).
//! - Deterministic idempotent child run identity
//!   `SHA256("afl/subrun@1" || len(parent_run_id) || parent_run_id || len(frame_key) || frame_key)`
//!   recorded atomically under the parent's `(owner_epoch, generation)` fence before
//!   dispatching child work.
//! - Deadline and cancellation propagation from parent to all descendants.
//! - Deadlock-free reserved return slot capacity on `SubrunSuspended`, preventing
//!   cross-parent same-depth starvation cycles.
//! - Atomic per-depth slot, byte, and worker fit checks with zero partial mutation on refusal.
//! - Orphaned child detection and cleanup.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

pub(crate) mod local;

use crate::storage::{
    self, ConsumerBinding, EffectKey, EffectRequest, EffectState, FrameKey, Reservation, Store,
};

/// Maximum permitted recursive subrun nesting depth (`0..=4`; depth `5` is always refused).
pub const MAX_SUBRUN_DEPTH: u8 = afl_ir::MAX_SUBRUN_DEPTH;

/// Number of depth tiers (`0..=4`).
pub const DEPTH_TIER_COUNT: usize = (MAX_SUBRUN_DEPTH as usize) + 1;

/// Durable effect authority namespace for Stage 7B subrun records in `afl/store@23`.
pub const SUBRUN_AUTHORITY_ID: &str = "afl/subrun@1";

/// Canonical operation identifier for subrun spawning.
pub const SUBRUN_OP_ID: &str = "@std/control@1.spawn_subrun@1";

/// Maximum root header size per run (`192 KiB`).
pub const MAX_ROOT_HEADER_BYTES: u64 = 192 * 1024;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("subrun depth {requested} exceeds max_subrun_depth {max}")]
    DepthExceeded { requested: u8, max: u8 },
    #[error("depth tier {depth} saturated: {reason}")]
    DepthTierSaturated { depth: u8, reason: &'static str },
    #[error(
        "depth tier {depth} byte budget exceeded: requested {requested}, available {available}"
    )]
    ByteBudgetExceeded {
        depth: u8,
        requested: u64,
        available: u64,
    },
    #[error("no eligible worker at depth {depth} for {required_bytes} bytes")]
    NoEligibleWorker { depth: u8, required_bytes: u64 },
    #[error("stale owner fence for run {run_id}: expected {expected:?}, got {provided:?}")]
    StaleOwnerFence {
        run_id: String,
        expected: OwnerFence,
        provided: OwnerFence,
    },
    #[error("parent run {run_id} is not active (state: {state:?})")]
    ParentNotActive { run_id: String, state: RunLifecycle },
    #[error("parent run {run_id} is not suspended (state: {state:?})")]
    ParentNotSuspended { run_id: String, state: RunLifecycle },
    #[error("child subrun {child_run_id} is not terminal (state: {state:?})")]
    ChildNotTerminal {
        child_run_id: String,
        state: SubrunState,
    },
    #[error("child authority escalation refused for operation `{op}`")]
    AuthorityEscalation { op: String },
    #[error("deadline expired for run {run_id} (deadline {deadline_ms} <= now {now_ms})")]
    DeadlineExpired {
        run_id: String,
        deadline_ms: i64,
        now_ms: i64,
    },
    #[error("conflicting subrun replay for {child_run_id}: {reason}")]
    SubrunConflict {
        child_run_id: String,
        reason: &'static str,
    },
    #[error("unknown run `{0}`")]
    UnknownRun(String),
    #[error("unknown subrun `{0}`")]
    UnknownSubrun(String),
    #[error("subrun {run_id} has an unresolved effect {effect:?}")]
    UnresolvedLaunch { run_id: String, effect: EffectKey },
    #[error("duplicate run `{0}`")]
    DuplicateRun(String),
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] storage::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Monotonic fencing token `(owner_epoch, generation)` for parent and child ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerFence {
    pub owner_epoch: u64,
    pub generation: u64,
}

impl OwnerFence {
    pub const fn new(owner_epoch: u64, generation: u64) -> Self {
        Self {
            owner_epoch,
            generation,
        }
    }
}

/// Lifecycle state of a coordinated run at depth `0..=4`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunLifecycle {
    Active,
    SubrunSuspended,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunLifecycle {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// State of a spawned child subrun tracked under its parent frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubrunState {
    /// Atomically recorded under parent fence while parent is `SubrunSuspended`,
    /// before child worker dispatch.
    Recorded,
    /// Admitted to `child_depth` and actively running on a worker.
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl SubrunState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// Terminal outcome returned to the parent when a child completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubrunOutcome {
    pub child_run_id: String,
    pub status: String,
    pub outputs_digest: String,
    pub output_summary: String,
}

/// Per-depth admission quota for a single nesting tier (`0..=4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthTierQuota {
    pub max_active_slots: usize,
    pub max_suspended_slots: usize,
    pub max_state_bytes: u64,
}

/// Live per-depth resource accounting.
///
/// Invariant: `active_slots + reserved_return_slots <= quota.max_active_slots`
/// and `suspended_slots == reserved_return_slots <= quota.max_suspended_slots`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthTierUsage {
    pub active_slots: usize,
    pub suspended_slots: usize,
    pub reserved_return_slots: usize,
    pub used_bytes: u64,
}

/// Worker execution capacity for atomic worker fit checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCapacity {
    pub worker_id: String,
    pub max_slots: usize,
    pub max_bytes: u64,
    pub used_slots: usize,
    pub used_bytes: u64,
}

impl WorkerCapacity {
    pub fn new(worker_id: impl Into<String>, max_slots: usize, max_bytes: u64) -> Self {
        Self {
            worker_id: worker_id.into(),
            max_slots,
            max_bytes,
            used_slots: 0,
            used_bytes: 0,
        }
    }

    pub fn fits(&self, required_bytes: u64) -> bool {
        self.used_slots < self.max_slots
            && self
                .used_bytes
                .checked_add(required_bytes)
                .is_some_and(|total| total <= self.max_bytes)
    }
}

/// Admission specification for a root run (depth 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSlotSpec {
    pub run_id: String,
    pub workflow_id: String,
    pub pin_digest: String,
    pub depth: u8,
    pub fence: OwnerFence,
    pub state_bytes: u64,
    pub deadline_ms: i64,
    pub active_deadline_ms: i64,
    pub authority_ops: BTreeSet<String>,
    pub preferred_worker: Option<String>,
}

/// Request from an active parent run to spawn a pinned child subrun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubrunSpawnRequest {
    pub parent_run_id: String,
    pub parent_fence: OwnerFence,
    pub frame_key: FrameKey,
    pub workflow_id: String,
    pub pin_digest: String,
    pub inputs_digest: String,
    pub child_max_active_wall_ms: u64,
    pub child_max_wall_ms: u64,
    pub child_state_bytes: u64,
    pub authority_ops: BTreeSet<String>,
    pub preferred_worker: Option<String>,
}

/// Durable subrun record linking a parent frame to its deterministic child run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubrunRecord {
    pub parent_run_id: String,
    pub frame_key: FrameKey,
    pub child_run_id: String,
    pub child_depth: u8,
    pub workflow_id: String,
    pub pin_digest: String,
    pub inputs_digest: String,
    pub recorded_fence: OwnerFence,
    pub propagated_deadline_ms: i64,
    pub propagated_active_deadline_ms: i64,
    pub child_state_bytes: u64,
    pub authority_ops: BTreeSet<String>,
    pub state: SubrunState,
    pub outcome: Option<SubrunOutcome>,
}

/// Result of recording or spawning a subrun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// Atomically recorded under parent fence and parent transitioned to `SubrunSuspended`;
    /// child dispatch is pending.
    Recorded(SubrunRecord),
    /// Recorded and admitted to a worker at `child_depth`.
    Dispatched(SubrunRecord),
    /// Idempotent replay of an already-recorded subrun for `(parent_run_id, frame_key)`.
    Replayed(SubrunRecord),
}

impl SpawnOutcome {
    pub fn record(&self) -> &SubrunRecord {
        match self {
            Self::Recorded(record) | Self::Dispatched(record) | Self::Replayed(record) => record,
        }
    }
}

/// Computes the deterministic idempotent child run ID:
/// `subrun:<hex(SHA256("afl/subrun@1" || len(parent_run_id) || parent_run_id || len(frame_key) || frame_key))>`.
pub fn derive_child_run_id(parent_run_id: &str, frame_key: &FrameKey) -> Result<String> {
    if parent_run_id.is_empty() {
        return Err(Error::Invalid("parent_run_id"));
    }
    let mut hasher = Sha256::new();
    hasher.update(SUBRUN_AUTHORITY_ID.as_bytes());
    hasher.update((parent_run_id.len() as u64).to_be_bytes());
    hasher.update(parent_run_id.as_bytes());
    hasher.update((frame_key.as_str().len() as u64).to_be_bytes());
    hasher.update(frame_key.as_str().as_bytes());
    Ok(format!(
        "subrun:{}",
        af_contracts::hex::encode(&hasher.finalize())
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_subrun_effect_request(
    parent_run_id: &str,
    frame_key: &FrameKey,
    child_run_id: &str,
    child_depth: u8,
    workflow_id: &str,
    pin_digest: &str,
    inputs_digest: &str,
    child_state_bytes: u64,
    propagated_deadline_ms: i64,
    propagated_active_deadline_ms: i64,
) -> Result<EffectRequest> {
    let args_jcs = serde_json::to_vec(&json!({
        "child_depth": child_depth,
        "child_run_id": child_run_id,
        "child_state_bytes": child_state_bytes,
        "inputs_digest": inputs_digest,
        "pin_digest": pin_digest,
        "propagated_active_deadline_ms": propagated_active_deadline_ms,
        "propagated_deadline_ms": propagated_deadline_ms,
        "workflow_id": workflow_id,
    }))?;
    Ok(EffectRequest {
        key: EffectKey {
            authority_instance_id: SUBRUN_AUTHORITY_ID.to_owned(),
            effect_id: child_run_id.to_owned(),
        },
        run_id: parent_run_id.to_owned(),
        frame: frame_key.clone(),
        idempotency_key: child_run_id.to_owned(),
        consumer: ConsumerBinding {
            op_id: SUBRUN_OP_ID.to_owned(),
            args_jcs,
        },
    })
}

/// Records the deterministic subrun reservation in `afl/store@23` before child dispatch.
///
/// Replaying with the same `(parent_run_id, frame_key)` after a parent crash returns
/// `Reservation::Replay(...)` without creating a duplicate child record.
pub fn durable_reserve_subrun(
    store: &mut Store,
    req: &SubrunSpawnRequest,
    child_depth: u8,
    propagated_deadline_ms: i64,
    propagated_active_deadline_ms: i64,
) -> Result<(String, Reservation)> {
    if child_depth == 0 || child_depth > MAX_SUBRUN_DEPTH {
        return Err(Error::DepthExceeded {
            requested: child_depth,
            max: MAX_SUBRUN_DEPTH,
        });
    }
    let child_run_id = derive_child_run_id(&req.parent_run_id, &req.frame_key)?;
    let effect = build_subrun_effect_request(
        &req.parent_run_id,
        &req.frame_key,
        &child_run_id,
        child_depth,
        &req.workflow_id,
        &req.pin_digest,
        &req.inputs_digest,
        req.child_state_bytes,
        propagated_deadline_ms,
        propagated_active_deadline_ms,
    )?;
    let reservation = store.reserve_effect(&effect)?;
    Ok((child_run_id, reservation))
}

#[derive(Debug, Clone)]
struct ManagedRun {
    #[allow(dead_code)]
    run_id: String,
    workflow_id: String,
    #[allow(dead_code)]
    pin_digest: String,
    depth: u8,
    fence: OwnerFence,
    state_bytes: u64,
    deadline_ms: i64,
    active_deadline_ms: i64,
    local_clock: Option<local::ActiveClock>,
    authority_ops: BTreeSet<String>,
    lifecycle: RunLifecycle,
    worker_id: Option<String>,
    children: BTreeSet<String>,
    cancel_reason: Option<String>,
}

/// Depth-partitioned recursive subrun coordinator with deadlock-free reserved return
/// slot capacity and atomic per-depth slot/byte/worker fit checks.
#[derive(Debug)]
pub struct SubrunCoordinator {
    quotas: [DepthTierQuota; DEPTH_TIER_COUNT],
    usage: [DepthTierUsage; DEPTH_TIER_COUNT],
    workers: BTreeMap<String, WorkerCapacity>,
    runs: BTreeMap<String, ManagedRun>,
    subruns: BTreeMap<String, SubrunRecord>,
    frame_index: BTreeMap<(String, String), String>,
}

impl SubrunCoordinator {
    pub fn new(
        quotas: [DepthTierQuota; DEPTH_TIER_COUNT],
        workers: Vec<WorkerCapacity>,
    ) -> Result<Self> {
        let mut worker_map = BTreeMap::new();
        for worker in workers {
            if worker.worker_id.is_empty() || worker.max_slots == 0 {
                return Err(Error::Invalid("worker capacity"));
            }
            if worker_map
                .insert(worker.worker_id.clone(), worker)
                .is_some()
            {
                return Err(Error::Invalid("duplicate worker_id"));
            }
        }
        Ok(Self {
            quotas,
            usage: [DepthTierUsage::default(); DEPTH_TIER_COUNT],
            workers: worker_map,
            runs: BTreeMap::new(),
            subruns: BTreeMap::new(),
            frame_index: BTreeMap::new(),
        })
    }

    pub fn tier_quota(&self, depth: u8) -> Result<&DepthTierQuota> {
        let idx = depth_index(depth)?;
        Ok(&self.quotas[idx])
    }

    pub fn tier_usage(&self, depth: u8) -> Result<&DepthTierUsage> {
        let idx = depth_index(depth)?;
        Ok(&self.usage[idx])
    }

    pub fn worker(&self, worker_id: &str) -> Option<&WorkerCapacity> {
        self.workers.get(worker_id)
    }

    pub fn subrun(&self, child_run_id: &str) -> Option<&SubrunRecord> {
        self.subruns.get(child_run_id)
    }

    pub fn run_state(&self, run_id: &str) -> Option<RunLifecycle> {
        self.runs.get(run_id).map(|run| run.lifecycle)
    }

    pub fn run_fence(&self, run_id: &str) -> Option<OwnerFence> {
        self.runs.get(run_id).map(|run| run.fence)
    }

    pub fn run_cancel_reason(&self, run_id: &str) -> Option<&str> {
        self.runs
            .get(run_id)
            .and_then(|run| run.cancel_reason.as_deref())
    }

    /// Admits a root run at depth `0` using atomic per-depth slot, byte, and worker fit checks.
    pub fn admit_root(&mut self, spec: RunSlotSpec, now_ms: i64) -> Result<String> {
        if spec.depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthExceeded {
                requested: spec.depth,
                max: MAX_SUBRUN_DEPTH,
            });
        }
        if spec.depth != 0 {
            return Err(Error::Invalid("root run must have depth 0"));
        }
        if spec.run_id.is_empty() || spec.workflow_id.is_empty() || spec.pin_digest.is_empty() {
            return Err(Error::Invalid("root run identity"));
        }
        if spec.state_bytes == 0 || spec.state_bytes > MAX_ROOT_HEADER_BYTES {
            return Err(Error::Invalid("root state_bytes"));
        }
        if self.runs.contains_key(&spec.run_id) {
            return Err(Error::DuplicateRun(spec.run_id));
        }
        if spec.deadline_ms <= now_ms {
            return Err(Error::DeadlineExpired {
                run_id: spec.run_id,
                deadline_ms: spec.deadline_ms,
                now_ms,
            });
        }
        let worker_id =
            self.check_new_admission_fit(0, spec.state_bytes, spec.preferred_worker.as_deref())?;

        // Commit atomically after all fit checks pass.
        self.usage[0].active_slots += 1;
        self.usage[0].used_bytes += spec.state_bytes;
        let worker = self
            .workers
            .get_mut(&worker_id)
            .expect("checked eligible worker");
        worker.used_slots += 1;
        worker.used_bytes += spec.state_bytes;

        self.runs.insert(
            spec.run_id.clone(),
            ManagedRun {
                run_id: spec.run_id,
                workflow_id: spec.workflow_id,
                pin_digest: spec.pin_digest,
                depth: 0,
                fence: spec.fence,
                state_bytes: spec.state_bytes,
                deadline_ms: spec.deadline_ms,
                active_deadline_ms: spec.active_deadline_ms,
                local_clock: None,
                authority_ops: spec.authority_ops,
                lifecycle: RunLifecycle::Active,
                worker_id: Some(worker_id.clone()),
                children: BTreeSet::new(),
                cancel_reason: None,
            },
        );
        Ok(worker_id)
    }

    /// Atomically verifies the parent's `(owner_epoch, generation)` fence, derives the
    /// deterministic `child_run_id`, reserves a return slot at `parent.depth`, releases the
    /// parent's worker slot (`Active -> SubrunSuspended`), and records the child BEFORE
    /// child dispatch.
    ///
    /// Replaying the same `(parent_run_id, frame_key)` after a parent crash returns
    /// `SpawnOutcome::Replayed` idempotently without double-charging slots or creating an
    /// orphan duplicate.
    pub fn record_and_suspend_parent(
        &mut self,
        req: &SubrunSpawnRequest,
        store: Option<&mut Store>,
        now_ms: i64,
    ) -> Result<SpawnOutcome> {
        if req.workflow_id.is_empty() || req.pin_digest.is_empty() || req.inputs_digest.is_empty() {
            return Err(Error::Invalid("subrun request"));
        }
        if req.child_max_active_wall_ms == 0 || req.child_max_wall_ms < req.child_max_active_wall_ms
        {
            return Err(Error::Invalid("child wall limits"));
        }
        if req.child_state_bytes == 0 || req.child_state_bytes > MAX_ROOT_HEADER_BYTES {
            return Err(Error::Invalid("child state_bytes"));
        }

        let child_run_id = derive_child_run_id(&req.parent_run_id, &req.frame_key)?;
        let frame_lookup = (req.parent_run_id.clone(), req.frame_key.as_str().to_owned());

        // Idempotent replay path across parent crash / retry.
        if let Some(existing_id) = self.frame_index.get(&frame_lookup) {
            let existing = self
                .subruns
                .get(existing_id)
                .expect("frame_index references subrun");
            let parent = self
                .runs
                .get(&req.parent_run_id)
                .ok_or_else(|| Error::UnknownRun(req.parent_run_id.clone()))?;
            if parent.fence != req.parent_fence {
                return Err(Error::StaleOwnerFence {
                    run_id: req.parent_run_id.clone(),
                    expected: parent.fence,
                    provided: req.parent_fence,
                });
            }
            if existing.child_run_id != child_run_id
                || existing.workflow_id != req.workflow_id
                || existing.pin_digest != req.pin_digest
                || existing.inputs_digest != req.inputs_digest
                || existing.authority_ops != req.authority_ops
                || existing.child_state_bytes != req.child_state_bytes
            {
                return Err(Error::SubrunConflict {
                    child_run_id,
                    reason: "pinned child workflow, pin_digest, or inputs_digest changed on replay",
                });
            }
            if let Some(store) = store {
                let _ = durable_reserve_subrun(
                    store,
                    req,
                    existing.child_depth,
                    existing.propagated_deadline_ms,
                    existing.propagated_active_deadline_ms,
                )?;
            }
            return Ok(SpawnOutcome::Replayed(existing.clone()));
        }

        let parent = self
            .runs
            .get(&req.parent_run_id)
            .ok_or_else(|| Error::UnknownRun(req.parent_run_id.clone()))?;
        if parent.lifecycle != RunLifecycle::Active {
            return Err(Error::ParentNotActive {
                run_id: req.parent_run_id.clone(),
                state: parent.lifecycle,
            });
        }
        if parent.fence != req.parent_fence {
            return Err(Error::StaleOwnerFence {
                run_id: req.parent_run_id.clone(),
                expected: parent.fence,
                provided: req.parent_fence,
            });
        }
        if parent.workflow_id == req.workflow_id {
            return Err(Error::Invalid("cyclic subrun workflow target"));
        }
        if parent.deadline_ms <= now_ms {
            return Err(Error::DeadlineExpired {
                run_id: req.parent_run_id.clone(),
                deadline_ms: parent.deadline_ms,
                now_ms,
            });
        }

        let child_depth = parent.depth.saturating_add(1);
        if child_depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthExceeded {
                requested: child_depth,
                max: MAX_SUBRUN_DEPTH,
            });
        }

        // Child authority MUST be a subset of parent authority.
        for op in &req.authority_ops {
            if !parent.authority_ops.contains(op) {
                return Err(Error::AuthorityEscalation { op: op.clone() });
            }
        }

        // Propagate and truncate child deadline against parent deadline.
        let child_wall_i64 = i64::try_from(req.child_max_wall_ms).unwrap_or(i64::MAX);
        let child_active_i64 = i64::try_from(req.child_max_active_wall_ms).unwrap_or(i64::MAX);
        let propagated_deadline_ms = parent
            .deadline_ms
            .min(now_ms.saturating_add(child_wall_i64));
        let parent_active_deadline_ms = if parent.local_clock.is_some() {
            // Local children each own an active allowance. Only the total wall
            // deadline of a suspended ancestor constrains the child.
            parent.deadline_ms
        } else {
            parent.active_deadline_ms
        };
        let propagated_active_deadline_ms = parent_active_deadline_ms
            .min(now_ms.saturating_add(child_active_i64))
            .min(propagated_deadline_ms);
        if propagated_deadline_ms <= now_ms || propagated_active_deadline_ms <= now_ms {
            return Err(Error::DeadlineExpired {
                run_id: child_run_id,
                deadline_ms: propagated_deadline_ms,
                now_ms,
            });
        }

        let parent_depth_idx = depth_index(parent.depth)?;
        if self.usage[parent_depth_idx].suspended_slots + 1
            > self.quotas[parent_depth_idx].max_suspended_slots
        {
            return Err(Error::DepthTierSaturated {
                depth: parent.depth,
                reason: "max_suspended_slots reached",
            });
        }

        // Persist durable reservation in SQLite BEFORE mutating in-memory state.
        if let Some(store) = store {
            let _ = durable_reserve_subrun(
                store,
                req,
                child_depth,
                propagated_deadline_ms,
                propagated_active_deadline_ms,
            )?;
        }

        // Atomic transition: parent Active -> SubrunSuspended.
        // Release physical worker slot & worker bytes, convert depth active slot
        // into a reserved return slot (keeping active + reserved_return constant so
        // new same-depth admissions can never starve this parent's wakeup!).
        let parent_mut = self
            .runs
            .get_mut(&req.parent_run_id)
            .expect("validated parent run");
        let released_worker = parent_mut.worker_id.take();
        let parent_bytes = parent_mut.state_bytes;
        parent_mut.lifecycle = RunLifecycle::SubrunSuspended;
        parent_mut.children.insert(child_run_id.clone());

        if let Some(worker_id) = released_worker
            && let Some(worker) = self.workers.get_mut(&worker_id)
        {
            worker.used_slots = worker.used_slots.saturating_sub(1);
            worker.used_bytes = worker.used_bytes.saturating_sub(parent_bytes);
        }

        self.usage[parent_depth_idx].active_slots =
            self.usage[parent_depth_idx].active_slots.saturating_sub(1);
        self.usage[parent_depth_idx].suspended_slots += 1;
        self.usage[parent_depth_idx].reserved_return_slots += 1;

        let record = SubrunRecord {
            parent_run_id: req.parent_run_id.clone(),
            frame_key: req.frame_key.clone(),
            child_run_id: child_run_id.clone(),
            child_depth,
            workflow_id: req.workflow_id.clone(),
            pin_digest: req.pin_digest.clone(),
            inputs_digest: req.inputs_digest.clone(),
            recorded_fence: req.parent_fence,
            propagated_deadline_ms,
            propagated_active_deadline_ms,
            child_state_bytes: req.child_state_bytes,
            authority_ops: req.authority_ops.clone(),
            state: SubrunState::Recorded,
            outcome: None,
        };
        self.frame_index.insert(frame_lookup, child_run_id.clone());
        self.subruns.insert(child_run_id, record.clone());
        Ok(SpawnOutcome::Recorded(record))
    }

    /// Admits a previously recorded child subrun into its depth tier (`1..=4`) using
    /// atomic per-depth slot, byte, and worker fit checks.
    ///
    /// On saturation or worker exhaustion, returns an error with zero state mutation
    /// (the child remains `Recorded` and the parent remains safely `SubrunSuspended` with
    /// its reserved return slot intact).
    pub fn admit_recorded_child(
        &mut self,
        child_run_id: &str,
        child_fence: OwnerFence,
        preferred_worker: Option<&str>,
        now_ms: i64,
    ) -> Result<String> {
        let record = self
            .subruns
            .get(child_run_id)
            .ok_or_else(|| Error::UnknownSubrun(child_run_id.to_owned()))?
            .clone();

        if record.state == SubrunState::Running {
            let worker_id = self
                .runs
                .get(child_run_id)
                .and_then(|run| run.worker_id.clone())
                .ok_or(Error::Invalid("running child missing worker"))?;
            return Ok(worker_id);
        }
        if record.state != SubrunState::Recorded {
            return Err(Error::SubrunConflict {
                child_run_id: child_run_id.to_owned(),
                reason: "child subrun is already terminal",
            });
        }
        if record.child_depth == 0 || record.child_depth > MAX_SUBRUN_DEPTH {
            return Err(Error::DepthExceeded {
                requested: record.child_depth,
                max: MAX_SUBRUN_DEPTH,
            });
        }

        // Verify parent is still suspended and neither parent nor child expired.
        let parent = self
            .runs
            .get(&record.parent_run_id)
            .ok_or_else(|| Error::UnknownRun(record.parent_run_id.clone()))?;
        if parent.lifecycle != RunLifecycle::SubrunSuspended {
            return Err(Error::ParentNotSuspended {
                run_id: record.parent_run_id.clone(),
                state: parent.lifecycle,
            });
        }
        if now_ms >= record.propagated_deadline_ms || now_ms >= parent.deadline_ms {
            return Err(Error::DeadlineExpired {
                run_id: child_run_id.to_owned(),
                deadline_ms: record.propagated_deadline_ms.min(parent.deadline_ms),
                now_ms,
            });
        }

        // Atomic per-depth slot + byte + worker fit check (zero mutation if any fails).
        let worker_id = self.check_new_admission_fit(
            record.child_depth,
            record.child_state_bytes,
            preferred_worker,
        )?;

        let idx = depth_index(record.child_depth)?;
        self.usage[idx].active_slots += 1;
        self.usage[idx].used_bytes += record.child_state_bytes;
        let worker = self
            .workers
            .get_mut(&worker_id)
            .expect("checked eligible worker");
        worker.used_slots += 1;
        worker.used_bytes += record.child_state_bytes;

        self.runs.insert(
            child_run_id.to_owned(),
            ManagedRun {
                run_id: child_run_id.to_owned(),
                workflow_id: record.workflow_id.clone(),
                pin_digest: record.pin_digest.clone(),
                depth: record.child_depth,
                fence: child_fence,
                state_bytes: record.child_state_bytes,
                deadline_ms: record.propagated_deadline_ms,
                active_deadline_ms: record.propagated_active_deadline_ms,
                local_clock: None,
                authority_ops: record.authority_ops.clone(),
                lifecycle: RunLifecycle::Active,
                worker_id: Some(worker_id.clone()),
                children: BTreeSet::new(),
                cancel_reason: None,
            },
        );
        self.subruns
            .get_mut(child_run_id)
            .expect("validated subrun")
            .state = SubrunState::Running;
        Ok(worker_id)
    }

    /// Convenience helper that atomically records + suspends the parent and immediately
    /// dispatches the child when capacity is available.
    pub fn spawn_subrun(
        &mut self,
        req: &SubrunSpawnRequest,
        child_fence: OwnerFence,
        store: Option<&mut Store>,
        now_ms: i64,
    ) -> Result<SpawnOutcome> {
        let outcome = self.record_and_suspend_parent(req, store, now_ms)?;
        match outcome {
            SpawnOutcome::Replayed(record) => Ok(SpawnOutcome::Replayed(record)),
            SpawnOutcome::Recorded(record) => {
                self.admit_recorded_child(
                    &record.child_run_id,
                    child_fence,
                    req.preferred_worker.as_deref(),
                    now_ms,
                )?;
                let updated = self
                    .subruns
                    .get(&record.child_run_id)
                    .expect("dispatched subrun")
                    .clone();
                Ok(SpawnOutcome::Dispatched(updated))
            }
            SpawnOutcome::Dispatched(record) => Ok(SpawnOutcome::Dispatched(record)),
        }
    }

    /// Completes a running child subrun, releasing its depth-tier and worker resources
    /// and optionally committing the durable outcome to `afl/store@23`.
    pub fn complete_child(
        &mut self,
        child_run_id: &str,
        terminal_state: SubrunState,
        outcome: SubrunOutcome,
        store: Option<&mut Store>,
    ) -> Result<()> {
        if !terminal_state.is_terminal() {
            return Err(Error::Invalid("terminal child state"));
        }
        if outcome.child_run_id != child_run_id {
            return Err(Error::Invalid("outcome child_run_id mismatch"));
        }
        let record = self
            .subruns
            .get(child_run_id)
            .ok_or_else(|| Error::UnknownSubrun(child_run_id.to_owned()))?;
        if record.state.is_terminal() {
            return Err(Error::SubrunConflict {
                child_run_id: child_run_id.to_owned(),
                reason: "child subrun already completed",
            });
        }

        if let Some(store) = store {
            let effect = build_subrun_effect_request(
                &record.parent_run_id,
                &record.frame_key,
                &record.child_run_id,
                record.child_depth,
                &record.workflow_id,
                &record.pin_digest,
                &record.inputs_digest,
                record.child_state_bytes,
                record.propagated_deadline_ms,
                record.propagated_active_deadline_ms,
            )?;
            let bytes = serde_json::to_vec(&outcome)?;
            store.record_reconciliation(&effect, &EffectState::Completed(bytes))?;
        }

        if let Some(run) = self.runs.get_mut(child_run_id)
            && !run.lifecycle.is_terminal()
        {
            let depth_idx = depth_index(run.depth)?;
            let state_bytes = run.state_bytes;
            let worker_id = run.worker_id.take();
            let was_suspended = run.lifecycle == RunLifecycle::SubrunSuspended;
            run.lifecycle = match terminal_state {
                SubrunState::Succeeded => RunLifecycle::Succeeded,
                SubrunState::Failed => RunLifecycle::Failed,
                SubrunState::Cancelled => RunLifecycle::Cancelled,
                _ => unreachable!("checked terminal_state"),
            };
            if was_suspended {
                self.usage[depth_idx].suspended_slots =
                    self.usage[depth_idx].suspended_slots.saturating_sub(1);
                self.usage[depth_idx].reserved_return_slots = self.usage[depth_idx]
                    .reserved_return_slots
                    .saturating_sub(1);
            } else {
                self.usage[depth_idx].active_slots =
                    self.usage[depth_idx].active_slots.saturating_sub(1);
            }
            self.usage[depth_idx].used_bytes =
                self.usage[depth_idx].used_bytes.saturating_sub(state_bytes);
            if let Some(worker_id) = worker_id
                && let Some(worker) = self.workers.get_mut(&worker_id)
            {
                worker.used_slots = worker.used_slots.saturating_sub(1);
                worker.used_bytes = worker.used_bytes.saturating_sub(state_bytes);
            }
        }

        let record_mut = self
            .subruns
            .get_mut(child_run_id)
            .expect("validated subrun");
        record_mut.state = terminal_state;
        record_mut.outcome = Some(outcome);
        Ok(())
    }

    /// Wakes a `SubrunSuspended` parent after its child reaches a terminal state by
    /// consuming the parent's pre-reserved return slot at `parent.depth` and claiming a
    /// worker slot.
    ///
    /// Because the return slot was reserved when the parent suspended, new same-depth
    /// admissions cannot starve this reacquisition.
    pub fn reacquire_parent_slot(
        &mut self,
        parent_run_id: &str,
        child_run_id: &str,
        new_fence: OwnerFence,
        preferred_worker: Option<&str>,
        now_ms: i64,
    ) -> Result<(String, SubrunOutcome)> {
        let record = self
            .subruns
            .get(child_run_id)
            .ok_or_else(|| Error::UnknownSubrun(child_run_id.to_owned()))?;
        if record.parent_run_id != parent_run_id {
            return Err(Error::SubrunConflict {
                child_run_id: child_run_id.to_owned(),
                reason: "child does not belong to parent_run_id",
            });
        }
        if !record.state.is_terminal() {
            return Err(Error::ChildNotTerminal {
                child_run_id: child_run_id.to_owned(),
                state: record.state,
            });
        }
        let outcome = record
            .outcome
            .clone()
            .ok_or(Error::Invalid("terminal child missing outcome"))?;

        let parent = self
            .runs
            .get(parent_run_id)
            .ok_or_else(|| Error::UnknownRun(parent_run_id.to_owned()))?;
        if parent.lifecycle != RunLifecycle::SubrunSuspended {
            return Err(Error::ParentNotSuspended {
                run_id: parent_run_id.to_owned(),
                state: parent.lifecycle,
            });
        }
        if new_fence < parent.fence {
            return Err(Error::StaleOwnerFence {
                run_id: parent_run_id.to_owned(),
                expected: parent.fence,
                provided: new_fence,
            });
        }
        if now_ms >= parent.deadline_ms {
            return Err(Error::DeadlineExpired {
                run_id: parent_run_id.to_owned(),
                deadline_ms: parent.deadline_ms,
                now_ms,
            });
        }

        let depth = parent.depth;
        let depth_idx = depth_index(depth)?;
        if self.usage[depth_idx].reserved_return_slots == 0
            || self.usage[depth_idx].suspended_slots == 0
        {
            return Err(Error::Invalid("missing reserved return slot"));
        }

        // Atomic worker fit check (depth slot and depth bytes were already reserved!).
        let worker_id = self.select_worker(depth, parent.state_bytes, preferred_worker)?;

        // Atomically consume reserved return slot -> active slot.
        self.usage[depth_idx].reserved_return_slots -= 1;
        self.usage[depth_idx].suspended_slots -= 1;
        self.usage[depth_idx].active_slots += 1;

        let parent_bytes = parent.state_bytes;
        let worker = self
            .workers
            .get_mut(&worker_id)
            .expect("selected eligible worker");
        worker.used_slots += 1;
        worker.used_bytes += parent_bytes;

        let parent_mut = self
            .runs
            .get_mut(parent_run_id)
            .expect("validated parent run");
        parent_mut.fence = new_fence;
        parent_mut.lifecycle = RunLifecycle::Active;
        parent_mut.worker_id = Some(worker_id.clone());

        Ok((worker_id, outcome))
    }

    /// Completes an active run (e.g., root run) and releases all depth and worker resources.
    pub fn complete_run(&mut self, run_id: &str, succeeded: bool) -> Result<()> {
        let run = self
            .runs
            .get_mut(run_id)
            .ok_or_else(|| Error::UnknownRun(run_id.to_owned()))?;
        if run.lifecycle.is_terminal() {
            return Ok(());
        }
        let depth_idx = depth_index(run.depth)?;
        let state_bytes = run.state_bytes;
        let worker_id = run.worker_id.take();
        let was_suspended = run.lifecycle == RunLifecycle::SubrunSuspended;
        run.lifecycle = if succeeded {
            RunLifecycle::Succeeded
        } else {
            RunLifecycle::Failed
        };
        if was_suspended {
            self.usage[depth_idx].suspended_slots =
                self.usage[depth_idx].suspended_slots.saturating_sub(1);
            self.usage[depth_idx].reserved_return_slots = self.usage[depth_idx]
                .reserved_return_slots
                .saturating_sub(1);
        } else {
            self.usage[depth_idx].active_slots =
                self.usage[depth_idx].active_slots.saturating_sub(1);
        }
        self.usage[depth_idx].used_bytes =
            self.usage[depth_idx].used_bytes.saturating_sub(state_bytes);
        if let Some(worker_id) = worker_id
            && let Some(worker) = self.workers.get_mut(&worker_id)
        {
            worker.used_slots = worker.used_slots.saturating_sub(1);
            worker.used_bytes = worker.used_bytes.saturating_sub(state_bytes);
        }
        Ok(())
    }

    /// Cancels `run_id` and recursively propagates cancellation to all non-terminal
    /// descendant subruns (`depth + 1 ..= 4`), releasing all slots, reserved return slots,
    /// byte budgets, and worker allocations.
    pub fn cancel_run(&mut self, run_id: &str, reason: &str) -> Result<Vec<String>> {
        if !self.runs.contains_key(run_id) && !self.subruns.contains_key(run_id) {
            return Err(Error::UnknownRun(run_id.to_owned()));
        }
        let mut cancelled = Vec::new();
        self.cancel_recursive(run_id, reason, &mut cancelled);
        Ok(cancelled)
    }

    /// Enforces wall deadlines across all active and suspended runs, propagating
    /// cancellation to descendants whenever a parent expires.
    pub fn enforce_deadlines(&mut self, now_ms: i64) -> Vec<String> {
        let expired: Vec<String> = self
            .runs
            .iter()
            .filter(|(_, run)| !run.lifecycle.is_terminal() && now_ms >= run.deadline_ms)
            .map(|(id, _)| id.clone())
            .collect();
        let mut cancelled = Vec::new();
        for run_id in expired {
            self.cancel_recursive(&run_id, "deadline_expired", &mut cancelled);
        }
        cancelled
    }

    /// Detects and cleans up orphaned children: any non-terminal child (`Recorded` or
    /// `Running`) whose parent is missing, terminal (`Cancelled`, `Failed`, `Succeeded`),
    /// or past its deadline.
    pub fn reap_orphaned_children(&mut self, now_ms: i64) -> Vec<String> {
        let orphans: Vec<String> = self
            .subruns
            .iter()
            .filter(|(_, record)| {
                if record.state.is_terminal() {
                    return false;
                }
                match self.runs.get(&record.parent_run_id) {
                    None => true,
                    Some(parent) => {
                        parent.lifecycle.is_terminal()
                            || now_ms >= parent.deadline_ms
                            || now_ms >= record.propagated_deadline_ms
                    }
                }
            })
            .map(|(child_id, _)| child_id.clone())
            .collect();

        let mut reaped = Vec::new();
        for child_id in orphans {
            self.cancel_recursive(&child_id, "orphaned_child_reaped", &mut reaped);
        }
        reaped
    }

    fn cancel_recursive(&mut self, run_id: &str, reason: &str, cancelled: &mut Vec<String>) {
        // Collect children first to avoid borrow conflicts.
        let children: Vec<String> = self
            .runs
            .get(run_id)
            .map(|run| run.children.iter().cloned().collect())
            .unwrap_or_default();

        let mut did_cancel = false;
        if let Some(run) = self.runs.get_mut(run_id)
            && !run.lifecycle.is_terminal()
        {
            let depth_idx = usize::from(run.depth);
            let state_bytes = run.state_bytes;
            let worker_id = run.worker_id.take();
            let was_suspended = run.lifecycle == RunLifecycle::SubrunSuspended;
            run.lifecycle = RunLifecycle::Cancelled;
            run.cancel_reason = Some(reason.to_owned());
            if was_suspended {
                self.usage[depth_idx].suspended_slots =
                    self.usage[depth_idx].suspended_slots.saturating_sub(1);
                self.usage[depth_idx].reserved_return_slots = self.usage[depth_idx]
                    .reserved_return_slots
                    .saturating_sub(1);
            } else {
                self.usage[depth_idx].active_slots =
                    self.usage[depth_idx].active_slots.saturating_sub(1);
            }
            self.usage[depth_idx].used_bytes =
                self.usage[depth_idx].used_bytes.saturating_sub(state_bytes);
            if let Some(worker_id) = worker_id
                && let Some(worker) = self.workers.get_mut(&worker_id)
            {
                worker.used_slots = worker.used_slots.saturating_sub(1);
                worker.used_bytes = worker.used_bytes.saturating_sub(state_bytes);
            }
            did_cancel = true;
        }

        if let Some(record) = self.subruns.get_mut(run_id)
            && !record.state.is_terminal()
        {
            record.state = SubrunState::Cancelled;
            record.outcome = Some(SubrunOutcome {
                child_run_id: run_id.to_owned(),
                status: "cancelled".to_owned(),
                outputs_digest: String::new(),
                output_summary: reason.to_owned(),
            });
            did_cancel = true;
        }

        if did_cancel {
            cancelled.push(run_id.to_owned());
        }

        for child_id in children {
            self.cancel_recursive(&child_id, reason, cancelled);
        }
    }

    fn check_new_admission_fit(
        &self,
        depth: u8,
        state_bytes: u64,
        preferred_worker: Option<&str>,
    ) -> Result<String> {
        let idx = depth_index(depth)?;
        let quota = &self.quotas[idx];
        let usage = &self.usage[idx];

        // Deadlock-free slot fit check: new admissions NEVER encroach on reserved_return_slots.
        let occupied = usage
            .active_slots
            .checked_add(usage.reserved_return_slots)
            .ok_or(Error::DepthTierSaturated {
                depth,
                reason: "slot counter overflow",
            })?;
        if occupied + 1 > quota.max_active_slots {
            return Err(Error::DepthTierSaturated {
                depth,
                reason: if usage.reserved_return_slots > 0 {
                    "remaining depth slots are reserved for suspended parent return"
                } else {
                    "max_active_slots reached"
                },
            });
        }

        // Depth-tier byte budget check.
        let available_bytes = quota.max_state_bytes.saturating_sub(usage.used_bytes);
        if state_bytes > available_bytes {
            return Err(Error::ByteBudgetExceeded {
                depth,
                requested: state_bytes,
                available: available_bytes,
            });
        }

        // Worker fit check.
        self.select_worker(depth, state_bytes, preferred_worker)
    }

    fn select_worker(
        &self,
        depth: u8,
        required_bytes: u64,
        preferred_worker: Option<&str>,
    ) -> Result<String> {
        if let Some(preferred) = preferred_worker {
            if let Some(worker) = self.workers.get(preferred)
                && worker.fits(required_bytes)
            {
                return Ok(worker.worker_id.clone());
            }
            return Err(Error::NoEligibleWorker {
                depth,
                required_bytes,
            });
        }
        // Deterministic best-fit selection (most free slots, then lexicographically smallest ID).
        self.workers
            .values()
            .filter(|worker| worker.fits(required_bytes))
            .max_by(|a, b| {
                let a_free = a.max_slots - a.used_slots;
                let b_free = b.max_slots - b.used_slots;
                a_free
                    .cmp(&b_free)
                    .then_with(|| b.worker_id.cmp(&a.worker_id))
            })
            .map(|worker| worker.worker_id.clone())
            .ok_or(Error::NoEligibleWorker {
                depth,
                required_bytes,
            })
    }
}

fn depth_index(depth: u8) -> Result<usize> {
    if depth > MAX_SUBRUN_DEPTH {
        return Err(Error::DepthExceeded {
            requested: depth,
            max: MAX_SUBRUN_DEPTH,
        });
    }
    Ok(usize::from(depth))
}
