use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::{Failure, Result};

pub(super) const BUILD: &str = "3.7.4";
pub(super) const MAX_SLOTS: u64 = 128;
pub(super) const PROFILE: &str = "af/cluster-profile@2";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub schema: String,
    pub etcd_version: String,
    pub cluster_id: String,
    pub generation: String,
    pub namespace: String,
    pub slots: u64,
    pub budget: u64,
    pub tls: Tls,
    pub recovery_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_epoch_key: Option<String>,
    pub voters: BTreeMap<String, Voter>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Voter {
    pub member_id: String,
    pub endpoint: String,
    pub peer_endpoint: String,
    pub physical_host: String,
    pub failure_domain: String,
    pub storage_ref: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tls {
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub token_file: Option<PathBuf>,
}

pub(super) fn label(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

pub(super) fn id(text: &str) -> bool {
    text.parse::<u64>()
        .is_ok_and(|n| n != 0 && n.to_string() == text)
}

fn endpoint(text: &str) -> bool {
    let Some((host, port)) = text
        .strip_prefix("https://")
        .and_then(|url| url.rsplit_once(':'))
    else {
        return false;
    };
    !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
        && port
            .parse::<u16>()
            .is_ok_and(|n| n != 0 && n.to_string() == port)
}

pub(super) fn input<T: DeserializeOwned>(path: &Path, max: usize) -> Result<T> {
    let file = File::open(path).map_err(|_| Failure::InvalidInput)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::InvalidInput);
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::InvalidInput)?;
    if bytes.len() > max {
        return Err(Failure::InvalidInput);
    }
    serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidInput)
}

pub(super) fn profile_path(context: &str) -> Result<PathBuf> {
    Ok(crate::config::config_home()
        .map_err(|_| Failure::InvalidInput)?
        .join("af/clusters")
        .join(format!("{context}.json")))
}

impl Profile {
    pub fn load(context: &str) -> Result<Self> {
        if !label(context) {
            return Err(Failure::InvalidInput);
        }
        Self::load_path(&profile_path(context)?)
    }

    pub(super) fn load_path(path: &Path) -> Result<Self> {
        let profile: Self = input(path, 16_384)?;
        profile.validate()?;
        Ok(profile)
    }

    fn validate(&self) -> Result<()> {
        let tls_paths = [&self.tls.ca, &self.tls.certificate, &self.tls.private_key]
            .into_iter()
            .chain(self.tls.token_file.as_ref());
        if self.schema != PROFILE
            || self.etcd_version != BUILD
            || !id(&self.cluster_id)
            || !label(&self.generation)
            || !label(&self.namespace)
            || !label(&self.recovery_ref)
            || !(1..=MAX_SLOTS).contains(&self.slots)
            || self.budget == 0
            || self.mac_epoch_key.as_ref().is_some_and(|key| {
                self.tls.token_file.is_none() || !super::artifacts::transport::public_key(key)
            })
            || self.voters.len() != 3
            || tls_paths.into_iter().any(|path| !path.is_absolute())
            || self.voters.iter().any(|(name, voter)| {
                !label(name)
                    || !id(&voter.member_id)
                    || !endpoint(&voter.endpoint)
                    || !endpoint(&voter.peer_endpoint)
                    || !label(&voter.physical_host)
                    || !label(&voter.failure_domain)
                    || !label(&voter.storage_ref)
            })
        {
            return Err(Failure::InvalidInput);
        }
        let mut voters = self.voters.values();
        while let Some(voter) = voters.next() {
            if voters.clone().any(|other| {
                voter.member_id == other.member_id
                    || voter.physical_host == other.physical_host
                    || voter.failure_domain == other.failure_domain
                    || voter.endpoint.eq_ignore_ascii_case(&other.endpoint)
                    || voter
                        .peer_endpoint
                        .eq_ignore_ascii_case(&other.peer_endpoint)
            }) {
                return Err(Failure::InvalidInput);
            }
        }
        Ok(())
    }

    pub fn plan_id(&self, context: &str, mac_controller: Option<&str>) -> String {
        let profile = serde_json::to_vec(self).expect("serializable cluster profile");
        Self::profile_id(
            b"af/cluster-attach-plan@1",
            context,
            &profile,
            Some(mac_controller.unwrap_or_default()),
        )
    }

    /// Pin shared deployment configuration while allowing each client its own TLS grant.
    pub fn namespace_id(&self, context: &str) -> String {
        let mut profile = serde_json::to_value(self).expect("serializable cluster profile");
        profile
            .as_object_mut()
            .expect("profile object")
            .remove("tls");
        let profile = serde_json::to_vec(&profile).expect("serializable cluster profile");
        Self::profile_id(b"af/cluster-task-namespace@1", context, &profile, None)
    }

    fn profile_id(domain: &[u8], context: &str, profile: &[u8], suffix: Option<&str>) -> String {
        let mut digest = Sha256::new();
        digest.update(domain);
        digest.update(b"\0");
        digest.update(context);
        digest.update(b"\0");
        digest.update(profile);
        if let Some(suffix) = suffix {
            digest.update(b"\0");
            digest.update(suffix);
        }
        use std::fmt::Write;
        let mut plan = String::from("sha256:");
        for byte in digest.finalize() {
            write!(plan, "{byte:02x}").expect("write to String");
        }
        plan
    }

    pub fn key(&self, suffix: &str) -> String {
        format!("/af/distributed/{}/v1/{suffix}", self.namespace)
    }
}
