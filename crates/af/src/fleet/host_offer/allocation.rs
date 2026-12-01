//! The Mac controller uses the fleet lifecycle operations and a private host journal.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use af_contracts::fleet::lifecycle::{Footprint, Operation, Phase};
use af_contracts::is_digest;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use super::{GIB, ImageRequirements, Receipt, ServerArgs};
use crate::fleet::{is_label, lifecycle};

mod supervisor;
mod workers;

pub(in crate::fleet) use workers::STATUS as WORKER_STATUS;
pub(crate) use workers::Worker;
pub(in crate::fleet) use workers::{
    ENROLL, EXECUTION, EnrollArgs, eligible, enroll, registered, serve_enroll, serve_execution,
    serve_status, status, verify_execution,
};

pub(in crate::fleet) const STATUS: &str = "af/infra-mac-lifecycle@1";
const JOURNAL: &str = "af/infra-mac-journal@1";
const JOURNAL_FILE: &str = "mac-journal.json";
const JOURNAL_LIMIT: u64 = 2 * 1024 * 1024;
const MAX_PLANS: usize = 256;

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum Grant {
    Inventory,
    Mutation,
    Worker,
    Execution,
}

impl Grant {
    fn allows_inventory(self) -> bool {
        matches!(self, Self::Inventory | Self::Mutation)
    }
}

#[derive(Debug, Args)]
pub(super) struct HostPolicy {
    /// Existing private Mac controller journal directory
    #[arg(long, requires_all = ["supervisor", "principal", "grant"])]
    state: Option<PathBuf>,
    /// Owner-installed local supervisor command
    #[arg(long, requires = "state")]
    supervisor: Option<PathBuf>,
    /// Owner-assigned principal for this restricted key
    #[arg(long, requires = "state")]
    principal: Option<String>,
    /// Authority for this restricted key
    #[arg(long, requires = "state")]
    grant: Option<Grant>,
    /// Exact allocation for the worker or guest execution grant
    #[arg(long, requires = "worker_session")]
    worker_allocation: Option<String>,
    /// Exact supervisor session for the worker or guest execution grant
    #[arg(long, requires = "worker_allocation")]
    worker_session: Option<String>,
    /// Exact guest runtime digest for the worker or guest execution grant
    #[arg(long, requires = "worker_session")]
    worker_runtime: Option<String>,
}

impl HostPolicy {
    pub(super) fn is_execution_grant(&self) -> bool {
        self.grant == Some(Grant::Execution)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    host: String,
    policy: String,
    footprint: Footprint,
    image_digest: String,
    image_build: String,
    hardware_model_digest: String,
    guest_disk_bytes: u64,
    auxiliary_bytes: u64,
    staging_bytes: u64,
    owner_headroom_bytes: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    storage_identity: Option<String>,
}

impl Spec {
    fn disk_bytes(&self) -> u64 {
        u64::from(self.footprint.disk_gib) * GIB
    }

