//! Opt-in attachment to the metadata service. Ordinary local commands never open this profile.

pub(crate) mod ant;
pub(crate) mod artifacts;
pub(crate) mod direct_task;
mod etcd;
pub(crate) mod placement;
mod profile;
pub(crate) mod scenario;
mod transitions;

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use etcd::Client;
use profile::{Profile, input, label};
use transitions::Operation;

const DOCUMENT: &str = "af/cluster-metadata@4";

type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    InvalidInput,
    InvalidPlan,
    Unavailable,
    Unauthorized,
    Ambiguous,
    IdentityMismatch,
    UnsupportedBuild,
    InvalidResponse,
    NotAttached,
    Conflict,
    ClockUncertain,
    AntBusy,
    RetryMismatch,
    CapacityExhausted,
    BudgetExhausted,
    StaleEpoch,
    ScenarioFenced,
    AlreadyAssigned,
    MissingDispatch,
    BoundsExceeded,
    MissingReplicaQuorum,
    UnreadableBytes,
    ProviderReconciliationRequired,
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Name of the machine-local attach profile
    #[arg(long)]
    infra: String,
    /// Print the exact attach plan without contacting etcd
    #[arg(long, required_unless_present = "apply", conflicts_with = "apply")]
    plan: bool,
    /// Attach or resume the exact plan
    #[arg(long, value_name = "PLAN_ID")]
    apply: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ConnectionArgs {
    /// Name of the machine-local attach profile
    #[arg(long)]
    pub(crate) context: String,
    /// Use exactly this voter for readback
    #[arg(long)]
    voter: Option<String>,
}

