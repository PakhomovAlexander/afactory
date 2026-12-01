//! Worker enrollment and guest execution use separate exact-session SSH grants.

use std::io::Read;
use std::time::{Duration, Instant};

use af_contracts::fleet::lifecycle::Phase;
use af_contracts::is_digest;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Controller, Grant, digest};
use crate::fleet::{Binding, Config, host_offer, validate_label};

pub(in crate::fleet) const ENROLL: &str = "af cluster mac-enroll-v1";
pub(in crate::fleet) const STATUS: &str = "af cluster mac-status-v1";
pub(in crate::fleet) const EXECUTION: &str = "af cluster mac-execution-v1";
const EXECUTION_CREDENTIAL: &str = "mac-execution";
const EXECUTION_REQUEST: &str = "af/mac-execution-request@1";
const REQUEST: &str = "af/mac-enrollment-request@1";
const RESPONSE: &str = "af/mac-workers@1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Role {
    Compute,
}

#[derive(Debug, Args)]
pub(in crate::fleet) struct EnrollArgs {
    /// Select the connected Mac fleet context
    #[arg(long)]
    context: String,
    /// Exact AF-owned Mac allocation ID
    #[arg(long)]
    allocation: String,
    /// Worker role authorized by the local supervisor session
    #[arg(long)]
    role: Role,
    /// Local SSH identity for the separate worker enrollment grant
    #[arg(long, default_value = "mac-worker")]
    credential_ref: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema: String,
    scope: String,
    allocation: String,
    role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Worker {
    worker_id: String,
    allocation_id: String,
    host: String,
    guest: String,
    session: String,
    os: String,
    arch: String,
    role: Role,
    runtime: String,
}

impl Worker {
    pub(crate) fn valid(&self) -> bool {
        super::is_label(&self.host)
            && self.os == "macos"
            && self.arch == "aarch64"
            && [
                &self.worker_id,
                &self.allocation_id,
                &self.guest,
                &self.session,
                &self.runtime,
            ]
            .into_iter()
            .all(|id| is_digest(id))
    }

    pub(crate) fn metadata_label(&self) -> Option<&str> {
        self.worker_id.strip_prefix("sha256:")
    }

