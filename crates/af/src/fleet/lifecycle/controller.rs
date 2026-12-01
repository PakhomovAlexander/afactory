//! An owner-installed management host owns the journal and sends all provider mutations.

mod legacy;

use std::fs::{self, File, OpenOptions, symlink_metadata};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use af_contracts::fleet::lifecycle::{
    AllocationRecord, AllocationView, Authority, CONFIG, ChildPlan, Consent, Effect, Footprint,
    JOURNAL, Journal, Manifest, ObservedFootprint, Operation, Phase, REQUEST, ReceiptVersion,
    ReleaseRecord, Request, STATUS, Status,
};
use af_contracts::fleet::{Action, Readiness};
use clap::{Args, ValueEnum};
use serde::Serialize;

use super::{
    MANIFEST_BYTES, SSH_COMMAND,
    broker::{Broker, Observation},
    manifest,
};
use crate::fleet::{is_label, next, validate_label};

const JOURNAL_FILE: &str = "journal.json";
const JOURNAL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PLANS: usize = 1024;
const MAX_CHILDREN: u32 = 32;
const WALL: Duration = Duration::from_secs(25);

#[derive(Debug, Args)]
pub(in crate::fleet) struct InitArgs {
    /// Existing private directory owned by the management account
    #[arg(long)]
    state: PathBuf,
    /// Management scope name that must match the connected fleet descriptor
    #[arg(long)]
    scope: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Grant {
    Inventory,
    Mutation,
}

#[derive(Debug, Args)]
pub(in crate::fleet) struct ServerArgs {
    #[command(flatten)]
    journal: InitArgs,
    /// Owner-assigned identity recorded on plans and approvals
    #[arg(long)]
    principal: String,
    /// Controller authority granted to the SSH identity
    #[arg(long)]
    grant: Grant,
    /// Owner-approved policy on the management host
    #[arg(long)]
    policy: PathBuf,
    /// Name of the broker route selected by the management host
    #[arg(long)]
    connection_ref: String,
    /// Name of the provider grant resolved by the local broker route
    #[arg(long)]
    provider_credential_ref: String,
    /// Trusted local control-api executable for the loopback broker
    #[arg(long)]
    control_api: PathBuf,
    /// Optional owner-granted read-only verifier of retained disks
    #[arg(long)]
    disk_probe: Option<PathBuf>,
}

pub(in crate::fleet) fn init(args: InitArgs) -> Result<i32, String> {
    validate_label(&args.scope)?;
    let _lock = lock(&args.state)?;
    let journal = Journal {
        schema: JOURNAL.into(),
        scope: args.scope,
        binding_revision: None,
        setup: None,
        setup_approved_by: None,
        capacity_revision: 0,
        plans: Default::default(),
        allocations: Default::default(),
    };
    save(&args.state, &journal, true)?;
    Ok(0)
}

pub(in crate::fleet) fn serve(args: ServerArgs) -> Result<i32, String> {
    if std::env::var("SSH_ORIGINAL_COMMAND").as_deref() != Ok(SSH_COMMAND) {
        return Err("This command requires the lifecycle SSH forced-command route".into());
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Reading lifecycle request: {error}"))?;
    if bytes.len() as u64 > MANIFEST_BYTES {
        return Err("Lifecycle request exceeded its size limit".into());
    }
    let request = serde_json::from_slice::<Request>(&bytes)
        .map_err(|error| format!("Invalid lifecycle request: {error}"))?;
    if request.schema != REQUEST || request.scope != args.journal.scope {
        return Err("Invalid lifecycle request version, size or management scope".into());
    }
    println!(
        "{}",
        serde_json::to_string(&handle(&args, request.command)).map_err(|error| error.to_string())?
    );
    Ok(0)
}

fn open_directory(directory: &Path) -> Result<File, String> {
    if !directory.is_absolute() {
        return Err("Use an absolute directory for the management journal".into());
    }
    let metadata = symlink_metadata(directory).map_err(|error| error.to_string())?;
    if !metadata.is_dir()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(
            "The management journal directory must be private and owned by the server account"
                .into(),
        );
    }
    File::open(directory).map_err(|error| error.to_string())
}

pub(in crate::fleet) fn lock(directory: &Path) -> Result<File, String> {
    let file = open_directory(directory)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        format!("Management journal is busy or cannot be locked. Retry the same plan: {error}")
    })?;
    Ok(file)
}

// All callers hold the directory lock. A fixed staging name bounds the disk
// footprint even if a process dies before publishing the journal.
fn save(directory: &Path, journal: &Journal, initialize: bool) -> Result<(), String> {
    let destination = directory.join(JOURNAL_FILE);
    if initialize {
        match symlink_metadata(&destination) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Ok(_) => return Err("Initializing infra journal refused an existing journal".into()),
            Err(error) => return Err(format!("Checking existing journal: {error}")),
        }
    }
    save_journal(directory, JOURNAL_FILE, journal)
}

