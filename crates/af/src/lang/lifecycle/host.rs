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
            let dev: DevTrust = value.try_into().map_err(refused)?;
            return Ok((
                VerifiedTrust::verify(&dev.trust, &dev.anchor, now)
                    .map_err(trust_verification_failure)?,
                true,
            ));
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
    /// verify against the host anchor; `afl/unsafe-local-trust@1` is only accepted when
    /// the caller opted into a grant-bound local run (or host policy permits dev trust),
    /// and execution admission still enforces `Self::verify` after grant reservation.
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
            let dev: DevTrust = value.try_into().map_err(refused)?;
            return Ok((
                VerifiedTrust::verify(&dev.trust, &dev.anchor, now)
                    .map_err(trust_verification_failure)?,
                true,
            ));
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
}
