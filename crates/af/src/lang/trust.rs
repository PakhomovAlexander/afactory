use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use afl_ir::trust::{RepositoryCapture, TrustAnchor, VerifiedTrust};
use serde::Deserialize;

#[cfg(test)]
mod tests;

const HOST_ADMISSION: &str = "/etc/af/host-admission.toml";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Host {
    anchor: Option<TrustAnchor>,
    #[serde(default)]
    revoked_principals: BTreeSet<String>,
    #[serde(default)]
    simulation_repositories: Vec<RepositoryCapture>,
    #[serde(default, rename = "allow_unsafe_local_trust")]
    _allow_unsafe_local_trust: bool,
    #[serde(default, rename = "actors")]
    _actors: BTreeMap<String, String>,
    #[serde(default, rename = "require_inputs_signature")]
    _require_inputs_signature: bool,
    #[serde(default, rename = "execution")]
    _execution: Option<toml::Table>,
    #[serde(default, rename = "cluster")]
    _cluster: Option<toml::Table>,
}

#[derive(Debug, clap::Args, Default)]
pub(super) struct TrustArgs {
    /// Authenticate and apply an offline signed trust file
    #[arg(long)]
    trust: Option<PathBuf>,
    /// Owner-provisioned anchor file when the machine has no anchor
    #[arg(long, requires_all = ["trust", "trust_anchor_digest"])]
    trust_anchor: Option<PathBuf>,
    /// Independently obtained SHA-256 digest of the owner anchor file
    #[arg(long, requires = "trust_anchor")]
    trust_anchor_digest: Option<String>,
}

pub(super) fn load(args: &TrustArgs) -> Result<Option<VerifiedTrust>, String> {
    let Some(path) = &args.trust else {
        return Ok(None);
    };
    let mut host = load_host()?;
    if let (Some(path), Some(expected)) = (&args.trust_anchor, &args.trust_anchor_digest) {
        if host.anchor.is_some() {
            return Err("an owner-supplied anchor cannot override machine admission".into());
        }
        let text = read(path)?;
        if afl_ir::source_digest(&text) != *expected {
            return Err(format!(
                "trust anchor digest mismatch at {}",
                path.display()
            ));
        }
        let supplied: Host = toml::from_str(&text)
            .map_err(|error| format!("invalid trust anchor {}: {error}", path.display()))?;
        host.anchor = supplied.anchor;
        host.revoked_principals.extend(supplied.revoked_principals);
        host.simulation_repositories
            .extend(supplied.simulation_repositories);
    }
    let anchor = host.anchor.ok_or("trust requires an authenticated machine admission policy or an explicitly digest-pinned owner anchor")?;
    let bytes = read(path)?;
    VerifiedTrust::verify(&bytes, &anchor, &host.revoked_principals, now_ms())
        .map(|trust| Some(trust.with_host_repository_captures(host.simulation_repositories)))
        .map_err(|error| format!("trust {}: {error}", path.display()))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| elapsed.as_millis().try_into().ok())
        .unwrap_or(-1)
}

fn load_host() -> Result<Host, String> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("AF_TEST_AFL_HOST_FILE") {
        return toml::from_str(&read(Path::new(&path))?).map_err(|error| error.to_string());
    }
    let path = match fs::canonicalize(HOST_ADMISSION) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Host::default()),
        Err(error) => return Err(format!("cannot locate {HOST_ADMISSION}: {error}")),
    };
    for directory in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(directory)
            .map_err(|error| format!("cannot inspect {}: {error}", directory.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(format!(
                "host admission requires root-controlled directories; '{}' is not a real directory",
                directory.display()
            ));
        }
        if metadata.uid() != 0 {
            return Err(format!(
                "host admission requires root-controlled directories; '{}' is owned by uid {}, expected uid 0",
                directory.display(),
                metadata.uid()
            ));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(format!(
                "host admission requires root-controlled directories; '{}' has mode {:04o} (group/world writable)",
                directory.display(),
                metadata.mode() & 0o7777
            ));
        }
    }
    let file = open(&path)?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.uid() != 0 {
        return Err(format!(
            "host admission requires a root-controlled regular file; '{}' is owned by uid {}, expected uid 0",
            path.display(),
            metadata.uid()
        ));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(format!(
            "host admission requires a root-controlled regular file; '{}' has mode {:04o} (group/world writable)",
            path.display(),
            metadata.mode() & 0o7777
        ));
    }
    let text = read_text(file, &path)?;
    toml::from_str(&text).map_err(|error| format!("invalid {HOST_ADMISSION}: {error}"))
}

fn open(path: &Path) -> Result<fs::File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err(format!("expected a regular file at {}", path.display()));
    }
    Ok(file)
}

fn read(path: &Path) -> Result<String, String> {
    read_text(open(path)?, path)
}

fn read_text(file: fs::File, path: &Path) -> Result<String, String> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut text = String::new();
    let size = file
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if size as u64 > LIMIT {
        return Err(format!("trust input {} exceeds 8 MiB", path.display()));
    }
    Ok(text)
}