impl ConnectionArgs {
    pub(crate) fn uses_fleet_context(&self) -> std::result::Result<bool, String> {
        if self.voter.is_some() || !profile::label(&self.context) {
            return Ok(false);
        }
        let path =
            profile::profile_path(&self.context).map_err(|_| "Invalid cluster profile path")?;
        match path.symlink_metadata() {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::fleet::is_connected(&self.context)
            }
            Err(error) => Err(format!("Reading cluster profile path: {error}")),
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct MetadataArgs {
    #[command(subcommand)]
    command: MetadataCommand,
}

#[derive(Debug, Subcommand)]
enum MetadataCommand {
    /// Observe the selected endpoint's identity and reported leader without a quorum read
    Probe(ConnectionArgs),
    /// Apply or replay a JSON operation. Mac epochs require live guest proof.
    Apply {
        #[command(flatten)]
        connection: ConnectionArgs,
        /// Operation JSON file
        #[arg(long)]
        request: PathBuf,
        /// Absolute path to the separate Mac epoch writer etcd token file
        #[arg(long, value_name = "FILE")]
        authority_token_file: Option<PathBuf>,
    },
    /// Read capacity and all pending obligations at one linearizable revision
    Snapshot {
        #[command(flatten)]
        connection: ConnectionArgs,
        /// Include the durable receipt for this operation ID in the same read
        #[arg(long)]
        operation: Option<String>,
    },
    /// Watch for a wakeup after the cursor and return a fresh pending snapshot
    Reconcile {
        #[command(flatten)]
        connection: ConnectionArgs,
        /// Last fully processed revision
        #[arg(long)]
        after: u64,
    },
}

fn emit(context: &str, command: &str, outcome: Result<Value>) -> i32 {
    let (outcome, exit) = match outcome {
        Ok(value) => (json!({"ok": true, "value": value}), 0),
        Err(error) => (json!({"ok": false, "error": error}), 1),
    };
    println!(
        "{}",
        json!({"schema": DOCUMENT, "context": context, "command": command, "outcome": outcome})
    );
    exit
}

pub(crate) struct AflEtcdProfile(Profile);

impl AflEtcdProfile {
    pub(crate) fn load(path: &std::path::Path) -> std::result::Result<Self, String> {
        Profile::load_path(path)
            .map(Self)
            .map_err(|failure| format!("AFL etcd profile: {failure:?}"))
    }

    pub(crate) fn ca(&self) -> &std::path::Path {
        &self.0.tls.ca
    }

    pub(crate) fn identity(&self) -> String {
        self.0.namespace_id("afl")
    }

    pub(crate) fn connect(
        self,
    ) -> afl_engine::cluster::Result<afl_engine::cluster::HttpEtcdV3Backend> {
        let voter = Client::with_afl(&self.0, |client| {
            client.membership()?;
            Ok(client.voter_name().to_owned())
        })
        .map_err(|failure| afl_engine::cluster::Error::BackendTransport {
            detail: format!("AFL etcd admission: {failure:?}"),
        })?;
        afl_engine::cluster::HttpEtcdV3Backend::connect_with_transport(
            afl_engine::cluster::HttpEtcdConfig::default(),
            move |path, bytes, read_only| {
                Client::afl_request(&self.0, &voter, path, bytes, read_only)
            },
        )
    }
}

pub(crate) fn init(args: InitArgs) -> i32 {
    let command = if args.plan { "plan" } else { "attach" };
    let profile = match Profile::load(&args.infra) {
        Ok(profile) => profile,
        Err(error) => return emit(&args.infra, command, Err(error)),
    };
    let mac_controller = match crate::fleet::mac_controller(&args.infra) {
        Ok(controller) => controller,
        Err(error) => {
            eprintln!("af cluster attachment: {error}");
            return emit(&args.infra, command, Err(Failure::InvalidInput));
        }
    };
    if profile.mac_epoch_key.is_some() && mac_controller.is_none() {
        return emit(&args.infra, command, Err(Failure::InvalidInput));
    }
    match artifacts::Topology::load(&args.infra, &profile) {
        Ok(Some(topology)) => {
            return artifacts::init(&args, &profile, &topology, mac_controller.as_deref());
        }
        Ok(None) => {}
        Err(error) => return artifacts::emit(&args.infra, command, Err(error)),
    }
    emit(
        &args.infra,
        command,
        (|| {
            let plan_id = profile.plan_id(&args.infra, mac_controller.as_deref());
            if args.plan {
                return Ok(json!({
                    "plan_id": plan_id, "profile": profile,
                    "effect": "create AF metadata identity and initial capacity if absent",
                    "deployment": "explicit_attach"
                }));
            }
            if args.apply.as_deref() != Some(&plan_id) {
                return Err(Failure::InvalidPlan);
            }
            Client::with(&profile, None, |client| {
                client.verify_all()?;
                client.attach(mac_controller.as_deref())
            })
        })(),
    )
}

pub(crate) fn status(args: ConnectionArgs) -> i32 {
    let profile = match Profile::load(&args.context) {
        Ok(profile) => profile,
        Err(error) => return emit(&args.context, "status", Err(error)),
    };
    match artifacts::Topology::load(&args.context, &profile) {
        Ok(Some(topology)) => return artifacts::status(&args, &profile, &topology),
        Ok(None) => {}
        Err(error) => return artifacts::emit(&args.context, "status", Err(error)),
    }
    emit(
        &args.context,
        "status",
        Client::with(&profile, args.voter.as_deref(), |client| {
            client.membership()?;
            let state = client.snapshot(None)?;
            Ok(
                json!({"metadata": "ready", "distributed_tasks": "unsupported",
                      "replicated_artifacts": "unsupported", "readback": state}),
            )
        }),
    )
}

pub(crate) fn metadata(args: MetadataArgs) -> i32 {
    let (connection, operation) = match &args.command {
        MetadataCommand::Probe(connection) => (connection, "probe"),
        MetadataCommand::Apply { connection, .. } => (connection, "apply"),
        MetadataCommand::Snapshot { connection, .. } => (connection, "snapshot"),
        MetadataCommand::Reconcile { connection, .. } => (connection, "reconcile"),
    };
    emit(
        &connection.context,
        operation,
        (|| {
            let profile = Profile::load(&connection.context)?;
            let voter = connection.voter.as_deref();
            match &args.command {
                MetadataCommand::Probe(_) => Client::with(&profile, voter, Client::probe),
                MetadataCommand::Apply {
                    request,
                    authority_token_file,
                    ..
                } => {
                    let request: Operation = input(request, 4096)?;
                    request.validate()?;
                    let execution = match request.action {
                        transitions::Action::AdvanceEpoch { .. }
                            if placement::reserved_worker(request.worker()) =>
                        {
                            Some(placement::Execution::for_epoch(
                                &connection.context,
                                request.worker(),
                            )?)
                        }
                        _ => None,
                    };
                    Client::with(&profile, voter, |client| {
                        client.apply(
                            &request,
                            execution.as_ref(),
                            authority_token_file.as_deref(),
                        )
                    })
                }
                MetadataCommand::Snapshot { operation, .. } => {
                    if operation.as_deref().is_some_and(|op| !label(op)) {
                        return Err(Failure::InvalidInput);
                    }
                    Client::with(&profile, voter, |client| {
                        client.snapshot(operation.as_deref())
                    })
                }
                MetadataCommand::Reconcile { after, .. } => {
                    Client::with(&profile, voter, |client| client.reconcile(*after))
                }
            }
        })(),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::transitions::{Capacity, Identity, MacRegistration};
    use super::*;

    pub(super) fn profile() -> Value {
        let voters: serde_json::Map<String, Value> = ["a", "b", "c"].into_iter().zip(11..).map(
            |(name, id)| (name.into(), json!({
                "member_id": id.to_string(), "endpoint": format!("https://{name}.invalid:2379"),
                "peer_endpoint": format!("https://{name}.invalid:2380"),
                "physical_host": name, "failure_domain": name, "storage_ref": name,
            })),
        ).collect();
        json!({
            "schema": "af/cluster-profile@2", "etcd_version": "3.7.4", "cluster_id": "42",
            "generation": "test-generation", "namespace": "fixture", "slots": 1, "budget": 5,
            "tls": {"ca": "/tls/ca", "certificate": "/tls/cert", "private_key": "/tls/key"},
            "recovery_ref": "fixture-recovery", "voters": voters,
        })
    }

    fn validate(schema: &str, value: &Value) {
        let schema: Value = serde_json::from_str(schema).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(validator.is_valid(value), "{:?}", validator.validate(value));
    }

    #[test]
    fn schemas_match_versioned_native_records_and_cli() {
        let value = profile();
        let profile: Profile = serde_json::from_value(value.clone()).unwrap();
        validate(
            include_str!("../../../schemas/cluster-profile-v2.json"),
            &value,
        );
        let digest = format!("sha256:{}", "1".repeat(64));
        for mac_controller in [None, Some(digest.clone())] {
            validate(
                include_str!("../../../schemas/cluster-identity-v2.json"),
                &serde_json::to_value(Identity::new(&profile, mac_controller)).unwrap(),
            );
        }
        let worker = json!({
            "worker_id": digest, "allocation_id": digest, "host": "macbook",
            "guest": digest, "session": digest, "runtime": digest, "role": "compute",
            "os": "macos", "arch": "aarch64",
        });
        let registration = json!({
            "schema": "af/cluster-mac-registration@2",
            "epoch": 1, "worker": worker, "signature": "AAAA",
        });
        let parsed: MacRegistration = serde_json::from_value(registration.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), registration);
        validate(
            include_str!("../../../schemas/cluster-mac-registration-v2.json"),
            &registration,
        );
        assert!(
            serde_json::from_value::<MacRegistration>(json!({
                "schema": "af/cluster-mac-registration@1", "epoch": 1, "worker_binding": digest
            }))
            .is_err()
        );

        let binding = json!({
            "schema": "af/cluster-mac-assignment@1",
            "assignment": "assignment", "task_id": "intended-task", "epoch": 1, "worker": worker,
            "input": {"kind": "work",
                "object": {"cluster": "42", "generation": "test-generation", "namespace": "fixture",
                    "version": "object", "content_id": digest, "length": 4},
                "target": {"owner": digest, "plan": digest, "node": "root.work", "acknowledge": "ack"}}
        });
        let parsed: artifacts::MacAssignment = serde_json::from_value(binding.clone()).unwrap();
        parsed.validate(&profile, "assignment").unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), binding);
        validate(
            include_str!("../../../schemas/cluster-mac-assignment-v1.json"),
            &binding,
        );

        let operation = json!({"schema": "af/cluster-operation@1", "id": "request",
            "generation": "test-generation",
            "action": {"kind": "claim", "worker": "worker", "epoch": 1, "assignment": "task", "budget": 5}});
        let parsed: Operation = serde_json::from_value(operation.clone()).unwrap();
        parsed.validate().unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), operation);
        validate(
            include_str!("../../../schemas/cluster-operation-v1.json"),
            &operation,
        );

        let document = json!({
            "schema": DOCUMENT, "context": "fixture", "command": "snapshot",
            "outcome": {"ok": true, "value": {
                "voter": "a", "generation": "test-generation",
                "header": {"cluster_id": "42", "member_id": "11", "revision": "2", "raft_term": "1"},
                "capacity": {"value": Capacity::from(&profile), "version": "1",
                             "mod_revision": "2", "create_revision": "2"},
                "pending": [], "receipt": null,
            }},
        });
        validate(
            include_str!("../../../schemas/cluster-metadata-v4.json"),
            &document,
        );
    }

    #[test]
    fn old_versions_and_unknown_operation_fields_fail_closed() {
        let profile: Profile = serde_json::from_value(profile()).unwrap();
        let mut identity = serde_json::to_value(Identity::new(&profile, None)).unwrap();
        identity["schema"] = "af/cluster-identity@1".into();
        assert!(serde_json::from_value::<Identity>(identity).is_err());
        let operation = json!({"schema": "af/cluster-operation@0", "id": "request",
            "generation": "generation", "action": {"kind": "advance_epoch", "worker": "w", "expected_epoch": 0}});
        assert!(serde_json::from_value::<Operation>(operation.clone()).is_err());
        let mut operation = operation;
        operation["schema"] = "af/cluster-operation@1".into();
        operation["action"]["extra"] = true.into();
        assert!(serde_json::from_value::<Operation>(operation).is_err());
        assert!(
            serde_json::from_value::<Capacity>(
                json!({"schema": "af/cluster-capacity@0", "slots": 1, "budget": 1, "epochs": {}})
            )
            .is_err()
        );
    }
}
