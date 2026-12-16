//! Windows confinement policy, descriptor, and safe launcher layer (`unsafe_code = "forbid"`).
//!
//! Models mandatory AppContainer + WFP block-all no-net sandboxing, JobObject
//! kill-on-close process-tree supervision, and `win_ro_mapping` read-only mount
//! handles. The policy and descriptor layer compiles and is unit-tested on all
//! platforms; native Windows process confinement hooks live under `#[cfg(windows)]`
//! with zero `unsafe` blocks and fail closed (`Error::ConfinementUnavailable`) if
//! host confinement prerequisites are absent.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Error;
use crate::protocol::{MountHandle, MountTransport, VerifiedReadOnly, valid_digest};

/// Maximum read-only mapping payload size permitted on `win_ro_mapping` (64 MiB).
pub const MAX_WIN_RO_MAPPING_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum length of a Windows mapping handle identifier.
pub const MAX_MAPPING_HANDLE_ID_LEN: usize = 128;

/// Windows AppContainer capability tokens that MUST remain unconditionally denied.
pub const DENIED_NETWORK_CAPABILITIES: &[&str] = &[
    "internetClient",
    "internetClientServer",
    "privateNetworkClientServer",
    "enterpriseAuthentication",
    "sharedUserCertificates",
];

/// WFP layers on which outbound and inbound traffic are unconditionally blocked.
pub const WFP_BLOCK_ALL_LAYERS: &[&str] = &[
    "FWPM_LAYER_ALE_AUTH_CONNECT_V4",
    "FWPM_LAYER_ALE_AUTH_CONNECT_V6",
    "FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4",
    "FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6",
];

/// Read-only Windows file mapping access flags (`PAGE_READONLY` / `FILE_MAP_READ`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WinMappingAccess {
    PageReadOnly,
    PageReadWrite,
    PageExecuteRead,
    PageExecuteReadWrite,
}

impl WinMappingAccess {
    pub const fn is_strictly_read_only(self) -> bool {
        matches!(self, Self::PageReadOnly)
    }
}

/// Deterministic AppContainer identity derived from tenant and worker profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppContainerProfile {
    pub profile_name: String,
    pub display_name: String,
    pub sid_moniker: String,
    pub denied_capabilities: Vec<String>,
    pub allow_loopback: bool,
    pub read_only_paths: Vec<String>,
}

impl AppContainerProfile {
    /// Construct a network-denied AppContainer profile for a tenant/worker pair.
    pub fn no_net(
        tenant_id: &str,
        worker_profile: &str,
        read_only_paths: Vec<String>,
    ) -> Result<Self, Error> {
        if tenant_id.is_empty()
            || worker_profile.is_empty()
            || tenant_id.len() > 128
            || worker_profile.len() > 128
        {
            return Err(Error::InvalidDeclaration);
        }
        let digest = sha256_hex(&format!(
            "afl/win-appcontainer@1\n{tenant_id}\n{worker_profile}"
        ));
        let suffix = &digest[..16];
        Ok(Self {
            profile_name: format!("af.worker.{suffix}"),
            display_name: format!("AF Confined Worker ({suffix})"),
            sid_moniker: format!("S-1-15-2-{}", &digest[..24]),
            denied_capabilities: DENIED_NETWORK_CAPABILITIES
                .iter()
                .map(|cap| (*cap).to_owned())
                .collect(),
            allow_loopback: false,
            read_only_paths,
        })
    }

    /// Verify that the profile maintains strict no-network isolation.
    pub fn verify_no_net(&self) -> Result<(), Error> {
        if self.allow_loopback || self.profile_name.is_empty() || self.sid_moniker.is_empty() {
            return Err(Error::ConfinementUnavailable);
        }
        for cap in DENIED_NETWORK_CAPABILITIES {
            if !self.denied_capabilities.iter().any(|c| c == cap) {
                return Err(Error::ConfinementUnavailable);
            }
        }
        Ok(())
    }
}

/// Windows Filtering Platform (WFP) block-all no-net policy bound to an AppContainer SID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WfpBlockAllPolicy {
    pub app_container_sid_moniker: String,
    pub layers: Vec<String>,
    pub default_action: String,
    pub permit_exceptions: Vec<String>,
    pub enforce_when_egress_empty: bool,
}

