//! Durable stages of a confirmed direct Task.

use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::bundle::{self, Binding};
use super::{Confirmation, WorkerPresence, diagnostic, profile};
use crate::cluster::artifacts::{self, Object};
use crate::cluster::etcd::Client;
use crate::cluster::placement::Capability;
use crate::cluster::profile::{Profile, label};
use crate::cluster::{Failure, Result};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::cluster) enum Version {
    #[serde(rename = "af/cluster-direct-execution@3")]
    V3,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Execution {
    pub schema: Version,
    pub input: Object,
    pub stage: Stage,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub artifact_unreadable: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::cluster) enum Stage {
    ComputeQueued,
    Computing {
        compute: WorkerPresence,
    },
    Publishing {
        candidate: Candidate,
    },
    GateQueued {
        candidate: Candidate,
    },
    Building {
        candidate: Candidate,
        builder: WorkerPresence,
    },
    AwaitingDecision {
        result: GateResult,
    },
    Finishing {
        result: GateResult,
        assignment: FinishAssignment,
        provider_started: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        provider_reconciliation: bool,
        #[serde(
            skip_serializing_if = "Option::is_none",
            default,
            deserialize_with = "af_contracts::task::present_option"
        )]
        completion_package: Option<Object>,
    },
    Finished {
        result: GateResult,
        completion: Completion,
    },
}

impl Stage {
    pub(in crate::cluster) fn result(&self) -> Option<&GateResult> {
        match self {
            Self::AwaitingDecision { result }
            | Self::Finishing { result, .. }
            | Self::Finished { result, .. } => Some(result),
            _ => None,
        }
    }