    fn ram_bytes(&self) -> u64 {
        u64::from(self.footprint.ram_gib) * GIB
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    id: String,
    planned_by: String,
    effect: Effect,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Effect {
    Allocate {
        spec: Spec,
    },
    Release {
        allocation_id: String,
        guest: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allocation {
    allocation_id: String,
    approved_by: String,
    spec: Spec,
    phase: Phase,
    #[serde(deserialize_with = "Option::deserialize")]
    guest: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    retained_bytes: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    release: Option<ReleaseIntent>,
    #[serde(deserialize_with = "Option::deserialize")]
    worker: Option<workers::Worker>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseIntent {
    plan_id: String,
    approved_by: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: String,
    scope: String,
    policy: String,
    plans: BTreeMap<String, Plan>,
    allocations: BTreeMap<String, Allocation>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::fleet) struct Status {
    pub schema: String,
    pub scope: String,
    host: String,
    #[serde(deserialize_with = "Option::deserialize")]
    consent: Option<Plan>,
    allocations: Vec<AllocationStatus>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub diagnostic: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllocationStatus {
    record: Allocation,
    #[serde(deserialize_with = "Option::deserialize")]
    live: Option<supervisor::Observation>,
}

impl Status {
    pub(in crate::fleet) fn has_diagnostic(&self) -> bool {
        self.diagnostic.is_some()
    }

    pub(in crate::fleet) fn matches(&self, command: &Operation) -> bool {
        if !is_label(&self.host) {
            return false;
        }
        match (command, &self.consent) {
            (Operation::Inspect { plan_id: None }, None) => true,
            (
                Operation::Inspect { plan_id: Some(id) }
                | Operation::Apply {
                    plan_id: id,
                    setup_only: false,
                },
                Some(plan),
            ) => plan.id == *id && is_digest(id),
            (Operation::Release { allocation_id }, Some(plan)) => {
                is_digest(&plan.id)
                    && matches!(&plan.effect,
                        Effect::Release { allocation_id: id, .. } if id == allocation_id)
            }
            _ => false,
        }
    }
}

struct Controller<'a> {
    args: &'a ServerArgs,
    state: &'a Path,
    principal: &'a str,
    grant: Grant,
    supervisor: supervisor::Supervisor<'a>,
    journal: Journal,
    _lock: fs::File,
}

fn digest(value: &impl Serialize) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    Ok(af_telemetry::trace::sha256_digest(&bytes))
}

impl<'a> Controller<'a> {
    fn open(args: &'a ServerArgs) -> Result<Self, String> {
        let policy = &args.allocation;
        let (Some(state), Some(program), Some(principal), Some(grant)) = (
            policy.state.as_deref(),
            policy.supervisor.as_deref(),
            policy.principal.as_deref(),
            policy.grant,
        ) else {
            return Err("Mac allocation enforcement is unconfigured".into());
        };
        if !program.is_absolute() || !is_label(principal) {
            return Err("Invalid Mac supervisor path or grant principal".into());
        }
        let lock = lifecycle::lock(state)?;
        lock.sync_all().map_err(|error| error.to_string())?;
        let storage = fs::symlink_metadata(&args.storage).map_err(|error| error.to_string())?;
        if !storage.is_dir()
            || fs::canonicalize(&args.storage).ok().as_deref() != Some(args.storage.as_path())
        {
            return Err("Mac allocation storage must be a canonical directory".into());
        }
        let helper = af_store::local_fs::read_bounded(program, 16 * 1024 * 1024)
            .map_err(|error| format!("Reading pinned supervisor: {error}"))?;
        let revision = digest(&(
            JOURNAL,
            &args.scope,
            &args.name,
            &args.image_digest,
            &args.image,
            state,
            &args.storage,
            storage.dev(),
            storage.ino(),
            args.disk_headroom,
            args.guest_disk_min,
            args.auxiliary_disk,
            args.staging_disk,
            program,
            af_telemetry::trace::sha256_digest(&helper),
        ))?;
        let journal =
            match af_store::local_fs::read_bounded(&state.join(JOURNAL_FILE), JOURNAL_LIMIT) {
                Ok(bytes) => serde_json::from_slice::<Journal>(&bytes)
                    .map_err(|error| format!("Invalid Mac allocation journal: {error}"))?,
                Err(error) if error.kind() == ErrorKind::NotFound => Journal {
                    schema: JOURNAL.into(),
                    scope: args.scope.clone(),
                    policy: revision.clone(),
                    plans: BTreeMap::new(),
                    allocations: BTreeMap::new(),
                },
                Err(error) => return Err(format!("Reading Mac allocation journal: {error}")),
            };
        if journal.schema != JOURNAL || journal.scope != args.scope || journal.policy != revision {
            return Err("Restore the original Mac allocation policy before replay".into());
        }
        Ok(Self {
            args,
            state,
            principal,
            grant,
            supervisor: supervisor::Supervisor { program },
            journal,
            _lock: lock,
        })
    }

    fn save(&self) -> Result<(), String> {
        lifecycle::save_journal(self.state, JOURNAL_FILE, &self.journal)
    }

    fn require_mutation(&self) -> Result<(), String> {
        if self.grant != Grant::Mutation {
            return Err("A Mac lifecycle mutation grant is required".into());
        }
        Ok(())
    }

    fn remember(&mut self, effect: Effect) -> Result<Plan, String> {
        let id = digest(&(
            JOURNAL,
            &self.journal.policy,
            self.principal,
            self.journal.plans.len(),
            &effect,
        ))?;
        let plan = Plan {
            id,
            planned_by: self.principal.into(),
            effect,
        };
        self.journal.plans.insert(plan.id.clone(), plan.clone());
        self.save()?;
        Ok(plan)
    }

    fn capacity(&self, spec: &Spec) -> Result<(), String> {
        // One active guest per dedicated supervisor. An ambiguous operation occupies the slot.
        if self
            .journal
            .allocations
            .values()
            .any(|allocation| allocation.phase != Phase::Released)
        {
            return Err(
                "The Mac guest slot is reserved; reconcile or release its allocation".into(),
            );
        }
        // The retained backing image is already reflected in physical free space.
        // Reserve the entire new ceiling, including auxiliary and installer bytes.
        let available = fs2::available_space(&self.args.storage)
            .map_err(|error| format!("Observing Mac allocation volume: {error}"))?;
        let outside_headroom = available.saturating_sub(u64::from(self.args.disk_headroom) * GIB);
        if spec.disk_bytes() > outside_headroom {
            return Err("The approved disk ceiling no longer fits outside owner headroom".into());
        }
        Ok(())
    }

    fn allocation(&self, id: &str) -> Result<&Allocation, String> {
        self.journal
            .allocations
            .get(id)
            .ok_or_else(|| "Unknown Mac allocation".into())
    }

    fn plan(&self, id: &str) -> Result<&Plan, String> {
        self.journal
            .plans
            .get(id)
            .ok_or_else(|| "Unknown Mac lifecycle plan".into())
    }

    fn release_plan(&mut self, allocation_id: String) -> Result<Plan, String> {
        let allocation = self.allocation(&allocation_id)?;
        let guest = match &allocation.guest {
            Some(guest) => guest.clone(),
            None => {
                let observed = self.supervisor.observe(&allocation_id, &allocation.spec)?;
                let allocation = self
                    .journal
                    .allocations
                    .get_mut(&allocation_id)
                    .expect("recorded create intent");
                allocation.guest = Some(observed.guest.clone());
                observed.guest
            }
        };
        if let Some(plan) = self.journal.plans.values().find(|plan| {
            matches!(&plan.effect, Effect::Release { allocation_id: id, .. } if id == &allocation_id)
        }) {
            return Ok(plan.clone());
        }
        self.remember(Effect::Release {
            allocation_id,
            guest,
        })
    }

    fn apply(&mut self, plan: &Plan) -> Result<Option<String>, String> {
        match &plan.effect {
            Effect::Allocate { spec } => self.create(&plan.id, spec),
            Effect::Release {
                allocation_id,
                guest,
            } => self.release(&plan.id, allocation_id, guest),
        }
    }

    fn create(&mut self, id: &str, spec: &Spec) -> Result<Option<String>, String> {
        use supervisor::Command;

        if !self.journal.allocations.contains_key(id) {
            self.capacity(spec)?;
            self.verify_plan(spec)?;
            // Verify the plan again before publishing an intent that could outlive this process.
            self.journal.allocations.insert(
                id.into(),
                Allocation {
                    allocation_id: id.into(),
                    approved_by: self.principal.into(),
                    spec: spec.clone(),
                    phase: Phase::CreatePending,
                    guest: None,
                    retained_bytes: None,
                    release: None,
                    worker: None,
                },
            );
            self.save()?;
        }
        let allocation = self.allocation(id)?;
        if matches!(allocation.phase, Phase::ReleasePending | Phase::Released) {
            return Err("A release already owns this allocation".into());
        }
        let observed = self.supervisor.observe(id, spec);
        let observed = match observed {
            Ok(observed) if observed.running => observed,
            _ => {
                if let Err(error) = self.supervisor.ensure(Command::Ensure {
                    allocation: id,
                    spec,
                    image: &self.args.image,
                    storage: &self.args.storage,
                    guest: allocation.guest.as_deref(),
                }) {
                    return Ok(Some(format!(
                        "{error}. Retry the original Mac allocation plan"
                    )));
                }
                match self.supervisor.observe(id, spec) {
                    Ok(observed) if observed.running => observed,
                    Ok(_) => return Ok(Some("The Mac guest has not reached running state".into())),
                    Err(error) => return Ok(Some(error)),
                }
            }
        };
        if allocation
            .guest
            .as_ref()
            .is_some_and(|guest| guest != &observed.guest)
        {
            return Err("Supervisor guest identity differs from the recorded allocation".into());
        }
        if allocation.phase == Phase::CreatePending {
            let allocation = self
                .journal
                .allocations
                .get_mut(id)
                .expect("recorded create");
            allocation.phase = Phase::Allocated;
            allocation.guest = Some(observed.guest);
            self.save()?;
        }
        Ok(None)
    }

    fn release(&mut self, plan_id: &str, id: &str, guest: &str) -> Result<Option<String>, String> {
        use supervisor::Command;

        let allocation = self.allocation(id)?;
        if allocation.guest.as_deref() != Some(guest) {
            return Err("Release plan guest identity differs from the allocation".into());
        }
        if allocation.phase == Phase::Released {
            return Ok(None);
        }
        if allocation.phase != Phase::ReleasePending {
            let allocation = self
                .journal
                .allocations
                .get_mut(id)
                .expect("recorded allocation");
            allocation.phase = Phase::ReleasePending;
            allocation.release = Some(ReleaseIntent {
                plan_id: plan_id.into(),
                approved_by: self.principal.into(),
            });
            self.save()?;
        }
        let allocation = self.allocation(id)?;
        if let Err(error) = self.supervisor.ensure(Command::Stop {
            allocation: id,
            guest,
        }) {
            return Ok(Some(format!(
                "{error}. Retry the original Mac release plan"
            )));
        }
        let observed = match self.supervisor.observe(id, &allocation.spec) {
            Ok(observed) => observed,
            Err(error) => return Ok(Some(error)),
        };
        if observed.guest != guest || observed.running || !observed.released {
            return Ok(Some(
                "Mac supervisor has not verified release of the exact guest".into(),
            ));
        }
        let allocation = self
            .journal
            .allocations
            .get_mut(id)
            .expect("recorded release");
        allocation.phase = Phase::Released;
        allocation.retained_bytes = Some(observed.disk_used_bytes);
        self.save()?;
        Ok(None)
    }

    fn verify_plan(&self, spec: &Spec) -> Result<(), String> {
        let verified = self
            .supervisor
            .check(spec, &self.args.image, &self.args.storage)?;
        if verified != *spec {
            return Err("The Mac storage reservation differs from the approved plan".into());
        }
        Ok(())
    }

    fn execute(&mut self, command: Operation) -> Result<Status, String> {
        if !self.grant.allows_inventory() {
            return Err("Mac lifecycle requires an inventory or mutation grant".into());
        }
        let mut diagnostic = None;
        let consent = match command {
            Operation::Inspect { plan_id } => {
                plan_id.map(|id| self.plan(&id).cloned()).transpose()?
            }
            Operation::Release { allocation_id } => {
                self.require_mutation()?;
                Some(self.release_plan(allocation_id)?)
            }
            Operation::Apply {
                plan_id,
                setup_only: false,
            } => {
                self.require_mutation()?;
                let plan = self.plan(&plan_id)?.clone();
                diagnostic = self.apply(&plan)?;
                Some(plan)
            }
            _ => return Err("This route accepts Mac lifecycle commands only".into()),
        };
        Ok(Status {
            schema: STATUS.into(),
            scope: self.args.scope.clone(),
            host: self.args.name.clone(),
            consent,
            allocations: self
                .journal
                .allocations
                .values()
                .map(|allocation| {
                    let live = if allocation.phase == Phase::Allocated {
                        self.supervisor
                            .observe(&allocation.allocation_id, &allocation.spec)
                            .ok()
                            .filter(|observed| allocation.guest.as_ref() == Some(&observed.guest))
                    } else {
                        None
                    };
                    AllocationStatus {
                        record: allocation.clone(),
                        live,
                    }
                })
                .collect(),
            diagnostic,
        })
    }
}

pub(super) fn plan(
    args: &ServerArgs,
    receipt: &Receipt,
    image: &ImageRequirements,
) -> Result<String, String> {
    let mut controller = Controller::open(args)?;
    controller.require_mutation()?;
    if controller.journal.plans.len() >= MAX_PLANS {
        return Err("Mac allocation plan limit reached".into());
    }
    let spec = Spec {
        host: args.name.clone(),
        policy: controller.journal.policy.clone(),
        footprint: receipt.requested,
        image_digest: args.image_digest.clone(),
        image_build: image.build.clone(),
        hardware_model_digest: image.hardware_model_digest.clone(),
        guest_disk_bytes: u64::from(receipt.requested.disk_gib) * GIB
            - receipt.disk.auxiliary_bytes
            - receipt.disk.staging_bytes,
        auxiliary_bytes: receipt.disk.auxiliary_bytes,
        staging_bytes: receipt.disk.staging_bytes,
        owner_headroom_bytes: receipt.disk.owner_headroom_bytes,
        storage_identity: None,
    };
    controller.capacity(&spec)?;
    let spec = controller
        .supervisor
        .check(&spec, &args.image, &args.storage)?;
    Ok(controller.remember(Effect::Allocate { spec })?.id)
}

pub(super) fn serve(args: &ServerArgs) -> Result<i32, String> {
    use af_contracts::fleet::lifecycle::{REQUEST, Request};

    let request: Request = super::read_request()?;
    if request.schema != REQUEST || request.scope != args.scope {
        return Err("Mac lifecycle request version or scope mismatch".into());
    }
    super::print(&Controller::open(args)?.execute(request.command)?, true)
}

pub(super) fn inventory(args: &ServerArgs, pools: bool) -> Result<i32, String> {
    if !matches!(
        args.allocation.grant,
        Some(Grant::Inventory | Grant::Mutation)
    ) {
        return Err("Mac management inventory grant required".into());
    }
    // This fixed host has no broker pools. Verified Mac allocations are listed through the
    // lifecycle controller, where they keep their native identities and resource receipts.
    let value = if pools {
        serde_json::json!({"static":[],"dynamic":[],"release":"explicit","available":[]})
    } else {
        serde_json::json!([])
    };
    super::print(&value, true)
}