pub(in crate::fleet) fn save_journal(
    directory: &Path,
    name: &str,
    journal: &impl Serialize,
) -> Result<(), String> {
    let destination = directory.join(name);
    let bytes = serde_json::to_vec(journal).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > JOURNAL_BYTES {
        return Err("Management journal exceeded its size limit".into());
    }
    let staged = directory.join(name).with_extension("pending");
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Removing interrupted journal staging file: {error}"
            ));
        }
    }
    let publish = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(staged, destination)?;
        File::open(directory)?.sync_all()
    };
    publish().map_err(|error| format!("Committing management journal: {error}"))
}

fn handle(args: &ServerArgs, command: Operation) -> Result<Status, String> {
    let deadline = Instant::now() + WALL;
    validate_label(&args.journal.scope)?;
    validate_label(&args.principal)?;
    if !args.policy.is_absolute()
        || !args.control_api.is_absolute()
        || args
            .disk_probe
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
    {
        return Err("Management policy and provider commands require absolute paths".into());
    }
    let policy = manifest(&args.policy)?;
    validate_policy(&policy)?;
    let provider = &policy.providers[0];
    if provider.connection_ref != args.connection_ref
        || provider.credential_ref != args.provider_credential_ref
    {
        return Err("Ask the owner to resolve the binding's connection and credential references on the management host".into());
    }
    let revision = hash(&(
        CONFIG,
        &args.journal.scope,
        &policy,
        &args.journal.state,
        &args.control_api,
        &args.disk_probe,
    ))?;

    let _writer = if matches!(command, Operation::Inspect { .. }) {
        // Rename publishes one coherent snapshot for readers, even during provider calls.
        open_directory(&args.journal.state)?;
        None
    } else {
        let writer = lock(&args.journal.state)?;
        // A previous command may have published intent and died before syncing the rename.
        writer
            .sync_all()
            .map_err(|error| format!("Syncing management journal before replay: {error}"))?;
        Some(writer)
    };
    let path = args.journal.state.join(JOURNAL_FILE);
    let bytes = af_store::local_fs::read_bounded(&path, JOURNAL_BYTES)
        .map_err(|error| format!("Reading the initialized management journal: {error}"))?;
    let (journal, historical) = legacy::read(&bytes, &policy, &args.journal.scope)?;
    let revision = if historical {
        journal
            .binding_revision
            .clone()
            .expect("verified historical binding")
    } else {
        revision
    };
    if (!historical && journal.schema != JOURNAL) || journal.scope != args.journal.scope {
        return Err("Invalid management journal version or scope".into());
    }
    if journal
        .binding_revision
        .as_ref()
        .is_some_and(|current| current != &revision)
    {
        return Err("Owner policy or provider route changed since setup. Restore the applied binding before recovery".into());
    }

    let mut session = Session {
        args,
        journal,
        policy,
        revision,
        historical,
        broker: Broker {
            program: &args.control_api,
            disk_probe: args.disk_probe.as_deref(),
            deadline,
        },
    };
    let (consent, diagnostic) = session.execute(command)?;
    Ok(session.status(consent, diagnostic))
}

fn validate_policy(policy: &Manifest) -> Result<(), String> {
    let ([provider], [pool]) = (policy.providers.as_slice(), policy.pools.as_slice()) else {
        return Err("Ask the owner for exactly one Proxmox binding and one pool".into());
    };
    if policy.schema != CONFIG
        || [
            &provider.name,
            &provider.connection_ref,
            &provider.credential_ref,
            &pool.name,
        ]
        .into_iter()
        .any(|name| !is_label(name))
        || pool.provider != provider.name
        || !metrics(pool.limits)
            .into_iter()
            .all(|value| (1..=1_000_000).contains(&value))
    {
        return Err(
            "Ask the owner for a valid versioned binding, references, pool and positive quota"
                .into(),
        );
    }
    if provider.kind != "proxmox" {
        return Err("Unsupported provider. Step 2 supports only proxmox".into());
    }
    if provider.scope.provider_pool != "dynamic" || !provider.scope.exclusive {
        return Err(
            "Ask the owner to grant exclusive AF lifecycle ownership of the broker's dynamic pool"
                .into(),
        );
    }
    if provider.scope.nodes.is_some() {
        return Err("Unsupported fixed placement. The broker cannot atomically enforce an approved node set".into());
    }
    Ok(())
}

fn hash(value: &impl Serialize) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    Ok(af_telemetry::trace::sha256_digest(&bytes))
}

fn metrics(footprint: Footprint) -> [u32; 4] {
    [
        footprint.instances,
        footprint.vcpu,
        footprint.ram_gib,
        footprint.disk_gib,
    ]
}

fn total_footprint(footprint: Footprint) -> Result<Footprint, String> {
    let count = footprint.instances;
    if !(1..=MAX_CHILDREN).contains(&count) || metrics(footprint).contains(&0) {
        return Err(format!(
            "Request 1 to {MAX_CHILDREN} VMs with positive CPU, RAM and disk per VM"
        ));
    }
    let scale = |value: u32| {
        value
            .checked_mul(count)
            .ok_or("Aggregate VM footprint overflow")
    };
    Ok(Footprint {
        instances: count,
        vcpu: scale(footprint.vcpu)?,
        ram_gib: scale(footprint.ram_gib)?,
        disk_gib: scale(footprint.disk_gib)?,
    })
}

