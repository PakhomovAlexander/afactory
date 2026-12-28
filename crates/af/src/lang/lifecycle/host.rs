use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use afl_engine::approval::{KeyQuorum, Proof, TrustAnchor, VerifiedTrust};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Result, TrustDevInit, emit, io_failure, refused, text};

const HOST_ADMISSION: &str = "/etc/af/host-admission.toml";
const DEV_SCHEMA: &str = "afl/unsafe-local-trust@1";
const DEV_PRINCIPAL: &str = "principal:afl-local-dev";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Host {
    #[serde(default)]
    allow_unsafe_local_trust: bool,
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
        Ok(Self::read(None)?.unwrap_or_default())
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
            let file = File::open(path).map_err(io_failure)?;
            return toml::from_str(&text(file)?).map(Some).map_err(refused);
        }
        let canonical = match fs::canonicalize(path.unwrap_or(Path::new(HOST_ADMISSION))) {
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
        toml::from_str(&text(file)?).map(Some).map_err(refused)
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
            if !opt_in || !self.allow_unsafe_local_trust {
                return Err(refused(
                    "unsafe local trust requires host admission and --allow-unsafe-local-trust",
                ));
            }
            let dev: DevTrust = value.try_into().map_err(refused)?;
            return Ok((
                VerifiedTrust::verify(&dev.trust, &dev.anchor, now).map_err(refused)?,
                true,
            ));
        }
        let anchor = self
            .anchor
            .as_ref()
            .ok_or_else(|| refused("no host AFL trust anchor is configured"))?;
        Ok((
            VerifiedTrust::verify(bytes, anchor, now).map_err(refused)?,
            false,
        ))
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
            let failure = io_failure(error);
            // Some special files, such as sockets, fail before descriptor metadata is available.
            if failure.unavailable
                && fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file())
            {
                refused(failure.message)
            } else {
                failure
            }
        })?;
    let metadata = file.metadata().map_err(io_failure)?;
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
                "AFL cannot inspect ancestor directory '{}': {error}",
                directory.display()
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
        refused(format!(
            "{label} '{}' cannot be inspected: {error}",
            path.display()
        ))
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
}
