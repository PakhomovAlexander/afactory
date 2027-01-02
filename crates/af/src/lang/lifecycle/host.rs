use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use afl_engine::approval::{self, KeyQuorum, Proof, TrustAnchor, VerifiedTrust};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Result, TrustDevInit, emit, host_failure, io_failure, refused, text};

const HOST_ADMISSION: &str = "/etc/af/host-admission.toml";
const DEV_SCHEMA: &str = "afl/unsafe-local-trust@1";
const DEV_PRINCIPAL: &str = "principal:afl-local-dev";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Host {
    #[serde(default)]
    pub(super) allow_unsafe_local_trust: bool,
    anchor: Option<TrustAnchor>,
    #[serde(default)]
    actors: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) revoked_principals: BTreeSet<String>,
    #[serde(default)]
    pub(super) require_inputs_signature: bool,
    pub(super) execution: Option<super::execution::Configuration>,
    pub(super) cluster: Option<super::cluster_slot::Configuration>,
    #[serde(default, rename = "simulation_repositories")]
    _simulation_repositories: Vec<afl_ir::trust::RepositoryCapture>,
    #[cfg(test)]
    #[serde(skip)]
    pub(super) publication_revocation_file: Option<std::path::PathBuf>,
    #[serde(skip)]
    pub(super) admission_loaded: bool,
    #[serde(skip)]
    pub(super) system_profiles: Vec<super::provider_profiles::ProviderProfile>,
    #[serde(skip)]
    pub(super) user_profiles: Vec<super::provider_profiles::ProviderProfile>,
    #[serde(skip)]
    pub(super) bound_grant: Option<crate::auth::BoundUserGrant>,
    #[serde(skip)]
    pub(super) readonly_workspace_override: Option<std::path::PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DevTrust {
    schema: String,
    anchor: TrustAnchor,
    trust: String,
}

impl Host {
    pub(super) fn load() -> Result<Self> {
        let (mut host, admission_loaded) = match Self::read(None)? {
            Some(host) => (host, true),
            None => (Self::default(), false),
        };
        host.admission_loaded = admission_loaded;
        host.system_profiles = super::provider_profiles::load_system_profiles()?;
        let drop_in_repos = super::repository_profiles::load_system_repositories()?;
        if host.execution.is_none()
            && (!host.system_profiles.is_empty() || !drop_in_repos.is_empty())
        {
            host.execution = Some(super::execution::Configuration::default_for_profiles());
        }
        if !drop_in_repos.is_empty()
            && let Some(execution) = host.execution.as_mut()
        {
            execution.merge_local_repositories(drop_in_repos)?;
        }
        Ok(host)
    }

    pub(super) fn admission_loaded(&self) -> bool {
        self.admission_loaded
    }

