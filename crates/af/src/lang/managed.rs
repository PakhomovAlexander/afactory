//! A protected host runs one exact, independently admitted job at a time.
//! The control directory and its parents are owned by the administrator.
//! A requester cannot choose them via argv, HOME, a checkout or environment.
//! Missing/malformed control state *inside* an enrolled host is a refusal.
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::lifecycle::digest;
use afl_engine::{
    execution_receipt::{self as receipt, Job, MAX_BUNDLE_BYTES, MAX_RESULT_BYTES},
    reducer::execution::{ExecutionPolicy, OperationPin},
    storage::{Allowance, EffectRequest},
};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
mod artifacts;
mod exchange;
mod issuer;
#[cfg(test)]
mod tests;
use exchange::{Directory, check_directory};
pub(crate) use issuer::issuer_main;

type Result<T> = std::result::Result<T, &'static str>;
const DENIED: &str = "E_OWNER_DENIED";
const MISSING: &str = "E_ADMISSION_REQUIRED";
const INVALID: &str = "E_INVALID_ADMISSION";
const MISMATCH: &str = "E_SUBJECT_MISMATCH";
const PENDING: &str = "E_PROOF_PENDING";
const BAD_RECORD: &str = "E_INVALID_EXECUTION_PROOF";
const UNAVAILABLE: &str = "E_EXECUTION_AUTHORITY_UNAVAILABLE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    Failed,
    Uncertain,
    Oversized,
    Incomplete,
}

impl Rejection {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Failed => "E_EXECUTION_FAILED",
            Self::Uncertain => "E_UNCERTAIN_DISPATCH",
            Self::Oversized => "E_SIZE_LIMIT",
            Self::Incomplete => "E_INCOMPLETE_EXECUTION",
        }
    }
}

pub(super) struct PreparedSeal {
    pub(super) result: Vec<u8>,
    ready: Vec<u8>,
}

fn control() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("AF_TEST_EXECUTION_ROOT") {
        return path.into();
    }
    #[cfg(target_os = "macos")]
    return "/private/etc/af/execution".into();
    #[cfg(not(target_os = "macos"))]
    return "/etc/af/execution".into();
}

/// The enrollment directory is permanent. Pause by withdrawing active.json or
/// setting admitted=false. Any I/O error other than absence locks the host.
pub(crate) fn enrolled() -> bool {
    !matches!(fs::symlink_metadata(control()),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
}

fn clock() -> Result<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| UNAVAILABLE)?
        .as_millis()
        .try_into()
        .map_err(|_| UNAVAILABLE)
}

fn bounded(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() > limit {
        return Err("E_SIZE_LIMIT");
    }
    Ok(bytes)
}

fn control_file(path: &Path) -> Result<File> {
    #[cfg(test)]
    if std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some() {
        return open(path).map_err(|_| MISSING);
    }
    super::lifecycle::control_file(path).map_err(|_| MISSING)
}

pub(super) type Generation = (u64, u64, i64, i64);

