use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use af_process::{ExitPolicy, run_supervised_captured_bounded, sanitized_path};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::artifacts::{MacAssignment, VerifiedInput};
use super::placement::{Execution, reserved_worker};
use super::profile::{BUILD, MAX_SLOTS, Profile, Voter};
use super::transitions::{
    Action, Capacity, Dispatch, Identity, MacRegistration, Operation, Pending,
};
use super::{Failure, Result};

mod ant;

const RESPONSE_LIMIT: usize = 512 * 1024;
const TXN: &str = "/v3/kv/txn";

// These paths are host policy. A workspace, PATH, or curl startup file
// cannot select the program used to authenticate a journal publication.
const AFL_CURL_DIRS: &[&str] = &["/usr/bin", "/usr/local/bin"];

fn admitted_curl() -> Result<PathBuf> {
    AFL_CURL_DIRS
        .iter()
        .map(|directory| Path::new(directory).join("curl"))
        .find_map(protected_executable)
        .ok_or(Failure::Unavailable)
}

fn protected_executable(mut path: PathBuf) -> Option<PathBuf> {
    // Check each link's containing directories before following it.
    for _ in 0..40 {
        if !protected_parent_directories(&path) {
            return None;
        }
        let metadata = path.symlink_metadata().ok()?;
        if metadata.uid() != 0 {
            return None;
        }
        if !metadata.is_symlink() {
            return (metadata.is_file()
                && metadata.mode() & 0o022 == 0
                && metadata.mode() & 0o111 != 0)
                .then_some(path);
        }
        path = path.parent()?.join(path.read_link().ok()?);
    }
    None
}

fn protected_parent_directories(path: &Path) -> bool {
    path.ancestors().skip(1).all(|directory| {
        directory.symlink_metadata().is_ok_and(|metadata| {
            metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0
        })
    })
}

#[derive(Clone, Deserialize, Serialize)]
struct Header {
    cluster_id: String,
    member_id: String,
    #[serde(default)]
    revision: String,
    raft_term: String,
}

impl Header {
    fn revision(&self) -> Result<u64> {
        self.revision.parse().map_err(|_| Failure::InvalidResponse)
    }
}

#[derive(Deserialize)]
struct Kv {
    key: String,
    value: String,
    mod_revision: String,
    create_revision: String,
    version: String,
    lease: Option<String>,
}

impl Kv {
    fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        let bytes = STANDARD
            .decode(&self.value)
            .map_err(|_| Failure::InvalidResponse)?;
        serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)
    }

    fn key(&self) -> Result<String> {
        let bytes = STANDARD
            .decode(&self.key)
            .map_err(|_| Failure::InvalidResponse)?;
        String::from_utf8(bytes).map_err(|_| Failure::InvalidResponse)
    }

    fn check(&self, revision: u64) -> Result<()> {
        let number = |text: &str| text.parse::<u64>().map_err(|_| Failure::InvalidResponse);
        let created = number(&self.create_revision)?;
        let modified = number(&self.mod_revision)?;
        if created == 0 || modified < created || modified > revision || number(&self.version)? == 0
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }

    fn immutable(&self) -> Result<()> {
        if self.version != "1" || self.create_revision != self.mod_revision {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }

    fn record(&self, value: impl Serialize) -> Value {
        json!({"value": value, "mod_revision": self.mod_revision, "create_revision": self.create_revision, "version": self.version})
    }
}

#[derive(Deserialize)]
struct Range {
    header: Option<RangeHeader>,
    #[serde(default)]
    kvs: Vec<Kv>,
    #[serde(default)]
    more: bool,
}

#[derive(Deserialize)]
struct RangeHeader {
    revision: String,
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| Failure::InvalidResponse)
}

fn base64(text: &str) -> String {
    STANDARD.encode(text.as_bytes())
}

fn range(key: &str) -> Value {
    json!({"request_range": {"key": base64(key), "serializable": false}})
}

fn range_prefix(prefix: &str, limit: u64) -> Value {
    // Every prefix here ends in ASCII slash. Its lexicographic successor ends in '0'.
    let end = format!(
        "{}0",
        prefix.strip_suffix('/').expect("prefix ends in slash")
    );
    json!({"request_range": {
        "key": base64(prefix), "range_end": base64(&end), "limit": limit.to_string(),
        "sort_order": "ASCEND", "sort_target": "KEY", "serializable": false
    }})
}

fn put(key: &str, value: &impl Serialize) -> Value {
    let bytes = serde_json::to_vec(value).expect("serializable metadata");
    json!({"request_put": {"key": base64(key), "value": STANDARD.encode(bytes)}})
}

fn valid_lease(lease: &str) -> bool {
    lease
        .parse::<i64>()
        .is_ok_and(|number| number > 0 && number.to_string() == lease)
}

