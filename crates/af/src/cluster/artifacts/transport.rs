use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use af_process::{
    ExitPolicy, run_supervised_captured_bounded, run_supervised_duplex, sanitized_path,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::cluster::{etcd::ReadPin, profile::Profile};

use super::replica::{LimitedWriter, Placement, Request};
use super::{Failure, Object, Result, label};

const TIMEOUT: Duration = Duration::from_secs(60);
const PLACEMENT_DOMAIN: &str = "af.cluster-artifact.placement.v1";
const SIGNING_DOMAIN: &str = "af.cluster-artifact.receipt.v1";
const REPLY_LIMIT: usize = 4096;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    pub host: String,
    pub port: u16,
    user: String,
    pub host_key: String,
    pub signing_key: String,
    pub placement_proof: String,
    pub placement: Placement,
}

impl Endpoint {
    pub fn valid(&self) -> bool {
        self.placement.valid()
            && self.port != 0
            && self.host.len() <= 253
            && self
                .host
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && self
                .host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
            && label(&self.user)
            && public_key(&self.host_key)
            && public_key(&self.signing_key)
    }

    pub fn probe(&self, key: &Path) -> Result<()> {
        self.probe_request(key, Request::Probe)
    }

    pub fn probe_gc(&self, key: &Path) -> Result<()> {
        self.probe_request(key, Request::ProbeGc)
    }

    fn probe_request(&self, key: &Path, request: Request) -> Result<()> {
        let placement: Placement = self.small_reply(key, &request, None)?;
        if placement != self.placement {
            return Err(Failure::IdentityMismatch);
        }
        Ok(())
    }

    pub fn store(&self, key: &Path, object: &Object, path: &Path) -> Result<String> {
        let file = File::open(path).map_err(|_| Failure::InvalidInput)?;
        let signature: String = self.small_reply(
            key,
            &Request::Store {
                object: object.clone(),
            },
            Some(file.take(object.length + 1)),
        )?;
        self.verify(object, &signature)?;
        Ok(signature)
    }

    pub fn delete(&self, key: &Path, object: &Object) -> Result<()> {
        self.small_reply(
            key,
            &Request::Delete {
                object: object.clone(),
            },
            None,
        )
    }

    pub fn fetch(&self, key: &Path, object: &Object, pin: &ReadPin, file: &mut File) -> Result<()> {
        let request = Request::Fetch {
            object: object.clone(),
            pin: pin.clone(),
        };
        self.exchange(key, &request, None, |reader| {
            let mut limited = LimitedWriter {
                writer: file,
                remaining: object.length,
            };
            io::copy(reader, &mut limited)
        })?
        .map_err(|_| Failure::InvalidResponse)?;
        Ok(())
    }

    fn small_reply<T: serde::de::DeserializeOwned>(
        &self,
        key: &Path,
        request: &Request,
        file: Option<io::Take<File>>,
    ) -> Result<T> {
        let bytes = self
            .exchange(key, request, file, |reader| {
                let mut bytes = Vec::new();
                reader
                    .take(REPLY_LIMIT as u64 + 1)
                    .read_to_end(&mut bytes)?;
                Ok::<_, io::Error>(bytes)
            })?
            .map_err(|_| Failure::InvalidResponse)?;
        if bytes.len() > REPLY_LIMIT {
            return Err(Failure::InvalidResponse);
        }
        serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)
    }

    fn exchange<T: Send>(
        &self,
        key: &Path,
        request: &Request,
        file: Option<io::Take<File>>,
        receive: impl FnOnce(&mut dyn Read) -> T + Send,
    ) -> Result<T> {
        require_credential(key)?;
        let mut known_hosts = tempfile::NamedTempFile::new().map_err(|_| Failure::Unavailable)?;
        writeln!(known_hosts, "af-artifact-target {}", self.host_key)
            .map_err(|_| Failure::Unavailable)?;
        if !safe_ssh_path(known_hosts.path()) {
            return Err(Failure::Unavailable);
        }
        let mut command = isolated("ssh");
        command
            .args([
                "-F",
                "/dev/null",
                "-T",
                "-p",
                &self.port.to_string(),
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "HostKeyAlias=af-artifact-target",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "PreferredAuthentications=publickey",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ConnectTimeout=3",
                "-o",
                &format!("UserKnownHostsFile=\"{}\"", known_hosts.path().display()),
                "-l",
                &self.user,
                "-i",
            ])
            .arg(key)
            .args(["--", &self.host, "af-artifact-v1"]);
        let frame = serde_json::to_vec(request).map_err(|_| Failure::InvalidInput)?;
        let reply = run_supervised_duplex(
            &mut command,
            TIMEOUT,
            ExitPolicy::KillProcessGroup,
            |mut writer| {
                writer.write_all(&frame)?;
                writer.write_all(b"\n")?;
                if let Some(mut file) = file {
                    io::copy(&mut file, &mut writer)?;
                }
                Ok::<(), io::Error>(())
            },
            receive,
        )
        .map_err(|_| Failure::Unavailable)?;
        if reply.stderr_held || reply.truncation.is_truncated() {
            return Err(Failure::InvalidResponse);
        }
        match reply.status.code() {
            Some(0) if reply.input.is_ok() => Ok(reply.output),
            Some(65) => Err(Failure::InvalidResponse),
            Some(77) => Err(Failure::Unauthorized),
            Some(78) => Err(Failure::IdentityMismatch),
            Some(255) => {
                let stderr = String::from_utf8_lossy(&reply.stderr);
                if stderr.contains("Host key verification failed") {
                    Err(Failure::IdentityMismatch)
                } else if stderr.contains("Permission denied (") {
                    Err(Failure::Unauthorized)
                } else {
                    Err(Failure::Unavailable)
                }
            }
            _ => Err(Failure::Unavailable),
        }
    }

    fn message(&self, object: &Object) -> Result<Vec<u8>> {
        serde_json::to_vec(&(SIGNING_DOMAIN, object, &self.placement))
            .map_err(|_| Failure::InvalidResponse)
    }

    pub fn sign(&self, object: &Object, key: &Path) -> Result<String> {
        let signature = sign_message(key, SIGNING_DOMAIN, self.message(object)?)?;
        self.verify(object, &signature)?;
        Ok(signature)
    }

    pub fn verify(&self, object: &Object, signature: &str) -> Result<()> {
        verify_signature(
            &self.signing_key,
            SIGNING_DOMAIN,
            signature,
            self.message(object)?,
        )
    }

    pub fn verify_placement(&self, profile: &Profile, authority_key: &str) -> Result<()> {
        let message = serde_json::to_vec(&(
            PLACEMENT_DOMAIN,
            &profile.cluster_id,
            &profile.generation,
            &profile.namespace,
            &self.host,
            self.port,
            &self.user,
            &self.host_key,
            &self.signing_key,
            &self.placement,
        ))
        .map_err(|_| Failure::IdentityMismatch)?;
        verify_signature(
            authority_key,
            PLACEMENT_DOMAIN,
            &self.placement_proof,
            message,
        )
        .map_err(|_| Failure::IdentityMismatch)
    }
}