impl WfpBlockAllPolicy {
    /// Build a mandatory block-all WFP policy with zero permit exceptions.
    pub fn block_all(profile: &AppContainerProfile) -> Result<Self, Error> {
        profile.verify_no_net()?;
        Ok(Self {
            app_container_sid_moniker: profile.sid_moniker.clone(),
            layers: WFP_BLOCK_ALL_LAYERS
                .iter()
                .map(|layer| (*layer).to_owned())
                .collect(),
            default_action: "FWP_ACTION_BLOCK".into(),
            permit_exceptions: Vec::new(),
            enforce_when_egress_empty: true,
        })
    }

    /// Verify that no network permit exceptions exist and all 4 ALE layers are blocked.
    pub fn verify_strict(&self) -> Result<(), Error> {
        if self.default_action != "FWP_ACTION_BLOCK"
            || !self.permit_exceptions.is_empty()
            || !self.enforce_when_egress_empty
        {
            return Err(Error::ConfinementUnavailable);
        }
        for layer in WFP_BLOCK_ALL_LAYERS {
            if !self.layers.iter().any(|l| l == layer) {
                return Err(Error::ConfinementUnavailable);
            }
        }
        Ok(())
    }
}

/// Windows JobObject supervision limits ensuring deterministic worker tree termination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobObjectPolicy {
    pub kill_on_job_close: bool,
    pub die_on_unhandled_exception: bool,
    pub active_process_limit: u32,
    pub memory_limit_bytes: u64,
    pub cancel_grace_ms: u64,
}

impl JobObjectPolicy {
    /// Default single-worker JobObject policy with kill-on-close and bounded cancel grace.
    pub fn strict_single_worker(
        memory_limit_bytes: u64,
        cancel_grace: Duration,
    ) -> Result<Self, Error> {
        let cancel_grace_ms =
            u64::try_from(cancel_grace.as_millis()).map_err(|_| Error::InvalidDeclaration)?;
        if memory_limit_bytes == 0 || cancel_grace_ms == 0 {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            kill_on_job_close: true,
            die_on_unhandled_exception: true,
            active_process_limit: 1,
            memory_limit_bytes,
            cancel_grace_ms,
        })
    }

    /// Validate that kill-on-close and bounded process limits cannot be weakened.
    pub fn verify_strict(&self) -> Result<(), Error> {
        if !self.kill_on_job_close
            || !self.die_on_unhandled_exception
            || self.active_process_limit == 0
            || self.memory_limit_bytes == 0
            || self.cancel_grace_ms == 0
        {
            return Err(Error::ConfinementUnavailable);
        }
        Ok(())
    }
}

/// Complete Windows no-net sandbox specification combining AppContainer, WFP, and JobObject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsSandboxSpec {
    pub program: PathBuf,
    pub app_container: AppContainerProfile,
    pub wfp: WfpBlockAllPolicy,
    pub job_object: JobObjectPolicy,
    pub clear_environment: bool,
    pub named_pipe_endpoint: Option<String>,
}

impl WindowsSandboxSpec {
    /// Build and validate a complete fail-closed Windows confinement specification.
    pub fn new(
        program: PathBuf,
        app_container: AppContainerProfile,
        job_object: JobObjectPolicy,
        named_pipe_endpoint: Option<String>,
    ) -> Result<Self, Error> {
        if program.as_os_str().is_empty() {
            return Err(Error::InvalidDeclaration);
        }
        let wfp = WfpBlockAllPolicy::block_all(&app_container)?;
        job_object.verify_strict()?;
        if let Some(pipe) = &named_pipe_endpoint
            && !pipe.starts_with(r"\\.\pipe\af-")
        {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            program,
            app_container,
            wfp,
            job_object,
            clear_environment: true,
            named_pipe_endpoint,
        })
    }

    /// Re-verify all confinement invariants prior to launch.
    pub fn verify(&self) -> Result<(), Error> {
        if !self.clear_environment || self.program.as_os_str().is_empty() {
            return Err(Error::ConfinementUnavailable);
        }
        self.app_container.verify_no_net()?;
        self.wfp.verify_strict()?;
        self.job_object.verify_strict()?;
        if self.wfp.app_container_sid_moniker != self.app_container.sid_moniker {
            return Err(Error::ConfinementUnavailable);
        }
        Ok(())
    }

    /// Prepare a confined Windows launcher command (safe Rust, zero `unsafe`).
    ///
    /// On Windows, requires an absolute host-selected confinement helper binary
    /// (`AF_WIN_CONFINEMENT_HELPER`) or fails closed with `Error::ConfinementUnavailable`.
    /// Never falls back to unconfined execution.
    #[cfg(windows)]
    pub fn prepare_command(&self) -> Result<std::process::Command, Error> {
        self.verify()?;
        let helper = std::env::var_os("AF_WIN_CONFINEMENT_HELPER")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
            .ok_or(Error::ConfinementUnavailable)?;
        if self.named_pipe_endpoint.is_some()
            || !self.program.is_absolute()
            || self.app_container.read_only_paths.len() > 1
            || self
                .app_container
                .read_only_paths
                .iter()
                .any(|path| !Path::new(path).is_absolute())
            || self.job_object.active_process_limit != 1
        {
            return Err(Error::ConfinementUnavailable);
        }
        let mut command = std::process::Command::new(helper);
        command
            .env_clear()
            .arg(self.job_object.memory_limit_bytes.to_string())
            .arg(
                self.app_container
                    .read_only_paths
                    .first()
                    .map_or("", String::as_str),
            )
            .arg(&self.program);
        Ok(command)
    }

    /// On non-Windows hosts, native Windows launch is unavailable and fails closed.
    #[cfg(not(windows))]
    pub fn prepare_command(&self) -> Result<std::process::Command, Error> {
        self.verify()?;
        Err(Error::ConfinementUnavailable)
    }
}