    pub(in crate::cluster) fn candidate(&self) -> Option<&Candidate> {
        match self {
            Self::Publishing { candidate }
            | Self::GateQueued { candidate }
            | Self::Building { candidate, .. } => Some(candidate),
            _ => self.result().map(|result| &result.candidate),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Candidate {
    pub compute: WorkerPresence,
    pub package: Object,
    pub snapshot: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct GateResult {
    pub candidate: Candidate,
    pub builder: WorkerPresence,
    pub package: Object,
    pub receipt: String,
    pub passed: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct FinishAssignment {
    pub worker: WorkerPresence,
    pub generation: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Completion {
    pub assignment: FinishAssignment,
    pub package: Object,
    pub result_id: String,
    pub report_id: String,
    pub accepted: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(in crate::cluster) enum Choice {
    Accept,
    Reject,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::cluster) struct Answer {
    pub schema: AnswerVersion,
    pub result: String,
    pub choice: Choice,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::cluster) enum AnswerVersion {
    #[serde(rename = "af/cluster-direct-decision@1")]
    V1,
}

impl Execution {
    pub fn validate(&self, profile: &Profile, confirmation: &Confirmation) -> Result<()> {
        let object =
            |object: &Object, stage| object.matches(profile, &version(confirmation, stage));
        let worker = |presence: &WorkerPresence, capability| {
            presence.valid() && confirmation.eligible(presence, capability)
        };
        let candidate = |value: &Candidate| {
            worker(&value.compute, Capability::Compute)
                && object(&value.package, "candidate")
                && af_contracts::is_digest(&value.snapshot)
        };
        let gate = |result: &GateResult| {
            candidate(&result.candidate)
                && worker(&result.builder, Capability::Build)
                && object(&result.package, "gate")
                && af_contracts::is_digest(&result.receipt)
        };
        let finisher = |assignment: &FinishAssignment| {
            worker(&assignment.worker, Capability::Compute)
                && (1..=af_contracts::json::SAFE_INTEGER_MAX as u64)
                    .contains(&assignment.generation)
        };
        let valid = object(&self.input, "input")
            && (!self.artifact_unreadable
                || matches!(self.stage, Stage::ComputeQueued | Stage::GateQueued { .. }))
            && match &self.stage {
                Stage::ComputeQueued => true,
                Stage::Computing { compute } => worker(compute, Capability::Compute),
                Stage::Publishing { candidate: value } | Stage::GateQueued { candidate: value } => {
                    candidate(value)
                }
                Stage::Building {
                    candidate: value,
                    builder,
                } => candidate(value) && worker(builder, Capability::Build),
                Stage::AwaitingDecision { result } => gate(result),
                Stage::Finishing {
                    result,
                    assignment,
                    provider_started,
                    provider_reconciliation,
                    completion_package,
                } => {
                    gate(result)
                        && finisher(assignment)
                        && (!provider_started || result.passed)
                        && (!provider_reconciliation
                            || (*provider_started && completion_package.is_none()))
                        && completion_package.as_ref().is_none_or(|package| {
                            package.matches(profile, &completion_version(confirmation, assignment))
                        })
                }
                Stage::Finished { result, completion } => {
                    gate(result)
                        && (!completion.accepted || result.passed)
                        && finisher(&completion.assignment)
                        && completion.package.matches(
                            profile,
                            &completion_version(confirmation, &completion.assignment),
                        )
                        && af_contracts::is_digest(&completion.result_id)
                        && af_contracts::is_digest(&completion.report_id)
                }
            };
        if !valid {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }

    pub fn phase(&self) -> &'static str {
        match self.stage {
            Stage::ComputeQueued => "compute_queued",
            Stage::Computing { .. } => "computing",
            Stage::Publishing { .. } => "publishing",
            Stage::GateQueued { .. } => "gate_queued",
            Stage::Building { .. } => "building",
            Stage::AwaitingDecision { .. } => "awaiting_decision",
            Stage::Finishing { .. } => "finishing",
            Stage::Finished { ref completion, .. } => {
                if completion.accepted {
                    "completed"
                } else {
                    "failed"
                }
            }
        }
    }
}

fn version(confirmation: &Confirmation, stage: &str) -> String {
    use sha2::{Digest, Sha256};
    let bytes = Sha256::digest(format!(
        "af/cluster-direct-package/v1\0{}\0{}\0{stage}",
        confirmation.owner, confirmation.plan_id
    ));
    af_contracts::hex::encode(&bytes)
}

fn completion_version(confirmation: &Confirmation, assignment: &FinishAssignment) -> String {
    version(
        confirmation,
        &format!("completion/{}", assignment.generation),
    )
}

pub(super) fn publish(
    context: &str,
    profile: &Profile,
    client: &Client<'_>,
    confirmation: &Confirmation,
    stage: &str,
    path: &Path,
    parent: Option<&crate::cluster::scenario::Attachment>,
) -> Result<Object> {
    if let Some(parent) = parent {
        client.scenario_confirmation(confirmation, parent)?;
    } else if let Some(binding) = confirmation.parent.as_ref() {
        client.check_scenario_child(binding)?;
    }
    artifacts::publish_direct_with(
        context,
        profile,
        client,
        &version(confirmation, stage),
        path,
        |_| {
            let checks = match parent {
                Some(parent) => vec![client.scenario_confirmation(confirmation, parent)?],
                None => client.scenario_child_fence(confirmation)?,
            };
            Ok((checks, vec![]))
        },
    )
}

#[derive(Debug, Args)]
pub(crate) struct DecisionArgs {
    #[command(subcommand)]
    command: DecisionCommand,
}

#[derive(Debug, Subcommand)]
enum DecisionCommand {
    /// Answer once against the exact pending Gate result and its metadata revision
    Answer {
        /// Decision ID printed by Task show or the cluster inbox
        decision_id: String,
        /// Machine-local cluster context
        #[arg(long)]
        context: String,
        /// Metadata revision of the pending Decision
        #[arg(long)]
        expected_revision: u64,
        /// Accept the passing result or reject the Task
        #[arg(long)]
        choice: Choice,
    },
}

pub(crate) fn decision(args: DecisionArgs) -> std::result::Result<i32, String> {
    let DecisionCommand::Answer {
        decision_id,
        context,
        expected_revision,
        choice,
    } = args.command;
    let profile = profile(&context)?;
    let answer = Client::with(&profile, None, |client| {
        client.answer_direct_decision(&decision_id, expected_revision, choice)
    })
    .map_err(|failure| diagnostic(&context, failure))?;
    println!("{}", json!(answer));
    Ok(0)
}

pub(crate) fn inbox(context: &str, as_json: bool) -> std::result::Result<i32, String> {
    let profile = profile(context)?;
    let inbox = Client::with(&profile, None, |client| client.direct_inbox())
        .map_err(|failure| diagnostic(context, failure))?;
    if as_json {
        println!("{inbox}");
    } else {
        for task in inbox["work"].as_array().into_iter().flatten() {
            println!("Task {} · {}", task["task_id"], task["status"]);
        }
        for decision in inbox["decisions"].as_array().into_iter().flatten() {
            println!(
                "Decision {} · revision {} · Gate result {}",
                decision["id"], decision["revision"], decision["result"]
            );
        }
    }
    Ok(0)
}

pub(crate) fn configured(context: &str) -> bool {
    label(context) && Profile::load(context).is_ok()
}

fn worker_state(
    profile: &Profile,
    record: &Confirmation,
    presence: &WorkerPresence,
) -> std::result::Result<(PathBuf, File), String> {
    use af_store::local_fs::{create_private_dir_all, private_file_options};
    use std::os::unix::fs::OpenOptionsExt as _;

    // One OS-account lock covers this worker even when different clients set different XDG homes.
    let account = crate::config::machine_account_home()?
        .ok_or("Cannot determine the OS account home for the direct Task worker lock")?;
    let namespace = profile.namespace_id(&record.placement.context);
    let worker = version(record, &format!("worker/{}", presence.worker));
    let namespace = namespace.trim_start_matches("sha256:");
    let lock_directory = account
        .join(".local/state/af/cluster-worker-locks")
        .join(namespace);
    create_private_dir_all(&lock_directory).map_err(|error| error.to_string())?;
    let lock = private_file_options()
        .create(true)
        .write(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(lock_directory.join(&worker))
        .map_err(|error| error.to_string())?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            "already_assigned: the worker is executing this Task".to_owned()
        } else {
            format!("Cannot lock the direct Task worker state: {error}")
        }
    })?;
    let directory = crate::config::state_home()?
        .join("af")
        .join(crate::storage::CLUSTER_WORKER_STATE)
        .join(namespace)
        .join(worker);
    create_private_dir_all(&directory).map_err(|error| error.to_string())?;
    // The worker lock excludes a live pack, including one from an earlier epoch.
    discard_pending_candidates(&directory)?;
    Ok((directory, lock))
}

fn staged_candidate(directory: &Path, origin: &WorkerPresence) -> PathBuf {
    directory.join(format!("candidate-{}", origin.epoch))
}

fn compute_state(directory: &Path, origin: &WorkerPresence) -> PathBuf {
    directory.join(format!("compute-{}", origin.epoch))
}

fn sync_worker_directories(directory: &Path, state_home: &Path) -> std::io::Result<()> {
    for parent in directory
        .ancestors()
        .take_while(|path| path.starts_with(state_home))
        .chain(state_home.parent())
    {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

fn preserve_candidate(
    directory: &Path,
    origin: &WorkerPresence,
    bytes: &[u8],
    storage_producer: &mut Option<Flock<OwnedFd>>,
) -> std::result::Result<(), String> {
    use crate::{config, storage};
    use af_store::local_fs::{create_private_dir_all, private_file_options};
    use std::io::Write as _;

    let checkpoint = staged_candidate(directory, origin);
    let pending = checkpoint.with_extension("pending");
    let policy = config::load_machine()?.storage_policy()?;
    let state_home = config::state_home()?;
    // The shared guard registered this state home before compute wrote to it.
    // Release it before taking both locks in the fleet cache's admission order.
    drop(storage_producer.take());
    let (admission, producers) = loop {
        let admission = storage::lock_account_admission(FlockArg::LockExclusive)?;
        match crate::fleet::cache::lock_storage_producers(
            &admission,
            FlockArg::LockExclusiveNonblock,
        ) {
            Ok(producers) => break (admission, producers),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                // A live producer may be waiting for an origin reader that needs admission.
                drop(admission);
                #[cfg(debug_assertions)]
                crate::task_commands::runs::observation_barrier(
                    "cluster-checkpoint-producer-wait",
                )?;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!(
                    "Cannot coordinate checkpoint storage writes: {error}"
                ));
            }
        }
    };
    let volume = nix::sys::statvfs::statvfs(directory)
        .map_err(|error| format!("Measuring the direct Task checkpoint volume: {error}"))?;
    #[allow(clippy::useless_conversion)]
    let block = allocation_block_size(
        u64::from(volume.fragment_size()),
        u64::from(volume.block_size()),
    );
    let required = checkpoint_allocation(bytes.len() as u64, block);
    let exceeds_budget = "The direct Task candidate checkpoint exceeds the machine storage budget";
    let used = storage::observation_storage_used(&state_home)?;
    if required > policy.max_bytes || used > policy.max_bytes - required {
        return Err(exceeds_budget.into());
    }
    let floor_with_checkpoint = policy
        .min_free_bytes
        .checked_add(required)
        .ok_or("The direct Task checkpoint and free-disk floor exceed the volume capacity")?;
    storage::judge_floor(&[storage::measure_volume(directory)], floor_with_checkpoint)?;
    let save = || -> std::result::Result<(), String> {
        let io =
            |error: std::io::Error| format!("Saving the direct Task candidate checkpoint: {error}");
        create_private_dir_all(&pending).map_err(io)?;
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("cluster-candidate-pending-created")?;
        let package = pending.join("bundle.json");
        let mut file = private_file_options()
            .create_new(true)
            .write(true)
            .open(&package)
            .map_err(io)?;
        // Fix EOF before the write to avoid extending-file preallocation.
        file.set_len(bytes.len() as u64).map_err(io)?;
        file.write_all(bytes).map_err(io)?;
        file.sync_all().map_err(io)?;
        let digest = artifacts::local_direct_digest(&package).map_err(|failure| {
            format!("Checking the direct Task candidate checkpoint: {failure:?}")
        })?;
        let mut proof = private_file_options()
            .create_new(true)
            .write(true)
            .open(pending.join("digest"))
            .map_err(io)?;
        proof.write_all(digest.as_bytes()).map_err(io)?;
        proof.sync_all().map_err(io)?;
        File::open(&pending)
            .and_then(|file| file.sync_all())
            .map_err(io)?;

        // The inventory includes this worker tree, so it charges the allocated blocks of the
        // synced bundle and checksum together before admitting the checkpoint.
        if storage::observation_storage_used(&state_home)? > policy.max_bytes {
            return Err(exceeds_budget.into());
        }
        storage::judge_floor(&[storage::measure_volume(directory)], policy.min_free_bytes)?;
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("cluster-before-candidate-checkpoint")?;
        fs::rename(&pending, &checkpoint).map_err(io)?;
        sync_worker_directories(directory, &state_home).map_err(io)
    };
    let saved = save();
    if saved.is_err() {
        remove_checkpoint(&pending)?;
    }
    saved?;
    drop(producers);
    drop(admission);
    *storage_producer = storage::hold_storage_producer()?;
    Ok(())
}

const CHECKPOINT_DIGEST_BYTES: u64 = 71;

fn allocation_block_size(fragment_size: u64, block_size: u64) -> u64 {
    // POSIX `f_frsize` is the fundamental filesystem allocation unit; `f_bsize` is preferred I/O
    // transfer size (1 MiB on macOS APFS) and would over-reserve small checkpoints.
    if fragment_size > 0 {
        fragment_size
    } else {
        block_size
    }
}

fn checkpoint_allocation(bundle_bytes: u64, filesystem_block: u64) -> u64 {
    // Round each file separately and leave room for the directory, parent entry and metadata.
    let block = filesystem_block.max(64 * 1024);
    bundle_bytes
        .div_ceil(block)
        .saturating_add(CHECKPOINT_DIGEST_BYTES.div_ceil(block))
        .saturating_add(4)
        .saturating_mul(block)
}

#[cfg(test)]
#[test]
fn checkpoint_reservation_rounds_files_and_includes_metadata() {
    let minimum = 64 * 1024;
    assert_eq!(allocation_block_size(4096, 1024 * 1024), 4096);
    assert_eq!(allocation_block_size(0, 4096), 4096);
    assert_eq!(checkpoint_allocation(minimum, 4096), 6 * minimum);
    assert_eq!(checkpoint_allocation(minimum + 1, 4096), 7 * minimum);
    assert_eq!(
        checkpoint_allocation(minimum + 1, 2 * minimum),
        12 * minimum
    );
    assert_eq!(checkpoint_allocation(u64::MAX, 4096), u64::MAX);
}

fn discard_pending_candidates(directory: &Path) -> std::result::Result<(), String> {
    let io = |error| format!("Listing direct Task candidate recovery state: {error}");
    for entry in fs::read_dir(directory).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("candidate-")?.strip_suffix(".pending"))
            .is_some_and(|epoch| epoch.parse::<u64>().is_ok())
        {
            remove_checkpoint(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_checkpoint(path: &Path) -> std::result::Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Removing direct Task candidate recovery state: {error}"
        )),
    }
}

fn remove_candidate_state(
    directory: &Path,
    origin: &WorkerPresence,
) -> std::result::Result<(), String> {
    remove_checkpoint(&staged_candidate(directory, origin))?;
    remove_checkpoint(&compute_state(directory, origin))
}

fn checkpoint_digest(checkpoint: &Path) -> std::result::Result<Vec<u8>, String> {
    af_store::local_fs::read_bounded(&checkpoint.join("digest"), CHECKPOINT_DIGEST_BYTES)
        .map_err(|error| format!("Reading the direct Task candidate checksum: {error}"))
}

fn check_candidate_digest(
    checkpoint: &Path,
    expected: Option<&str>,
    call_error: impl Fn(Failure) -> String,
) -> std::result::Result<(), String> {
    let digest =
        artifacts::local_direct_digest(&checkpoint.join("bundle.json")).map_err(&call_error)?;
    if checkpoint_digest(checkpoint)? != digest.as_bytes()
        || expected.is_some_and(|value| value != digest)
    {
        return Err(call_error(Failure::IdentityMismatch));
    }
    Ok(())
}

fn publish_candidate(
    profile: &Profile,
    record: &Confirmation,
    presence: &WorkerPresence,
    origin: &WorkerPresence,
    directory: &Path,
    snapshot: &str,
) -> std::result::Result<(), String> {
    let context = &record.placement.context;
    let task = &record.task_id;
    let checkpoint = staged_candidate(directory, origin);
    let digest = checkpoint_digest(&checkpoint)?;
    Client::with(profile, None, |client| {
        if let Some(binding) = &record.parent {
            client.check_scenario_child(binding)?;
        }
        artifacts::publish_direct_with(
            context,
            profile,
            client,
            &version(record, "candidate"),
            &checkpoint.join("bundle.json"),
            |package| {
                if package.content_id.as_bytes() != digest {
                    return Err(Failure::IdentityMismatch);
                }
                client.candidate_publication(
                    task,
                    presence,
                    &Candidate {
                        compute: origin.clone(),
                        package: package.clone(),
                        snapshot: snapshot.to_owned(),
                    },
                )
            },
        )
    })
    .map_err(|failure| diagnostic(context, failure))?;
    remove_candidate_state(directory, origin)?;
    #[cfg(debug_assertions)]
    crate::task_commands::runs::observation_barrier("cluster-candidate-published")?;
    Client::with(profile, None, |client| {
        client.reconcile_direct_candidate(task)
    })
    .map_err(|failure| diagnostic(context, failure))
}

pub(super) fn run(
    context: &str,
    task: &str,
    worker: &str,
    epoch: u64,
    expected_candidate: Option<&str>,
) -> std::result::Result<i32, String> {
    use crate::task_commands::cluster_execution::{
        Identity, execute_stage, read_candidate, read_gate,
    };

    crate::umask_guard::ensure_non_group_writable_umask()?;
    let profile = profile(context)?;
    let call_error = |failure| diagnostic(context, failure);
    crate::storage::ensure_worker_disk_floor()?;
    let (presence, mut status) = Client::with(&profile, None, |client| {
        let presence = client.registered_direct_worker(worker, epoch)?;
        let status = client
            .confirmed_task(task)?
            .ok_or(Failure::MissingDispatch)?;
        if !status.record.eligible_worker(&presence) {
            return Err(Failure::Unauthorized);
        }
        Ok((presence, status))
    })
    .map_err(call_error)?;
    let binding = status.record.parent.clone();
    let fence = || {
        if let Some(binding) = &binding {
            Client::with(&profile, None, |client| {
                client.check_scenario_child(binding)
            })
            .map_err(call_error)?;
        }
        Ok(())
    };
    fence()?;
    let mut storage_producer = if presence.capability == Capability::Compute {
        crate::storage::hold_storage_producer()?
    } else {
        None
    };
    let worker_state = (presence.capability == Capability::Compute)
        .then(|| worker_state(&profile, &status.record, &presence))
        .transpose()?;
    if worker_state.is_some() {
        // A worker may have completed its claim while this invocation obtained the lock.
        status = Client::with(&profile, None, |client| {
            client.registered_direct_worker(worker, epoch)?;
            client.confirmed_task(task)?.ok_or(Failure::MissingDispatch)
        })
        .map_err(call_error)?;
    }
    // A previous process may have lost the publication reply after the replica transaction.
    if let Some((directory, _lock)) = &worker_state
        && let Some(candidate) = status
            .execution
            .as_ref()
            .and_then(|run| run.stage.candidate())
        && presence.can_recover_candidate(&candidate.compute)
    {
        remove_candidate_state(directory, &candidate.compute)?;
    }
    if let Some(Stage::Publishing { candidate }) = status.execution.as_ref().map(|run| &run.stage) {
        if expected_candidate.is_some_and(|digest| digest != candidate.package.content_id) {
            return Err(call_error(Failure::IdentityMismatch));
        }
        status = Client::with(&profile, None, |client| {
            client.reconcile_direct_candidate(task)?;
            client.confirmed_task(task)?.ok_or(Failure::MissingDispatch)
        })
        .map_err(call_error)?;
    }
    if status.answer.as_ref().is_some() && presence.capability == Capability::Compute {
        if expected_candidate.is_some_and(|digest| {
            status
                .execution
                .as_ref()
                .and_then(|run| run.stage.candidate())
                .is_none_or(|candidate| digest != candidate.package.content_id)
        }) {
            return Err(call_error(Failure::IdentityMismatch));
        }
        return finish(context, &profile, task, &presence, status, &fence);
    }
    let record = status.record;
    let run = status.execution.ok_or("Task has no durable dispatch")?;
    let (candidate, resuming) = match (&run.stage, presence.capability) {
        (Stage::ComputeQueued, Capability::Compute) => (None, false),
        (Stage::Computing { compute }, Capability::Compute)
            if presence.can_recover_candidate(compute) =>
        {
            let directory = &worker_state.as_ref().expect("compute worker state").0;
            let path = staged_candidate(directory, compute);
            let scratch = af_sandbox::attempt_directory().map_err(|error| error.to_string())?;
            let binding = Binding::Candidate {
                input: run.input.clone(),
                compute: compute.clone(),
            };
            let checkpoint_exists = path.try_exists().map_err(|error| error.to_string())?;
            let (cas, store) = if checkpoint_exists {
                let package = path.join("bundle.json");
                check_candidate_digest(&path, expected_candidate, call_error)?;
                bundle::unpack(&package, &scratch.path().join("candidate"), task, &binding)?
            } else {
                let state = compute_state(directory, compute);
                let events = state.join("events.sqlite");
                if !events.try_exists().map_err(|error| error.to_string())? {
                    return Err(call_error(Failure::AlreadyAssigned));
                }
                let cas = crate::providers::open_existing_task_cas(state.join("cas"))
                    .map_err(|error| error.to_string())?;
                let store = af_store::EventStore::open_read_only(events)
                    .map_err(|error| error.to_string())?;
                (cas, store)
            };
            let input = Client::with(&profile, None, |client| {
                artifacts::read_direct(context, &profile, client, &run.input, |path| {
                    bundle::unpack(path, &scratch.path().join("input"), task, &Binding::Input)
                })
            })
            .map_err(call_error)??;
            bundle::check_extension(task, &input.1, &store)?;
            let identity = Identity {
                task,
                owner: &record.owner,
                plan: &record.plan_id,
                revision: &record.task_revision_id,
            };
            let snapshot = read_candidate(&cas, &store, &identity)?;
            if !checkpoint_exists {
                let bytes = bundle::candidate_bytes(&cas, &store, task, binding)?;
                preserve_candidate(directory, compute, &bytes, &mut storage_producer)?;
                check_candidate_digest(&path, expected_candidate, call_error)?;
            }
            drop((cas, store));
            publish_candidate(&profile, &record, &presence, compute, directory, &snapshot)?;
            println!("Task {task} · gate_queued · worker {worker} · epoch {epoch}");
            return Ok(0);
        }
        (Stage::GateQueued { candidate }, Capability::Build) => (Some(candidate), false),
        (Stage::Building { candidate, builder }, Capability::Build) if builder == &presence => {
            (Some(candidate), true)
        }
        _ => return Err(diagnostic(context, Failure::AlreadyAssigned)),
    };
    if expected_candidate
        .is_some_and(|expected| candidate.is_none_or(|value| value.package.content_id != expected))
    {
        return Err(call_error(Failure::IdentityMismatch));
    }
    let scratch = af_sandbox::attempt_directory().map_err(|error| error.to_string())?;
    let state = if let Some((directory, _lock)) = &worker_state {
        let state = compute_state(directory, &presence);
        // The queued stage has never admitted compute under this assignment. A failed
        // input restore can be discarded before trying the claim again.
        remove_checkpoint(&state)?;
        af_store::local_fs::create_private_dir_all(&state).map_err(|error| error.to_string())?;
        state
    } else {
        scratch.path().join("state")
    };
    let repo = scratch.path().join("repo");
    std::fs::create_dir(&repo).map_err(|error| error.to_string())?;
    let identity = Identity {
        task,
        owner: &record.owner,
        plan: &record.plan_id,
        revision: &record.task_revision_id,
    };
    if resuming {
        let candidate = candidate.ok_or("The assigned Gate has no candidate")?;
        let binding = Binding::Gate {
            candidate: candidate.clone(),
            builder: presence.clone(),
        };
        let (package, (cas, store)) = Client::with(&profile, None, |client| {
            let package =
                artifacts::direct_object(context, &profile, client, &version(&record, "gate"))?;
            let restored = artifacts::read_direct(context, &profile, client, &package, |path| {
                bundle::unpack(path, &state, task, &binding)
            })?;
            Ok((package, restored))
        })
        .map_err(call_error)
        .and_then(|(package, restored)| Ok((package, restored?)))?;
        let (receipt, passed) = read_gate(&cas, &store, &identity, &candidate.snapshot)?;
        let result = GateResult {
            candidate: candidate.clone(),
            builder: presence.clone(),
            package,
            receipt,
            passed,
        };
        Client::with(&profile, None, |client| {
            client.accept_direct_gate(task, &presence, &result)
        })
        .map_err(call_error)?;
        println!("Task {task} · awaiting_decision · worker {worker} · epoch {epoch}");
        return Ok(0);
    }
    let object = candidate.map_or(&run.input, |value| &value.package);
    let binding = candidate.map_or(Binding::Input, |value| Binding::Candidate {
        input: run.input.clone(),
        compute: value.compute.clone(),
    });
    let claimed = (|| -> std::result::Result<_, String> {
        let (cas, store) = match Client::with(&profile, None, |client| {
            artifacts::read_direct(context, &profile, client, object, |path| {
                bundle::unpack(path, &state, task, &binding)
            })
        }) {
            Ok(bundle) => bundle?,
            Err(failure @ Failure::UnreadableBytes) => {
                Client::with(&profile, None, |client| {
                    client.note_direct_unreadable(task, &presence, &run)
                })
                .map_err(call_error)?;
                return Err(call_error(failure));
            }
            Err(failure) => return Err(call_error(failure)),
        };
        identity.checked(&cas, &store)?;
        if worker_state.is_some() {
            sync_worker_directories(&state, &crate::config::state_home()?)
                .map_err(|error| format!("Saving the direct Task compute directory: {error}"))?;
        }
        Client::with(&profile, None, |client| {
            client.claim_direct(task, &presence, &run)
        })
        .map_err(call_error)?;
        Ok((cas, store))
    })();
    if claimed.is_err() && worker_state.is_some() {
        // No native work has started, including when another worker won the claim.
        remove_checkpoint(&state)?;
    }
    let (cas, mut store) = claimed?;
    let handoff = execute_stage(
        &cas,
        &mut store,
        &state,
        &repo,
        &identity,
        candidate.map(|value| value.snapshot.as_str()),
        &fence,
    )?;
    let phase = if let Some(candidate) = candidate {
        let file = bundle::pack(
            &cas,
            &store,
            task,
            None,
            Binding::Gate {
                candidate: candidate.clone(),
                builder: presence.clone(),
            },
        )?;
        let (receipt, passed) = handoff.receipt.ok_or("Missing native Gate receipt")?;
        let package = Client::with(&profile, None, |client| {
            publish(
                context,
                &profile,
                client,
                &record,
                "gate",
                &file.path(),
                None,
            )
        })
        .map_err(call_error)?;
        let result = GateResult {
            candidate: candidate.clone(),
            builder: presence.clone(),
            package,
            receipt,
            passed,
        };
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("cluster-before-gate-acceptance")?;
        Client::with(&profile, None, |client| {
            client.accept_direct_gate(task, &presence, &result)
        })
        .map_err(call_error)?;
        "awaiting_decision"
    } else {
        let directory = &worker_state.as_ref().expect("compute worker state").0;
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("cluster-before-candidate-pack")?;
        let bytes = bundle::candidate_bytes(
            &cas,
            &store,
            task,
            Binding::Candidate {
                input: run.input,
                compute: presence.clone(),
            },
        )?;
        preserve_candidate(directory, &presence, &bytes, &mut storage_producer)?;
        drop(bytes);
        drop((cas, store));
        #[cfg(debug_assertions)]
        crate::task_commands::runs::observation_barrier("cluster-before-candidate-staging")?;
        publish_candidate(
            &profile,
            &record,
            &presence,
            &presence,
            directory,
            &handoff.snapshot,
        )?;
        "gate_queued"
    };
    println!("Task {task} · {phase} · worker {worker} · epoch {epoch}");
    Ok(0)
}

fn finish(
    context: &str,
    profile: &Profile,
    task: &str,
    presence: &WorkerPresence,
    status: super::Status,
    fence: af_runtime::task::EffectFence<'_>,
) -> std::result::Result<i32, String> {
    use crate::task_commands::cluster_execution::{
        Identity, finish_task, read_completion, read_gate,
    };

    let call_error = |failure| diagnostic(context, failure);
    let run = status.execution.ok_or("Task has no durable dispatch")?;
    let (gate, previous) = match run.stage {
        Stage::AwaitingDecision { result } => (result, None),
        Stage::Finishing {
            result,
            assignment,
            provider_started,
            completion_package,
            ..
        } => (
            result,
            Some((assignment, provider_started, completion_package)),
        ),
        _ => return Err(call_error(Failure::AlreadyAssigned)),
    };
    let answer = status.answer.ok_or("Task has no authorized Decision")?;
    let record = status.record;
    let identity = Identity {
        task,
        owner: &record.owner,
        plan: &record.plan_id,
        revision: &record.task_revision_id,
    };
    let choice = match answer.choice {
        Choice::Accept => af_contracts::task::gate_decision::GateChoice::Accept,
        Choice::Reject => af_contracts::task::gate_decision::GateChoice::Reject,
    };
    let scratch = af_sandbox::attempt_directory().map_err(|error| error.to_string())?;
    let state = scratch.path().join("state");
    let gate_binding = Binding::Gate {
        candidate: gate.candidate.clone(),
        builder: gate.builder.clone(),
    };
    let (gate_cas, mut gate_store) = Client::with(profile, None, |client| {
        artifacts::read_direct(context, profile, client, &gate.package, |path| {
            bundle::unpack(path, &state, task, &gate_binding)
        })
    })
    .map_err(call_error)??;
    let (receipt, passed) = read_gate(&gate_cas, &gate_store, &identity, &gate.candidate.snapshot)?;
    if passed != gate.passed || receipt != gate.receipt || receipt != answer.result {
        return Err(call_error(Failure::IdentityMismatch));
    }
    let completion_binding = |assignment: &FinishAssignment| Binding::Completion {
        gate: Box::new(gate.clone()),
        answer: answer.clone(),
        assignment: assignment.clone(),
    };
    let (assignment, package, (result_id, report_id, accepted)) =
        if let Some((assignment, _, Some(package))) = previous {
            let (cas, store) = Client::with(profile, None, |client| {
                artifacts::read_direct(context, profile, client, &package, |path| {
                    bundle::unpack(
                        path,
                        &scratch.path().join("restored"),
                        task,
                        &completion_binding(&assignment),
                    )
                })
            })
            .map_err(call_error)??;
            bundle::check_extension(task, &gate_store, &store)?;
            let result = read_completion(&cas, &store, &identity, choice, &receipt)?;
            (assignment, package, result)
        } else {
            if previous.as_ref().is_some_and(|(_, started, _)| *started) {
                return Err(call_error(Failure::ProviderReconciliationRequired));
            }
            let repo = scratch.path().join("repo");
            std::fs::create_dir(&repo).map_err(|error| error.to_string())?;
            let assignment = Client::with(profile, None, |client| {
                client.claim_direct_finish(
                    task,
                    presence,
                    &gate,
                    &answer,
                    previous.as_ref().map(|(assignment, _, _)| assignment),
                )
            })
            .map_err(call_error)?;
            let published = (|| {
                #[cfg(debug_assertions)]
                crate::task_commands::runs::observation_barrier("cluster-finishing-claimed")?;
                let before_provider = |first| {
                    Client::with(profile, None, |client| {
                        if first {
                            client.mark_direct_provider_started(task, &assignment)
                        } else {
                            client.check_direct_provider_active(task, &assignment)
                        }
                    })
                    .map_err(call_error)
                };
                finish_task(
                    &gate_cas,
                    &mut gate_store,
                    &state,
                    &repo,
                    &identity,
                    (&receipt, choice),
                    (
                        af_runtime::task::DirectTaskStage::Finish(&before_provider),
                        fence,
                    ),
                )?;
                fence()?;
                let result = read_completion(&gate_cas, &gate_store, &identity, choice, &receipt)?;
                let file = bundle::pack(
                    &gate_cas,
                    &gate_store,
                    task,
                    None,
                    completion_binding(&assignment),
                )?;
                #[cfg(debug_assertions)]
                crate::task_commands::runs::observation_barrier(
                    "cluster-before-completion-publication",
                )?;
                let package = Client::with(profile, None, |client| {
                    artifacts::publish_direct_with(
                        context,
                        profile,
                        client,
                        &completion_version(&record, &assignment),
                        &file.path(),
                        |package| client.completion_publication(task, &assignment, package),
                    )
                })
                .map_err(call_error)?;
                #[cfg(debug_assertions)]
                crate::task_commands::runs::observation_barrier("cluster-completion-published")?;
                Ok::<_, String>((package, result))
            })();
            if published.is_err() {
                // A lost epoch or an already committed package seals this assignment
                // independently. Keep the original diagnostic if this observation races it.
                let _ = Client::with(profile, None, |client| {
                    client.note_direct_finish_interrupted(task, &assignment)
                });
            }
            let (package, result) = published?;
            (assignment, package, result)
        };
    let completion = Completion {
        assignment,
        package,
        result_id,
        report_id,
        accepted,
    };
    Client::with(profile, None, |client| {
        client.finish_direct(task, presence, &gate, &answer, &completion)
    })
    .map_err(call_error)?;
    let phase = if answer.choice == Choice::Reject {
        "rejected"
    } else if accepted {
        "completed"
    } else {
        "failed"
    };
    println!(
        "Task {task} · {phase} · worker {} · epoch {}",
        presence.worker, presence.epoch
    );
    Ok(0)
}

impl super::Status {
    pub(in crate::cluster) fn scenario_outcome(
        &self,
        profile: &Profile,
    ) -> std::result::Result<
        Option<crate::task_commands::cluster_execution::ScenarioCompletion>,
        String,
    > {
        use crate::task_commands::cluster_execution::{Identity, scenario_outcome};
        use af_contracts::task::gate_decision::GateChoice;

        let Some(Stage::Finished { result, completion }) =
            self.execution.as_ref().map(|run| &run.stage)
        else {
            return Ok(None);
        };
        let answer = self
            .answer
            .as_ref()
            .ok_or("Direct completion lacks the cluster Decision")?;
        let choice = match answer.choice {
            Choice::Accept => GateChoice::Accept,
            Choice::Reject => GateChoice::Reject,
        };
        let record = &self.record;
        let context = &record.placement.context;
        let binding = Binding::Completion {
            gate: Box::new(result.clone()),
            answer: answer.clone(),
            assignment: completion.assignment.clone(),
        };
        let scratch = af_sandbox::attempt_directory().map_err(|error| error.to_string())?;
        let state = scratch.path().join("state");
        let (cas, store) = Client::with(profile, None, |client| {
            artifacts::read_direct(context, profile, client, &completion.package, |path| {
                bundle::unpack(path, &state, &record.task_id, &binding)
            })
        })
        .map_err(|failure| diagnostic(context, failure))??;
        let identity = Identity {
            task: &record.task_id,
            owner: &record.owner,
            plan: &record.plan_id,
            revision: &record.task_revision_id,
        };
        scenario_outcome(
            state,
            cas,
            store,
            &identity,
            (
                &completion.result_id,
                &completion.report_id,
                completion.accepted,
            ),
            choice,
            &result.receipt,
        )
        .map(Some)
    }
}