fn leased_put(key: &str, value: &impl Serialize, lease: &str) -> Value {
    let mut action = put(key, value);
    action["request_put"]["lease"] = json!(lease);
    action
}

fn compare(key: &str, row: Option<&Kv>) -> Value {
    match row {
        Some(row) => json!({"key": base64(key), "target": "MOD", "mod_revision": row.mod_revision}),
        None => json!({"key": base64(key), "target": "VERSION", "version": "0"}),
    }
}

pub(super) struct Client<'a> {
    profile: &'a Profile,
    name: &'a str,
    voter: &'a Voter,
    authority_token: Option<&'a Path>,
    afl_transport: bool,
}

impl<'a> Client<'a> {
    pub fn with<T>(
        profile: &'a Profile,
        selector: Option<&str>,
        action: impl FnMut(&Self) -> Result<T>,
    ) -> Result<T> {
        Self::with_transport(profile, selector, false, action)
    }

    pub(super) fn with_afl<T>(
        profile: &'a Profile,
        action: impl FnMut(&Self) -> Result<T>,
    ) -> Result<T> {
        Self::with_transport(profile, None, true, action)
    }

    fn with_transport<T>(
        profile: &'a Profile,
        selector: Option<&str>,
        afl_transport: bool,
        mut action: impl FnMut(&Self) -> Result<T>,
    ) -> Result<T> {
        if selector.is_some_and(|name| !profile.voters.contains_key(name)) {
            return Err(Failure::InvalidInput);
        }
        for (name, voter) in &profile.voters {
            if selector.is_some_and(|selected| selected != name) {
                continue;
            }
            let client = Self {
                profile,
                name,
                voter,
                authority_token: None,
                afl_transport,
            };
            match client.probe().and_then(|_| action(&client)) {
                Err(Failure::Unavailable) if selector.is_none() => {}
                result => return result,
            }
        }
        Err(Failure::Unavailable)
    }

    pub(super) fn voter_name(&self) -> &str {
        self.name
    }

    pub(super) fn afl_request(
        profile: &Profile,
        name: &str,
        path: &str,
        bytes: &[u8],
        read_only: bool,
    ) -> afl_engine::cluster::Result<Value> {
        use afl_engine::cluster::{Error, FaultKind};

        let failure = |error| Error::BackendTransport {
            detail: format!("AFL etcd {path}: {error:?}"),
        };
        let client = Client {
            profile,
            name,
            voter: &profile.voters[name],
            authority_token: None,
            afl_transport: true,
        };
        let body = serde_json::from_slice(bytes).map_err(|e| Error::BackendTransport {
            detail: format!("AFL etcd request: {e}"),
        })?;
        let streaming = path == "/v3/lease/keepalive";
        let (status, response) =
            client
                .exchange_http(path, Some(&body), streaming)
                .map_err(|error| {
                    if !read_only && matches!(error, Failure::Unavailable | Failure::BoundsExceeded)
                    {
                        Error::BackendFault(FaultKind::TimeoutAfterCommit)
                    } else {
                        failure(error)
                    }
                })?;
        if status != 200 {
            return Err(Error::BackendTransport {
                detail: format!(
                    "AFL etcd {path} (HTTP {status}): {}",
                    String::from_utf8_lossy(&response)
                ),
            });
        }
        let value: Value = serde_json::from_slice(&response).map_err(|_| {
            if read_only {
                failure(Failure::InvalidResponse)
            } else {
                Error::BackendFault(FaultKind::TimeoutAfterCommit)
            }
        })?;
        client
            .origin(value.get("result").unwrap_or(&value))
            .map_err(failure)?;
        Ok(value)
    }

    pub fn probe(&self) -> Result<Value> {
        let response = self.request("/v3/maintenance/status", Some(&json!({})))?;
        let header = self.header(&response)?;
        if response["version"] != BUILD {
            return Err(Failure::UnsupportedBuild);
        }
        if response["isLearner"] == true {
            return Err(Failure::IdentityMismatch);
        }
        let leader = response["leader"].as_str();
        if leader.is_some_and(|id| {
            !self
                .profile
                .voters
                .values()
                .any(|voter| voter.member_id == id)
        }) {
            return Err(Failure::IdentityMismatch);
        }
        Ok(json!({"voter": self.name, "header": header, "leader": leader, "build": BUILD}))
    }

    pub fn verify_all(&self) -> Result<()> {
        for (name, voter) in &self.profile.voters {
            Self {
                profile: self.profile,
                name,
                voter,
                authority_token: None,
                afl_transport: self.afl_transport,
            }
            .probe()?;
        }
        self.membership()
    }