    pub(super) fn has_trust_anchor(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn has_actor_for_euid(&self, euid: u32) -> bool {
        self.actors.contains_key(&euid.to_string())
    }

    pub(super) fn attach_user_grant(&mut self, grant: crate::auth::BoundUserGrant) -> Result<()> {
        self.user_profiles = super::provider_profiles::load_user_profiles()?;
        self.bound_grant = Some(grant);
        if self.execution.is_none() {
            self.execution = Some(super::execution::Configuration::default_for_profiles());
        }
        Ok(())
    }

    pub(super) fn resolve_antigravity(
        &self,
        alias: &str,
        env_provider: &crate::lang::config::Provider,
        wants_readonly_workspace: bool,
        unsafe_local: bool,
    ) -> Option<super::provider::antigravity::Configuration> {
        let user_grant_local = unsafe_local && self.bound_grant.is_some();
        let user_ws = |profile_ws: &Option<std::path::PathBuf>| {
            if wants_readonly_workspace {
                self.readonly_workspace_override
                    .clone()
                    .or_else(|| profile_ws.clone())
            } else {
                None
            }
        };
        let system_ws = |profile_ws: &Option<std::path::PathBuf>| {
            if !wants_readonly_workspace {
                return None;
            }
            if user_grant_local {
                profile_ws
                    .clone()
                    .or_else(|| self.readonly_workspace_override.clone())
            } else {
                profile_ws.clone()
            }
        };
        if user_grant_local
            && let Some(cfg) = self
                .user_profiles
                .iter()
                .find(|p| p.matches(alias, env_provider))
                .map(|p| p.to_antigravity(env_provider, user_ws(&p.readonly_workspace), true))
        {
            return Some(cfg);
        }
        if let Some(explicit) = self
            .execution
            .as_ref()
            .and_then(|e| e.antigravity_explicit(alias))
        {
            let mut cfg = explicit.clone();
            if wants_readonly_workspace && cfg.readonly_workspace.is_none() && user_grant_local {
                cfg.readonly_workspace = self.readonly_workspace_override.clone();
            }
            return Some(cfg);
        }
        // Strict signed runs and host-admitted runs may only use root-admitted system profiles
        // and their host-admitted workspace, never user-owned profiles or CLI overrides.
        self.system_profiles
            .iter()
            .find(|p| p.matches(alias, env_provider))
            .map(|p| p.to_antigravity(env_provider, system_ws(&p.readonly_workspace), false))
    }

    pub(super) fn resolve_codex_subscription(
        &self,
        alias: &str,
        env_provider: &crate::lang::config::Provider,
        wants_readonly_workspace: bool,
        unsafe_local: bool,
    ) -> Option<super::provider::codex_subscription::Configuration> {
        let user_grant_local = unsafe_local && self.bound_grant.is_some();
        let user_ws = |profile_ws: &Option<std::path::PathBuf>| {
            if wants_readonly_workspace {
                self.readonly_workspace_override
                    .clone()
                    .or_else(|| profile_ws.clone())
            } else {
                None
            }
        };
        let system_ws = |profile_ws: &Option<std::path::PathBuf>| {
            if !wants_readonly_workspace {
                return None;
            }
            if user_grant_local {
                profile_ws
                    .clone()
                    .or_else(|| self.readonly_workspace_override.clone())
            } else {
                profile_ws.clone()
            }
        };
        if user_grant_local
            && let Some(cfg) = self
                .user_profiles
                .iter()
                .find(|p| p.matches(alias, env_provider))
                .map(|p| {
                    p.to_codex_subscription(env_provider, user_ws(&p.readonly_workspace), true)
                })
        {
            return Some(cfg);
        }
        if let Some(explicit) = self
            .execution
            .as_ref()
            .and_then(|e| e.codex_subscription_explicit(alias))
        {
            let mut cfg = explicit.clone();
            if wants_readonly_workspace && cfg.readonly_workspace.is_none() && user_grant_local {
                cfg.readonly_workspace = self.readonly_workspace_override.clone();
            }
            return Some(cfg);
        }
        // Strict signed runs and host-admitted runs may only use root-admitted system profiles
        // and their host-admitted workspace, never user-owned profiles or CLI overrides.
        self.system_profiles
            .iter()
            .find(|p| p.matches(alias, env_provider))
            .map(|p| p.to_codex_subscription(env_provider, system_ws(&p.readonly_workspace), false))
    }

    pub(super) fn publication_revocations(&self) -> Result<BTreeSet<String>> {
        #[cfg(test)]
        let path = self.publication_revocation_file.as_deref();
        #[cfg(not(test))]
        let path = None;
        let mut current = Self::read(path)?
            .ok_or_else(|| {
                io_failure(io::Error::new(
                    io::ErrorKind::NotFound,
                    "publication host admission is unavailable",
                ))
            })?
            .revoked_principals;
        current.extend(self.revoked_principals.iter().cloned());
        Ok(current)
    }

    fn read(path: Option<&Path>) -> Result<Option<Self>> {
        #[cfg(test)]
        if path.is_none()
            && let Some(path) = std::env::var_os("AF_TEST_AFL_HOST_FILE")
        {
            let path = std::path::PathBuf::from(path);
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(io_failure(error)),
            };
            let raw = text(file)?;
            return parse_host_admission(&path, &raw).map(Some);
        }
        let canonical = match canonicalize(path.unwrap_or(Path::new(HOST_ADMISSION))) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(io_failure(error)),
        };
        #[cfg(test)]
        let file = match path {
            Some(_) => super::open_regular(&canonical)?,
            None => root_file(&canonical)?,
        };
        #[cfg(not(test))]
        let file = root_file(&canonical)?;
        let raw = text(file)?;
        parse_host_admission(&canonical, &raw).map(Some)
    }

    pub(super) fn actor(&self, unsafe_local: bool) -> Result<String> {
        if unsafe_local {
            return Ok(DEV_PRINCIPAL.into());
        }
        self.actors
            .get(&nix::unistd::geteuid().as_raw().to_string())
            .cloned()
            .ok_or_else(|| refused("the host has no principal for this effective user"))
    }

    pub(super) fn permits_host_sinks(&self, unsafe_local: bool) -> bool {
        !unsafe_local || self.allow_unsafe_local_trust
    }

    fn admitted_repositories(&self) -> super::execution::AdmittedRepositories {
        let mut admitted = self
            .execution
            .as_ref()
            .map(super::execution::Configuration::admitted_repositories)
            .unwrap_or_default();
        for profile in &self.system_profiles {
            admitted.record_subscription_scope(None, &profile.allowed_repositories);
        }
        admitted
    }

    fn verify_dev_trust(&self, value: toml::Table, now: i64) -> Result<(VerifiedTrust, bool)> {
        let dev: DevTrust = value.try_into().map_err(refused)?;
        let verified = VerifiedTrust::verify(&dev.trust, &dev.anchor, now)
            .map_err(trust_verification_failure)?;
        if !self.allow_unsafe_local_trust {
            let admitted = self.admitted_repositories();
            verified
                .check_grant_scoped_local_dev(DEV_PRINCIPAL, &admitted.specific_lower)
                .map_err(refused)?;
            if admitted.all {
                return Err(refused(
                    "grant-scoped unsafe local trust cannot target a host-admitted repository without host allow_unsafe_local_trust = true",
                ));
            }
        }
        Ok((verified, true))
    }

    pub(super) fn verify(
        &self,
        bytes: &str,
        opt_in: bool,
        now: i64,
    ) -> Result<(VerifiedTrust, bool)> {
        let value: toml::Table = toml::from_str(bytes).map_err(refused)?;
        if value.get("schema").and_then(toml::Value::as_str) == Some(DEV_SCHEMA) {
            if !opt_in || (!self.allow_unsafe_local_trust && self.bound_grant.is_none()) {
                return Err(refused(
                    "unsafe local trust requires host admission and --allow-unsafe-local-trust (or a grant-bound `af lang run`)",
                ));
            }
            return self.verify_dev_trust(value, now);
        }
        let anchor = self
            .anchor
            .as_ref()
            .ok_or_else(|| refused("no host AFL trust anchor is configured"))?;
        Ok((
            VerifiedTrust::verify(bytes, anchor, now).map_err(trust_verification_failure)?,
            false,
        ))
    }

    /// Verify a trust document solely for preflight owner extraction in `af lang run`
    /// before user-grant reservation runs. Production `afl-trust/1` documents still
    /// verify against the host anchor; when `allow_unsafe_local_trust = false`,
    /// `afl/unsafe-local-trust@1` requires a grant-bound local run AND must satisfy all
    /// `check_grant_scoped_local_dev` invariants (sole `principal:afl-local-dev`,
    /// `allow_self_approval = true`, read-only/pure/agent-only effects, concrete repo
    /// disjoint from all host-admitted repositories). Execution admission still enforces
    /// `Self::verify` after grant reservation.
    pub(super) fn verify_for_preflight(
        &self,
        bytes: &str,
        grant_bound_opt_in: bool,
        now: i64,
    ) -> Result<(VerifiedTrust, bool)> {
        let value: toml::Table = toml::from_str(bytes).map_err(refused)?;
        if value.get("schema").and_then(toml::Value::as_str) == Some(DEV_SCHEMA) {
            if !self.allow_unsafe_local_trust && !grant_bound_opt_in {
                return Err(refused(
                    "unsafe local trust requires host admission and --allow-unsafe-local-trust (or a grant-bound `af lang run`)",
                ));
            }
            return self.verify_dev_trust(value, now);
        }
        self.verify(bytes, false, now)
    }
}