fn accounted(record: &AllocationRecord) -> Footprint {
    if record.phase == Phase::Refused {
        return Footprint::default();
    }
    let mismatch = record.footprint_mismatch;
    let disk_gib = record
        .desired
        .disk_gib
        .max(mismatch.ssd_gib.unwrap_or(0))
        .max(
            record
                .release
                .as_ref()
                .and_then(|release| release.retained_disk_gib)
                .map_or(0, |gib| gib.ceil() as u32),
        );
    if record.phase == Phase::Released {
        return Footprint {
            disk_gib,
            ..Footprint::default()
        };
    }
    Footprint {
        instances: record.desired.instances,
        vcpu: record.desired.vcpu.max(mismatch.vcpus.unwrap_or(0)),
        ram_gib: record.desired.ram_gib.max(mismatch.ram_gib.unwrap_or(0)),
        disk_gib,
    }
}

fn pending_plan(record: &AllocationRecord) -> Option<&str> {
    match record.phase {
        Phase::CreatePending | Phase::NeedsReview => Some(&record.allocation_plan_id),
        Phase::ReleasePending | Phase::Released => record
            .release
            .as_ref()
            .filter(|release| release.retained_disk_gib.is_none())
            .map(|release| release.plan_id.as_str()),
        Phase::Allocated | Phase::Refused => None,
    }
}

fn child_action(
    record: &AllocationRecord,
    historical: bool,
    mutation: bool,
) -> af_contracts::fleet::NextAction {
    if historical {
        return next(
            Action::AskOwner,
            "Historical allocation receipt",
            "Use the original controller for historical operations",
        );
    }
    let action = if mutation {
        Action::Run
    } else {
        Action::AskOwner
    };
    if let Some(plan) = pending_plan(record) {
        if record.vm.is_some() && matches!(record.phase, Phase::CreatePending | Phase::NeedsReview)
        {
            return next(
                action,
                "Owned VM has unsettled create evidence",
                &format!(
                    "Apply {plan} or preview release with af infra release --plan {}",
                    record.allocation_id
                ),
            );
        }
        return next(
            action,
            "Reconcile the recorded child",
            &format!("Apply the original plan with af infra apply {plan}"),
        );
    }
    if record.phase == Phase::Allocated {
        return next(
            action,
            "VM identity was verified",
            &format!(
                "To stop it and retain its disk, run af infra release --plan {}",
                record.allocation_id
            ),
        );
    }
    let reason = if record.phase == Phase::Refused {
        CREATE_REFUSED
    } else {
        "Shutdown verified and retained disk accounted"
    };
    next(
        Action::Wait,
        reason,
        "No further action is required for this child",
    )
}

fn reconcile_dimension(
    desired: u32,
    previous: Option<u32>,
    reply: Option<u32>,
    observed: Option<u32>,
    allocated: bool,
) -> Option<u32> {
    let mismatch = reply
        .into_iter()
        .chain(observed)
        .filter(|&actual| actual != desired)
        .max();
    match mismatch {
        Some(actual) => Some(actual.max(previous.unwrap_or(0))),
        None if allocated && observed == Some(desired) => None,
        None => previous,
    }
}

fn reconcile_footprint(
    desired: Footprint,
    previous: ObservedFootprint,
    reply: ObservedFootprint,
    observed: ObservedFootprint,
    verified: bool,
) -> ObservedFootprint {
    ObservedFootprint {
        vcpus: reconcile_dimension(
            desired.vcpu,
            previous.vcpus,
            reply.vcpus,
            observed.vcpus,
            verified,
        ),
        ram_gib: reconcile_dimension(
            desired.ram_gib,
            previous.ram_gib,
            reply.ram_gib,
            observed.ram_gib,
            verified,
        ),
        ssd_gib: reconcile_dimension(
            desired.disk_gib,
            previous.ssd_gib,
            reply.ssd_gib,
            observed.ssd_gib,
            verified,
        ),
    }
}

const CREATE_REFUSED: &str = "Broker definitively refused this child";
const FOOTPRINT_DIAGNOSTIC: &str =
    "Broker footprint differs from the approved footprint or the mismatch remains unverified";

struct Session<'a> {
    args: &'a ServerArgs,
    journal: Journal,
    policy: Manifest,
    revision: String,
    historical: bool,
    broker: Broker<'a>,
}

type Outcome = (Option<Consent>, Option<String>);