/// Verified read-only Windows file mapping descriptor (`win_ro_mapping`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinRoMapping {
    pub name: String,
    pub mapping_handle_id: String,
    pub digest: String,
    pub size_bytes: u64,
    pub access: WinMappingAccess,
    pub artifact_ref: Option<String>,
}

impl WinRoMapping {
    /// Construct a `win_ro_mapping` descriptor after verifying digest, size, and strictly
    /// read-only mapping access flags (`PAGE_READONLY`).
    pub fn new(
        name: impl Into<String>,
        mapping_handle_id: impl Into<String>,
        payload: &[u8],
        expected_digest: &str,
        access: WinMappingAccess,
        artifact_ref: Option<String>,
    ) -> Result<Self, Error> {
        let name = name.into();
        let mapping_handle_id = mapping_handle_id.into();
        if name.is_empty() || !access.is_strictly_read_only() {
            return Err(Error::InvalidDeclaration);
        }
        validate_mapping_handle_id(&mapping_handle_id)?;
        let size_bytes = u64::try_from(payload.len()).map_err(|_| Error::InvalidDeclaration)?;
        if size_bytes > MAX_WIN_RO_MAPPING_BYTES {
            return Err(Error::InvalidDeclaration);
        }
        if !valid_digest(expected_digest) {
            return Err(Error::InvalidDeclaration);
        }
        let actual_digest = format!("sha256:{}", sha256_hex_bytes(payload));
        if actual_digest != expected_digest {
            return Err(Error::MountUnavailable);
        }
        Ok(Self {
            name,
            mapping_handle_id,
            digest: actual_digest,
            size_bytes,
            access,
            artifact_ref,
        })
    }

    /// Convert this verified descriptor into the normative `afl-harness@1` `MountHandle`.
    pub fn into_mount_handle(self) -> Result<MountHandle, Error> {
        if !self.access.is_strictly_read_only() || !valid_digest(&self.digest) {
            return Err(Error::InvalidDeclaration);
        }
        validate_mapping_handle_id(&self.mapping_handle_id)?;
        Ok(MountHandle {
            name: self.name,
            digest: self.digest,
            size_bytes: self.size_bytes,
            artifact_ref: self.artifact_ref,
            transport: MountTransport::WinRoMapping {
                mapping_handle_id: self.mapping_handle_id,
                verified_ro: VerifiedReadOnly,
            },
        })
    }
}

/// Validate a Windows mapping handle identifier (`winmap-<hex>` or safe handle token).
pub fn validate_mapping_handle_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > MAX_MAPPING_HANDLE_ID_LEN
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::InvalidDeclaration);
    }
    Ok(())
}

/// Build a safe default Windows sandbox specification for a worker program path.
pub fn default_windows_sandbox(
    program: &Path,
    tenant_id: &str,
    worker_profile: &str,
) -> Result<WindowsSandboxSpec, Error> {
    let app_container = AppContainerProfile::no_net(tenant_id, worker_profile, Vec::new())?;
    let job_object =
        JobObjectPolicy::strict_single_worker(512 * 1024 * 1024, Duration::from_secs(5))?;
    WindowsSandboxSpec::new(program.to_path_buf(), app_container, job_object, None)
}