pub(in crate::cluster) fn sign_message(
    key: &Path,
    domain: &str,
    message: Vec<u8>,
) -> Result<String> {
    require_credential(key)?;
    let mut command = isolated("ssh-keygen");
    command
        .args(["-Y", "sign", "-n", domain, "-f"])
        .arg(key)
        .arg("-");
    Ok(STANDARD.encode(signature_command(&mut command, message)?))
}

pub(in crate::cluster) fn verify_signature(
    public: &str,
    domain: &str,
    signature: &str,
    message: Vec<u8>,
) -> Result<()> {
    if signature.len() > 512 {
        return Err(Failure::InvalidResponse);
    }
    let bytes = STANDARD
        .decode(signature)
        .map_err(|_| Failure::InvalidResponse)?;
    let mut signers = tempfile::NamedTempFile::new().map_err(|_| Failure::Unavailable)?;
    writeln!(signers, "replica {public}").map_err(|_| Failure::Unavailable)?;
    let mut signature = tempfile::NamedTempFile::new().map_err(|_| Failure::Unavailable)?;
    signature
        .write_all(&bytes)
        .map_err(|_| Failure::Unavailable)?;
    let mut command = isolated("ssh-keygen");
    command
        .args(["-Y", "verify", "-I", "replica", "-n", domain, "-f"])
        .arg(signers.path())
        .arg("-s")
        .arg(signature.path());
    signature_command(&mut command, message)?;
    Ok(())
}

pub(super) fn require_credential(key: &Path) -> Result<()> {
    if !safe_ssh_path(key) || !key.is_file() {
        return Err(Failure::Unauthorized);
    }
    Ok(())
}

fn isolated(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", sanitized_path())
        .env("LC_ALL", "C");
    command
}

fn signature_command(command: &mut Command, message: Vec<u8>) -> Result<Vec<u8>> {
    let output = run_supervised_captured_bounded(
        command,
        Some(message),
        Duration::from_secs(5),
        ExitPolicy::KillProcessGroup,
        None,
        REPLY_LIMIT,
    );
    if output.truncation.is_truncated() || output.stderr_held {
        return Err(Failure::InvalidResponse);
    }
    if !output.status.is_ok_and(|status| status.success()) {
        return Err(Failure::InvalidResponse);
    }
    Ok(output.stdout)
}

fn safe_ssh_path(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|path| {
            !path
                .chars()
                .any(|ch| ch.is_control() || "%${}\\\"".contains(ch))
        })
}

pub(in crate::cluster) fn public_key(key: &str) -> bool {
    let Some(value) = key.strip_prefix("ssh-ed25519 ") else {
        return false;
    };
    if value.len() != 68 {
        return false;
    }
    STANDARD.decode(value).is_ok_and(|bytes| {
        bytes.len() == 51 && bytes.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
    })
}