pub(super) fn safe_toml_parse_error(
    kind: &str,
    path: &Path,
    raw: &str,
    error: &toml::de::Error,
) -> String {
    let location = error.span().map(|span| {
        let mut start = span.start.min(raw.len());
        while start > 0 && !raw.is_char_boundary(start) {
            start -= 1;
        }
        let prefix = &raw[..start];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        format!("line {line}, column {col}")
    });
    let message = error.message();
    let category = if message.contains("unknown field `codex_subscription`") {
        "unknown field `codex_subscription` (hint: use plural `[execution.codex_subscriptions.<alias>]`)"
    } else if message.starts_with("unknown field") {
        "unknown configuration field"
    } else if message.starts_with("missing field") {
        "missing required configuration field"
    } else if message.starts_with("duplicate key") {
        "duplicate configuration key"
    } else if message.starts_with("invalid type") {
        "invalid value type"
    } else if message.starts_with("invalid value") {
        "invalid configuration value"
    } else if message.starts_with("unknown variant") {
        "unknown configuration variant"
    } else {
        "invalid TOML syntax or configuration schema"
    };
    match location {
        Some(loc) => format!("invalid {kind} '{}' at {loc}: {category}", path.display()),
        None => format!("invalid {kind} '{}': {category}", path.display()),
    }
}

fn parse_host_admission(path: &Path, raw: &str) -> Result<Host> {
    toml::from_str(raw)
        .map_err(|error| refused(safe_toml_parse_error("host admission", path, raw, &error)))
}

fn trust_verification_failure(error: approval::Error) -> super::Failure {
    if matches!(error, approval::Error::Expired) {
        super::Failure {
            unavailable: true,
            ..refused(error)
        }
    } else {
        refused(error)
    }
}
pub(super) fn root_file(path: &Path) -> Result<File> {
    if !path.is_absolute() {
        return Err(refused(format!(
            "AFL host admission requires an absolute path; got '{}'",
            path.display()
        )));
    }
    check_root_directories(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(|error| {
            let failure = super::Failure {
                message: format!("opening '{}': {error}", path.display()),
                ..io_failure(error)
            };
            // Some special files, such as sockets, fail before descriptor metadata is available.
            if failure.unavailable
                && fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file())
            {
                refused(failure.message)
            } else {
                failure
            }
        })?;
    let metadata = file.metadata().map_err(|error| super::Failure {
        message: format!("stat '{}': {error}", path.display()),
        ..io_failure(error)
    })?;
    if !metadata.is_file() {
        return Err(refused(format!(
            "host admission requires a root-controlled regular file; '{}' is not a regular file",
            path.display()
        )));
    }
    if metadata.uid() != 0 {
        return Err(refused(format!(
            "host admission requires a root-controlled regular file; '{}' is owned by uid {}, expected uid 0",
            path.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(refused(format!(
            "host admission requires a root-controlled regular file; '{}' has mode {:04o} (group/world writable)",
            path.display(),
            metadata.mode() & 0o7777
        )));
    }
    Ok(file)
}

pub(super) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound
            && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink())
        {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("'{}' is a symbolic link", path.display()),
            )
        } else {
            error
        }
    })
}