impl Session<'_> {
    fn execute(&mut self, command: Operation) -> Result<Outcome, String> {
        if self.historical {
            return self
                .inspect_historical(command)
                .map(|consent| (consent, None));
        }
        let consent = match command {
            Operation::Inspect { plan_id } => {
                plan_id.map(|id| self.plan(&id).cloned()).transpose()?
            }
            Operation::Setup { manifest, provider } => {
                if manifest.is_some_and(|candidate| candidate != self.policy)
                    || provider.is_some_and(|kind| kind != "proxmox")
                {
                    return Err(
                        "Ask the owner to reconcile the requested binding with management policy"
                            .into(),
                    );
                }
                self.broker.discover()?;
                Some(self.remember(Effect::Setup {
                    manifest: self.policy.clone(),
                })?)
            }
            Operation::Plan { pool, footprint } => {
                self.require_mutation()?;
                self.require_setup()?;
                Some(self.preview_allocation(pool, footprint)?)
            }
            Operation::Release { allocation_id } => {
                self.require_mutation()?;
                self.require_setup()?;
                let record = self.allocation(&allocation_id)?;
                let plan_id = record
                    .release
                    .as_ref()
                    .map(|release| release.plan_id.as_str())
                    .or_else(|| {
                        self.journal
                            .plans
                            .values()
                            .find_map(|plan| match &plan.effect {
                                Effect::Release {
                                    allocation_id: id, ..
                                } if id == &allocation_id => Some(plan.id.as_str()),
                                _ => None,
                            })
                    });
                if let Some(plan_id) = plan_id {
                    Some(self.plan(plan_id)?.clone())
                } else {
                    let vm = record
                        .vm
                        .clone()
                        .ok_or("Reconcile create before planning release")?;
                    Some(self.remember(Effect::Release { allocation_id, vm })?)
                }
            }
            Operation::Apply {
                plan_id,
                setup_only,
            } => {
                self.require_mutation()?;
                let consent = self.plan(&plan_id)?.clone();
                if matches!(consent.effect, Effect::Setup { .. }) != setup_only {
                    return Err("Plan kind does not match the apply command".into());
                }
                let diagnostic = self.apply(&consent)?;
                return Ok((Some(consent), diagnostic));
            }
        };
        Ok((consent, None))
    }

    fn inspect_historical(&self, command: Operation) -> Result<Option<Consent>, String> {
        const READ_ONLY: &str = "Historical journal is receipt-only. Use the original controller for pending operations";
        match command {
            Operation::Inspect { plan_id } => plan_id.map(|id| self.plan(&id).cloned()).transpose(),
            Operation::Plan { pool, footprint } => {
                self.require_mutation()?;
                self.check_capacity(&pool, total_footprint(footprint)?)?;
                Err(READ_ONLY.into())
            }
            Operation::Apply {
                plan_id,
                setup_only,
            } => {
                self.require_mutation()?;
                let plan = self.plan(&plan_id)?;
                let settled = match &plan.effect {
                    Effect::Setup { .. } => {
                        setup_only
                            && self
                                .journal
                                .setup
                                .as_ref()
                                .is_some_and(|setup| setup.id == plan.id)
                    }
                    Effect::Release { allocation_id, .. } => {
                        !setup_only
                            && self
                                .allocation(allocation_id)?
                                .release
                                .as_ref()
                                .is_some_and(|release| {
                                    release.plan_id == plan.id
                                        && release.shutdown_verified
                                        && release.retained_disk_gib.is_some()
                                })
                    }
                    Effect::Allocate { .. } | Effect::AllocateBatch { .. } => false,
                };
                if settled {
                    Ok(Some(plan.clone()))
                } else {
                    Err(READ_ONLY.into())
                }
            }
            Operation::Setup { .. } | Operation::Release { .. } => Err(READ_ONLY.into()),
        }
    }

    fn preview_allocation(
        &mut self,
        pool: String,
        footprint: Footprint,
    ) -> Result<Consent, String> {
        let total = total_footprint(footprint)?;
        self.check_capacity(&pool, total)?;
        let revision = self.journal.capacity_revision;
        let planned_by = &self.args.principal;
        let existing = self.journal.plans.values().find(|plan| {
            plan.planned_by == *planned_by
                && match &plan.effect {
                    Effect::Allocate {
                        pool: name,
                        footprint: desired,
                        capacity_revision,
                        ..
                    } => name == &pool && *desired == footprint && *capacity_revision == revision,
                    Effect::AllocateBatch {
                        pool: name,
                        total: desired,
                        capacity_revision,
                        ..
                    } => name == &pool && *desired == total && *capacity_revision == revision,
                    _ => false,
                }
        });
        if let Some(plan) = existing {
            return Ok(self.plan(&plan.id)?.clone());
        }
        self.check_plan_budget(1 + footprint.instances as usize)?;
        let per_instance = Footprint {
            instances: 1,
            ..footprint
        };
        let mut children = Vec::with_capacity(footprint.instances as usize);
        for ordinal in 0..footprint.instances {
            let allocation_id = hash(&(
                JOURNAL,
                &self.revision,
                revision,
                planned_by,
                &pool,
                footprint,
                ordinal,
            ))?;
            let broker_key = allocation_id.trim_start_matches("sha256:").to_owned();
            let advisory_node = self.broker.preview(&broker_key, per_instance)?;
            children.push(ChildPlan {
                allocation_id,
                broker_key,
                advisory_node,
            });
        }
        let effect = if footprint.instances == 1 {
            let child = children.pop().expect("one child");
            Effect::Allocate {
                pool,
                footprint,
                capacity_revision: revision,
                advisory_node: child.advisory_node,
                broker_key: child.broker_key,
            }
        } else {
            Effect::AllocateBatch {
                pool,
                per_instance,
                total,
                capacity_revision: revision,
                children,
            }
        };
        self.remember(effect)
    }

    fn require_mutation(&self) -> Result<(), String> {
        if !matches!(self.args.grant, Grant::Mutation) {
            return Err("Management mutation grant required. Ask the owner for a separately authorized identity".into());
        }
        Ok(())
    }

    fn require_setup(&self) -> Result<(), String> {
        if self.journal.binding_revision.as_ref() != Some(&self.revision) {
            return Err("Review and apply a setup plan before managing allocations".into());
        }
        Ok(())
    }

    fn check_plan_budget(&self, requested: usize) -> Result<(), String> {
        // An allocation preview buys one release-plan slot for every child.
        // The controller retains earlier plans, so replay and broker keys stay stable.
        // A setup plan fits within 2 KiB, and a full allocation and release history
        // fits within 4 KiB under the journal's bounded labels and VM identities.
        let used: usize = self
            .journal
            .plans
            .values()
            .map(|plan| match &plan.effect {
                Effect::Setup { .. } => 1,
                Effect::Allocate { .. } => 2,
                Effect::AllocateBatch { children, .. } => 1 + children.len(),
                Effect::Release { .. } => 0,
            })
            .sum();
        if used.saturating_add(requested) > MAX_PLANS {
            return Err(
                "Management journal plan limit reached. Ask the owner to review the journal".into(),
            );
        }
        Ok(())
    }

    fn check_capacity(&self, pool: &str, desired: Footprint) -> Result<(), String> {
        let configured = &self.policy.pools[0];
        if pool != configured.name {
            return Err("Ask the owner which AF pool may be used".into());
        }
        if self.journal.allocations.values().any(|allocation| {
            matches!(allocation.phase, Phase::ReleasePending | Phase::Released)
                && allocation
                    .release
                    .as_ref()
                    .and_then(|release| release.retained_disk_gib)
                    .is_none()
        }) {
            return Err("Pool disk quota is unavailable until retained disk is observed. Apply the original release plan ID".into());
        }
        let fits = metrics(self.reserved())
            .into_iter()
            .zip(metrics(desired))
            .zip(metrics(configured.limits))
            .all(|((reserved, desired), limit)| {
                reserved
                    .checked_add(desired)
                    .is_some_and(|total| total <= limit)
            });
        if !fits {
            return Err(
                "Pool quota exhausted, including pending operations and retained disks".into(),
            );
        }
        if self
            .journal
            .allocations
            .values()
            .any(|allocation| matches!(allocation.phase, Phase::CreatePending | Phase::NeedsReview))
        {
            return Err("An unsettled create requires recovery with its original plan ID".into());
        }
        Ok(())
    }

    fn reserved(&self) -> Footprint {
        self.journal
            .allocations
            .values()
            .map(accounted)
            .fold(Footprint::default(), |sum, child| Footprint {
                instances: sum.instances.saturating_add(child.instances),
                vcpu: sum.vcpu.saturating_add(child.vcpu),
                ram_gib: sum.ram_gib.saturating_add(child.ram_gib),
                disk_gib: sum.disk_gib.saturating_add(child.disk_gib),
            })
    }

    fn remember(&mut self, effect: Effect) -> Result<Consent, String> {
        let planned_by = &self.args.principal;
        let scope = &self.args.journal.scope;
        let id = hash(&(REQUEST, &self.revision, scope, planned_by, &effect))?;
        if let Some(plan) = self.journal.plans.get(&id) {
            return Ok(plan.clone());
        }
        match &effect {
            Effect::Setup { .. } => self.check_plan_budget(1)?,
            Effect::Allocate { .. } => self.check_plan_budget(2)?,
            Effect::AllocateBatch { children, .. } => self.check_plan_budget(1 + children.len())?,
            Effect::Release { .. } => {}
        }
        let plan = Consent {
            id: id.clone(),
            binding_revision: self.revision.clone(),
            scope: scope.clone(),
            planned_by: planned_by.clone(),
            effect,
        };
        self.journal.plans.insert(id, plan.clone());
        self.commit()?;
        Ok(plan)
    }

    fn commit(&self) -> Result<(), String> {
        let directory = &self.args.journal.state;
        save(directory, &self.journal, false)
    }

    fn plan(&self, id: &str) -> Result<&Consent, String> {
        self.journal
            .plans
            .get(id)
            .filter(|plan| {
                plan.id == id
                    && plan.binding_revision == self.revision
                    && plan.scope == self.args.journal.scope
                    && hash(&(
                        REQUEST,
                        &plan.binding_revision,
                        &plan.scope,
                        &plan.planned_by,
                        &plan.effect,
                    ))
                    .is_ok_and(|digest| digest == id)
            })
            .ok_or_else(|| "Plan is unknown for this exact binding revision and scope".into())
    }

    fn allocation(&self, id: &str) -> Result<&AllocationRecord, String> {
        self.journal
            .allocations
            .get(id)
            .filter(|record| record.allocation_id == id && record.binding_revision == self.revision)
            .ok_or_else(|| "Allocation is not owned by the active management binding".into())
    }

    fn apply(&mut self, consent: &Consent) -> Result<Option<String>, String> {
        match &consent.effect {
            Effect::Setup { .. } => {
                if self.journal.binding_revision.is_none() {
                    self.broker.discover()?;
                    self.journal.binding_revision = Some(self.revision.clone());
                    self.journal.setup = Some(consent.clone());
                    self.journal.setup_approved_by = Some(self.args.principal.clone());
                    self.commit()?;
                }
                Ok(None)
            }
            Effect::Allocate {
                pool,
                footprint,
                capacity_revision,
                broker_key,
                ..
            } => {
                if footprint.instances != 1 {
                    return Err("Invalid single-allocation consent".into());
                }
                self.apply_allocation(
                    consent,
                    pool,
                    *footprint,
                    total_footprint(*footprint)?,
                    *capacity_revision,
                    [(consent.id.as_str(), broker_key.as_str())],
                )
            }
            Effect::AllocateBatch {
                pool,
                per_instance,
                total,
                capacity_revision,
                children,
            } => {
                if children.len() != total.instances as usize
                    || total_footprint(Footprint {
                        instances: total.instances,
                        ..*per_instance
                    })? != *total
                    || per_instance.instances != 1
                    || total.instances < 2
                {
                    return Err("Invalid batch consent footprint or children".into());
                }
                self.apply_allocation(
                    consent,
                    pool,
                    *per_instance,
                    *total,
                    *capacity_revision,
                    children
                        .iter()
                        .map(|child| (child.allocation_id.as_str(), child.broker_key.as_str())),
                )
            }
            Effect::Release { allocation_id, vm } => {
                self.require_setup()?;
                let allocation = self.allocation(allocation_id)?;
                if allocation.vm.as_ref() != Some(vm) {
                    return Err("Release plan no longer has the recorded VM identity".into());
                }
                if let Some(release) = &allocation.release {
                    if release.plan_id != consent.id {
                        return Err("Use the recorded release plan ID for this allocation".into());
                    }
                } else {
                    let allocation = self
                        .journal
                        .allocations
                        .get_mut(allocation_id)
                        .expect("checked allocation");
                    allocation.phase = Phase::ReleasePending;
                    allocation.release = Some(ReleaseRecord {
                        plan_id: consent.id.clone(),
                        approved_by: self.args.principal.clone(),
                        shutdown_verified: false,
                        retained_disk_gib: None,
                    });
                    self.commit()?;
                }
                self.reconcile_release(allocation_id, vm)
            }
        }
    }

    fn apply_allocation<'a>(
        &mut self,
        consent: &Consent,
        pool: &str,
        per_instance: Footprint,
        total: Footprint,
        capacity_revision: u64,
        children: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Option<String>, String> {
        self.require_setup()?;
        let children: Vec<_> = children.into_iter().collect();
        let existing = children
            .iter()
            .filter(|(id, _)| self.journal.allocations.contains_key(*id))
            .count();
        if existing == 0 {
            // Compare and reserve the entire batch under one lock before any provider POST.
            if self.journal.capacity_revision != capacity_revision {
                return Err(
                    "Capacity revision changed. Inspect reservations and preview a new plan".into(),
                );
            }
            self.check_capacity(pool, total)?;
            self.advance_capacity()?;
            for &(id, key) in &children {
                let record = AllocationRecord {
                    allocation_id: id.into(),
                    allocation_plan_id: consent.id.clone(),
                    binding_revision: self.revision.clone(),
                    lifecycle_owner: self.policy.providers[0].name.clone(),
                    approved_by: self.args.principal.clone(),
                    broker_key: key.into(),
                    desired: per_instance,
                    footprint_mismatch: ObservedFootprint::default(),
                    phase: Phase::CreatePending,
                    vm: None,
                    release: None,
                };
                if self.journal.allocations.insert(id.into(), record).is_some() {
                    return Err("Duplicate allocation identity in batch consent".into());
                }
            }
            self.commit()?;
        } else if existing != children.len() {
            return Err("Incomplete batch reservation in management journal".into());
        }
        let mut diagnostics = Vec::new();
        let batch = children.len() > 1;
        for &(id, key) in &children {
            let child = self.allocation(id)?;
            if child.allocation_plan_id != consent.id
                || child.broker_key != key
                || child.desired != per_instance
            {
                return Err("Allocation reservation differs from the approved plan".into());
            }
        }
        for (id, _) in children {
            if let Some(error) = self.reconcile_create(id, batch)? {
                if !batch {
                    return Ok(Some(error));
                }
                diagnostics.push(format!("{id}: {error}"));
                let child = self.allocation(id)?;
                if child.phase == Phase::CreatePending && child.vm.is_none() {
                    break;
                }
            }
        }
        Ok((!diagnostics.is_empty()).then(|| diagnostics.join(" | ")))
    }

    fn advance_capacity(&mut self) -> Result<(), String> {
        self.journal.capacity_revision = self
            .journal
            .capacity_revision
            .checked_add(1)
            .ok_or("Management capacity revision exhausted")?;
        Ok(())
    }

    fn reconcile_create(&mut self, id: &str, batch: bool) -> Result<Option<String>, String> {
        let record = self.allocation(id)?;
        if record.phase == Phase::Refused {
            return Ok(Some(CREATE_REFUSED.into()));
        }
        if !matches!(record.phase, Phase::CreatePending | Phase::NeedsReview) {
            return Ok(None);
        }
        let desired = record.desired;
        let previous = record.footprint_mismatch;
        let (reply_resources, reply) =
            match self
                .broker
                .create(&record.broker_key, &record.broker_key, desired)
            {
                Ok(reply) => reply,
                Err(error) => return Ok(Some(error)),
            };
        let provisional = reconcile_footprint(
            desired,
            previous,
            reply_resources,
            ObservedFootprint::default(),
            false,
        );
        if provisional != previous {
            // Preserve POST evidence before identity validation or another broker call.
            self.journal
                .allocations
                .get_mut(id)
                .expect("checked allocation")
                .footprint_mismatch = provisional;
            self.commit()?;
        }
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => return Ok(Some(error)),
        };
        let record = self.allocation(id)?;
        let key = &record.broker_key;
        if reply.definitively_refused(key)
            && record.phase == Phase::CreatePending
            && record.vm.is_none()
            && provisional == ObservedFootprint::default()
            && reply_resources == ObservedFootprint::default()
        {
            self.advance_capacity()?;
            self.journal
                .allocations
                .get_mut(id)
                .expect("checked allocation")
                .phase = Phase::Refused;
            self.commit()?;
            return Ok(Some(CREATE_REFUSED.into()));
        }
        if batch && reply.needs_review(key) {
            if record.phase != Phase::NeedsReview {
                self.journal
                    .allocations
                    .get_mut(id)
                    .expect("checked allocation")
                    .phase = Phase::NeedsReview;
                self.commit()?;
            }
            return Ok(Some(
                "Broker reports needs-review. The reservation remains held".into(),
            ));
        }
        let mut observed_resources = ObservedFootprint::default();
        let result = (|| {
            match reply.state.as_deref() {
                Some("allocated") => {}
                Some("needs-review") => {
                    return Err("Broker reports needs-review. The reservation remains held".into());
                }
                _ => {
                    return Err("Broker did not acknowledge an allocated VM".into());
                }
            }
            let vm = reply.identity(key)?;
            if record.vm.as_ref().is_some_and(|owned| *owned != vm) {
                return Err("Broker create reply differs from the recorded VM identity".into());
            }
            let observation = self.broker.observe(vm.vmid)?;
            if observation.identity(key)? != vm {
                return Err("Broker observation did not confirm the allocated VM identity".into());
            }
            observed_resources = observation.resources();
            if observation.state.as_deref() != Some("allocated") {
                return Err("Broker observation did not confirm the allocated VM state".into());
            }
            if self.journal.allocations.values().any(|other| {
                other.allocation_id != id
                    && other.vm.as_ref().is_some_and(|owned| owned.vmid == vm.vmid)
            }) {
                return Err("Broker VM ID already has a recorded lifecycle owner".into());
            }
            Ok(vm)
        })();
        let resources = reconcile_footprint(
            desired,
            previous,
            reply_resources,
            observed_resources,
            result.is_ok(),
        );
        let mismatch = resources != ObservedFootprint::default();
        let record = self
            .journal
            .allocations
            .get_mut(id)
            .expect("checked allocation");
        let mut changed = resources != provisional;
        record.footprint_mismatch = resources;
        let diagnostic = match result {
            Ok(vm) => {
                changed |= record.vm.as_ref() != Some(&vm) || !mismatch;
                record.vm = Some(vm);
                if !mismatch {
                    record.phase = Phase::Allocated;
                }
                mismatch.then(|| FOOTPRINT_DIAGNOSTIC.into())
            }
            Err(error) => Some(error),
        };
        if changed {
            self.commit()?;
        }
        Ok(diagnostic)
    }

    fn reconcile_release(
        &mut self,
        id: &str,
        vm: &af_contracts::fleet::lifecycle::Vm,
    ) -> Result<Option<String>, String> {
        let record = self.allocation(id)?;
        let release = record.release.as_ref().expect("journaled release");
        if release.retained_disk_gib.is_some() {
            return Ok(None);
        }
        let observe = || -> Result<Observation, String> {
            let observed = self.broker.observe(vm.vmid)?;
            if observed.identity(&record.broker_key)? != *vm {
                return Err("Broker observation did not confirm the owned VM identity".into());
            }
            Ok(observed)
        };
        let result = (|| {
            let mut observed = observe()?;
            if observed.state.as_deref() == Some("allocated") && !release.shutdown_verified {
                self.broker.release(vm.vmid)?;
                observed = observe()?;
            }
            if observed.state.as_deref() != Some("released")
                || observed.power.as_deref() != Some("stopped")
            {
                return Err(
                    "Broker observation did not confirm released state and stopped power".into(),
                );
            }
            Ok(observed)
        })();
        let observation = match result {
            Ok(observation) => observation,
            Err(error) => return Ok(Some(error)),
        };
        if !release.shutdown_verified {
            let record = self
                .journal
                .allocations
                .get_mut(id)
                .expect("checked allocation");
            record.phase = Phase::Released;
            record
                .release
                .as_mut()
                .expect("journaled release")
                .shutdown_verified = true;
            self.advance_capacity()?;
            self.commit()?;
        }
        let retained = self.broker.disk(vm, &observation);
        if let Some(gib) = retained {
            self.journal
                .allocations
                .get_mut(id)
                .expect("checked allocation")
                .release
                .as_mut()
                .expect("journaled release")
                .retained_disk_gib = Some(gib);
            self.commit()?;
            Ok(None)
        } else {
            Ok(Some(
                "Shutdown verified. Retained disk could not be observed independently".into(),
            ))
        }
    }

    fn status(self, consent: Option<Consent>, diagnostic: Option<String>) -> Status {
        let mutation = !self.historical && matches!(self.args.grant, Grant::Mutation);
        let configured = self.journal.binding_revision.is_some();
        let reserved = self.reserved();
        let plan_capacity = self.check_plan_budget(2).is_ok();
        let quota_available = metrics(reserved)
            .into_iter()
            .zip(metrics(self.policy.pools[0].limits))
            .all(|(used, limit)| used < limit);
        let pending = self.journal.allocations.values().find_map(pending_plan);
        let awaiting_consent = consent.as_ref().filter(|plan| match &plan.effect {
            Effect::Setup { .. } => !configured,
            Effect::Allocate { .. } => !self.journal.allocations.contains_key(&plan.id),
            Effect::AllocateBatch { children, .. } => children
                .first()
                .is_some_and(|child| !self.journal.allocations.contains_key(&child.allocation_id)),
            Effect::Release { allocation_id, .. } => self
                .journal
                .allocations
                .get(allocation_id)
                .is_some_and(|allocation| allocation.release.is_none()),
        });
        let awaiting_release =
            awaiting_consent.is_some_and(|plan| matches!(plan.effect, Effect::Release { .. }));
        let next_action = if self.historical {
            next(
                Action::AskOwner,
                "Historical consent is available for inspection",
                "Use the original controller to service historical operations",
            )
        } else if !mutation && let Some(plan) = pending {
            next(
                Action::AskOwner,
                &format!("The durable operation {plan} requires reconciliation"),
                &format!("Ask an owner-authorized operator to run af infra apply {plan}"),
            )
        } else if !mutation {
            next(
                Action::AskOwner,
                "This identity has inventory access",
                "Use an owner-authorized mutation identity to apply a plan",
            )
        } else if let Some(plan) = consent
            .as_ref()
            .filter(|plan| {
                diagnostic.is_some()
                    && self
                        .journal
                        .allocations
                        .values()
                        .any(|child| pending_plan(child) == Some(plan.id.as_str()))
            })
            .map(|plan| plan.id.as_str())
            .or(pending.filter(|_| !awaiting_release))
        {
            next(
                Action::Run,
                &format!("Reconcile the durable operation {plan}"),
                &format!(
                    "Run af infra apply {plan} with the original context and a mutation identity"
                ),
            )
        } else if let Some(plan) = awaiting_consent {
            let command = if matches!(plan.effect, Effect::Setup { .. }) {
                "af infra setup --apply"
            } else {
                "af infra apply"
            };
            next(
                Action::Run,
                &format!("Review the exact consent for {}", plan.id),
                &format!("Approve with {command} {}", plan.id),
            )
        } else if !configured {
            next(
                Action::Run,
                "Management scope awaits setup approval",
                "Run af infra setup --plan",
            )
        } else if !quota_available {
            next(
                Action::Run,
                "At least one pool quota is exhausted",
                "Inspect current reservations and retained disks or preview release of an owned VM",
            )
        } else if !plan_capacity {
            next(
                Action::AskOwner,
                "The general consent plan budget is exhausted",
                "Ask the owner to review the journal. Owned VMs can still be released",
            )
        } else {
            next(
                Action::Run,
                "The management binding is active",
                "Inspect receipts, preview an allocation or preview release of an owned VM",
            )
        };
        let consent =
            consent.or_else(|| pending.and_then(|id| self.journal.plans.get(id).cloned()));
        Status {
            schema: STATUS.into(),
            scope: self.journal.scope,
            principal: self.args.principal.clone(),
            binding_revision: self.revision,
            manifest: self.policy,
            authority: Authority {
                inventory: true,
                mutation,
                preparation: false,
                cluster_enrollment: false,
            },
            allocation_readiness: if !configured {
                Readiness::Unconfigured
            } else if pending.is_some() || !mutation || !quota_available || !plan_capacity {
                Readiness::Partial
            } else {
                Readiness::Ready
            },
            preparation: "unsupported".into(),
            cluster_enrollment: "separate_operation".into(),
            unsupported: [
                "fixed_placement",
                "adoption",
                "disk_reclamation",
                "terraform",
                "kubernetes",
                "host",
                "ansible",
                "guest_preparation",
                "worker_enrollment",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            setup: self.journal.setup,
            setup_approved_by: self.journal.setup_approved_by,
            consent,
            receipt_version: if self.historical {
                ReceiptVersion::HistoricalV1
            } else {
                ReceiptVersion::CurrentV2
            },
            allocations: self
                .journal
                .allocations
                .into_values()
                .map(|record| {
                    let next_action = child_action(&record, self.historical, mutation);
                    AllocationView {
                        accounted: accounted(&record),
                        record,
                        next_action,
                    }
                })
                .collect(),
            reserved,
            diagnostic,
            next_action,
        }
    }
}