    pub fn membership(&self) -> Result<()> {
        let response = self.request(
            "/v3/cluster/member/list",
            Some(&json!({"linearizable": true})),
        )?;
        // MemberList identifies the responding voter but carries no KV revision.
        self.origin(&response)?;
        let members = response["members"]
            .as_array()
            .ok_or(Failure::InvalidResponse)?;
        if members.len() != self.profile.voters.len() {
            return Err(Failure::IdentityMismatch);
        }
        for (name, voter) in &self.profile.voters {
            if !members.iter().any(|member| {
                member["ID"] == voter.member_id
                    && member["name"] == *name
                    && member["isLearner"] != true
                    && member["clientURLs"] == json!([voter.endpoint])
                    && member["peerURLs"] == json!([voter.peer_endpoint])
            }) {
                return Err(Failure::IdentityMismatch);
            }
        }
        Ok(())
    }

    fn header(&self, response: &Value) -> Result<Header> {
        let header = self.origin(response)?;
        if !super::profile::id(&header.revision) {
            return Err(Failure::InvalidResponse);
        }
        Ok(header)
    }

    fn origin(&self, response: &Value) -> Result<Header> {
        let header: Header = decode(response["header"].clone())?;
        if header.cluster_id != self.profile.cluster_id || header.member_id != self.voter.member_id
        {
            return Err(Failure::IdentityMismatch);
        }
        if !super::profile::id(&header.raft_term) {
            return Err(Failure::InvalidResponse);
        }
        Ok(header)
    }