pub(super) fn require_canonical(path: &Path, label: &str) -> Result<()> {
    if !path.is_absolute() {
        return Err(refused(format!(
            "{label} '{}' must be an absolute path",
            path.display()
        )));
    }
    let canonical = canonicalize(path).map_err(|error| super::Failure {
        message: format!(
            "{label} '{}' cannot be canonicalized: {error}",
            path.display()
        ),
        ..io_failure(error)
    })?;
    if canonical != path {
        return Err(refused(format!(
            "{label} '{}' is not canonical; use '{}'",
            path.display(),
            canonical.display()
        )));
    }
    Ok(())
}

pub(super) fn check_root_directories(path: &Path) -> Result<()> {
    for directory in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(directory).map_err(|error| super::Failure {
            message: format!(
                "AFL cannot inspect ancestor directory '{}' for '{}': {error}",
                directory.display(),
                path.display()
            ),
            ..io_failure(error)
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(refused(format!(
                "AFL requires root-controlled directories; '{}' is not a real directory",
                directory.display()
            )));
        }
        if metadata.uid() != 0 {
            return Err(refused(format!(
                "AFL requires root-controlled directories; '{}' is owned by uid {}, expected uid 0",
                directory.display(),
                metadata.uid()
            )));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "AFL requires root-controlled directories; '{}' has mode {:04o} (group/world writable)",
                directory.display(),
                metadata.mode() & 0o7777
            )));
        }
    }
    Ok(())
}