fn sha256_hex(input: &str) -> String {
    sha256_hex_bytes(input.as_bytes())
}

fn sha256_hex_bytes(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appcontainer_and_wfp_enforce_mandatory_block_all_no_net() {
        let profile =
            AppContainerProfile::no_net("tenant-acme", "issue-sync-ref", vec![r"C:\af\ro".into()])
                .unwrap();
        assert!(!profile.allow_loopback);
        assert!(profile.sid_moniker.starts_with("S-1-15-2-"));
        profile.verify_no_net().unwrap();

        let wfp = WfpBlockAllPolicy::block_all(&profile).unwrap();
        assert_eq!(wfp.default_action, "FWP_ACTION_BLOCK");
        assert!(wfp.permit_exceptions.is_empty());
        assert!(wfp.enforce_when_egress_empty);
        wfp.verify_strict().unwrap();

        // Any permit exception or loopback allowance must fail closed.
        let mut weakened_wfp = wfp.clone();
        weakened_wfp.permit_exceptions.push("127.0.0.1".into());
        assert_eq!(
            weakened_wfp.verify_strict(),
            Err(Error::ConfinementUnavailable)
        );

        let mut weakened_profile = profile.clone();
        weakened_profile.allow_loopback = true;
        assert_eq!(
            weakened_profile.verify_no_net(),
            Err(Error::ConfinementUnavailable)
        );
    }

    #[test]
    fn job_object_enforces_kill_on_close_and_single_worker_limit() {
        let job = JobObjectPolicy::strict_single_worker(256 * 1024 * 1024, Duration::from_secs(3))
            .unwrap();
        assert!(job.kill_on_job_close);
        assert!(job.die_on_unhandled_exception);
        assert_eq!(job.active_process_limit, 1);
        job.verify_strict().unwrap();

        let mut weakened = job.clone();
        weakened.kill_on_job_close = false;
        assert_eq!(weakened.verify_strict(), Err(Error::ConfinementUnavailable));
    }

    #[test]
    fn win_ro_mapping_verifies_digest_and_rejects_writable_access() {
        let payload = b"immutable-artifact-bytes";
        let digest = format!("sha256:{}", sha256_hex_bytes(payload));

        let mapping = WinRoMapping::new(
            "cue_sheet",
            "winmap-0000abcd",
            payload,
            &digest,
            WinMappingAccess::PageReadOnly,
            Some(format!("artifact:{digest}@application/json:24")),
        )
        .unwrap();
        let handle = mapping.into_mount_handle().unwrap();
        assert_eq!(
            handle.transport,
            MountTransport::WinRoMapping {
                mapping_handle_id: "winmap-0000abcd".into(),
                verified_ro: VerifiedReadOnly,
            }
        );

        // Writable access must be rejected.
        assert_eq!(
            WinRoMapping::new(
                "cue_sheet",
                "winmap-0000abcd",
                payload,
                &digest,
                WinMappingAccess::PageReadWrite,
                None,
            ),
            Err(Error::InvalidDeclaration)
        );

        // Digest mismatch must be rejected.
        assert_eq!(
            WinRoMapping::new(
                "cue_sheet",
                "winmap-0000abcd",
                b"tampered",
                &digest,
                WinMappingAccess::PageReadOnly,
                None,
            ),
            Err(Error::MountUnavailable)
        );
    }

    #[test]
    fn sandbox_spec_rejects_untrusted_pipe_and_never_falls_back_unconfined() {
        let profile = AppContainerProfile::no_net("tenant-acme", "worker", vec![]).unwrap();
        let job = JobObjectPolicy::strict_single_worker(128 * 1024 * 1024, Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            WindowsSandboxSpec::new(
                PathBuf::from(r"C:\af\worker.exe"),
                profile.clone(),
                job.clone(),
                Some(r"\\.\pipe\untrusted".into()),
            ),
            Err(Error::InvalidDeclaration)
        );

        let spec = WindowsSandboxSpec::new(
            PathBuf::from(r"C:\af\worker.exe"),
            profile,
            job,
            Some(r"\\.\pipe\af-worker-1".into()),
        )
        .unwrap();
        spec.verify().unwrap();
        #[cfg(not(windows))]
        assert_eq!(
            spec.prepare_command().unwrap_err(),
            Error::ConfinementUnavailable
        );
    }
}