    fn matches_grant(&self, policy: &super::HostPolicy) -> bool {
        policy.worker_allocation.as_deref() == Some(&self.allocation_id)
            && policy.worker_session.as_deref() == Some(&self.session)
            && policy.worker_runtime.as_deref() == Some(&self.runtime)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionRequest {
    schema: String,
    scope: String,
    worker: Worker,
    boot_digest: String,
}

fn local_boot_digest() -> Result<String, String> {
    // Production enrollment accepts only macOS arm64 evidence from the owner-pinned
    // guest probe. Linux's local boot ID lets disposable supervisors exercise this protocol.
    #[cfg(target_os = "linux")]
    let boot = std::fs::read("/proc/sys/kernel/random/boot_id").map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    let boot = {
        let mut command = std::process::Command::new("/usr/sbin/sysctl");
        command.args(["-n", "kern.bootsessionuuid"]).env_clear();
        let output = af_process::run_supervised_captured_bounded_until(
            &mut command,
            None,
            Instant::now() + Duration::from_secs(2),
            af_process::ExitPolicy::KillProcessGroup,
            None,
            128,
        )
        .into_result()
        .map_err(|_| "Cannot read local macOS boot identity")?;
        if !output.status.success() || output.truncation.is_truncated() || output.stderr_held {
            return Err("Cannot read local macOS boot identity".into());
        }
        output.stdout
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let boot = Vec::<u8>::new();
    let boot = std::str::from_utf8(&boot)
        .map_err(|error| error.to_string())?
        .trim();
    if boot.len() != 36 || !boot.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err("Cannot read local guest boot identity".into());
    }
    Ok(format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(boot.to_ascii_lowercase()))
    ))
}

pub(in crate::fleet) fn verify_execution(
    config: &Config,
    binding: &Binding,
    worker: &Worker,
) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut executable = std::fs::File::open(executable).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = executable.read(&mut buffer).map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    if worker.runtime != format!("sha256:{}", af_contracts::hex::encode(&digest.finalize())) {
        return Err("Run the Task with the pinned AF runtime inside the enrolled Mac guest".into());
    }
    let request = ExecutionRequest {
        schema: EXECUTION_REQUEST.into(),
        scope: binding.descriptor.scope.clone(),
        worker: worker.clone(),
        boot_digest: local_boot_digest()?,
    };
    let status = read(
        config,
        binding,
        EXECUTION_CREDENTIAL,
        EXECUTION,
        Some(&request),
    )?;
    if !matches!(status.workers.as_slice(), [result] if result.ready && &result.worker == worker) {
        return Err("The executing Task is outside the enrolled Mac guest session".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    schema: String,
    scope: String,
    host: String,
    workers: Vec<Readiness>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Readiness {
    worker: Worker,
    ready: bool,
}

pub(in crate::fleet) fn enroll(config: &Config, args: EnrollArgs) -> Result<i32, String> {
    validate_label(&args.context)?;
    validate_label(&args.credential_ref)?;
    let binding = config
        .binding(&args.context)?
        .ok_or("Connect the owner-provided Mac fleet context first")?;
    if binding.credential_ref == args.credential_ref || !is_digest(&args.allocation) {
        return Err(
            "Enrollment requires a distinct worker grant and an exact allocation ID".into(),
        );
    }
    let request = Request {
        schema: REQUEST.into(),
        scope: binding.descriptor.scope.clone(),
        allocation: args.allocation,
        role: args.role,
    };
    let response = read(
        config,
        &binding,
        &args.credential_ref,
        ENROLL,
        Some(&request),
    )?;
    if !matches!(response.workers.as_slice(), [result]
        if result.ready && result.worker.allocation_id == request.allocation
            && result.worker.role == request.role)
    {
        return Err("Mac enrollment receipt does not confirm the exact allocation and role".into());
    }
    host_offer::print(&response, true)
}

pub(in crate::fleet) fn status(
    config: &Config,
    binding: &Binding,
    credential: Option<&str>,
) -> Result<i32, String> {
    let credential = credential.unwrap_or(&binding.credential_ref);
    validate_label(credential)?;
    host_offer::print(
        &read(config, binding, credential, STATUS, None::<&Request>)?,
        true,
    )
}

pub(in crate::fleet) fn eligible(
    config: &Config,
    binding: &Binding,
    host: &str,
    os: &str,
) -> Result<Option<Worker>, String> {
    let status = read(
        config,
        binding,
        &binding.credential_ref,
        STATUS,
        None::<&Request>,
    )?;
    let mut matches = status
        .workers
        .into_iter()
        .filter(|row| {
            row.ready
                && row.worker.host == host
                && row.worker.os == os
                && row.worker.arch == "aarch64"
                && row.worker.role == Role::Compute
        })
        .map(|row| row.worker);
    let worker = matches.next();
    if matches.next().is_some() {
        return Err("Mac worker response reports multiple ready guests for the host slot".into());
    }
    Ok(worker)
}

pub(in crate::fleet) fn registered(
    config: &Config,
    binding: &Binding,
    label: &str,
) -> Result<Worker, String> {
    let mut workers = read(
        config,
        binding,
        &binding.credential_ref,
        STATUS,
        None::<&Request>,
    )?
    .workers
    .into_iter()
    .filter(|row| row.worker.metadata_label() == Some(label));
    match (workers.next(), workers.next()) {
        (Some(row), None) if row.ready => Ok(row.worker),
        _ => Err("Mac worker label has no unique ready enrollment".into()),
    }
}

fn read(
    config: &Config,
    binding: &Binding,
    credential: &str,
    command: &'static str,
    request: Option<&impl Serialize>,
) -> Result<Status, String> {
    let bytes = request
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|error| error.to_string())?;
    let response: Status = binding
        .descriptor
        .management
        .request(
            &config.management_key(credential),
            command,
            bytes,
            Instant::now() + Duration::from_secs(20),
        )
        .map_err(|error| format!("Mac worker route unavailable: {}", error.reason()))?;
    if response.schema != RESPONSE
        || response.scope != binding.descriptor.scope
        || !super::is_label(&response.host)
        || response.workers.iter().any(|row| {
            let worker = &row.worker;
            worker.host != response.host || !worker.valid()
        })
    {
        return Err("Mac worker response scope or host mismatch".into());
    }
    Ok(response)
}

pub(in crate::fleet) fn serve_enroll(args: &host_offer::ServerArgs) -> Result<i32, String> {
    let request: Request = host_offer::read_request()?;
    let mut controller = Controller::open(args)?;
    if request.schema != REQUEST
        || request.scope != args.scope
        || controller.grant != Grant::Worker
        || args.allocation.worker_allocation.as_deref() != Some(&request.allocation)
    {
        return Err("Exact Mac worker enrollment grant required".into());
    }
    let allocation = controller.allocation(&request.allocation)?;
    let worker = controller.current_worker(allocation, request.role)?;
    if !worker.matches_grant(&args.allocation) {
        return Err(
            "Worker grant does not authorize the live supervisor session and runtime".into(),
        );
    }
    if allocation.worker.as_ref() != Some(&worker) {
        controller
            .journal
            .allocations
            .get_mut(&request.allocation)
            .expect("observed allocation")
            .worker = Some(worker.clone());
        controller.save()?;
    }
    host_offer::print(
        &Status {
            schema: RESPONSE.into(),
            scope: args.scope.clone(),
            host: args.name.clone(),
            workers: vec![Readiness {
                worker,
                ready: true,
            }],
        },
        true,
    )
}

pub(in crate::fleet) fn serve_status(args: &host_offer::ServerArgs) -> Result<i32, String> {
    let controller = Controller::open(args)?;
    if !controller.grant.allows_inventory() {
        return Err("Mac worker inventory grant required".into());
    }
    let workers = controller
        .journal
        .allocations
        .values()
        .filter_map(|allocation| {
            let worker = allocation.worker.as_ref()?;
            let fresh = controller.current_worker(allocation, worker.role).ok();
            Some(Readiness {
                worker: worker.clone(),
                ready: fresh.as_ref() == Some(worker),
            })
        })
        .collect();
    host_offer::print(
        &Status {
            schema: RESPONSE.into(),
            scope: args.scope.clone(),
            host: args.name.clone(),
            workers,
        },
        true,
    )
}

pub(in crate::fleet) fn serve_execution(args: &host_offer::ServerArgs) -> Result<i32, String> {
    let request: ExecutionRequest = host_offer::read_request()?;
    let controller = Controller::open(args)?;
    if request.schema != EXECUTION_REQUEST
        || request.scope != args.scope
        || controller.grant != Grant::Execution
        || !request.worker.matches_grant(&args.allocation)
        || !is_digest(&request.boot_digest)
    {
        return Err("Exact Mac guest execution grant and boot proof required".into());
    }
    let allocation = controller.allocation(&request.worker.allocation_id)?;
    if allocation.worker.as_ref() != Some(&request.worker)
        || controller.current_worker_for_boot(
            allocation,
            request.worker.role,
            Some(&request.boot_digest),
        )? != request.worker
    {
        return Err("The executing Task is outside the enrolled Mac guest session".into());
    }
    host_offer::print(
        &Status {
            schema: RESPONSE.into(),
            scope: args.scope.clone(),
            host: args.name.clone(),
            workers: vec![Readiness {
                worker: request.worker,
                ready: true,
            }],
        },
        true,
    )
}

impl Controller<'_> {
    fn current_worker(&self, allocation: &super::Allocation, role: Role) -> Result<Worker, String> {
        self.current_worker_for_boot(allocation, role, None)
    }

    fn current_worker_for_boot(
        &self,
        allocation: &super::Allocation,
        role: Role,
        boot_digest: Option<&str>,
    ) -> Result<Worker, String> {
        if allocation.phase != Phase::Allocated {
            return Err("Worker enrollment requires an active Mac allocation".into());
        }
        let observed = match boot_digest {
            Some(boot) => {
                self.supervisor
                    .verify(&allocation.allocation_id, &allocation.spec, boot)?
            }
            None => self
                .supervisor
                .observe(&allocation.allocation_id, &allocation.spec)?,
        };
        if !observed.running || allocation.guest.as_ref() != Some(&observed.guest) {
            return Err("The recorded Mac guest is unavailable".into());
        }
        let session = observed
            .session
            .ok_or("Guest worker runtime proof unavailable")?;
        if session.os != "macos" || session.arch != "aarch64" {
            return Err("Mac compute enrollment requires a verified macOS arm64 guest".into());
        }
        let worker_id = digest(&(&self.journal.policy, &allocation.allocation_id, role))?;
        Ok(Worker {
            worker_id,
            allocation_id: allocation.allocation_id.clone(),
            host: self.args.name.clone(),
            guest: observed.guest,
            session: session.id,
            os: session.os,
            arch: session.arch,
            role,
            runtime: session.runtime,
        })
    }
}
