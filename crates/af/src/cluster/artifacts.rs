//! The artifact data plane is opt-in. A namespace's metadata and endpoint credentials are
//! selected by machine-local configuration, never by an artifact digest or request body.

mod native;
mod replica;
pub(super) mod transport;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use af_store::canonical::blob_content_id_reader_with_buffer;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::etcd::{Client, ReadPin};
use super::profile::{Profile, id, input, label};
use super::transitions::{Action, Operation};
use super::{ConnectionArgs, Failure, Result};
use transport::Endpoint;

const MAX_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_VERSIONS: usize = 128;
pub(super) const READ_SLOTS: usize = 8;
const BUFFER: usize = 64 * 1024;
const FORMAT: &str = "af/cluster-artifacts@5";

pub(crate) use native::{
    NodeInputs, TaskInput, TaskInputs, load_task_inputs, prepare_task_input, select_context,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Object {
    cluster: String,
    generation: String,
    namespace: String,
    pub(super) version: String,
    pub(super) content_id: String,
    length: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AdmissionKind {
    Work,
    Gate,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArtifactInput {
    pub kind: AdmissionKind,
    pub object: Object,
    pub target: native::TaskTarget,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum MacAssignmentVersion {
    #[serde(rename = "af/cluster-mac-assignment@1")]
    V1,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MacAssignment {
    schema: MacAssignmentVersion,
    pub assignment: String,
    pub task_id: String,
    pub epoch: u64,
    pub worker: crate::fleet::MacWorker,
    pub input: ArtifactInput,
}

impl MacAssignment {
    pub fn validate(&self, profile: &Profile, assignment: &str) -> Result<()> {
        if self.assignment != assignment
            || !label(assignment)
            || !af_contracts::task::is_name(&self.task_id)
            || !(1..=af_contracts::json::SAFE_INTEGER_MAX as u64).contains(&self.epoch)
            || !self.worker.valid()
            || !self.input.target.valid()
            || !self
                .input
                .object
                .matches(profile, &self.input.object.version)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }
}

/// Only the replica read path can construct this authority, while its read pin is held.
pub(super) struct VerifiedInput<'a> {
    binding: ArtifactInput,
    task_id: &'a str,
    record: &'a Record,
    topology: &'a Topology,
    pin: &'a ReadPin,
}

impl VerifiedInput<'_> {
    pub fn task_id(&self) -> &str {
        self.task_id
    }

    pub(super) fn binding(&self) -> &ArtifactInput {
        &self.binding
    }

    pub(super) fn checks(&self, client: &Client<'_>) -> Result<Vec<Value>> {
        client.check_artifact_admission(self.topology, self.record, self.pin)
    }
}

impl Object {
    fn valid(&self) -> bool {
        id(&self.cluster)
            && label(&self.generation)
            && label(&self.namespace)
            && label(&self.version)
            && digest(&self.content_id)
            && self.length <= MAX_BYTES
    }

    pub(super) fn matches(&self, profile: &Profile, version: &str) -> bool {
        self.valid()
            && self.cluster == profile.cluster_id
            && self.generation == profile.generation
            && self.namespace == profile.namespace
            && self.version == version
    }
}

fn digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn raw_id(file: &mut File, max: u64) -> Result<(String, u64)> {
    use std::io::{Read, Seek};
    file.rewind().map_err(|_| Failure::InvalidInput)?;
    let result =
        blob_content_id_reader_with_buffer((&mut *file).take(max + 1), &mut vec![0; BUFFER])
            .map_err(|_| Failure::InvalidInput)?;
    file.rewind().map_err(|_| Failure::InvalidInput)?;
    if result.1 > max {
        return Err(Failure::BoundsExceeded);
    }
    Ok(result)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Version {
    #[serde(rename = "af/cluster-artifact-version@1")]
    V1,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    schema: Version,
    pub(super) object: Object,
    pub(super) state: State,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum State {
    Staging,
    Committed { receipts: BTreeMap<String, String> },
    Retired,
    Deleting,
    Deleted,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Topology {
    schema: TopologyVersion,
    authority_key: String,
    replicas: BTreeMap<String, Endpoint>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum TopologyVersion {
    #[serde(rename = "af/cluster-artifact-topology@1")]
    V1,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grants {
    schema: GrantsVersion,
    read_key: Option<PathBuf>,
    write_key: Option<PathBuf>,
    gc_key: Option<PathBuf>,
}

#[derive(Deserialize)]
enum GrantsVersion {
    #[serde(rename = "af/cluster-artifact-grants@1")]
    V1,
}

impl Topology {
    pub(super) fn load(context: &str, profile: &Profile) -> Result<Option<Self>> {
        let path = config_file(context, "replicas")?;
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Failure::InvalidInput),
            Ok(_) => {}
        }
        let topology: Self = input(&path, 32 * 1024)?;
        topology.validate(profile)?;
        Ok(Some(topology))
    }

    fn validate(&self, profile: &Profile) -> Result<()> {
        self.validate_pins(profile)?;
        for endpoint in self.replicas.values() {
            endpoint.verify_placement(profile, &self.authority_key)?;
        }
        Ok(())
    }

    fn validate_pins(&self, profile: &Profile) -> Result<()> {
        let mut hosts = BTreeSet::new();
        let mut domains = BTreeSet::new();
        let mut disks = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        let mut keys = BTreeSet::new();
        if self.replicas.len() != 3
            || !transport::public_key(&self.authority_key)
            || !keys.insert(&self.authority_key)
            || self.replicas.iter().any(|(name, endpoint)| {
                let placement = &endpoint.placement;
                !endpoint.valid()
                    || !profile.voters.get(name).is_some_and(|voter| {
                        placement.replica == *name
                            && placement.host == voter.physical_host
                            && placement.domain == voter.failure_domain
                    })
                    || !hosts.insert(&placement.host)
                    || !domains.insert(&placement.domain)
                    || !disks.insert(&placement.backing_uuid)
                    || !endpoints.insert((endpoint.host.to_ascii_lowercase(), endpoint.port))
                    || !keys.insert(&endpoint.host_key)
                    || !keys.insert(&endpoint.signing_key)
            })
        {
            return Err(Failure::IdentityMismatch);
        }
        Ok(())
    }

    pub(super) fn validate_receipts(
        &self,
        object: &Object,
        receipts: &BTreeMap<String, String>,
    ) -> Result<()> {
        if !(2..=3).contains(&receipts.len()) {
            return Err(Failure::InvalidResponse);
        }
        for (replica, signature) in receipts {
            self.replicas
                .get(replica)
                .ok_or(Failure::IdentityMismatch)?
                .verify(object, signature)?;
        }
        Ok(())
    }
}

fn config_file(context: &str, suffix: &str) -> Result<PathBuf> {
    if !label(context) {
        return Err(Failure::InvalidInput);
    }
    Ok(crate::config::config_home()
        .map_err(|_| Failure::InvalidInput)?
        .join("af/clusters")
        .join(format!("{context}.{suffix}.json")))
}

impl Grants {
    fn load(context: &str) -> Result<Self> {
        let grants: Self = input(&config_file(context, "artifact-grants")?, 8192)
            .map_err(|_| Failure::Unauthorized)?;
        let GrantsVersion::V1 = grants.schema;
        Ok(grants)
    }
}

#[derive(Debug, Args)]
pub(crate) struct ArtifactArgs {
    #[command(flatten)]
    connection: ConnectionArgs,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Publish raw bytes under a caller-reserved immutable version
    Publish {
        /// Immutable version label reserved for these bytes
        version: String,
        /// Local file containing the raw bytes to publish
        source: PathBuf,
    },
    /// Materialize a committed version as independently verified raw bytes
    Fetch {
        /// Committed version label to fetch
        version: String,
        /// Local path for the verified raw bytes
        destination: PathBuf,
    },
    /// Claim a recorded Task command Worker with its declared artifact input
    AdmitWork(AdmissionArgs),
    /// Claim a recorded Task Gate with its declared artifact input
    AdmitGate(AdmissionArgs),
    /// Bind a placed Task node to its Mac assignment using the dispatcher grant
    #[command(
        override_usage = "af cluster artifacts --context <CONTEXT> bind-assignment [OPTIONS]\n       --task <TASK> --node <NODE> --authority-token-file <FILE>"
    )]
    BindAssignment {
        #[command(flatten)]
        task: TaskArgs,
        /// Absolute path to the dispatcher etcd token file
        #[arg(long, value_name = "FILE")]
        authority_token_file: PathBuf,
    },
    /// Copy an exact committed version from a verified survivor
    Repair {
        /// Committed version label to repair
        version: String,
    },
    /// Drop the committed reference, allowing collection after all existing reads expire
    Release {
        /// Committed version label to release
        version: String,
    },
    /// Finish deletion of a retired version or an expired staging root
    Collect {
        /// Retired or expired staging version label to collect
        version: String,
    },
}

#[derive(Debug, Args)]
struct AdmissionArgs {
    /// Committed version required by this dispatch
    version: String,
    /// New local path for the verified bytes the executor will consume
    destination: PathBuf,
    /// Metadata claim request JSON for this assignment
    #[arg(long, value_name = "FILE")]
    request: PathBuf,
    #[command(flatten)]
    task: TaskArgs,
}

#[derive(Debug, Args)]
struct TaskArgs {
    /// Task ID in the selected Task Store
    #[arg(long)]
    task: String,
    /// Qualified Work or Gate node in the recorded plan
    #[arg(long)]
    node: String,
    /// Repository whose Task Store is selected
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// Explicit Task Store outside the repository
    #[arg(long)]
    state: Option<PathBuf>,
}

struct Target<'a> {
    task_id: &'a str,
    node: native::TaskTarget,
}

pub(crate) use replica::{ServeArgs, serve};

pub(super) fn emit(context: &str, command: &str, outcome: Result<Value>) -> i32 {
    let (value, exit) = match outcome {
        Ok(value) => (json!({"ok": true, "value": value}), 0),
        Err(error) => {
            let action = match error {
                Failure::Unauthorized => {
                    "provision the namespace's local credentials and operation grants"
                }
                Failure::IdentityMismatch => {
                    "verify endpoint pins, provider disks and independent physical hosts"
                }
                Failure::Unavailable => {
                    "restore access to the pinned endpoints and metadata quorum"
                }
                Failure::MissingReplicaQuorum => {
                    "restore at least two independently placed and writable replicas"
                }
                Failure::UnreadableBytes => {
                    "restore an intact replica or recover the version from verified backup"
                }
                Failure::Conflict => {
                    "check the version lifecycle and outstanding staging or read leases"
                }
                Failure::Ambiguous if matches!(command, "admit-work" | "admit-gate") => {
                    "retry the exact operation and version with a fresh destination"
                }
                Failure::Ambiguous => {
                    "retry the exact version and bytes to reconcile the original write"
                }
                Failure::BoundsExceeded => "check object length and the namespace version limit",
                Failure::CapacityExhausted | Failure::BudgetExhausted => {
                    "check the namespace's remaining capacity and the requested budget"
                }
                Failure::StaleEpoch => "reconcile the worker's current epoch",
                Failure::RetryMismatch => {
                    "reconcile the original request or choose a new operation ID"
                }
                Failure::AlreadyAssigned | Failure::MissingDispatch => {
                    "reconcile the assignment and its pending dispatch"
                }
                Failure::NotAttached => {
                    "apply the exact cluster plan and verify the version is committed"
                }
                Failure::InvalidResponse => {
                    "verify metadata and fetch the bytes from an intact replica"
                }
                _ => "inspect the pinned configuration and request",
            };
            (json!({"ok": false, "error": error, "action": action}), 1)
        }
    };
    println!(
        "{}",
        json!({"schema": FORMAT, "context": context, "command": command, "outcome": value})
    );
    exit
}

pub(crate) fn run(args: ArtifactArgs) -> i32 {
    let (name, version): (&str, Option<&str>) = match &args.command {
        Command::Publish { version, .. } => ("publish", Some(version)),
        Command::Fetch { version, .. } => ("fetch", Some(version)),
        Command::AdmitWork(args) => ("admit-work", Some(&args.version)),
        Command::AdmitGate(args) => ("admit-gate", Some(&args.version)),
        Command::Repair { version } => ("repair", Some(version)),
        Command::Release { version } => ("release", Some(version)),
        Command::Collect { version } => ("collect", Some(version)),
        Command::BindAssignment { .. } => ("bind-assignment", None),
    };
    let context = &args.connection.context;
    emit(
        context,
        name,
        (|| {
            if version.is_some_and(|version| !label(version)) {
                return Err(Failure::InvalidInput);
            }
            let profile = Profile::load(context)?;
            let topology = Topology::load(context, &profile)?.ok_or(Failure::NotAttached)?;
            let grants = Grants::load(context)?;
            require_metadata_credentials(&profile)?;
            Client::with(&profile, args.connection.voter.as_deref(), |client| {
                let catalog = Catalog {
                    profile: &profile,
                    topology: &topology,
                    client,
                };
                match &args.command {
                    Command::Publish { version, source } => catalog.publish(
                        version,
                        source,
                        grants.write_key.as_deref().ok_or(Failure::Unauthorized)?,
                    ),
                    Command::Fetch {
                        version,
                        destination,
                    } => {
                        let record = catalog.resolve(version)?;
                        let bytes = catalog.fetch(
                            &record,
                            grants.read_key.as_deref().ok_or(Failure::Unauthorized)?,
                            Some(destination_parent(destination)),
                        )?;
                        bytes
                            .persist_noclobber(destination)
                            .map_err(|_| Failure::InvalidInput)?;
                        Ok(json!({"object": record.object}))
                    }
                    Command::AdmitWork(admission) | Command::AdmitGate(admission) => catalog.admit(
                        context,
                        admission,
                        if matches!(args.command, Command::AdmitWork(_)) {
                            AdmissionKind::Work
                        } else {
                            AdmissionKind::Gate
                        },
                        grants.read_key.as_deref().ok_or(Failure::Unauthorized)?,
                    ),
                    Command::BindAssignment {
                        task,
                        authority_token_file,
                    } => catalog.bind_assignment(context, task, authority_token_file),
                    Command::Repair { version } => {
                        let record = catalog.resolve(version)?;
                        let bytes = catalog.fetch(
                            &record,
                            grants.read_key.as_deref().ok_or(Failure::Unauthorized)?,
                            None,
                        )?;
                        catalog.commit(
                            &record,
                            bytes.path(),
                            grants.write_key.as_deref().ok_or(Failure::Unauthorized)?,
                            |_| Ok((vec![], vec![])),
                        )
                    }
                    Command::Release { version } => {
                        let key = grants.gc_key.as_deref().ok_or(Failure::Unauthorized)?;
                        catalog.authorize_gc(key)?;
                        let record = client.retire_artifact(&topology, version)?;
                        Ok(catalog.describe(&record))
                    }
                    Command::Collect { version } => catalog.collect(
                        version,
                        grants.gc_key.as_deref().ok_or(Failure::Unauthorized)?,
                    ),
                }
            })
        })(),
    )
}

fn destination_parent(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn open_path(path: &Path, no_symlink: bool) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if no_symlink {
        flags |= OFlags::NOFOLLOW;
    }
    Ok(File::from(open(path, flags, Mode::empty())?))
}

fn open_regular(path: &Path) -> Result<File> {
    let file = open_path(path, false).map_err(|_| Failure::InvalidInput)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::InvalidInput);
    }
    Ok(file)
}

struct Catalog<'a> {
    profile: &'a Profile,
    topology: &'a Topology,
    client: &'a Client<'a>,
}