    fn request(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        let bytes = self.exchange(path, body, false)?;
        serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidResponse)
    }

    fn exchange(&self, path: &str, body: Option<&Value>, watch: bool) -> Result<Vec<u8>> {
        let (status, body) = self.exchange_http(path, body, watch)?;
        match status {
            200 => Ok(body),
            401 | 403 => Err(Failure::Unauthorized),
            _ => Err(Failure::Unavailable),
        }
    }

    fn exchange_http(
        &self,
        path: &str,
        body: Option<&Value>,
        watch: bool,
    ) -> Result<(u16, Vec<u8>)> {
        let tls = &self.profile.tls;
        // Isolate curl's CA directory from platform trust roots and keep any token private.
        // Journal subprocesses may be invoked directly. Their Etcd evidence
        // must come from the pinned TLS transport even with caller-chosen env.
        let (trust, executable) = if self.afl_transport {
            (tempfile::tempdir_in("/tmp"), admitted_curl()?)
        } else {
            (tempfile::tempdir(), PathBuf::from("curl"))
        };
        let trust = trust.map_err(|_| Failure::Unavailable)?;
        let mut curl = Command::new(executable);
        curl.env_clear();
        if !self.afl_transport {
            curl.env("PATH", sanitized_path());
        }
        curl.args([
            "--disable",
            "--globoff",
            "--proto",
            "=https",
            "--noproxy",
            "*",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "2",
            "--max-time",
            if watch { "2" } else { "5" },
            "--tlsv1.2",
            "--no-buffer",
            "--write-out",
            "\n%{http_code}",
        ]);
        curl.arg("--cacert")
            .arg(&tls.ca)
            .arg("--capath")
            .arg(trust.path())
            .arg("--cert")
            .arg(&tls.certificate)
            .arg("--key")
            .arg(&tls.private_key);
        // Keep the token out of argv and out of the command's reported output.
        if let Some(path) = self.authority_token.or(tls.token_file.as_deref()) {
            let header = auth_header(path, trust.path())?;
            curl.arg("--header").arg(format!("@{}", header.display()));
        }
        if body.is_some() {
            curl.args([
                "--header",
                "Content-Type: application/json",
                "--data-binary",
                "@-",
            ]);
        }
        curl.arg(format!("{}{path}", self.voter.endpoint));
        let response = run_supervised_captured_bounded(
            &mut curl,
            body.map(|value| value.to_string().into_bytes()),
            Duration::from_secs(7),
            ExitPolicy::KillProcessGroup,
            None,
            RESPONSE_LIMIT,
        );
        if response.truncation.is_truncated() {
            return Err(Failure::BoundsExceeded);
        }
        let code = response.status.map_err(|_| Failure::Unavailable)?.code();
        let split = response
            .stdout
            .iter()
            .rposition(|byte| *byte == b'\n')
            .ok_or(Failure::Unavailable)?;
        let (body, footer) = response.stdout.split_at(split);
        let status = std::str::from_utf8(&footer[1..])
            .ok()
            .and_then(|status| status.parse().ok())
            .filter(|status| *status != 0)
            .ok_or(Failure::Unavailable)?;
        if code == Some(0) || (watch && status == 200 && code == Some(28)) {
            Ok((status, body.to_vec()))
        } else {
            Err(Failure::Unavailable)
        }
    }

    fn grant_lease(&self, seconds: u32) -> Result<String> {
        let response = self.request("/v3/lease/grant", Some(&json!({"TTL": seconds})))?;
        self.header(&response)?;
        let lease = response["ID"]
            .as_str()
            .filter(|lease| valid_lease(lease))
            .ok_or(Failure::InvalidResponse)?;
        if response["TTL"]
            .as_str()
            .and_then(|ttl| ttl.parse::<u32>().ok())
            != Some(seconds)
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(lease.into())
    }

    fn read(&self, requests: Vec<Value>) -> Result<(Header, Vec<Range>)> {
        let response = self.request(TXN, Some(&json!({"success": requests})))?;
        let header = self.header(&response)?;
        if response["succeeded"] != true {
            return Err(Failure::InvalidResponse);
        }
        let responses = response["responses"]
            .as_array()
            .ok_or(Failure::InvalidResponse)?;
        if responses.len() != requests.len() {
            return Err(Failure::InvalidResponse);
        }
        let ranges = responses
            .iter()
            .map(|reply| {
                let range: Range = decode(reply["response_range"].clone())?;
                if range.more {
                    return Err(Failure::BoundsExceeded);
                }
                if range.header.as_ref().map(|h| h.revision.as_str()) != Some(&header.revision) {
                    return Err(Failure::InvalidResponse);
                }
                for row in &range.kvs {
                    row.check(header.revision()?)?;
                }
                Ok(range)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((header, ranges))
    }

    fn write(&self, checks: Vec<Value>, writes: Vec<Value>) -> Result<Option<Header>> {
        let count = writes.len();
        let response = self
            .request(TXN, Some(&json!({"compare": checks, "success": writes})))
            .map_err(|error| match error {
                Failure::Unauthorized => error,
                _ => Failure::Ambiguous,
            })?;
        let header = self.header(&response).map_err(|_| Failure::Ambiguous)?;
        match response["succeeded"].as_bool() {
            Some(true)
                if response["responses"]
                    .as_array()
                    .is_some_and(|items| items.len() == count) =>
            {
                Ok(Some(header))
            }
            // etcd's gateway omits the false protobuf default.
            Some(false) | None
                if response.get("succeeded").is_none_or(Value::is_boolean)
                    && response["responses"].as_array().is_none_or(Vec::is_empty) =>
            {
                Ok(None)
            }
            _ => Err(Failure::Ambiguous),
        }
    }

    fn identity(&self, range: &Range) -> Result<Identity> {
        let row = one(range, &self.profile.key("identity"))?.ok_or(Failure::NotAttached)?;
        row.immutable()?;
        let identity: Identity = row.decode()?;
        if identity
            .mac_controller
            .as_deref()
            .is_some_and(|id| !af_contracts::is_digest(id))
        {
            return Err(Failure::InvalidResponse);
        }
        if identity != Identity::new(self.profile, identity.mac_controller.clone()) {
            return Err(Failure::IdentityMismatch);
        }
        Ok(identity)
    }

    fn authority(&self, ranges: &[Range]) -> Result<(Identity, Capacity)> {
        let identity = self.identity(&ranges[0])?;
        let capacity: Capacity = one(&ranges[1], &self.profile.key("capacity"))?
            .ok_or(Failure::InvalidResponse)?
            .decode()?;
        capacity.validate(self.profile)?;
        self.verify_mac_epochs(
            &identity,
            &capacity,
            ranges.last().ok_or(Failure::InvalidResponse)?,
        )?;
        Ok((identity, capacity))
    }

    fn verify_mac_epochs(
        &self,
        identity: &Identity,
        capacity: &Capacity,
        rows: &Range,
    ) -> Result<()> {
        let prefix = self.profile.key("mac-workers/");
        for row in &rows.kvs {
            let key = row.key()?;
            let worker = key.strip_prefix(&prefix).ok_or(Failure::InvalidResponse)?;
            let registration: MacRegistration = row.decode()?;
            if !reserved_worker(worker)
                || row.lease.as_deref().is_some_and(|lease| lease != "0")
                || registration.worker.metadata_label() != Some(worker)
                || capacity.epochs.get(worker) != Some(&registration.epoch)
            {
                return Err(Failure::InvalidResponse);
            }
            registration.verify(
                self.profile,
                identity
                    .mac_controller
                    .as_deref()
                    .ok_or(Failure::InvalidResponse)?,
            )?;
        }
        if rows.kvs.len()
            != capacity
                .epochs
                .keys()
                .filter(|worker| reserved_worker(worker))
                .count()
        {
            return Err(Failure::InvalidResponse);
        }
        Ok(())
    }

    fn mac_epoch_range(&self) -> Value {
        range_prefix(&self.profile.key("mac-workers/"), MAX_SLOTS + 1)
    }

    fn with_authority_token<'b>(&'b self, token: &'b Path) -> Result<Client<'b>> {
        if !token.is_absolute()
            || self.profile.mac_epoch_key.is_none()
            || self.profile.tls.token_file.as_deref() == Some(token)
        {
            return Err(Failure::Unauthorized);
        }
        Ok(Client {
            profile: self.profile,
            name: self.name,
            voter: self.voter,
            authority_token: Some(token),
            afl_transport: self.afl_transport,
        })
    }

    pub fn bind_mac_assignment(
        &self,
        binding: &MacAssignment,
        controller: &str,
        token: &Path,
    ) -> Result<Value> {
        let writer = self.with_authority_token(token)?;
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        let label = binding
            .worker
            .metadata_label()
            .ok_or(Failure::InvalidInput)?;
        let registration_key = self.profile.key(&format!("mac-workers/{label}"));
        let key = self
            .profile
            .key(&format!("mac-assignments/{}", binding.assignment));
        let dispatch = self
            .profile
            .key(&format!("assignments/{}", binding.assignment));
        let pending = self.profile.key(&format!("pending/{}", binding.assignment));
        binding.validate(self.profile, &binding.assignment)?;
        for _ in 0..4 {
            let (_, rows) = self.read(vec![
                range(&identity_key),
                range(&capacity_key),
                range(&key),
                range(&dispatch),
                range(&pending),
                self.mac_epoch_range(),
            ])?;
            let (identity, _) = self.authority(&rows)?;
            if identity.mac_controller.as_deref() != Some(controller) {
                return Err(Failure::Unauthorized);
            }
            if let Some(existing) = one(&rows[2], &key)? {
                existing.immutable()?;
                if existing.decode::<MacAssignment>()? != *binding {
                    return Err(Failure::AlreadyAssigned);
                }
                return Ok(json!({"bound_assignment": binding.assignment,
                    "creation_revision": existing.create_revision}));
            }
            let registration =
                row_in_prefix(&rows[5], &registration_key).ok_or(Failure::Unauthorized)?;
            let registered: MacRegistration = registration.decode()?;
            if registered.worker != binding.worker || registered.epoch != binding.epoch {
                return Err(Failure::Unauthorized);
            }
            if one(&rows[3], &dispatch)?.is_some() || one(&rows[4], &pending)?.is_some() {
                return Err(Failure::AlreadyAssigned);
            }
            let checks = vec![
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&capacity_key, one(&rows[1], &capacity_key)?),
                compare(&registration_key, Some(registration)),
                compare(&key, None),
                compare(&dispatch, None),
                compare(&pending, None),
            ];
            if let Some(header) = writer.write(checks, vec![put(&key, binding)])? {
                return Ok(json!({"bound_assignment": binding.assignment,
                    "creation_revision": header.revision}));
            }
        }
        Err(Failure::Conflict)
    }

    pub fn attach(&self, mac_controller: Option<&str>) -> Result<Value> {
        let identity_key = self.profile.key("identity");
        let checks = vec![
            compare(&identity_key, None),
            compare(&self.profile.key("capacity"), None),
        ];
        let writes = vec![
            put(
                &identity_key,
                &Identity::new(self.profile, mac_controller.map(str::to_owned)),
            ),
            put(&self.profile.key("capacity"), &Capacity::from(self.profile)),
        ];
        let created = self.write(checks, writes)?.is_some();
        if !created {
            let (_, rows) = self.read(vec![range(&identity_key)])?;
            if self.identity(&rows[0])?.mac_controller.as_deref() != mac_controller {
                return Err(Failure::IdentityMismatch);
            }
        }
        Ok(json!({"created": created, "readback": self.snapshot(None)?}))
    }

    pub fn apply(
        &self,
        operation: &Operation,
        execution: Option<&Execution>,
        token: Option<&Path>,
    ) -> Result<Value> {
        self.apply_operation(operation, None, execution, token)
    }

    pub fn apply_with_input(
        &self,
        operation: &Operation,
        input: &VerifiedInput<'_>,
        execution: Option<&Execution>,
    ) -> Result<Value> {
        self.apply_operation(operation, Some(input), execution, None)
    }

    fn apply_operation(
        &self,
        operation: &Operation,
        input: Option<&VerifiedInput<'_>>,
        execution: Option<&Execution>,
        token: Option<&Path>,
    ) -> Result<Value> {
        if operation.generation != self.profile.generation {
            return Err(Failure::IdentityMismatch);
        }
        let worker = operation.worker();
        if reserved_worker(worker) != execution.is_some()
            || (execution.is_some() && operation.assignment().is_some() && input.is_none())
        {
            return Err(Failure::Unauthorized);
        }
        let mac = execution.map(|_| self.profile.key(&format!("mac-workers/{worker}")));
        let advancing_mac =
            mac.is_some() && matches!(operation.action, Action::AdvanceEpoch { .. });
        let writer = match (advancing_mac, token) {
            (true, Some(token)) => Some(self.with_authority_token(token)?),
            (false, None) => None,
            _ => return Err(Failure::Unauthorized),
        };
        let identity_key = self.profile.key("identity");
        let capacity_key = self.profile.key("capacity");
        let receipt_key = self.profile.key(&format!("operations/{}", operation.id));
        let assignment_key = operation
            .assignment()
            .map(|id| self.profile.key(&format!("assignments/{id}")));
        let pending_key = operation
            .assignment()
            .map(|id| self.profile.key(&format!("pending/{id}")));
        let binding_key = operation
            .assignment()
            .map(|id| self.profile.key(&format!("mac-assignments/{id}")));
        let unbound_topology_key = operation
            .assignment()
            .filter(|_| input.is_none())
            .map(|_| self.profile.key("artifact-topology"));
        for _ in 0..4 {
            let mut requests = vec![
                range(&identity_key),
                range(&capacity_key),
                range(&receipt_key),
            ];
            if let (Some(assignment), Some(pending)) = (&assignment_key, &pending_key) {
                requests.extend([range(assignment), range(pending)]);
            }
            if let Some(topology) = &unbound_topology_key {
                requests.push(range(topology));
            }
            if let Some(key) = &binding_key {
                requests.push(range(key));
            }
            requests.push(self.mac_epoch_range());
            let (header, rows) = self.read(requests)?;
            let (identity, capacity) = self.authority(&rows)?;
            let mac_epochs = rows.last().ok_or(Failure::InvalidResponse)?;
            let receipt = one(&rows[2], &receipt_key)?;
            if let Some(receipt) = receipt {
                receipt.immutable()?;
                if receipt.decode::<Operation>()? != *operation {
                    return Err(Failure::RetryMismatch);
                }
            }
            let mut checks = vec![
                compare(&identity_key, one(&rows[0], &identity_key)?),
                compare(&capacity_key, one(&rows[1], &capacity_key)?),
                compare(&receipt_key, receipt),
            ];
            if let Some((key, assignment)) = binding_key.as_ref().zip(operation.assignment()) {
                let row = one(&rows[rows.len() - 2], key)?;
                // The dispatcher and a concurrent first claim compare one another's keys.
                checks.push(compare(key, row));
                match (row, execution, input) {
                    (Some(row), Some(proof), Some(input)) => {
                        row.immutable()?;
                        if row.lease.as_deref().is_some_and(|lease| lease != "0") {
                            return Err(Failure::InvalidResponse);
                        }
                        let binding: MacAssignment = row.decode()?;
                        binding.validate(self.profile, assignment)?;
                        if binding.task_id != input.task_id()
                            || &binding.input != input.binding()
                            || &binding.worker != proof.worker()
                            || Some(binding.epoch) != capacity.epochs.get(worker).copied()
                        {
                            return Err(Failure::Unauthorized);
                        }
                    }
                    (None, None, _) => {}
                    _ => return Err(Failure::Unauthorized),
                }
            }
            let mut registration = None;
            if let (Some(key), Some(proof)) = (&mac, execution) {
                if identity.mac_controller.as_deref() != Some(proof.controller())
                    || proof.worker().metadata_label() != Some(worker)
                {
                    return Err(Failure::Unauthorized);
                }
                let row = row_in_prefix(mac_epochs, key);
                let current = row.map(Kv::decode::<MacRegistration>).transpose()?;
                if let Action::AdvanceEpoch { expected_epoch, .. } = operation.action
                    && receipt.is_none()
                {
                    operation.check_epoch(&capacity)?;
                    registration = Some(put(
                        key,
                        &MacRegistration::sign(self.profile, expected_epoch + 1, proof)?,
                    ));
                }
                if registration.is_none()
                    && (current.as_ref().map(|record| &record.worker) != Some(proof.worker())
                        || matches!(operation.action, Action::AdvanceEpoch { expected_epoch, .. }
                            if current.as_ref().is_none_or(|record| record.epoch <= expected_epoch)))
                {
                    return Err(Failure::Unauthorized);
                }
                checks.push(compare(key, row));
            }
            let mut dispatch = None;
            if let (Some(assignment), Some(pending)) = (&assignment_key, &pending_key) {
                let assigned = one(&rows[3], assignment)?;
                let waiting = one(&rows[4], pending)?;
                checks.extend([compare(assignment, assigned), compare(pending, waiting)]);
                dispatch = match (assigned, waiting) {
                    (Some(assigned), Some(waiting))
                        if assigned.value == waiting.value
                            && assigned.create_revision == waiting.create_revision =>
                    {
                        assigned.immutable()?;
                        waiting.immutable()?;
                        Some(waiting.decode::<Dispatch>()?)
                    }
                    (Some(assigned), None) => {
                        assigned.immutable()?;
                        Some(assigned.decode::<Dispatch>()?)
                    }
                    (_, None) => None,
                    _ => return Err(Failure::InvalidResponse),
                };
                if let (Some(dispatch), Some(assignment)) = (&dispatch, operation.assignment()) {
                    dispatch.validate(assignment, &capacity, self.profile)?;
                    let stored = dispatch.artifact_input.as_ref();
                    if stored != input.map(VerifiedInput::binding)
                        && (receipt.is_some()
                            || matches!(operation.action, Action::Acknowledge { .. }))
                    {
                        return Err(if receipt.is_some() {
                            Failure::RetryMismatch
                        } else {
                            Failure::Unauthorized
                        });
                    }
                }
                if receipt.is_some() && dispatch.is_none() {
                    return Err(Failure::InvalidResponse);
                }
                if waiting.is_none() && matches!(operation.action, Action::Acknowledge { .. }) {
                    dispatch = None;
                }
            }
            if let Some(input) = input {
                operation.check_epoch(&capacity)?;
                if matches!(operation.action, Action::Acknowledge { .. })
                    && input.binding().target.acknowledge != operation.id
                {
                    return Err(Failure::Unauthorized);
                }
                checks.extend(input.checks(self)?);
            }
            if let Some(receipt) = receipt {
                if input.is_some() || mac.is_some() {
                    // Linearize protected replays against the current registration or
                    // the dispatch and live artifact pin, as applicable.
                    if let Some(header) = self.write(checks, vec![range(&receipt_key)])? {
                        return Ok(self.applied(
                            &header,
                            operation,
                            &receipt.create_revision,
                            true,
                        ));
                    }
                    continue;
                }
                return Ok(self.applied(&header, operation, &receipt.create_revision, true));
            }
            if let Some(topology) = &unbound_topology_key {
                if one(&rows[5], topology)?.is_some() {
                    return Err(Failure::Unauthorized);
                }
                // An attachment that races this metadata-only operation closes unbound admission.
                checks.push(compare(topology, None));
            }
            let change = operation.transition(
                capacity,
                dispatch.as_ref(),
                input.map(VerifiedInput::binding),
            )?;
            let mut writes = vec![put(&receipt_key, operation)];
            writes.extend(registration);
            match change.pending {
                Pending::Unchanged => writes.push(put(&capacity_key, &change.capacity)),
                Pending::Create(dispatch) => {
                    writes.push(put(&capacity_key, &change.capacity));
                    writes.push(put(
                        assignment_key.as_deref().expect("claim assignment"),
                        &dispatch,
                    ));
                    writes.push(put(
                        pending_key.as_deref().expect("claim pending"),
                        &dispatch,
                    ));
                }
                Pending::Remove => writes.push(json!({"request_delete_range": {
                    "key": base64(pending_key.as_deref().expect("acknowledged pending"))
                }})),
            }
            if let Some(header) = writer.as_ref().unwrap_or(self).write(checks, writes)? {
                return Ok(self.applied(&header, operation, &header.revision, false));
            }
        }
        Err(Failure::Conflict)
    }

    fn applied(
        &self,
        header: &Header,
        operation: &Operation,
        creation: &str,
        replay: bool,
    ) -> Value {
        json!({
            "voter": self.name, "header": header, "generation": self.profile.generation,
            "operation": operation, "creation_revision": creation, "replayed": replay,
        })
    }

    pub fn snapshot(&self, operation: Option<&str>) -> Result<Value> {
        let prefix = self.profile.key("pending/");
        let capacity_key = self.profile.key("capacity");
        let receipt_key = operation.map(|id| self.profile.key(&format!("operations/{id}")));
        let mut requests = vec![
            range(&self.profile.key("identity")),
            range(&capacity_key),
            range_prefix(&prefix, MAX_SLOTS + 1),
        ];
        if let Some(key) = &receipt_key {
            requests.push(range(key));
        }
        requests.push(self.mac_epoch_range());
        let (header, rows) = self.read(requests)?;
        let (_, capacity) = self.authority(&rows)?;
        let mut pending = Vec::new();
        let mut last = String::new();
        if rows[2].kvs.len() as u64 > self.profile.slots - capacity.slots {
            return Err(Failure::InvalidResponse);
        }
        for row in &rows[2].kvs {
            row.immutable()?;
            let key = row.key()?;
            if key <= last {
                return Err(Failure::InvalidResponse);
            }
            let id = key.strip_prefix(&prefix).ok_or(Failure::InvalidResponse)?;
            let dispatch = row.decode::<Dispatch>()?;
            dispatch.validate(id, &capacity, self.profile)?;
            pending.push(row.record(dispatch));
            last = key;
        }
        let receipt = if let Some(key) = &receipt_key {
            one(&rows[3], key)?
                .map(|row| {
                    row.immutable()?;
                    let stored: Operation = row.decode()?;
                    if Some(stored.id.as_str()) != operation
                        || stored.generation != self.profile.generation
                    {
                        return Err(Failure::InvalidResponse);
                    }
                    stored.validate()?;
                    Ok(row.record(stored))
                })
                .transpose()?
        } else {
            None
        };
        let capacity_row = one(&rows[1], &capacity_key)?.ok_or(Failure::InvalidResponse)?;
        Ok(json!({
            "voter": self.name, "header": header, "generation": self.profile.generation,
            "capacity": capacity_row.record(capacity), "pending": pending, "receipt": receipt,
        }))
    }

    pub fn reconcile(&self, after: u64) -> Result<Value> {
        let start = after.checked_add(1).ok_or(Failure::InvalidInput)?;
        if after == 0 {
            return Err(Failure::InvalidInput);
        }
        let initial = self.snapshot(None)?;
        let revision = |value: &Value| -> Result<u64> {
            value["header"]["revision"]
                .as_str()
                .and_then(|raw| raw.parse().ok())
                .ok_or(Failure::InvalidResponse)
        };
        if after > revision(&initial)? {
            return Err(Failure::InvalidInput);
        }
        let prefix = self.profile.key("pending/");
        let range = range_prefix(&prefix, MAX_SLOTS + 1);
        let request = json!({"create_request": {
            "key": range["request_range"]["key"], "range_end": range["request_range"]["range_end"],
            "start_revision": start.to_string()
        }});
        let bytes = self.exchange("/v3/watch", Some(&request), true)?;
        let mut wake = "idle";
        let mut compact_revision = None;
        for item in serde_json::Deserializer::from_slice(&bytes).into_iter::<Value>() {
            let value = match item {
                Ok(value) => value,
                Err(error) if error.is_eof() => break,
                Err(_) => return Err(Failure::InvalidResponse),
            };
            let event = &value["result"];
            self.origin(event)?;
            if event["canceled"] == true {
                let compact = event["compact_revision"]
                    .as_str()
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .filter(|&n| n > start)
                    .ok_or(Failure::InvalidResponse)?;
                wake = "compacted";
                compact_revision = Some(compact);
                break;
            }
            if event["events"]
                .as_array()
                .is_some_and(|events| !events.is_empty())
            {
                wake = "changed";
            }
        }
        let snapshot = self.snapshot(None)?;
        let current = revision(&snapshot)?;
        if current < revision(&initial)?
            || compact_revision.is_some_and(|compact| current < compact)
        {
            return Err(Failure::InvalidResponse);
        }
        let next = current.checked_add(1).ok_or(Failure::InvalidResponse)?;
        Ok(
            json!({"wake": wake, "watch_start": start, "compact_revision": compact_revision,
            "next_watch_revision": next, "readback": snapshot}),
        )
    }
}