pub(super) fn generation(file: &File) -> Result<Generation> {
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    Ok((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(|_| UNAVAILABLE)?;
    if !file.metadata().map_err(|_| UNAVAILABLE)?.is_file() {
        return Err(INVALID);
    }
    Ok(file)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Policy {
    providers: BTreeMap<String, OperationPin>,
    run_ceiling: Allowance,
    /// Approved dataflow, independent of the submitted program's identity.
    required_ir_digest: String,
    /// Independent expression commitment, including output paths and types.
    outputs_digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    schema: String,
    admitted: bool,
    runner_uid: u32,
    issuer_uid: u32,
    verification_key: [u8; 32],
    job: Job,
    policy: Policy,
    // Only a separately installed historical checkpoint can set this.
    checkpoint_ms: Option<i64>,
}

#[derive(Clone)]
pub(super) struct Access {
    pub(super) job: Job,
    pub(super) key: VerifyingKey,
    pub(super) now_ms: i64,
    // Replacing the active record invalidates an outstanding claim even if a
    // later grant happens to restore identical JSON. The authority publishes
    // immutable files via atomic replacement on a single non-rollback host.
    generation: Generation,
    policy: Policy,
    runner_uid: u32,
    issuer_uid: u32,
    root: PathBuf,
}

fn identifier(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn independent_services(runner: u32, issuer: u32) -> bool {
    runner != 0 && issuer != 0 && runner != issuer
}

fn load(root: PathBuf, history: Option<&str>) -> Result<Access> {
    let path = match history {
        Some(id) if identifier(id) => root.join("history").join(format!("{id}.json")),
        Some(_) => return Err(INVALID),
        None => root.join("active.json"),
    };
    let file = control_file(&path)?;
    let observed = generation(&file)?;
    let bytes = bounded(file, 8 * 1024 * 1024)?;
    let authority: Authority = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if !authority.admitted {
        return Err(DENIED);
    }
    let separate = independent_services(authority.runner_uid, authority.issuer_uid);
    #[cfg(test)]
    let separate = separate
        || (std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some()
            && root == control()
            && authority.runner_uid == nix::unistd::geteuid().as_raw()
            && authority.issuer_uid == authority.runner_uid);
    if authority.schema != "afl/execution-authority@1"
        || !separate
        || !af_contracts::is_digest(&authority.policy.outputs_digest)
        || !af_contracts::is_digest(&authority.policy.required_ir_digest)
        || authority.job.policy_digest != canonical_digest(&authority.policy)?
    {
        return Err(INVALID);
    }
    let now = clock()?;
    let now_ms = match (history, authority.checkpoint_ms) {
        (None, None) => now,
        (Some(id), Some(ms)) if ms > 0 && ms <= now && id == authority.job.job_id => ms,
        _ => return Err(INVALID),
    };
    authority.job.validate(now_ms).map_err(|e| e.code())?;
    let key = VerifyingKey::from_bytes(&authority.verification_key).map_err(|_| INVALID)?;
    if key.is_weak() {
        return Err(INVALID);
    }
    // Reading an already open descriptor can return a complete old grant.
    // Verify the current pathname after the potentially blocking read.
    if generation(&control_file(&path)?)? != observed {
        return Err(DENIED);
    }
    Ok(Access {
        job: authority.job,
        key,
        generation: observed,
        policy: authority.policy,
        runner_uid: authority.runner_uid,
        issuer_uid: authority.issuer_uid,
        root,
        now_ms,
    })
}

pub(super) fn canonical_digest(value: &impl Serialize) -> Result<String> {
    let value = serde_json::to_value(value).map_err(|_| INVALID)?;
    Ok(digest(
        &af_contracts::canonical_json::canonicalize(&value).map_err(|_| INVALID)?,
    ))
}

pub(super) fn resolve(job_id: &str) -> Result<Access> {
    let access = load(control(), None)?;
    if access.job.job_id != job_id {
        return Err(MISMATCH);
    }
    Ok(access)
}

pub(super) fn historical(job_id: &str) -> Result<Access> {
    load(control(), Some(job_id))
}

pub(super) fn active() -> Result<Access> {
    load(control(), None)
}

pub(super) fn runner() -> Result<Access> {
    let access = active()?;
    access.require_runner()?;
    Ok(access)
}

impl Access {
    /// Never discover protected state via the client's HOME or XDG settings.
    pub(super) fn state_dir(&self) -> Result<PathBuf> {
        self.require_runner()?;
        super::admit_afl_state_dir(&self.root, false).map_err(|_| UNAVAILABLE)
    }

    fn require_runner(&self) -> Result<()> {
        if self.runner_uid != nix::unistd::geteuid().as_raw() {
            return Err(DENIED);
        }
        Ok(())
    }

    pub(super) fn recheck(&self) -> Result<()> {
        self.live_time().map(|_| ())
    }

    /// The supervisor takes the exclusive side before publishing either
    /// control document. The shared descriptor must outlive the actual write.
    pub(super) fn release_guard(&self) -> Result<File> {
        let path = self.root.join("release.lock");
        let lock = control_file(&path)?;
        fs2::FileExt::try_lock_shared(&lock).map_err(|_| UNAVAILABLE)?;
        if generation(&lock)? != generation(&control_file(&path)?)? {
            return Err(UNAVAILABLE);
        }
        Ok(lock)
    }

    pub(super) fn check_generation(&self) -> Result<()> {
        if generation(&control_file(&self.root.join("active.json"))?)? != self.generation {
            return Err(DENIED);
        }
        self.job.validate(clock()?).map_err(|e| e.code())
    }

    // Sample after reading live evidence: an issuer may have completed while
    // the verifier was reading. Historical verification uses its fixed checkpoint.
    pub(super) fn live_time(&self) -> Result<i64> {
        let live = load(self.root.clone(), None)?;
        if live.job != self.job
            || live.generation != self.generation
            || live.key != self.key
            || live.runner_uid != self.runner_uid
            || live.issuer_uid != self.issuer_uid
            || live.policy != self.policy
            || live.now_ms < self.now_ms
        {
            return Err(DENIED);
        }
        Ok(live.now_ms)
    }

    pub(super) fn matches_policy(
        &self,
        execution: &ExecutionPolicy,
        outputs: &[serde_json::Value],
    ) -> Result<()> {
        if !execution.operations.is_empty()
            || self.job.ir_digest != self.policy.required_ir_digest
            || execution.providers != self.policy.providers
            || execution.run_ceiling != self.policy.run_ceiling
            || self.policy.outputs_digest != canonical_digest(&outputs)?
        {
            return Err(MISMATCH);
        }
        Ok(())
    }

    fn directory(&self) -> Result<PathBuf> {
        let records = self.root.join("records");
        Directory::read(&records, self.runner_uid)?;
        Ok(records.join(&self.job.job_id))
    }

    fn issued(&self) -> Result<PathBuf> {
        self.exchange()?;
        Ok(self.root.join("issued"))
    }

    /// A single durable, service-owned occurrence. Do not release on failure.
    /// This precedes Store admission, so a crash can strand a grant but cannot
    /// launch a second run, even with a different HOME or Store.
    pub(super) fn claim(&self, run_id: &str, principal: impl Fn() -> Result<()>) -> Result<File> {
        self.require_runner()?;
        self.recheck()?;
        #[cfg(test)]
        if std::env::var_os("AF_TEST_AFL_CLAIM_UMASK_077").is_some() {
            // The fixture launches its own dedicated child for this command.
            assert!(std::env::var_os("AF_TEST_AFL_ARGS").is_some());
            let _ = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
        }
        let exchange = self.preflight_exchange(exchange::Writer::Runner)?;
        self.contact_issuer(issuer::PREFLIGHT)?;
        self.recheck()?;
        let dir = self.directory()?;
        let parent = dir.parent().ok_or(INVALID)?;
        consume_admission(parent, &self.job.job_id, &self.job.challenge, || {
            let lock = self.release_guard()?;
            principal()?;
            if self.exchange()? != exchange {
                return Err(UNAVAILABLE);
            }
            self.recheck()?;
            Ok(lock)
        })?;
        #[cfg(test)]
        interrupt_claim("reserved");
        self.recheck()?;
        // A dot-prefixed sibling cannot be a job ID. Readers must see
        // either no directory or the complete, correctly permissioned claim.
        let staged = tempfile::Builder::new()
            .prefix(".claim-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|_| UNAVAILABLE)?;
        #[cfg(test)]
        interrupt_claim("created");
        exchange::prepare_job_directory(staged.path(), self.runner_uid)?;
        // Establish ownership before the claim can be observed. The retained
        // descriptor is close-on-exec, so a provider cannot keep it alive.
        let claim = stage_record(staged.path(), &self.claim_bytes(run_id)?)?;
        fs2::FileExt::try_lock_exclusive(claim.as_file()).map_err(|_| UNAVAILABLE)?;
        let owner = claim
            .persist_noclobber(staged.path().join("claim"))
            .map_err(|_| UNAVAILABLE)?;
        sync_directory(staged.path())?;
        #[cfg(test)]
        interrupt_claim("synced");
        self.recheck()?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            staged.path(),
            rustix::fs::CWD,
            &dir,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|_| UNAVAILABLE)?;
        // Disarm TempDir cleanup after moving its contents into place.
        let _ = staged.keep();
        #[cfg(test)]
        interrupt_claim("published");
        sync_directory(parent)?;
        self.check_run(run_id)?;
        Ok(owner)
    }

    fn claim_bytes(&self, run_id: &str) -> Result<Vec<u8>> {
        serde_json::to_vec(&(&self.job, run_id, self.generation)).map_err(|_| INVALID)
    }

    pub(super) fn check_run(&self, run_id: &str) -> Result<()> {
        self.require_runner()?;
        self.check_claim(run_id)
    }

    pub(super) fn check_claim(&self, run_id: &str) -> Result<()> {
        self.exchange()?;
        let dir = self.directory()?;
        check_directory(&dir, self.runner_uid)?;
        let bytes = record(&dir.join("claim"), self.runner_uid, 8 * 1024 * 1024)?;
        if bytes != self.claim_bytes(run_id)? {
            return Err("E_STALE_ADMISSION");
        }
        self.recheck()
    }

    pub(super) fn check_effect(&self, effect: &EffectRequest) -> Result<()> {
        let request = digest(&effect.consumer.args_jcs);
        if !self.job.required_effects.iter().any(|r| {
            r.frame == effect.frame.as_str()
                && r.operation == effect.consumer.op_id
                && r.request_digest == request
        }) {
            return Err("E_UNAUTHORIZED_EFFECT");
        }
        self.check_run(&effect.run_id)
    }

    /// Classify immutable evidence before publishing even a partial success.
    /// Operational errors (e.g. a busy Store) must leave sealing retryable.
    pub(super) fn prepare_seal(
        &self,
        store: &afl_engine::storage::Store,
        run_id: &str,
        outputs: &serde_json::Value,
    ) -> Result<PreparedSeal> {
        use afl_engine::storage::Error;
        let result = af_contracts::canonical_json::canonicalize(outputs)
            .map_err(|_| "E_INCOMPLETE_EXECUTION")?;
        if result.len() > MAX_RESULT_BYTES {
            return Err("E_SIZE_LIMIT");
        }
        let effects = store.execution_evidence(run_id).map_err(|e| match e {
            Error::Invalid(_) | Error::Missing(_) | Error::BindingMismatch => {
                "E_INCOMPLETE_EXECUTION"
            }
            _ => UNAVAILABLE,
        })?;
        let ready = serde_json::to_vec(&(run_id, digest(&result), &effects))
            .map_err(|_| "E_INCOMPLETE_EXECUTION")?;
        if ready.len() > MAX_BUNDLE_BYTES {
            return Err("E_SIZE_LIMIT");
        }
        receipt::check_issuable(&self.job, run_id, effects, &result, &self.key).map_err(
            |e| match e {
                receipt::Error::InvalidReceipt => "E_INCOMPLETE_EXECUTION",
                _ => e.code(),
            },
        )?;
        Ok(PreparedSeal { result, ready })
    }

    pub(super) fn seal(&self, run_id: &str, prepared: &PreparedSeal) -> Result<()> {
        self.check_run(run_id)?;
        self.ensure_no_failure()?;
        let dir = self.directory()?;
        self.recheck()?;
        publish(&dir, "result", &prepared.result)?;
        self.check_run(run_id)?;
        publish(&dir, "ready", &prepared.ready)?;
        self.contact_issuer(issuer::SEAL)
    }

    pub(super) fn verified_result(
        &self,
        run_id: Option<&str>,
    ) -> Result<(String, serde_json::Value)> {
        let artifacts = self.read_artifacts_for(run_id)?;
        let verified = artifacts.proof;
        let result = artifacts.result;
        if !verified.requirements_met() {
            return Err("E_REQUIRED_WORK_MISSING");
        }
        let outputs = serde_json::from_slice(&result).map_err(|_| MISMATCH)?;
        self.check_claim(verified.run_id())?;
        Ok((verified.run_id().into(), outputs))
    }

    /// Only release a fully prepared answer. Decoding, hashing, formatting and
    /// staging may take long enough for the original admission to expire.
    pub(super) fn result_release(&self, run: &str) -> Result<File> {
        #[cfg(test)]
        if std::env::var_os("AF_TEST_WITHDRAW_BEFORE_RESULT_RELEASE").is_some()
            && self.root == control()
        {
            fs::rename(
                self.root.join("replacement.json"),
                self.root.join("active.json"),
            )
            .unwrap();
        }
        self.check_claim(run)?;
        let lock = self.release_guard()?;
        // check_claim read the entire immutable grant. Exclude replacement
        // while checking its identity and sample the clock after the last I/O.
        if generation(&control_file(&self.root.join("active.json"))?)? != self.generation {
            return Err(DENIED);
        }
        let now = clock()?;
        if now < self.now_ms {
            return Err(DENIED);
        }
        if now >= self.job.expires_at_ms {
            return Err("E_ADMISSION_EXPIRED");
        }
        Ok(lock)
    }
}

pub(super) const CLAIM_SCHEMA: &str = include_str!("managed/claims.sql");

/// Only enrollment may create this database. A lost index after a crash can
/// leave a completely empty records directory with both identifiers spent.
fn consume_admission<G>(
    records: &Path,
    job: &str,
    challenge: &str,
    recheck: impl Fn() -> Result<G>,
) -> Result<()> {
    use rusqlite::{Connection, OpenFlags, TransactionBehavior};

    let path = records.join(".claims.sqlite");
    let meta = fs::symlink_metadata(&path).map_err(|_| UNAVAILABLE)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
    {
        return Err(UNAVAILABLE);
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| UNAVAILABLE)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| UNAVAILABLE)?;
    db.execute_batch("PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;")
        .map_err(|_| UNAVAILABLE)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| UNAVAILABLE)?;
    // Both unique constraints must be present. Only SQLite's implicit indexes
    // have null SQL. No extra triggers or other schema objects are allowed.
    let valid = tx
        .query_row(
            "SELECT count(*) = 1 AND min(sql) = ?1 FROM sqlite_schema WHERE sql IS NOT NULL",
            [CLAIM_SCHEMA.trim().trim_end_matches(';')],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| UNAVAILABLE)?;
    if !valid {
        return Err(UNAVAILABLE);
    }
    // BEGIN IMMEDIATE can wait behind another claimant. A grant that lapsed
    // during that wait must not be consumed on the strength of the preflight.
    recheck()?;
    match tx.execute(
        "INSERT INTO spent(job, challenge) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        (job, challenge),
    ) {
        Ok(1) => {
            let _guard = recheck()?;
            tx.commit().map_err(|_| UNAVAILABLE)?;
            sync_directory(records)
        }
        Ok(0) => Err("E_ADMISSION_USED"),
        _ => Err(UNAVAILABLE),
    }
}

#[cfg(test)]
fn interrupt_claim(point: &str) {
    if std::env::var("AF_TEST_AFL_PAUSE_CLAIM").as_deref() == Ok(point) {
        eprintln!("{point}");
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
    if std::env::var("AF_TEST_AFL_INTERRUPT_CLAIM").as_deref() == Ok(point) {
        std::process::exit(86);
    }
}

fn record(path: &Path, owner: u32, limit: usize) -> Result<Vec<u8>> {
    let file = open(path)?;
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    Directory::read(path.parent().ok_or(UNAVAILABLE)?, owner)?.check_record(&meta, 0o640)?;
    bounded(file, limit)
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| UNAVAILABLE)
}

fn stage_record(dir: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    let parent = Directory::read(dir, nix::unistd::geteuid().as_raw())?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| UNAVAILABLE)?;
    parent.check_record(&file.as_file().metadata().map_err(|_| UNAVAILABLE)?, 0o600)?;
    file.write_all(bytes).map_err(|_| UNAVAILABLE)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o640))
        .map_err(|_| UNAVAILABLE)?;
    parent.check_record(&file.as_file().metadata().map_err(|_| UNAVAILABLE)?, 0o640)?;
    file.as_file().sync_all().map_err(|_| UNAVAILABLE)?;
    Ok(file)
}

fn publish_once(dir: &Path, name: &str, bytes: &[u8]) -> Result<bool> {
    let file = stage_record(dir, bytes)?;
    let path = dir.join(name);
    match file.persist_noclobber(&path) {
        Ok(_) => sync_directory(dir).map(|_| true),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) => Err(UNAVAILABLE),
    }
}

fn publish(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    if publish_once(dir, name, bytes)? {
        return Ok(());
    }
    let path = dir.join(name);
    let winner =
        record(&path, nix::unistd::geteuid().as_raw(), bytes.len()).map_err(|_| BAD_RECORD)?;
    if winner != bytes {
        return Err(BAD_RECORD);
    }
    sync_directory(dir)
}

pub(crate) fn blocked(code: &str, json: bool) -> i32 {
    if json {
        println!(
            "{}",
            serde_json::json!({"code":code,"state":"blocked","publish":false,
            "execution_verified":false,"retryable":false,"allowed_next":["status"]})
        );
    } else {
        eprintln!(
            "AFactory execution blocked ({code}). Stop here. Do not run the source or IR through another interpreter."
        );
    }
    3
}