impl Catalog<'_> {
    fn admit(
        &self,
        context: &str,
        args: &AdmissionArgs,
        kind: AdmissionKind,
        key: &Path,
    ) -> Result<Value> {
        let operation = self.admission_request(&args.request)?;
        let (declared, target, placement) = native::claim_target(context, args, kind, &operation)?;
        match args.destination.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(Failure::InvalidInput),
        }
        let (receipt, bytes) = self.admitted_input(
            &declared,
            &operation,
            target,
            key,
            Some(destination_parent(&args.destination)),
            placement.as_ref(),
        )?;
        bytes
            .persist_noclobber(&args.destination)
            .map_err(|_| Failure::Ambiguous)?;
        Ok(receipt)
    }

    fn bind_assignment(&self, context: &str, args: &TaskArgs, token: &Path) -> Result<Value> {
        let (declared, target, placement) = native::recorded_target(args)?;
        let placement = placement.ok_or(Failure::Unauthorized)?;
        placement
            .require_claim_binding(context, &declared.worker)
            .map_err(|_| Failure::Unauthorized)?;
        if declared.context != context
            || !declared
                .object
                .matches(self.profile, &declared.object.version)
        {
            return Err(Failure::IdentityMismatch);
        }
        let record = self.resolve(&declared.object.version)?;
        if record.object != declared.object {
            return Err(Failure::IdentityMismatch);
        }
        let binding = MacAssignment {
            schema: MacAssignmentVersion::V1,
            assignment: declared.assignment,
            task_id: args.task.clone(),
            epoch: declared.epoch,
            worker: placement.worker().clone(),
            input: ArtifactInput {
                kind: declared.kind,
                object: declared.object,
                target: target.node,
            },
        };
        self.client
            .bind_mac_assignment(&binding, placement.controller(), token)
    }

    fn admission_request(&self, request: &Path) -> Result<Operation> {
        let operation: Operation = input(request, 4096)?;
        operation.validate()?;
        if operation.generation != self.profile.generation {
            return Err(Failure::IdentityMismatch);
        }
        Ok(operation)
    }

    fn admitted_input(
        &self,
        declared: &native::TaskInput,
        operation: &Operation,
        target: Target<'_>,
        key: &Path,
        parent: Option<&Path>,
        placement: Option<&super::placement::Captured>,
    ) -> Result<(Value, tempfile::NamedTempFile)> {
        let assignment = operation.assignment().ok_or(Failure::InvalidInput)?;
        if !declared
            .object
            .matches(self.profile, &declared.object.version)
        {
            return Err(Failure::IdentityMismatch);
        }
        let worker = operation.worker();
        if super::placement::reserved_worker(worker) && placement.is_none() {
            return Err(Failure::Unauthorized);
        }
        let record = self.resolve(&declared.object.version)?;
        if record.object != declared.object {
            return Err(Failure::IdentityMismatch);
        }
        self.with_verified_bytes(&record, key, parent, |pin, bytes| {
            let verified = VerifiedInput {
                binding: ArtifactInput { kind: declared.kind, object: record.object.clone(), target: target.node },
                task_id: target.task_id,
                record: &record,
                topology: self.topology,
                pin,
            };
            let execution = placement
                .map(|placement| placement.prove_dispatch(&declared.context, worker))
                .transpose()?;
            let dispatch = self.client.apply_with_input(operation, &verified, execution.as_ref())?;
            Ok((json!({
                "input": verified.binding, "operation": operation.id, "assignment": assignment,
                "creation_revision": dispatch["creation_revision"], "replayed": dispatch["replayed"],
            }), bytes))
        })
    }

    fn list(&self) -> Result<Vec<Record>> {
        self.client.artifact_records(self.topology)
    }

    fn resolve(&self, version: &str) -> Result<Record> {
        let record = self
            .client
            .artifact_record(self.topology, version)?
            .ok_or(Failure::NotAttached)?;
        self.validate(&record)?;
        if !matches!(record.state, State::Committed { .. }) {
            return Err(Failure::NotAttached);
        }
        Ok(record)
    }

    fn validate(&self, record: &Record) -> Result<()> {
        if let State::Committed { receipts } = &record.state {
            self.topology.validate_receipts(&record.object, receipts)?;
        }
        Ok(())
    }

    fn publish(&self, version: &str, source: &Path, key: &Path) -> Result<Value> {
        self.publish_with(version, source, key, |_| Ok((vec![], vec![])))
    }

    fn publish_with(
        &self,
        version: &str,
        source: &Path,
        key: &Path,
        prepare_commit: impl Fn(&Object) -> Result<(Vec<Value>, Vec<Value>)>,
    ) -> Result<Value> {
        use std::io::Read;
        transport::require_credential(key)?;
        let file = open_regular(source)?;
        let mut snapshot = tempfile::NamedTempFile::new().map_err(|_| Failure::Unavailable)?;
        let length = std::io::copy(&mut file.take(MAX_BYTES + 1), snapshot.as_file_mut())
            .map_err(|_| Failure::InvalidInput)?;
        if length > MAX_BYTES {
            return Err(Failure::BoundsExceeded);
        }
        let (content_id, length) = raw_id(snapshot.as_file_mut(), MAX_BYTES)?;
        let object = Object {
            cluster: self.profile.cluster_id.clone(),
            generation: self.profile.generation.clone(),
            namespace: self.profile.namespace.clone(),
            version: version.into(),
            content_id,
            length,
        };
        let staging = Record {
            schema: Version::V1,
            object,
            state: State::Staging,
        };
        let record = self.client.stage_artifact(self.topology, staging)?;
        if matches!(record.state, State::Committed { .. }) {
            self.validate(&record)?;
            let mut result = self.describe(&record);
            result["replayed"] = json!(true);
            return Ok(result);
        }
        if !matches!(record.state, State::Staging) {
            return Err(Failure::Conflict);
        }
        self.commit(&record, snapshot.path(), key, prepare_commit)
    }

    fn commit(
        &self,
        record: &Record,
        source: &Path,
        key: &Path,
        prepare_commit: impl Fn(&Object) -> Result<(Vec<Value>, Vec<Value>)>,
    ) -> Result<Value> {
        let mut receipts = BTreeMap::new();
        let mut last_failure = Failure::MissingReplicaQuorum;
        for (replica, endpoint) in &self.topology.replicas {
            match endpoint.store(key, &record.object, source) {
                Ok(signature) => {
                    receipts.insert(replica.clone(), signature);
                }
                Err(failure @ (Failure::Unauthorized | Failure::IdentityMismatch)) => {
                    last_failure = failure
                }
                Err(_) => {}
            }
        }
        if receipts.len() < 2 {
            return Err(last_failure);
        }
        let committed =
            self.client
                .commit_artifact_with(self.topology, record, receipts, prepare_commit)?;
        self.validate(&committed)?;
        Ok(self.describe(&committed))
    }

    fn authorize_gc(&self, key: &Path) -> Result<()> {
        transport::require_credential(key)?;
        let mut last = Failure::Unavailable;
        for endpoint in self.topology.replicas.values() {
            match endpoint.probe_gc(key) {
                Ok(()) => return Ok(()),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    fn collect(&self, version: &str, key: &Path) -> Result<Value> {
        self.authorize_gc(key)?;
        let record = self.client.mark_artifact_deleting(self.topology, version)?;
        if matches!(record.state, State::Deleted) {
            return Ok(self.describe(&record));
        }
        let mut pending = None;
        for endpoint in self.topology.replicas.values() {
            if let Err(error) = endpoint.delete(key, &record.object) {
                pending = Some(error);
            }
        }
        if let Some(error) = pending {
            return Err(error);
        }
        let record = self.client.finish_artifact_delete(self.topology, &record)?;
        Ok(self.describe(&record))
    }

    fn fetch(
        &self,
        record: &Record,
        key: &Path,
        parent: Option<&Path>,
    ) -> Result<tempfile::NamedTempFile> {
        self.with_verified_bytes(record, key, parent, |_, bytes| Ok(bytes))
    }

    fn with_verified_bytes<T>(
        &self,
        record: &Record,
        key: &Path,
        parent: Option<&Path>,
        use_bytes: impl FnOnce(&ReadPin, tempfile::NamedTempFile) -> Result<T>,
    ) -> Result<T> {
        transport::require_credential(key)?;
        let pin = self.client.pin_artifact(self.topology, record)?;
        let result = self
            .read_pinned(record, key, parent, &pin)
            .and_then(|bytes| use_bytes(&pin, bytes));
        self.client.unpin_artifact(&pin);
        result
    }

    fn read_pinned(
        &self,
        record: &Record,
        key: &Path,
        parent: Option<&Path>,
        pin: &ReadPin,
    ) -> Result<tempfile::NamedTempFile> {
        let State::Committed { receipts } = &record.state else {
            return Err(Failure::NotAttached);
        };
        let mut last_failure = Failure::UnreadableBytes;
        for replica in receipts.keys() {
            let endpoint = self
                .topology
                .replicas
                .get(replica)
                .ok_or(Failure::IdentityMismatch)?;
            let mut file = match parent {
                Some(parent) => tempfile::NamedTempFile::new_in(parent),
                None => tempfile::NamedTempFile::new(),
            }
            .map_err(|_| Failure::InvalidInput)?;
            match endpoint.fetch(key, &record.object, pin, file.as_file_mut()) {
                Ok(()) => {
                    let identity = raw_id(file.as_file_mut(), record.object.length)
                        .map_err(|_| Failure::InvalidResponse);
                    if identity.is_ok_and(|(id, length)| {
                        id == record.object.content_id && length == record.object.length
                    }) {
                        file.flush().map_err(|_| Failure::InvalidInput)?;
                        return Ok(file);
                    }
                    self.client
                        .record_artifact_repair(self.topology, record, replica)?;
                }
                Err(Failure::InvalidResponse) => {
                    self.client
                        .record_artifact_repair(self.topology, record, replica)?;
                }
                Err(failure @ (Failure::Unauthorized | Failure::IdentityMismatch)) => {
                    last_failure = failure
                }
                Err(_) => {}
            }
        }
        Err(last_failure)
    }

    fn describe(&self, record: &Record) -> Value {
        self.describe_with_repairs(record, None)
    }

    fn describe_with_repairs(&self, record: &Record, marks: Option<&BTreeSet<String>>) -> Value {
        let missing: Vec<_> = match &record.state {
            State::Staging => self.topology.replicas.keys().collect(),
            State::Committed { receipts } => self
                .topology
                .replicas
                .keys()
                .filter(|name| {
                    !receipts.contains_key(*name)
                        || marks.is_some_and(|marks| marks.contains(*name))
                })
                .collect(),
            State::Retired | State::Deleting | State::Deleted => Vec::new(),
        };
        json!({"record": record, "outstanding_repairs": missing})
    }
}

pub(super) fn bound_direct_package(length: u64) -> std::result::Result<(), String> {
    if length > MAX_BYTES {
        return Err("The direct Task package exceeds the artifact size limit".into());
    }
    Ok(())
}

pub(super) fn local_direct_digest(path: &Path) -> Result<String> {
    let mut file = open_regular(path)?;
    raw_id(&mut file, MAX_BYTES).map(|(digest, _)| digest)
}

pub(super) fn publish_direct_with(
    context: &str,
    profile: &Profile,
    client: &Client<'_>,
    version: &str,
    source: &Path,
    prepare_commit: impl Fn(&Object) -> Result<(Vec<Value>, Vec<Value>)>,
) -> Result<Object> {
    let topology = Topology::load(context, profile)?.ok_or(Failure::NotAttached)?;
    let grants = Grants::load(context)?;
    let catalog = Catalog {
        profile,
        topology: &topology,
        client,
    };
    catalog.publish_with(
        version,
        source,
        grants.write_key.as_deref().ok_or(Failure::Unauthorized)?,
        prepare_commit,
    )?;
    Ok(catalog.resolve(version)?.object)
}

pub(super) fn direct_object(
    context: &str,
    profile: &Profile,
    client: &Client<'_>,
    version: &str,
) -> Result<Object> {
    let topology = Topology::load(context, profile)?.ok_or(Failure::NotAttached)?;
    let catalog = Catalog {
        profile,
        topology: &topology,
        client,
    };
    Ok(catalog.resolve(version)?.object)
}

pub(super) fn read_direct<T>(
    context: &str,
    profile: &Profile,
    client: &Client<'_>,
    object: &Object,
    read: impl FnOnce(&Path) -> T,
) -> Result<T> {
    let topology = Topology::load(context, profile)?.ok_or(Failure::NotAttached)?;
    let grants = Grants::load(context)?;
    let catalog = Catalog {
        profile,
        topology: &topology,
        client,
    };
    let record = catalog.resolve(&object.version)?;
    if &record.object != object {
        return Err(Failure::IdentityMismatch);
    }
    let bytes = catalog.fetch(
        &record,
        grants.read_key.as_deref().ok_or(Failure::Unauthorized)?,
        None,
    )?;
    Ok(read(bytes.path()))
}

pub(super) fn check_direct_object(
    context: &str,
    profile: &Profile,
    client: &Client<'_>,
    object: &Object,
) -> Result<Vec<Value>> {
    let topology = Topology::load(context, profile)?.ok_or(Failure::NotAttached)?;
    let catalog = Catalog {
        profile,
        topology: &topology,
        client,
    };
    let record = catalog.resolve(&object.version)?;
    if &record.object != object {
        return Err(Failure::IdentityMismatch);
    }
    client.check_direct_artifact(&topology, &record)
}

pub(super) fn require_metadata_credentials(profile: &Profile) -> Result<()> {
    let tls = &profile.tls;
    if [&tls.ca, &tls.certificate, &tls.private_key]
        .into_iter()
        .chain(tls.token_file.as_ref())
        .any(|path| !path.is_file())
    {
        return Err(Failure::Unauthorized);
    }
    Ok(())
}

pub(super) fn init(
    args: &super::InitArgs,
    profile: &Profile,
    topology: &Topology,
    mac_controller: Option<&str>,
) -> i32 {
    emit(
        &args.infra,
        if args.plan { "plan" } else { "attach" },
        (|| {
            let bytes =
                serde_json::to_vec(&(profile.plan_id(&args.infra, mac_controller), topology))
                    .map_err(|_| Failure::InvalidInput)?;
            let plan = af_store::canonical::blob_content_id(&bytes);
            if args.plan {
                return Ok(json!({"plan_id": plan, "backend": "native-filesystem+etcd",
                "profile": profile, "topology": topology}));
            }
            if args.apply.as_deref() != Some(&plan) {
                return Err(Failure::InvalidPlan);
            }
            require_metadata_credentials(profile)?;
            let grants = Grants::load(&args.infra)?;
            let key = grants.write_key.as_deref().ok_or(Failure::Unauthorized)?;
            Client::with(profile, None, |client| {
                client.verify_all()?;
                for endpoint in topology.replicas.values() {
                    endpoint.probe(key)?;
                }
                // The foundation's marker is checked again inside the topology transaction.
                client.attach(mac_controller)?;
                client.attach_artifacts(topology)?;
                Ok(json!({"backend": "native-filesystem+etcd", "topology": topology}))
            })
        })(),
    )
}

pub(super) fn status(args: &ConnectionArgs, profile: &Profile, topology: &Topology) -> i32 {
    emit(
        &args.context,
        "status",
        (|| {
            require_metadata_credentials(profile)?;
            let grants = Grants::load(&args.context)?;
            let key = grants
                .read_key
                .as_deref()
                .or(grants.write_key.as_deref())
                .ok_or(Failure::Unauthorized)?;
            Client::with(profile, args.voter.as_deref(), |client| {
                client.membership()?;
                let metadata = client.snapshot(None)?;
                let catalog = Catalog {
                    profile,
                    topology,
                    client,
                };
                let records = catalog.list()?;
                let repairs = client.artifact_repair_marks()?;
                let mut placement = BTreeMap::new();
                for (name, endpoint) in &topology.replicas {
                    let value = match endpoint.probe(key) {
                        Ok(()) => json!({"verified": true, "endpoint": endpoint}),
                        Err(error) => {
                            json!({"verified": false, "endpoint": endpoint, "error": error})
                        }
                    };
                    placement.insert(name, value);
                }
                let versions = records
                    .iter()
                    .map(|record| {
                        catalog.validate(record)?;
                        Ok(catalog
                            .describe_with_repairs(record, repairs.get(&record.object.version)))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(
                    json!({"backend": "native-filesystem+etcd", "metadata": metadata,
                "placement": placement, "versions": versions, "failure_tolerance": "unqualified"}),
                )
            })
        })(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    const SCHEMA: &str = include_str!("../../../../schemas/cluster-artifacts-v5.json");

    fn check_schema(definition: &str, value: &Value) {
        let schema: Value = serde_json::from_str(SCHEMA).unwrap();
        let entry = json!({"$defs": schema["$defs"], "$ref": format!("#/$defs/{definition}")});
        let validator = jsonschema::validator_for(&entry).unwrap();
        assert!(validator.is_valid(value), "{:?}", validator.validate(value));
    }

    fn key(byte: u8) -> String {
        let mut bytes = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        bytes.extend([byte; 32]);
        format!("ssh-ed25519 {}", STANDARD.encode(bytes))
    }

    pub(super) fn topology() -> Value {
        let replicas: serde_json::Map<String, Value> = ["a", "b", "c"].into_iter().zip(1..4)
            .map(|(node, n)| (node.into(), json!({
                "host": format!("{node}.example"), "port": 22, "user": "artifact",
                "host_key": key(n), "signing_key": key(n + 10), "placement_proof": "AAAA",
                "placement": {
                    "replica": node, "incarnation": "one", "host": node, "domain": node,
                    "provider_disk": format!("local-lvm:disk-{n}"), "backing_uuid": format!("disk-{n}"),
                    "guest_device": "/dev/disk/by-path/identical-guest-path-part1"
                }
            }))).collect();
        json!({"schema": "af/cluster-artifact-topology@1", "authority_key": key(0),
            "replicas": replicas})
    }

    #[test]
    fn receipt_and_topology_shapes_fail_closed() {
        let mut topology = topology();
        let parsed: Topology = serde_json::from_value(topology.clone()).unwrap();
        let normalized = serde_json::to_value(parsed).unwrap();
        check_schema("topology", &normalized);
        assert_eq!(topology, normalized);
        topology["schema"] = json!("af/cluster-artifact-topology@0");
        assert!(serde_json::from_value::<Topology>(topology).is_err());

        let mut record = json!({
            "schema": "af/cluster-artifact-version@1",
            "object": {"cluster": "42", "generation": "gen", "namespace": "project",
                "version": "version-one", "content_id": af_store::canonical::blob_content_id(b"data"),
                "length": 4},
            "state": {"kind": "committed", "receipts": {"a": "AAAA", "b": "BBBB"}}
        });
        let parsed: Record = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), record);
        check_schema("record", &record);
        record["state"]["extra"] = json!(1);
        assert!(serde_json::from_value::<Record>(record).is_err());
    }

    #[test]
    fn dispatch_and_admission_schemas_share_the_exact_input_contract() {
        let artifact: Value = serde_json::from_str(SCHEMA).unwrap();
        let metadata: Value =
            serde_json::from_str(include_str!("../../../../schemas/cluster-metadata-v4.json"))
                .unwrap();
        for definition in [
            "artifactInput",
            "taskTarget",
            "object",
            "label",
            "id",
            "digest",
        ] {
            assert_eq!(artifact["$defs"][definition], metadata["$defs"][definition]);
        }
        let binding = ArtifactInput {
            kind: AdmissionKind::Gate,
            target: serde_json::from_value(json!({
                "owner": af_store::canonical::blob_content_id(b"owner"),
                "plan": af_store::canonical::blob_content_id(b"plan"),
                "node": "root.gate",
                "acknowledge": "ack"
            }))
            .unwrap(),
            object: Object {
                cluster: "42".into(),
                generation: "gen".into(),
                namespace: "project".into(),
                version: "v1".into(),
                content_id: af_store::canonical::blob_content_id(b"data"),
                length: 4,
            },
        };
        let value = json!({"input": binding, "operation": "op", "assignment": "job",
                           "creation_revision": "5", "replayed": false});
        let response = |command, value: Value| {
            json!({
                "schema": FORMAT, "context": "lab", "command": command,
                "outcome": {"ok": true, "value": value}
            })
        };
        let validator = jsonschema::validator_for(&artifact).unwrap();
        assert!(validator.is_valid(&response("admit-gate", value.clone())));
        assert!(!validator.is_valid(&response("run-gate", value.clone())));
        let receipt = json!({"bound_assignment": "job", "creation_revision": "5"});
        assert!(validator.is_valid(&response("bind-assignment", receipt.clone())));
        assert!(!validator.is_valid(&response("fetch", receipt)));
        let mut replay = value.clone();
        replay["replayed"] = json!(true);
        assert!(validator.is_valid(&response("admit-gate", replay)));
        assert!(!validator.is_valid(&response("admit-work", value.clone())));
        assert!(!validator.is_valid(&response("fetch", value)));
        assert!(!validator.is_valid(&response("admit-gate", json!({"object": binding.object}))));

        let definition = json!({"$defs": metadata["$defs"], "$ref": "#/$defs/dispatch"});
        let validator = jsonschema::validator_for(&definition).unwrap();
        let mut dispatch = json!({
            "schema": "af/cluster-dispatch@3", "operation": "op", "assignment": "job",
            "worker": "worker", "epoch": 1, "budget": 1, "artifact_input": binding
        });
        let parsed: super::super::transitions::Dispatch =
            serde_json::from_value(dispatch.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), dispatch);
        assert!(validator.is_valid(&dispatch));
        dispatch["schema"] = json!("af/cluster-dispatch@2");
        assert!(!validator.is_valid(&dispatch));
        assert!(serde_json::from_value::<super::super::transitions::Dispatch>(dispatch).is_err());
    }

    #[test]
    fn placement_counts_distinct_hosts_and_backing_disks_with_cloned_guest_paths() {
        let mut profile: Profile = serde_json::from_value(super::super::tests::profile()).unwrap();
        let mut topology: Topology = serde_json::from_value(topology()).unwrap();
        assert_eq!(topology.validate_pins(&profile), Ok(()));

        let original = topology.replicas["a"].placement.clone();
        let replica = topology.replicas.get_mut("b").unwrap();
        replica.placement.backing_uuid = original.backing_uuid;
        assert_eq!(
            topology.validate_pins(&profile),
            Err(Failure::IdentityMismatch)
        );

        let replica = topology.replicas.get_mut("b").unwrap();
        replica.placement.backing_uuid = "disk-2".into();
        replica.placement.host = original.host;
        profile.voters.get_mut("b").unwrap().physical_host = replica.placement.host.clone();
        assert_eq!(
            topology.validate_pins(&profile),
            Err(Failure::IdentityMismatch)
        );
    }
}
