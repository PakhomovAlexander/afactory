//! Opt-in client for the management-side lifecycle controller.

mod broker;
mod controller;

pub(super) use controller::{InitArgs, ServerArgs, init, serve};
pub(super) use controller::{lock, save_journal};

use std::path::{Path, PathBuf};
use std::time::Instant;

use af_contracts::fleet::lifecycle::{
    Footprint, Manifest, Operation, REQUEST, Request, STATUS, Status,
};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{Binding, Config, transport::Target, validate_label};

pub(super) const SSH_COMMAND: &str = "af infra controller-v1";
const MANIFEST_BYTES: u64 = 128 * 1024;

#[derive(Debug, Args)]
pub(super) struct ClientArgs {
    /// Select a connected fleet context and its pinned management target
    #[arg(long)]
    context: String,
    /// Local SSH identity reference for controller access (defaults to the context's reference)
    #[arg(long)]
    credential_ref: Option<String>,
    /// Print the lifecycle response as compact JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(super) struct InspectArgs {
    #[command(flatten)]
    client: ClientArgs,
    /// Read a saved plan by ID. Verified historical consent shows the original approved values.
    ///
    /// Current reservations are shown separately. Unverifiable historical consent is refused.
    plan_id: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct SetupArgs {
    #[command(flatten)]
    client: ClientArgs,
    /// Preview the management binding and record a setup plan ID on the controller
    #[arg(long, required_unless_present = "apply")]
    plan: bool,
    /// Approve the exact saved setup plan ID and activate its management binding
    #[arg(long, conflicts_with_all = ["plan", "file", "provider"])]
    apply: Option<String>,
    /// Preview a JSON or YAML infra manifest that matches the controller's approved policy
    #[arg(long)]
    file: Option<PathBuf>,
    /// Preview the controller's configured binding for this provider kind (proxmox)
    #[arg(long)]
    provider: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct PlanArgs {
    #[command(flatten)]
    client: ClientArgs,
    /// AF pool name from the active management binding
    #[arg(long)]
    pool: String,
    /// Number of identical VMs to request (1 to 32)
    #[arg(long)]
    count: u32,
    /// Number of virtual CPUs per VM
    #[arg(long)]
    vcpu: u32,
    /// Per-VM memory as a positive whole number with the GiB suffix (for example, 4GiB)
    #[arg(long, value_parser = gib)]
    ram: u32,
    /// Per-VM disk capacity as a positive whole number with the GiB suffix (for example, 80GiB)
    #[arg(long, value_parser = gib)]
    disk: u32,
}

#[derive(Debug, Args)]
pub(super) struct ApplyArgs {
    #[command(flatten)]
    client: ClientArgs,
    /// Approve the exact saved allocation or release plan ID
    plan_id: String,
}

#[derive(Debug, Args)]
pub(super) struct ReleaseArgs {
    #[command(flatten)]
    client: ClientArgs,
    /// AF-owned allocation ID shown by af infra inspect
    allocation_id: String,
    /// Record a release plan ID for apply to stop the VM and retain its disk
    #[arg(long, required = true)]
    plan: bool,
}

pub(super) fn gib(value: &str) -> Result<u32, String> {
    value
        .strip_suffix("GiB")
        .and_then(|number| number.parse().ok())
        .filter(|&number| number > 0)
        .ok_or_else(|| "Expected a positive whole number of GiB, such as 4GiB".into())
}

fn manifest(path: &Path) -> Result<Manifest, String> {
    let bytes = af_store::local_fs::read_bounded(path, MANIFEST_BYTES)
        .map_err(|error| format!("Reading infra manifest: {error}"))?;
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("yaml" | "yml") => yaml_serde::from_slice(&bytes)
            .map_err(|error| format!("Invalid infra manifest: {error}")),
        _ => serde_json::from_slice(&bytes)
            .map_err(|error| format!("Invalid infra manifest: {error}")),
    }
}

pub(super) fn setup(config: &Config, args: SetupArgs) -> Result<i32, String> {
    let operation = match args.apply {
        Some(plan_id) => Operation::Apply {
            plan_id,
            setup_only: true,
        },
        None => Operation::Setup {
            manifest: args.file.as_deref().map(manifest).transpose()?,
            provider: args.provider,
        },
    };
    run(config, args.client, operation)
}

pub(super) fn plan(config: &Config, args: PlanArgs) -> Result<i32, String> {
    run(
        config,
        args.client,
        Operation::Plan {
            pool: args.pool,
            footprint: Footprint {
                instances: args.count,
                vcpu: args.vcpu,
                ram_gib: args.ram,
                disk_gib: args.disk,
            },
        },
    )
}

pub(super) fn apply(config: &Config, args: ApplyArgs) -> Result<i32, String> {
    run(
        config,
        args.client,
        Operation::Apply {
            plan_id: args.plan_id,
            setup_only: false,
        },
    )
}

pub(super) fn release(config: &Config, args: ReleaseArgs) -> Result<i32, String> {
    run(
        config,
        args.client,
        Operation::Release {
            allocation_id: args.allocation_id,
        },
    )
}

pub(super) fn inspect(config: &Config, args: InspectArgs) -> Result<i32, String> {
    run(
        config,
        args.client,
        Operation::Inspect {
            plan_id: args.plan_id,
        },
    )
}

#[derive(Serialize)]
pub(super) struct View {
    context: String,
    target: Target,
    cluster_workers: Option<u32>,
    #[serde(flatten)]
    pub(super) status: ControllerStatus,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum ControllerStatus {
    Broker(Box<Status>),
    Mac(Box<super::host_offer::allocation::Status>),
}

impl ControllerStatus {
    fn diagnostic(&self) -> bool {
        match self {
            Self::Broker(status) => status.diagnostic.is_some(),
            Self::Mac(status) => status.has_diagnostic(),
        }
    }
}

fn run(config: &Config, args: ClientArgs, command: Operation) -> Result<i32, String> {
    validate_label(&args.context)?;
    let binding = config
        .binding(&args.context)?
        .ok_or("Ask the owner for a pinned management descriptor and connect this context first")?;
    let credential_ref = args
        .credential_ref
        .as_deref()
        .unwrap_or(&binding.credential_ref);
    validate_label(credential_ref)?;
    let view = request(
        config,
        &args.context,
        &binding,
        credential_ref,
        command,
        Instant::now() + super::connect_wall(),
    )?;
    let code = i32::from(view.status.diagnostic());
    // Print the exact plan and target in both modes so text-mode approvals have the same evidence.
    println!(
        "{}",
        if args.json {
            serde_json::to_string(&view)
        } else {
            serde_json::to_string_pretty(&view)
        }
        .map_err(|error| error.to_string())?
    );
    Ok(code)
}

pub(super) fn read(
    config: &Config,
    context: &str,
    binding: &Binding,
    credential_ref: &str,
    deadline: Instant,
) -> Result<View, String> {
    request(
        config,
        context,
        binding,
        credential_ref,
        Operation::Inspect { plan_id: None },
        deadline,
    )
}

#[derive(Deserialize)]
struct ResponseIdentity<'a> {
    schema: &'a str,
    scope: &'a str,
}

fn request(
    config: &Config,
    context: &str,
    binding: &Binding,
    credential_ref: &str,
    command: Operation,
    deadline: Instant,
) -> Result<View, String> {
    let target = &binding.descriptor.management;
    let scope = &binding.descriptor.scope;
    let request = Request {
        schema: REQUEST.into(),
        scope: scope.clone(),
        command,
    };
    let response: Box<RawValue> = target
        .request(
            &config.management_key(credential_ref),
            SSH_COMMAND,
            Some(serde_json::to_vec(&request).map_err(|error| error.to_string())?),
            deadline,
        )
        .map_err(|error| format!("Management controller: {}. Inspect or retry the same approved plan if its result is unknown", error.reason()))?;
    let status = if let Ok(broker) = serde_json::from_str::<Result<Status, String>>(response.get())
    {
        let status = broker?;
        if status.schema != STATUS || status.scope != *scope {
            return Err("Invalid lifecycle response version or scope".into());
        }
        ControllerStatus::Broker(Box::new(status))
    } else {
        let identity: ResponseIdentity<'_> = serde_json::from_str(response.get())
            .map_err(|_| "Invalid lifecycle response identity")?;
        if identity.scope != scope {
            return Err("Invalid lifecycle response scope".into());
        }
        if identity.schema != super::host_offer::allocation::STATUS {
            return Err("Invalid lifecycle response version".into());
        }
        let status: super::host_offer::allocation::Status = serde_json::from_str(response.get())
            .map_err(|_| "Invalid lifecycle response fields")?;
        if !status.matches(&request.command) {
            return Err("Mac lifecycle response does not match the exact request".into());
        }
        ControllerStatus::Mac(Box::new(status))
    };
    Ok(View {
        context: context.into(),
        target: target.clone(),
        cluster_workers: (matches!(status, ControllerStatus::Broker(_))
            && matches!(
                binding.descriptor.cluster,
                af_contracts::fleet::ClusterState::Absent
            ))
        .then_some(0),
        status,
    })
}