pub(super) fn require_private_user_dir(path: &Path, label: &str) -> Result<()> {
    require_canonical(path, label)?;
    #[cfg(not(test))]
    check_root_directories(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        let message = format!("{label} '{}' cannot be inspected: {error}", path.display());
        host_failure(error, message)
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(refused(format!(
            "{label} '{}' must be a real directory",
            path.display()
        )));
    }
    let euid = nix::unistd::geteuid().as_raw();
    if metadata.uid() != euid {
        return Err(refused(format!(
            "{label} '{}' is owned by uid {}, expected uid {euid}",
            path.display(),
            metadata.uid()
        )));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(refused(format!(
            "{label} '{}' has mode {:04o} (group/world accessible); run: chmod 700 '{}'",
            path.display(),
            metadata.mode() & 0o7777,
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn init(args: &TrustDevInit) -> Result<()> {
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).map_err(refused)?;
    let signing_key = SigningKey::from_bytes(&seed);
    let public = format!(
        "ed25519:{}",
        af_contracts::hex::encode(signing_key.verifying_key().as_bytes())
    );
    let mut body = format!(
        r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."{DEV_PRINCIPAL}"]
pubkey = "{public}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_dev]
repositories = ["local/dev"]
allowed_ops = ["structural"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
    );
    let preimage = VerifiedTrust::signing_bytes(&body).map_err(refused)?;
    let proof = Proof {
        signer: "local-dev".into(),
        signature: format!(
            "ed25519:{}",
            URL_SAFE_NO_PAD.encode(signing_key.sign(&preimage).to_bytes())
        ),
    };
    let mut value: toml::Table = toml::from_str(&body).map_err(refused)?;
    for name in ["root_signatures", "policy_admin_signatures"] {
        value.insert(
            name.into(),
            toml::Value::try_from([&proof]).map_err(refused)?,
        );
    }
    body = toml::to_string(&value).map_err(refused)?;
    let quorum = || KeyQuorum {
        threshold: 1,
        keys: BTreeMap::from([(proof.signer.clone(), public.clone())]),
    };
    let dev = DevTrust {
        schema: DEV_SCHEMA.into(),
        anchor: TrustAnchor {
            minimum_serial: 1,
            roots: quorum(),
            policy_admins: quorum(),
        },
        trust: body,
    };
    let bytes = toml::to_string(&dev).map_err(refused)?;
    write_new(&args.out, bytes.as_bytes())?;
    emit(
        args.json,
        &json!({"trust": args.out}),
        &format!(
            "Created {}",
            crate::terminal_text(&args.out.to_string_lossy())
        ),
    )
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(io_failure)?;
    file.write_all(bytes).map_err(io_failure)?;
    file.as_file().sync_all().map_err(io_failure)?;
    file.persist_noclobber(path)
        .map_err(|error| super::Failure {
            message: error.to_string(),
            ..io_failure(error.error)
        })?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(io_failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_expired_trust_is_unavailable() {
        let expired = trust_verification_failure(approval::Error::Expired);
        assert!(expired.unavailable);
        assert_eq!(expired.exit, 3);
        assert_eq!(expired.message, refused(approval::Error::Expired).message);

        assert!(!trust_verification_failure(approval::Error::Binding).unavailable);
    }

    #[test]
    fn host_file_io_failures_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Path::new("/").join(dir.path().file_name().unwrap());
        assert!(root_file(&missing).unwrap_err().unavailable);

        let path = dir.path().join("missing/file");
        assert!(write_new(&path, b"bytes").unwrap_err().unavailable);

        let path = dir.path().join("existing");
        write_new(&path, b"original").unwrap();
        assert!(write_new(&path, b"replacement").unwrap_err().unavailable);
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[test]
    fn a_dangling_host_admission_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        assert!(Host::read(Some(&path)).unwrap().is_none());

        std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
        let Err(error) = Host::read(Some(&path)) else {
            panic!("a dangling host admission symlink was taken for a missing file");
        };
        assert!(!error.unavailable, "{}", error.message);
    }

    fn sample_env_provider(backend: &str) -> crate::lang::config::Provider {
        crate::lang::config::Provider {
            backend: backend.into(),
            endpoint: "agy-cli".into(),
            model: "gemini-2.5-pro".into(),
            credential_ref: "default".into(),
            reasoning_effort: "medium".into(),
            max_attempt_cost_usd: toml::Spanned::new(0..0, 0.0),
            budget_enforcement: crate::lang::config::BudgetEnforcement::SoftPerAttempt,
        }
    }

    fn sample_user_profile(backend: &str) -> super::super::provider_profiles::ProviderProfile {
        super::super::provider_profiles::ProviderProfile {
            schema: super::super::provider_profiles::PROFILE_SCHEMA.into(),
            name: "test".into(),
            backend: backend.into(),
            authority_instance_id: "local-test".into(),
            executable: PathBuf::from("/tmp/fake-bin"),
            executable_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            home: PathBuf::from("/tmp/fake-home"),
            credential_ref: "*".into(),
            allowed_models: Vec::new(),
            allowed_repositories: BTreeSet::new(),
            max_attempts: 4,
            max_attempt_ms: 60_000,
            max_input_tokens: 100_000,
            max_output_tokens: 16_000,
            max_stream_bytes: 1_048_576,
            max_result_bytes: 65_536,
            max_request_bytes: Some(262_144),
            result_schema: None,
            readonly_workspace: None,
            max_readonly_turns: None,
            user_local: true,
            source_path: None,
        }
    }

    #[test]
    fn strict_signed_runs_never_resolve_user_profiles() {
        let mut host = Host::default();
        host.user_profiles
            .push(sample_user_profile(afl_engine::pool::ANTIGRAVITY_BACKEND));
        host.user_profiles.push(sample_user_profile(
            afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND,
        ));
        host.bound_grant = Some(crate::auth::BoundUserGrant {
            grant_id: "grant-test".into(),
            run_id: "run-1".into(),
            reserved_tokens: 1_000,
            reserved_cost_microusd: None,
            strict_token_ceiling: false,
            mode: crate::auth::GrantMode::ReadOnly,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            expires_at_ms: None,
        });

        let agy_env = sample_env_provider(afl_engine::pool::ANTIGRAVITY_BACKEND);
        let codex_env = sample_env_provider(afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND);

        assert!(
            host.resolve_antigravity("test", &agy_env, false, false)
                .is_none()
        );
        assert!(
            host.resolve_codex_subscription("test", &codex_env, false, false)
                .is_none()
        );

        let agy_cfg = host
            .resolve_antigravity("test", &agy_env, false, true)
            .unwrap();
        assert!(agy_cfg.allow_user_home);
        let codex_cfg = host
            .resolve_codex_subscription("test", &codex_env, false, true)
            .unwrap();
        assert!(codex_cfg.allow_user_home);
    }

    #[test]
    fn grant_scoped_dev_trust_enforces_all_five_invariants_in_preflight_and_verify() {
        let now_ms = 1_700_000_000_000;
        let dev_key = SigningKey::from_bytes(&[13u8; 32]);
        let dev_pub = format!(
            "ed25519:{}",
            af_contracts::hex::encode(dev_key.verifying_key().as_bytes())
        );

        let sign_dev_trust = |body: &str| -> String {
            let preimage = VerifiedTrust::signing_bytes(body).unwrap();
            let proof = Proof {
                signer: "local-dev".into(),
                signature: format!(
                    "ed25519:{}",
                    URL_SAFE_NO_PAD.encode(dev_key.sign(&preimage).to_bytes())
                ),
            };
            let mut table: toml::Table = toml::from_str(body).unwrap();
            for field in ["root_signatures", "policy_admin_signatures"] {
                table.insert(field.into(), toml::Value::try_from([&proof]).unwrap());
            }
            let signed = toml::to_string(&table).unwrap();
            let quorum = || KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("local-dev".into(), dev_pub.clone())]),
            };
            let dev = DevTrust {
                schema: DEV_SCHEMA.into(),
                anchor: TrustAnchor {
                    minimum_serial: 1,
                    roots: quorum(),
                    policy_admins: quorum(),
                },
                trust: signed,
            };
            toml::to_string(&dev).unwrap()
        };

        let root_key = SigningKey::from_bytes(&[9u8; 32]);
        let root_pub = format!(
            "ed25519:{}",
            af_contracts::hex::encode(root_key.verifying_key().as_bytes())
        );
        let root_quorum = || KeyQuorum {
            threshold: 1,
            keys: BTreeMap::from([("prod-root".into(), root_pub.clone())]),
        };
        let grant = crate::auth::BoundUserGrant {
            grant_id: "grant-user".into(),
            run_id: "run-1".into(),
            reserved_tokens: 1_000,
            reserved_cost_microusd: None,
            strict_token_ceiling: false,
            mode: crate::auth::GrantMode::All,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            expires_at_ms: None,
        };

        let exec: super::super::execution::Configuration = serde_json::from_value(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "readonly_github_repositories": ["PakhomovAlexander/afactory"]
        }))
        .unwrap();
        let strict_host = Host {
            allow_unsafe_local_trust: false,
            anchor: Some(TrustAnchor {
                minimum_serial: 1,
                roots: root_quorum(),
                policy_admins: root_quorum(),
            }),
            execution: Some(exec),
            bound_grant: Some(grant),
            ..Host::default()
        };

        let assert_both_refused = |doc: &str, expected: &str, label: &str| {
            let Err(pre_err) = strict_host.verify_for_preflight(doc, true, now_ms) else {
                panic!("{label}: expected preflight refusal");
            };
            assert_eq!(pre_err.exit, 3, "{label}: {}", pre_err.message);
            assert!(
                pre_err.message.contains(expected),
                "{label} preflight expected `{expected}`, got: {}",
                pre_err.message
            );
            let Err(ver_err) = strict_host.verify(doc, true, now_ms) else {
                panic!("{label}: expected verify refusal");
            };
            assert_eq!(ver_err.exit, 3, "{label}: {}", ver_err.message);
            assert!(
                ver_err.message.contains(expected),
                "{label} verify expected `{expected}`, got: {}",
                ver_err.message
            );
        };

        // 0) Valid strictly-scoped local-dev trust (matches GA-20 T03/T06b & synthesize_scoped_trust)
        let valid_doc = sign_dev_trust(&format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["local/dev"]
allowed_ops = ["@std/agent@1.run@1", "@std/control@1.decide@1"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."@std/agent@1"]
allowed_ops = ["run"]
allowed_effect_classes = ["sandbox_exec"]
max_output_trust = "VerifiedOp"

[packages."@std/control@1"]
allowed_ops = ["decide"]
allowed_effect_classes = ["pure"]
max_output_trust = "VerifiedOp"
"#
        ));
        // Without grant opt-in / bound_grant, MUST still fail closed!
        let no_grant_host = Host {
            allow_unsafe_local_trust: false,
            anchor: strict_host.anchor.as_ref().map(|_| TrustAnchor {
                minimum_serial: 1,
                roots: root_quorum(),
                policy_admins: root_quorum(),
            }),
            ..Host::default()
        };
        assert!(
            no_grant_host
                .verify_for_preflight(&valid_doc, false, now_ms)
                .is_err()
        );
        assert!(no_grant_host.verify(&valid_doc, true, now_ms).is_err());
        // With grant opt-in / bound_grant, strictly-scoped local-dev trust succeeds!
        let (_, pre_unsafe) = strict_host
            .verify_for_preflight(&valid_doc, true, now_ms)
            .expect("strictly-scoped local/dev trust should pass preflight with grant");
        assert!(pre_unsafe);
        let (_, ver_unsafe) = strict_host
            .verify(&valid_doc, true, now_ms)
            .expect("strictly-scoped local/dev trust should pass verify with grant");
        assert!(ver_unsafe);

        // 1) Invariant 1: Forged reviewer principal refused.
        let fake_key = SigningKey::from_bytes(&[17u8; 32]);
        let fake_pub = format!(
            "ed25519:{}",
            af_contracts::hex::encode(fake_key.verifying_key().as_bytes())
        );
        let forged_principal = sign_dev_trust(&format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[principals."principal:fake-reviewer"]
pubkey = "{fake_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["local/dev"]
allowed_ops = ["structural"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
        ));
        assert_both_refused(
            &forged_principal,
            "principal:afl-local-dev",
            "forged_principal",
        );

        // 2) Invariant 3: `allow_self_approval = false` refused.
        let no_self_approval = sign_dev_trust(&format!(
            r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["local/dev"]
allowed_ops = ["structural"]
allow_self_approval = false
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
        ));
        assert_both_refused(
            &no_self_approval,
            "sole-operator local_dev self-approval",
            "allow_self_approval_false",
        );

        // 3) Invariant 4: Mutation & non-agent sandbox_exec & wildcard packages refused.
        for (label, pkg, eff) in [
            (
                "reconcilable_mutation",
                "@af/github@2",
                "reconcilable_mutation",
            ),
            ("cas_mutation", "@af/ledger@1", "cas_mutation"),
            ("non_agent_sandbox", "@std/exec@1", "sandbox_exec"),
            ("wildcard_pkg", "@std/*", "sandbox_exec"),
        ] {
            let mut_doc = sign_dev_trust(&format!(
                r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["local/dev"]
allowed_ops = ["structural"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []

[packages."{pkg}"]
allowed_ops = ["run"]
allowed_effect_classes = ["{eff}"]
max_output_trust = "VerifiedOp"
"#
            ));
            let expected = if pkg.contains('*') {
                "wildcard packages"
            } else {
                "forbids mutation or non-agent sandbox_exec"
            };
            assert_both_refused(&mut_doc, expected, label);
        }

        // 4) Invariant 5: Host-admitted repo (exact & case-variant) and wildcards refused.
        for (label, repo, expected) in [
            (
                "exact_host_repo",
                "PakhomovAlexander/afactory",
                "host-admitted repository",
            ),
            (
                "lowercase_host_repo",
                "pakhomovalexander/afactory",
                "host-admitted repository",
            ),
            ("wildcard_repo", "*/*", "wildcard or malformed repository"),
            (
                "prefix_glob_repo",
                "Pakhomov*/*",
                "wildcard or malformed repository",
            ),
            (
                "traversal_repo",
                "../afactory",
                "wildcard or malformed repository",
            ),
        ] {
            let repo_doc = sign_dev_trust(&format!(
                r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["{repo}"]
allowed_ops = ["structural"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
            ));
            assert_both_refused(&repo_doc, expected, label);
        }

        // 5) Root-consented `allow_unsafe_local_trust = true` permits custom dev trust with opt-in.
        let root_opted_in = Host {
            allow_unsafe_local_trust: true,
            anchor: Some(TrustAnchor {
                minimum_serial: 1,
                roots: root_quorum(),
                policy_admins: root_quorum(),
            }),
            ..Host::default()
        };
        assert!(
            root_opted_in
                .verify(&no_self_approval, true, now_ms)
                .is_ok()
        );
    }

    #[test]
    fn subscription_repository_bindings_and_unrestricted_scopes_exclude_dev_trust() {
        let now_ms = 1_700_000_000_000;
        let dev_key = SigningKey::from_bytes(&[19u8; 32]);
        let dev_pub = format!(
            "ed25519:{}",
            af_contracts::hex::encode(dev_key.verifying_key().as_bytes())
        );
        let sign_dev_trust_for_repo = |repo: &str| -> String {
            let body = format!(
                r#"schema = "afl-trust/1"
serial = 1
expires_at = "2100-01-01T00:00:00Z"
packages = {{}}

[principals."{DEV_PRINCIPAL}"]
pubkey = "{dev_pub}"

[owners]
local_dev = ["{DEV_PRINCIPAL}"]

[workflows.local_demo]
repositories = ["{repo}"]
allowed_ops = ["structural"]
allow_self_approval = true
sole_operator = "{DEV_PRINCIPAL}"
quorum_group = "local_dev"
minimum_quorum = 1
required_groups = []
protected_paths = []
"#
            );
            let preimage = VerifiedTrust::signing_bytes(&body).unwrap();
            let proof = Proof {
                signer: "local-dev".into(),
                signature: format!(
                    "ed25519:{}",
                    URL_SAFE_NO_PAD.encode(dev_key.sign(&preimage).to_bytes())
                ),
            };
            let mut table: toml::Table = toml::from_str(&body).unwrap();
            for field in ["root_signatures", "policy_admin_signatures"] {
                table.insert(field.into(), toml::Value::try_from([&proof]).unwrap());
            }
            let signed = toml::to_string(&table).unwrap();
            let quorum = || KeyQuorum {
                threshold: 1,
                keys: BTreeMap::from([("local-dev".into(), dev_pub.clone())]),
            };
            let dev = DevTrust {
                schema: DEV_SCHEMA.into(),
                anchor: TrustAnchor {
                    minimum_serial: 1,
                    roots: quorum(),
                    policy_admins: quorum(),
                },
                trust: signed,
            };
            toml::to_string(&dev).unwrap()
        };

        let make_host = |exec_json: serde_json::Value| -> Host {
            let exec: super::super::execution::Configuration =
                serde_json::from_value(exec_json).unwrap();
            Host {
                allow_unsafe_local_trust: false,
                execution: Some(exec),
                bound_grant: Some(crate::auth::BoundUserGrant {
                    grant_id: "grant-user".into(),
                    run_id: "run-1".into(),
                    reserved_tokens: 1_000,
                    reserved_cost_microusd: None,
                    strict_token_ceiling: false,
                    mode: crate::auth::GrantMode::ReadOnly,
                    providers: vec!["*".into()],
                    repositories: Vec::new(),
                    expires_at_ms: None,
                }),
                ..Host::default()
            }
        };

        let assert_refused = |host: &Host, doc: &str, label: &str| {
            let Err(err) = host.verify(doc, true, now_ms) else {
                panic!("{label}: expected verify refusal");
            };
            assert!(
                err.message.contains("host-admitted repository"),
                "{label} verify: {}",
                err.message
            );
            let Err(pre_err) = host.verify_for_preflight(doc, true, now_ms) else {
                panic!("{label}: expected preflight refusal");
            };
            assert!(
                pre_err.message.contains("host-admitted repository"),
                "{label} preflight: {}",
                pre_err.message
            );
        };

        let zero_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
        let bound_doc = sign_dev_trust_for_repo("bound/repo");
        let bound_case_doc = sign_dev_trust_for_repo("Bound/Repo");
        let disjoint_doc = sign_dev_trust_for_repo("other/local");

        // 1. Codex subscription with explicit `repository` and empty `allowed_repositories`:
        //    excludes `bound/repo` (case-insensitively) while allowing disjoint `other/local`.
        let codex_explicit = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "codex_subscriptions": {
                "codex_personal": {
                    "repository": "Bound/Repo",
                    "authority_instance_id": "codex-1",
                    "executable": "/tmp/codex",
                    "executable_digest": zero_digest,
                    "codex_home": "/tmp/codex-home",
                    "credential_ref": "codex-personal",
                    "model": "gpt-6.3-astra",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536
                }
            }
        }));
        assert_refused(&codex_explicit, &bound_doc, "codex_explicit_lower");
        assert_refused(&codex_explicit, &bound_case_doc, "codex_explicit_case");
        assert!(codex_explicit.verify(&disjoint_doc, true, now_ms).is_ok());

        // 2. Antigravity subscription with explicit `repository` and empty `allowed_repositories`:
        let agy_explicit = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "antigravity": {
                "agy_personal": {
                    "repository": "Bound/Repo",
                    "authority_instance_id": "agy-1",
                    "executable": "/tmp/agy",
                    "executable_digest": zero_digest,
                    "antigravity_home": "/tmp/agy-home",
                    "credential_ref": "agy-personal",
                    "model": "gemini-4-neon",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536
                }
            }
        }));
        assert_refused(&agy_explicit, &bound_doc, "agy_explicit");
        assert!(agy_explicit.verify(&disjoint_doc, true, now_ms).is_ok());

        // 3. Claude subscription with explicit `repository`:
        let claude_explicit = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "claude_subscriptions": {
                "claude_personal": {
                    "pin_digest": zero_digest,
                    "repository": "Bound/Repo",
                    "authority_instance_id": "claude-1",
                    "executable": "/tmp/claude",
                    "executable_digest": zero_digest,
                    "claude_config_dir": "/tmp/claude-home",
                    "credential_ref": "claude-personal",
                    "model": "claude-sonnet-4-5",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536,
                    "result_schema": { "type": "object" }
                }
            }
        }));
        assert_refused(&claude_explicit, &bound_doc, "claude_explicit");
        assert!(claude_explicit.verify(&disjoint_doc, true, now_ms).is_ok());

        // 4. Unrestricted Codex subscription (no `repository` + empty `allowed_repositories`):
        //    admits every repository, so grant-scoped dev trust MUST be refused for ANY repo.
        let codex_unrestricted = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "codex_subscriptions": {
                "codex_any": {
                    "authority_instance_id": "codex-any",
                    "executable": "/tmp/codex",
                    "executable_digest": zero_digest,
                    "codex_home": "/tmp/codex-home",
                    "credential_ref": "*",
                    "model": "gpt-6.3-astra",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536
                }
            }
        }));
        assert_refused(&codex_unrestricted, &bound_doc, "codex_unrestricted_bound");
        assert_refused(
            &codex_unrestricted,
            &disjoint_doc,
            "codex_unrestricted_disjoint",
        );

        // 5. Unrestricted Antigravity subscription: refuses ANY grant-scoped dev trust repo.
        let agy_unrestricted = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "antigravity": {
                "agy_any": {
                    "authority_instance_id": "agy-any",
                    "executable": "/tmp/agy",
                    "executable_digest": zero_digest,
                    "antigravity_home": "/tmp/agy-home",
                    "credential_ref": "*",
                    "model": "gemini-4-neon",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536
                }
            }
        }));
        assert_refused(&agy_unrestricted, &disjoint_doc, "agy_unrestricted");

        // 6. Unrestricted system profile refuses ANY repo, while user-local profiles remain
        //    outside host admission and still permit grant-scoped local dev trust.
        let mut sys_profile = sample_user_profile(afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND);
        sys_profile.user_local = false;
        let host_with_unrestricted_sys = Host {
            allow_unsafe_local_trust: false,
            system_profiles: vec![sys_profile],
            bound_grant: codex_explicit.bound_grant.clone(),
            ..Host::default()
        };
        assert_refused(
            &host_with_unrestricted_sys,
            &disjoint_doc,
            "unrestricted_system_profile",
        );
        let host_with_user_profile_only = Host {
            allow_unsafe_local_trust: false,
            user_profiles: vec![sample_user_profile(
                afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND,
            )],
            bound_grant: codex_explicit.bound_grant.clone(),
            ..Host::default()
        };
        assert!(
            host_with_user_profile_only
                .verify(&disjoint_doc, true, now_ms)
                .is_ok()
        );

        // 7. Explicit `repository` combined with intersecting vs disjoint `allowed_repositories`:
        let codex_intersect = make_host(json!({
            "clock": { "max_slew_ppm": 100500, "utc_error_ms": 50 },
            "run_ceiling": { "cost_microusd": 0, "tokens": 20000000 },
            "codex_subscriptions": {
                "codex_narrow": {
                    "repository": "Bound/Repo",
                    "allowed_repositories": ["Bound/Repo", "Extra/Repo"],
                    "authority_instance_id": "codex-2",
                    "executable": "/tmp/codex",
                    "executable_digest": zero_digest,
                    "codex_home": "/tmp/codex-home",
                    "credential_ref": "codex-personal",
                    "model": "gpt-6.3-astra",
                    "effort": "medium",
                    "max_attempts": 2,
                    "max_attempt_ms": 60000,
                    "max_input_tokens": 10000,
                    "max_output_tokens": 4000,
                    "max_stream_bytes": 1048576,
                    "max_result_bytes": 65536
                }
            }
        }));
        assert_refused(&codex_intersect, &bound_doc, "codex_intersect_bound");
        assert!(
            codex_intersect
                .verify(&sign_dev_trust_for_repo("extra/repo"), true, now_ms)
                .is_ok()
        );
    }
}
