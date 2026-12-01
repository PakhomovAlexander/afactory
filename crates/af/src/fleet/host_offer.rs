//! macOS offers and lifecycle through owner-selected SSH forced commands.

pub(super) mod allocation;

use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use af_contracts::fleet::lifecycle::Footprint;
use af_contracts::is_digest;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use super::{Config, is_label, lifecycle::gib, transport, validate_label};

const COMMAND: &str = "af infra host-offer-v1";
const REQUEST: &str = "af/infra-host-offer-request@1";
const RECEIPT: &str = "af/infra-host-offer@2";
const INPUT_LIMIT: u64 = 4096;
const GIB: u64 = 1 << 30;

#[derive(Debug, Args)]
pub(super) struct HostArgs {
    #[command(subcommand)]
    command: HostCommand,
}

#[derive(Debug, Subcommand)]
enum HostCommand {
    /// Check a macOS footprint on the selected host
    #[command(
        override_usage = "af infra host offer [OPTIONS] --context <CONTEXT> --name <NAME> --plan\n       --vcpu <VCPU> --ram <RAM> --disk <DISK>"
    )]
    Offer(OfferArgs),
}

#[derive(Debug, Args)]
struct OfferArgs {
    /// Select a connected fleet context
    #[arg(long)]
    context: String,
    /// Local SSH identity reference for the host offer grant
    #[arg(long)]
    credential_ref: Option<String>,
    /// Owner-assigned physical host selector
    #[arg(long)]
    name: String,
    /// Requested virtual CPUs
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    vcpu: u32,
    /// Requested guest memory, such as 4GiB
    #[arg(long, value_parser = gib)]
    ram: u32,
    /// Total disk ceiling, including staging and auxiliary storage, such as 80GiB
    #[arg(long, value_parser = gib)]
    disk: u32,
    /// Check the footprint and record an exact plan when enforcement is available
    #[arg(long, required = true)]
    plan: bool,
    /// Print compact JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(super) struct ServerArgs {
    /// Management scope bound to this key
    #[arg(long)]
    scope: String,
    /// Owner-assigned physical host selector
    #[arg(long)]
    name: String,
    /// Absolute path to the signed metadata probe
    #[arg(long)]
    probe: PathBuf,
    /// Absolute path to the owner-pinned local restore image
    #[arg(long)]
    image: PathBuf,
    /// SHA-256 digest of the raw restore image
    #[arg(long)]
    image_digest: String,
    /// Filesystem directory where allocation storage would live
    #[arg(long)]
    storage: PathBuf,
    /// Disk space reserved for the owner
    #[arg(long, value_parser = gib)]
    disk_headroom: u32,
    /// Owner-declared minimum guest disk capacity
    #[arg(long, value_parser = gib)]
    guest_disk_min: u32,
    /// Owner-declared auxiliary storage budget
    #[arg(long, value_parser = gib)]
    auxiliary_disk: u32,
    /// Owner-declared installer staging budget
    #[arg(long, value_parser = gib)]
    staging_disk: u32,
    #[command(flatten)]
    allocation: allocation::HostPolicy,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema: String,
    scope: String,
    host: String,
    requested: Footprint,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    scope: String,
    host: String,
    requested: Footprint,
    image_digest: String,
    disk: DiskPolicy,
    #[serde(deserialize_with = "Option::deserialize")]
    image: Option<ImageRequirements>,
    outcome: Outcome,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskPolicy {
    guest_min_bytes: u64,
    auxiliary_bytes: u64,
    staging_bytes: u64,
    owner_headroom_bytes: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    available_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageRequirements {
    build: String,
    hardware_model_digest: String,
    minimum_vcpu: u32,
    minimum_ram_bytes: u64,
    maximum_vcpu: u32,
    maximum_ram_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Outcome {
    Planned {
        plan_id: String,
    },
    Incompatible {
        dimension: Dimension,
        requested: u64,
        minimum: u64,
        maximum: u64,
    },
    Unavailable {
        reason: Unavailable,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Dimension {
    Vcpu,
    RamBytes,
    DiskBytes,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Unavailable {
    UnsupportedHost,
    StorageObservation,
    ImageProbe,
    ImageDigestMismatch,
    UnsupportedImageOrHost,
    AllocationEnforcement,
}

pub(super) fn run(config: &Config, args: HostArgs) -> Result<i32, String> {
    let HostCommand::Offer(args) = args.command;
    validate_label(&args.context)?;
    validate_label(&args.name)?;
    let binding = config
        .binding(&args.context)?
        .ok_or("Connect the owner-provided fleet context first")?;
    let credential = args
        .credential_ref
        .as_deref()
        .unwrap_or(&binding.credential_ref);
    validate_label(credential)?;
    let request = Request {
        schema: REQUEST.into(),
        scope: binding.descriptor.scope,
        host: args.name,
        requested: Footprint {
            instances: 1,
            vcpu: args.vcpu,
            ram_gib: args.ram,
            disk_gib: args.disk,
        },
    };
    let receipt: Receipt = binding
        .descriptor
        .management
        .request(
            &config.management_key(credential),
            COMMAND,
            Some(serde_json::to_vec(&request).map_err(|error| error.to_string())?),
            Instant::now() + Duration::from_secs(95),
        )
        .map_err(|error| format!("Host offer route unavailable: {}", error.reason()))?;
    if receipt.schema != RECEIPT
        || receipt.scope != request.scope
        || receipt.host != request.host
        || receipt.requested != request.requested
        || !is_digest(&receipt.image_digest)
    {
        return Err(
            "Host offer response does not match the authenticated scope and exact request".into(),
        );
    }
    let code = match &receipt.outcome {
        Outcome::Planned { plan_id } if is_digest(plan_id) && receipt.image.is_some() => 0,
        Outcome::Planned { .. } => return Err("Invalid exact Mac plan receipt".into()),
        _ => 1,
    };
    print(&receipt, args.json)?;
    Ok(code)
}

fn print(value: &impl Serialize, compact: bool) -> Result<i32, String> {
    let output = if compact {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    };
    println!("{}", output.map_err(|error| error.to_string())?);
    Ok(0)
}

pub(super) fn serve(args: ServerArgs) -> Result<i32, String> {
    let command = std::env::var("SSH_ORIGINAL_COMMAND");
    if !matches!(
        command.as_deref(),
        Ok(COMMAND
            | super::lifecycle::SSH_COMMAND
            | allocation::ENROLL
            | allocation::WORKER_STATUS
            | allocation::EXECUTION
            | transport::POOLS
            | transport::ALLOCATIONS)
    ) {
        return Err("Host offer requires an owner-installed SSH forced-command route".into());
    }
    if args.allocation.is_execution_grant() && command.as_deref() != Ok(allocation::EXECUTION) {
        return Err("Mac guest execution grants are scoped to execution proof".into());
    }
    validate_label(&args.scope)?;
    validate_label(&args.name)?;
    if !is_digest(&args.image_digest)
        || [&args.probe, &args.image, &args.storage]
            .iter()
            .any(|path| !path.is_absolute())
    {
        return Err("Host offer policy requires absolute paths and a pinned image digest".into());
    }
    if command.as_deref() != Ok(COMMAND) {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err("Mac allocation enforcement requires an Apple silicon Mac".into());
        }
        return match command.as_deref() {
            Ok(super::lifecycle::SSH_COMMAND) => allocation::serve(&args),
            Ok(allocation::ENROLL) => allocation::serve_enroll(&args),
            Ok(allocation::WORKER_STATUS) => allocation::serve_status(&args),
            Ok(allocation::EXECUTION) => allocation::serve_execution(&args),
            Ok(transport::POOLS) => allocation::inventory(&args, true),
            Ok(transport::ALLOCATIONS) => allocation::inventory(&args, false),
            _ => unreachable!(),
        };
    }
    let request: Request = read_request()?;
    if request.schema != REQUEST
        || request.scope != args.scope
        || request.host != args.name
        || request.requested.instances != 1
        || [
            request.requested.vcpu,
            request.requested.ram_gib,
            request.requested.disk_gib,
        ]
        .contains(&0)
    {
        return Err(
            "Host offer request does not match the authorized scope, host or footprint".into(),
        );
    }
    let mut receipt = Receipt {
        schema: RECEIPT.into(),
        scope: request.scope,
        host: request.host,
        requested: request.requested,
        image_digest: args.image_digest.clone(),
        disk: DiskPolicy {
            guest_min_bytes: u64::from(args.guest_disk_min) * GIB,
            auxiliary_bytes: u64::from(args.auxiliary_disk) * GIB,
            staging_bytes: u64::from(args.staging_disk) * GIB,
            owner_headroom_bytes: u64::from(args.disk_headroom) * GIB,
            available_bytes: None,
        },
        image: None,
        outcome: Outcome::Unavailable {
            reason: Unavailable::UnsupportedHost,
        },
    };
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        receipt.outcome = evaluate(
            &mut receipt,
            || {
                if !args.storage.is_dir() {
                    return None;
                }
                fs2::available_space(&args.storage).ok()
            },
            || probe(&args),
        );
        if matches!(
            receipt.outcome,
            Outcome::Unavailable {
                reason: Unavailable::AllocationEnforcement
            }
        ) && let Some(image) = &receipt.image
            && let Ok(plan_id) = allocation::plan(&args, &receipt, image)
        {
            receipt.outcome = Outcome::Planned { plan_id };
        }
    }
    print(&receipt, true)
}

fn read_request<T: serde::de::DeserializeOwned>() -> Result<T, String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(INPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Reading Mac host request: {error}"))?;
    if bytes.len() as u64 > INPUT_LIMIT {
        return Err("Mac host request exceeded its size limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid Mac host request".into())
}

fn evaluate(
    receipt: &mut Receipt,
    available_space: impl FnOnce() -> Option<u64>,
    probe_image: impl FnOnce() -> Result<ImageRequirements, Unavailable>,
) -> Outcome {
    let Some(available) = available_space() else {
        return Outcome::Unavailable {
            reason: Unavailable::StorageObservation,
        };
    };
    receipt.disk.available_bytes = Some(available);
    let requested_disk = u64::from(receipt.requested.disk_gib) * GIB;
    let minimum_disk =
        receipt.disk.guest_min_bytes + receipt.disk.auxiliary_bytes + receipt.disk.staging_bytes;
    let maximum_disk = available.saturating_sub(receipt.disk.owner_headroom_bytes);
    if requested_disk < minimum_disk || requested_disk > maximum_disk {
        return Outcome::Incompatible {
            dimension: Dimension::DiskBytes,
            requested: requested_disk,
            minimum: minimum_disk,
            maximum: maximum_disk,
        };
    }

    let image = match probe_image() {
        Ok(image)
            if is_digest(&image.hardware_model_digest)
                && is_label(&image.build)
                && (1..=image.maximum_vcpu).contains(&image.minimum_vcpu)
                && (1..=image.maximum_ram_bytes).contains(&image.minimum_ram_bytes) =>
        {
            image
        }
        Ok(_) => {
            return Outcome::Unavailable {
                reason: Unavailable::ImageProbe,
            };
        }
        Err(reason) => return Outcome::Unavailable { reason },
    };
    let limits = [
        (
            Dimension::Vcpu,
            u64::from(receipt.requested.vcpu),
            u64::from(image.minimum_vcpu),
            u64::from(image.maximum_vcpu),
        ),
        (
            Dimension::RamBytes,
            u64::from(receipt.requested.ram_gib) * GIB,
            image.minimum_ram_bytes,
            image.maximum_ram_bytes,
        ),
    ];
    receipt.image = Some(image);
    for (dimension, requested, minimum, maximum) in limits {
        if !(minimum..=maximum).contains(&requested) {
            return Outcome::Incompatible {
                dimension,
                requested,
                minimum,
                maximum,
            };
        }
    }
    Outcome::Unavailable {
        reason: Unavailable::AllocationEnforcement,
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn probe(args: &ServerArgs) -> Result<ImageRequirements, Unavailable> {
    use af_process::{ExitPolicy, run_supervised_captured_bounded_until};

    let mut command = std::process::Command::new(&args.probe);
    command
        .env_clear()
        .current_dir("/")
        .arg(&args.image)
        .arg(&args.image_digest);
    let output = run_supervised_captured_bounded_until(
        &mut command,
        None,
        Instant::now() + Duration::from_secs(85),
        ExitPolicy::KillProcessGroup,
        None,
        INPUT_LIMIT as usize,
    )
    .into_result()
    .map_err(|_| Unavailable::ImageProbe)?;
    if output.truncation.is_truncated() || output.stderr_held {
        return Err(Unavailable::ImageProbe);
    }
    match output.status.code() {
        Some(0) => serde_json::from_slice(&output.stdout).map_err(|_| Unavailable::ImageProbe),
        Some(2) => Err(Unavailable::ImageDigestMismatch),
        Some(3) => Err(Unavailable::UnsupportedImageOrHost),
        _ => Err(Unavailable::ImageProbe),
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn probe(_: &ServerArgs) -> Result<ImageRequirements, Unavailable> {
    Err(Unavailable::UnsupportedHost)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt() -> Receipt {
        Receipt {
            schema: RECEIPT.into(),
            scope: "lab".into(),
            host: "macbook".into(),
            requested: Footprint {
                instances: 1,
                vcpu: 2,
                ram_gib: 4,
                disk_gib: 80,
            },
            image_digest: format!("sha256:{}", "a".repeat(64)),
            disk: DiskPolicy {
                guest_min_bytes: 60 * GIB,
                auxiliary_bytes: GIB,
                staging_bytes: 15 * GIB,
                owner_headroom_bytes: 10 * GIB,
                available_bytes: None,
            },
            image: None,
            outcome: Outcome::Unavailable {
                reason: Unavailable::UnsupportedHost,
            },
        }
    }

    fn requirements() -> ImageRequirements {
        ImageRequirements {
            build: "26B131".into(),
            hardware_model_digest: format!("sha256:{}", "b".repeat(64)),
            minimum_vcpu: 2,
            minimum_ram_bytes: 4 * GIB,
            maximum_vcpu: 8,
            maximum_ram_bytes: 16 * GIB,
        }
    }

    #[test]
    fn refuses_insufficient_disk_before_loading_image() {
        let mut receipt = receipt();
        for (requested, available) in [(75, 100), (80, 89)] {
            receipt.requested.disk_gib = requested;
            let outcome = evaluate(
                &mut receipt,
                || Some(available * GIB),
                || panic!("disk refusal must precede image loading"),
            );
            assert!(matches!(outcome, Outcome::Incompatible {
                dimension: Dimension::DiskBytes, requested: actual, minimum, maximum,
            } if actual == u64::from(requested) * GIB && minimum == 76 * GIB
                && maximum == (available - 10) * GIB));
        }
        assert!(receipt.image.is_none());
    }

    #[test]
    fn image_digest_failure_exposes_no_image_metadata() {
        let mut receipt = receipt();
        let outcome = evaluate(
            &mut receipt,
            || Some(100 * GIB),
            || Err(Unavailable::ImageDigestMismatch),
        );
        assert!(matches!(
            outcome,
            Outcome::Unavailable {
                reason: Unavailable::ImageDigestMismatch
            }
        ));
        assert!(receipt.image.is_none());
    }

    #[test]
    fn reports_exact_image_mismatches_and_holds_readiness() {
        let mut receipt = receipt();
        receipt.requested.vcpu = 1;
        let cpu = evaluate(&mut receipt, || Some(100 * GIB), || Ok(requirements()));
        assert!(matches!(
            cpu,
            Outcome::Incompatible {
                dimension: Dimension::Vcpu,
                requested: 1,
                minimum: 2,
                maximum: 8,
            }
        ));
        receipt.requested.vcpu = 2;
        receipt.requested.ram_gib = 3;
        let ram = evaluate(&mut receipt, || Some(100 * GIB), || Ok(requirements()));
        assert!(matches!(ram, Outcome::Incompatible {
            dimension: Dimension::RamBytes, requested, minimum, ..
        } if requested == 3 * GIB && minimum == 4 * GIB));
        receipt.requested.ram_gib = 4;
        let result = evaluate(&mut receipt, || Some(100 * GIB), || Ok(requirements()));
        assert!(matches!(
            result,
            Outcome::Unavailable {
                reason: Unavailable::AllocationEnforcement
            }
        ));
        assert_eq!(receipt.requested.ram_gib, 4);
        assert_eq!(receipt.image.unwrap().build, "26B131");
    }
}