fn one<'a>(range: &'a Range, key: &str) -> Result<Option<&'a Kv>> {
    match range.kvs.as_slice() {
        [] => Ok(None),
        [one] if one.key()? == key => Ok(Some(one)),
        _ => Err(Failure::InvalidResponse),
    }
}

fn row_in_prefix<'a>(range: &'a Range, key: &str) -> Option<&'a Kv> {
    let key = base64(key);
    range.kvs.iter().find(|row| row.key == key)
}

fn auth_header(path: &std::path::Path, scratch: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut token = String::new();
    let file = std::fs::File::open(path).map_err(|_| Failure::Unauthorized)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::Unauthorized);
    }
    file.take(4097)
        .read_to_string(&mut token)
        .map_err(|_| Failure::Unauthorized)?;
    let token = token.strip_suffix('\n').unwrap_or(&token);
    if token.is_empty() || token.len() > 4096 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Failure::Unauthorized);
    }
    let header = scratch.join("authorization");
    let mut file = std::fs::File::create_new(&header).map_err(|_| Failure::Unauthorized)?;
    writeln!(file, "Authorization: {token}").map_err(|_| Failure::Unauthorized)?;
    Ok(header)
}

mod artifact;
mod direct_task;
mod scenario;
pub(super) use artifact::ReadPin;
