use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use afl_engine::{
    approval::{self, Proof, RecordedSubrunStatus, RunContext, VerifiedTrust},
    migration::LocalPin as Pin,
    reducer::{
        self, Program,
        execution::{
            AdmittedExecution, DecisionResponse, builtin_bench, builtin_review, builtin_subrun,
        },
    },
    storage::{DecisionDisposition, DecisionKey, FrameKey, RunSnapshot, Store},
};
use afl_ir::{
    package::{self, LockMode},
    value::ArtifactRef,
};
use clap::{ArgGroup, Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod cluster_slot;
pub(crate) use cluster_slot::journal_worker_main;
mod decisions;
mod execution;
mod host;
mod local_git;
pub(crate) mod oneshot;
mod provider;
pub(super) use provider::implementer;
pub(crate) mod provider_profiles;
mod publication;
mod readonly_connectors;
mod repository_profiles;
mod restart;
pub(crate) use provider::inference_harness;
pub(crate) use restart::Restart;
#[cfg(test)]
mod tests;

pub(super) fn serve_worker(args: &super::worker::WorkerArgs) -> std::result::Result<(), String> {
    serve_admitted_worker(args).map_err(|error| error.message)
}

fn serve_admitted_worker(args: &super::worker::WorkerArgs) -> Result<()> {
    let host = host::Host::load()?;
    let pin = args
        .pin
        .as_deref()
        .map(|id| LoadedPin::reopen(&State::locate(false)?, id, &host, false))
        .transpose()?;
    execution::check_worker_admission(&host, &args.work_dir, &args.labels())?;
    super::worker::check_serving_directory(&args.work_dir).map_err(refused)?;
    let server = super::worker::make_server(args).map_err(refused)?;
    execution::register_worker_handlers(
        &host,
        &server,
        args.repository
            .as_deref()
            .ok_or_else(|| refused("worker requires a repository"))?,
        pin.as_ref(),
    )?;
    super::worker::listen(args, &server).map_err(refused)
}

#[derive(Debug, Args)]
pub(crate) struct TrustDevInit {
    /// Acknowledge that generated trust is for local development only
    #[arg(long, required = true)]
    unsafe_local_dev: bool,
    /// Path for the new development trust document
    #[arg(long)]
    out: PathBuf,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct PinArgs {
    /// AFL workflow source file to pin
    file: PathBuf,
    /// Path to the environment configuration
    #[arg(long)]
    env: PathBuf,
    /// Path to the trust document to verify
    #[arg(long)]
    trust: PathBuf,
    /// Path to the workflow policy configuration
    #[arg(long)]
    policy: Option<PathBuf>,
    /// Allow development trust when enabled by host policy
    #[arg(long)]
    allow_unsafe_local_trust: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct Challenge {
    /// Digest of the admitted workflow pin
    pin: String,
    /// Path to the exact workflow inputs JSON file
    #[arg(long)]
    inputs: PathBuf,
    /// Principal requesting the run
    #[arg(long)]
    on_behalf_of: String,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct Start {
    /// Digest of the admitted workflow pin
    pin: String,
    /// Path to the exact workflow inputs JSON file
    #[arg(long)]
    inputs: PathBuf,
    /// Principal the signer requests the run on behalf of
    #[arg(long, requires_all = ["requester_nonce", "requester_signature"])]
    on_behalf_of: Option<String>,
    /// Nonce from the requester authentication challenge
    #[arg(long, requires = "on_behalf_of")]
    requester_nonce: Option<String>,
    /// Detached signature over the requester challenge preimage
    #[arg(long, requires = "on_behalf_of")]
    requester_signature: Option<String>,
    /// Detached signature over the exact inputs file bytes
    #[arg(long)]
    inputs_signature: Option<String>,
    /// Allow development trust when enabled by host policy
    #[arg(long)]
    allow_unsafe_local_trust: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RunId {
    /// Identifier of the admitted run
    run_id: String,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ArtifactCommand {
    /// List sealed ArtifactRef pointers recorded for an AFL run
    List(RunId),
    /// Export a digest-verified sealed ArtifactRef blob from the private Store
    Export(ArtifactExportArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ArtifactExportArgs {
    /// Identifier of the admitted run
    run_id: String,
    /// Sealed ArtifactRef pointer (`artifact:sha256:<digest>@<media_type>:<size>`)
    artifact_ref: String,
    /// Destination file path (`-` or omit to write raw verified bytes to stdout)
    #[arg(long)]
    out: Option<PathBuf>,
    /// Overwrite an existing regular destination file
    #[arg(long)]
    force: bool,
    /// Emit machine-readable JSON metadata (requires --out <path>)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    #[command(flatten)]
    run: RunId,
    /// Include committed `revise` / epoch-loop states and latest state payload from the local Store
    #[arg(long)]
    revise_state: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DoctorArgs {
    /// Inspect an explicit AFL state directory instead of XDG_STATE_HOME/af/afl
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct Resume {
    #[command(flatten)]
    run: RunId,
    /// Allow development trust when enabled by host policy
    #[arg(long)]
    allow_unsafe_local_trust: bool,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("action").required(true).args(["inspect", "choice"])))]
pub(crate) struct Decide {
    #[command(flatten)]
    run: RunId,
    /// Decision step path or exact frame path
    #[arg(long)]
    step: String,
    /// Print the afl/decision@3 document with preimages keyed by choice
    #[arg(long)]
    inspect: bool,
    /// Write the exact verified patch to stderr
    #[arg(long, requires = "inspect")]
    show_diff: bool,
    /// Submit this choice with its signed decision document on stdin
    #[arg(long)]
    choice: Option<String>,
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Debug)]
pub(super) struct Failure {
    exit: i32,
    pub(super) message: String,
    /// The host could not read or write a file. Nothing it holds was refused.
    unavailable: bool,
}

impl Failure {
    fn for_run(mut self, run_id: &str) -> Self {
        if self.exit == 3 {
            self.message = format!("AFL run {run_id}: {}", self.message);
        }
        self
    }
}

fn refused(error: impl ToString) -> Failure {
    Failure {
        exit: 3,
        message: error.to_string(),
        unavailable: false,
    }
}

pub(super) fn io_unavailable(error: &io::Error) -> bool {
    error.kind() != io::ErrorKind::InvalidData
        && error.raw_os_error() != Some(nix::errno::Errno::ELOOP as i32)
}

/// Refuse what a file is or holds, and report every other error as an unavailable host.
fn io_failure(error: io::Error) -> Failure {
    Failure {
        unavailable: io_unavailable(&error),
        ..refused(error)
    }
}

/// The classification of `io_failure` with a message that names what was read.
fn host_failure(error: io::Error, message: impl Into<String>) -> Failure {
    Failure {
        message: message.into(),
        ..io_failure(error)
    }
}

fn load_failure(error: package::LoadError) -> Failure {
    Failure {
        exit: super::load_exit(&error),
        message: error.to_string(),
        unavailable: error.io_error().is_some_and(io_unavailable),
    }
}

fn failure(error: Failure) -> reducer::Error {
    if error.unavailable {
        reducer::Error::HostUnavailable(error.message)
    } else {
        reducer::Error::Reference(error.message)
    }
}

fn invalid(error: impl ToString) -> Failure {
    Failure {
        exit: 1,
        message: error.to_string(),
        unavailable: false,
    }
}

fn finish(verb: &str, subject: impl AsRef<Path>, json: bool, result: Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) if error.message.is_empty() => error.exit,
        Err(error) => super::fail(verb, subject.as_ref(), json, &error.message, error.exit),
    }
}

fn emit(machine: bool, document: &impl Serialize, human: &str) -> Result<()> {
    if machine {
        println!("{}", serde_json::to_string(document).map_err(invalid)?);
    } else {
        println!("{}", crate::terminal_lines(human));
    }
    Ok(())
}

fn now() -> Result<i64> {
    fn unavailable(error: impl ToString) -> Failure {
        Failure {
            unavailable: true,
            ..refused(error)
        }
    }

    #[cfg(test)]
    if let Ok(now) = std::env::var("AF_TEST_AFL_UTC_MS") {
        return now.parse().map_err(refused);
    }
    #[cfg(test)]
    if let Ok(fixed) = std::env::var("AF_TEST_AFL_NOW_MS") {
        return fixed.parse().map_err(refused);
    }
    #[cfg(test)]
    if let Some(clock) = execution::fixture_clock().map_err(|error| match error {
        reducer::Error::HostUnavailable(_) => unavailable(error),
        _ => refused(error),
    })? {
        // Keep CLI admission on the same timeline as the reducer's clock bounds.
        return Ok(clock.utc_lower_ms.midpoint(clock.utc_upper_ms));
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(unavailable)?
        .as_millis()
        .try_into()
        .map_err(unavailable)
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

fn digest_name(value: &str) -> Result<&str> {
    value
        .strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| refused("expected a sha256 digest"))
}

const DOCUMENT_LIMIT: u64 = 16 * 1024 * 1024;

fn text(reader: impl Read) -> Result<String> {
    let mut value = String::new();
    reader
        .take(DOCUMENT_LIMIT + 1)
        .read_to_string(&mut value)
        .map_err(io_failure)?;
    if value.len() as u64 > DOCUMENT_LIMIT {
        return Err(refused("AFL document exceeds the input size limit"));
    }
    Ok(value)
}

fn open_regular(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((nix::fcntl::OFlag::O_NOFOLLOW | nix::fcntl::OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(io_failure)?;
    if !file.metadata().map_err(io_failure)?.is_file() {
        return Err(refused("expected a regular AFL file"));
    }
    Ok(file)
}

fn read_text(path: &Path) -> Result<String> {
    if path == Path::new("-") {
        return text(io::stdin());
    }
    text(open_regular(path)?)
}

fn check_afl_state_dir_metadata(
    path: &Path,
    metadata: &fs::Metadata,
    euid: u32,
) -> std::result::Result<(), (String, String)> {
    if metadata.file_type().is_symlink() {
        return Err((
            format!(
                "AFL state directory '{}' is a symlink; AFL Store refuses symlinked paths",
                path.display()
            ),
            format!(
                "use the canonical physical directory path instead of '{}'",
                path.display()
            ),
        ));
    }
    if !metadata.is_dir() {
        return Err((
            format!("AFL state path '{}' is not a directory", path.display()),
            format!(
                "remove the non-directory at '{}' or point --state-dir / XDG_STATE_HOME at a private 0700 directory",
                path.display()
            ),
        ));
    }
    let uid = metadata.uid();
    let mode = metadata.mode() & 0o7777;
    if uid != euid || mode & 0o077 != 0 {
        return Err((
            format!(
                "AFL state directory '{}' has uid {uid} and mode {mode:04o} (expected uid {euid}, mode 0700)",
                path.display()
            ),
            format!("run `chmod 0700 '{}'`", path.display()),
        ));
    }
    Ok(())
}

pub(crate) fn admit_afl_state_dir(
    state_root: &Path,
    create: bool,
) -> std::result::Result<PathBuf, String> {
    State::open(state_root.join("afl"), create)
        .map(|state| state.0)
        .map_err(|error| error.message)
}

struct State(PathBuf);

impl State {
    fn locate(create: bool) -> Result<Self> {
        let path = crate::xdg_state_root().map_err(refused)?.join("afl");
        Self::open(path, create)
    }

    fn open(path: PathBuf, create: bool) -> Result<Self> {
        if create {
            let parent = path.parent().expect("AFL state has a parent");
            fs::create_dir_all(parent).map_err(io_failure)?;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(io_failure(error)),
            }
        }
        let metadata = fs::symlink_metadata(&path).map_err(io_failure)?;
        check_afl_state_dir_metadata(&path, &metadata, nix::unistd::geteuid().as_raw())
            .map_err(|_| refused("AFL state must be a private user-owned directory"))?;
        Ok(Self(path))
    }

    fn store_path(&self) -> PathBuf {
        self.0.join("runs.sqlite")
    }

    fn store(&self, create: bool) -> Result<Store> {
        let path = self.store_path();
        if create && !path.exists() {
            match Store::create(&path) {
                Ok(store) => return Ok(store),
                Err(error) if !path.exists() => return Err(refused(error)),
                Err(_) => {}
            }
        }
        Store::open(path).map_err(refused)
    }

    fn store_readonly(&self) -> Result<Store> {
        Store::open_readonly(self.store_path()).map_err(refused)
    }

    fn object(&self, kind: &str, id: &str) -> Result<PathBuf> {
        Ok(self.0.join(format!("{kind}-{}", digest_name(id)?)))
    }

    fn put(&self, kind: &str, id: &str, bytes: &[u8]) -> Result<()> {
        let path = self.object(kind, id)?;
        match host::write_new(&path, bytes) {
            Ok(()) => Ok(()),
            Err(error) => match self.verified_object(kind, id) {
                Ok(saved) if saved == bytes => Ok(()),
                Ok(_) => Err(refused(format!("{kind} bytes do not match"))),
                Err(check) if !check.unavailable => Err(check),
                Err(_) => Err(error),
            },
        }
    }

    fn verified_object(&self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        open_regular(&self.object(kind, id)?)?
            .take(DOCUMENT_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(io_failure)?;
        if bytes.len() as u64 > DOCUMENT_LIMIT {
            return Err(refused("AFL document exceeds the input size limit"));
        }
        if digest(&bytes) != id {
            return Err(refused(format!("{kind} digest does not match")));
        }
        Ok(bytes)
    }

    fn get(&self, kind: &str, id: &str) -> Result<String> {
        String::from_utf8(self.verified_object(kind, id)?).map_err(refused)
    }
}

struct LoadedPin {
    pin: Pin,
    program: Program,
    trust: VerifiedTrust,
    policy: Value,
    environment: super::config::Environment,
    env: Value,
    unsafe_local: bool,
}

impl LoadedPin {
    fn load(
        source: PathBuf,
        env: PathBuf,
        trust: PathBuf,
        policy: Option<PathBuf>,
        expected_closure: Option<&str>,
        verify_trust: impl FnOnce(&str) -> Result<(VerifiedTrust, bool)>,
    ) -> Result<Self> {
        if source
            .extension()
            .is_none_or(|extension| extension != "afl")
        {
            return Err(invalid("expected an .afl source file"));
        }
        let lock = expected_closure.map_or(LockMode::Require, LockMode::Pinned);
        let loaded = package::load(&source, lock).map_err(load_failure)?;
        let env_bytes = read_text(&env)?;
        let trust_bytes = read_text(&trust)?;
        let policy_bytes = policy.as_deref().map(read_text).transpose()?;
        let (verified, unsafe_local) = verify_trust(&trust_bytes)?;
        let environment = super::config::parse_environment(&env_bytes).map_err(refused)?;
        let bindings = environment.bindings();
        let policy_values = policy_bytes
            .as_deref()
            .map(|bytes| {
                super::config::policy_bytes(bytes, |key, value| {
                    loaded.check_declared_policy_integer(key, value)
                })
            })
            .transpose()
            .map_err(refused)?
            .unwrap_or_else(|| json!({}));
        let program =
            Program::compile_pinned(&loaded, &source.to_string_lossy(), verified.owners())
                .map_err(invalid)?;
        program
            .validate_config(&policy_values, &bindings, policy.is_some())
            .map_err(refused)?;
        for op in &program.ir().opcodes {
            if let Some(placement) = op.operands["placement"].as_str() {
                environment.has_valid_pool(placement).map_err(refused)?;
            }
            if op.operands["harness"] != "afl-harness@1" {
                continue;
            }
            let args = &op.operands["args"];
            let provider = provider::alias(&args["provider"])
                .and_then(|id| environment.provider(id))
                .ok_or_else(|| refused("AFL agent provider must reference a declared env alias"))?;
            if provider.backend == afl_engine::pool::ANTIGRAVITY_BACKEND {
                provider::antigravity::check_model_effort_pairing(
                    &provider.model,
                    &provider.reasoning_effort,
                )
                .map_err(refused)?;
            }
            if let Some(model) = args.get("model")
                && model["expression"]["literal"].as_str() != Some(provider.model.as_str())
            {
                return Err(refused(
                    "AFL agent model differs from its pinned provider model",
                ));
            }
        }
        verified
            .check_workflow(&program.ir().workflow_id)
            .map_err(refused)?;
        for op in &program.ir().opcodes {
            if let Some(operation) = op.operands["operation"].as_str().filter(|operation| {
                local_git::handles(operation)
                    || builtin_review(operation).is_some()
                    || builtin_bench(operation).is_some()
                    || builtin_subrun(operation).is_some()
            }) {
                verified
                    .check_execution_operation(operation)
                    .map_err(|error| refused(format!("{operation}: {error}")))?;
            }
        }
        let pin = Pin {
            schema: "afl/pin@1".into(),
            source,
            env,
            trust,
            policy,
            source_digest: loaded.source_digest(),
            ir_digest: program.ir().ir_digest.clone(),
            closure_digest: loaded.closure_digest().into(),
            environment_digest: digest(env_bytes.as_bytes()),
            trust_digest: verified.digest().into(),
            trust_document_digest: digest(trust_bytes.as_bytes()),
            policy_digest: policy_bytes.map(|bytes| digest(bytes.as_bytes())),
        };
        Ok(Self {
            pin,
            program,
            trust: verified,
            policy: policy_values,
            environment,
            env: bindings,
            unsafe_local,
        })
    }

    fn publication_pin(&self, locator_digest: String) -> Result<afl_engine::publication::Pin> {
        let ir = self.publication_ir()?;
        Ok(afl_engine::publication::Pin {
            source_digest: self.pin.source_digest.clone(),
            ir_digest: digest(&ir),
            env_digest: self.pin.environment_digest.clone(),
            lock_digest: locator_digest,
            trust_digest: self.pin.trust_digest.clone(),
            trust_serial: self.trust.serial(),
        })
    }

    fn publication_ir(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self.program.ir()).map_err(refused)
    }

    fn locator(state: &State, id: &str) -> Result<(Pin, Option<afl_engine::publication::Pin>)> {
        let bytes = state.get("pin", id)?;
        let public: Option<afl_engine::publication::Pin> = serde_json::from_str(&bytes).ok();
        let locator = match &public {
            Some(pin) => state.get("pin-locator", &pin.lock_digest)?,
            None => bytes,
        };
        Ok((serde_json::from_str(&locator).map_err(refused)?, public))
    }

    fn reopen(state: &State, id: &str, host: &host::Host, allow_unsafe: bool) -> Result<Self> {
        Self::reopen_with_trust(state, id, |trust| host.verify(trust, allow_unsafe, now()?))
    }

    fn reopen_with_trust(
        state: &State,
        id: &str,
        verify_trust: impl FnOnce(&str) -> Result<(VerifiedTrust, bool)>,
    ) -> Result<Self> {
        let (pin, public) = Self::locator(state, id)?;
        let loaded = Self::load(
            pin.source.clone(),
            pin.env.clone(),
            pin.trust.clone(),
            pin.policy.clone(),
            Some(&pin.closure_digest),
            verify_trust,
        )
        .map_err(|error| Failure { exit: 3, ..error })?;
        if loaded.pin != pin {
            return Err(refused(
                "source, closure, environment, trust or policy differs from the pin",
            ));
        }
        if let Some(public) = public
            && (public.digest().map_err(refused)? != id
                || loaded.publication_pin(public.lock_digest.clone())? != public)
        {
            return Err(refused(
                "publication Pin differs from the compiled workflow",
            ));
        }
        Ok(loaded)
    }

    fn context(
        &self,
        id: &str,
        inputs: &Inputs,
        host: &host::Host,
        requester: Option<&str>,
    ) -> Result<RunContext> {
        self.program
            .validate_bindings(&inputs.values, &self.policy, &self.env)
            .map_err(invalid)?;
        let workflow = &self.program.ir().workflow_id;
        let repository = self
            .trust
            .repository(workflow, inputs.values["repo"].as_str())
            .map_err(refused)?;
        let actor = host.actor(self.unsafe_local)?;
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(refused)?;
        Ok(RunContext {
            pin_digest: id.into(),
            trust_digest: self.trust.digest().into(),
            trust_serial: self.trust.serial(),
            workflow: workflow.clone(),
            run_id: format!("run-{}", af_contracts::hex::encode(&random)),
            repository,
            inputs_digest: inputs.id.clone(),
            on_behalf_of: requester.unwrap_or(&actor).into(),
            started_by: actor,
        })
    }
}

struct Inputs {
    bytes: String,
    values: Value,
    id: String,
}

impl Inputs {
    fn parse(bytes: String) -> Result<Self> {
        let values = serde_json::from_str(&bytes).map_err(invalid)?;
        let id = digest(bytes.as_bytes());
        Ok(Self { bytes, values, id })
    }
}

pub(super) fn trust_preimage(file: &Path) -> i32 {
    let result = (|| {
        let preimage = VerifiedTrust::signing_bytes(&read_text(file)?).map_err(refused)?;
        use std::io::Write as _;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&preimage).map_err(refused)?;
        stdout.flush().map_err(refused)
    })();
    finish("trust-preimage", file, false, result)
}

pub(super) fn trust_dev_init(args: &TrustDevInit) -> i32 {
    finish("trust-dev-init", &args.out, args.json, host::init(args))
}

pub(super) fn pin(args: &PinArgs) -> i32 {
    let run = || {
        let absolute = |path: &Path| fs::canonicalize(path).map_err(refused);
        let host = host::Host::load()?;
        let pin = LoadedPin::load(
            absolute(&args.file)?,
            absolute(&args.env)?,
            absolute(&args.trust)?,
            args.policy.as_deref().map(absolute).transpose()?,
            None,
            |trust| host.verify(trust, args.allow_unsafe_local_trust, now()?),
        )?;
        let state = State::locate(true)?;
        let encoded = serde_json::to_vec(&pin.pin).map_err(invalid)?;
        let id = digest(&encoded);
        if !pin.unsafe_local
            && pin.program.ir().opcodes.iter().any(|op| {
                op.op == "call" && op.operands["operation"] == afl_engine::publication::OPEN
            })
        {
            let public = pin.publication_pin(id.clone())?;
            let public_id = public.digest().map_err(refused)?;
            let encoded_public = af_contracts::canonical_json::canonicalize(
                &serde_json::to_value(&public).map_err(refused)?,
            )
            .map_err(refused)?;
            state.put("publication-ir", &public.ir_digest, &pin.publication_ir()?)?;
            state.put("pin-locator", &id, &encoded)?;
            state.put("pin", &public_id, &encoded_public)?;
            return emit(
                args.json,
                &json!({"pin_digest": public_id, "pin": pin.pin, "publication_pin": public}),
                &public_id,
            );
        }
        state.put("pin", &id, &encoded)?;
        emit(args.json, &json!({"pin_digest": id, "pin": pin.pin}), &id)
    };
    finish("pin", &args.file, args.json, run())
}

#[derive(Serialize)]
struct ChallengeDocument<'a> {
    schema: &'static str,
    pin_digest: &'a str,
    inputs_digest: &'a str,
    on_behalf_of: &'a str,
    nonce: &'a str,
    expires_at_ms: i64,
    canonical_preimage_jcs: &'a str,
    sha256: String,
}

pub(super) fn auth_challenge(args: &Challenge) -> i32 {
    let run = || {
        let host = host::Host::load()?;
        let state = State::locate(false)?;
        let pin = LoadedPin::reopen(&state, &args.pin, &host, false)?;
        let inputs = Inputs::parse(read_text(&args.inputs)?)?;
        let mut context = pin.context(&args.pin, &inputs, &host, Some(&args.on_behalf_of))?;
        execution::BoundExecution::bind(&state, &mut context, &pin, &host)?;
        let mut store = state.store(true)?;
        let challenge = approval::issue_auth_challenge(
            &mut store,
            context,
            &pin.trust,
            &host.revoked_principals,
            now()?,
        )
        .map_err(refused)?;
        let bytes = challenge.signing_bytes().map_err(refused)?;
        let preimage = std::str::from_utf8(&bytes).expect("canonical JSON is UTF-8");
        let document = ChallengeDocument {
            schema: "afl/auth-challenge@1",
            pin_digest: &args.pin,
            inputs_digest: &inputs.id,
            on_behalf_of: &args.on_behalf_of,
            nonce: challenge.nonce(),
            expires_at_ms: challenge.expires_at_ms(),
            canonical_preimage_jcs: preimage,
            sha256: digest(&bytes),
        };
        emit(
            args.json,
            &document,
            &format!(
                "Nonce {}\nExpires at {} (Unix milliseconds)\n{}\n{}",
                document.nonce, document.expires_at_ms, document.sha256, preimage
            ),
        )
    };
    finish("auth-challenge", &args.pin, args.json, run())
}

fn start_run(args: &Start, host: &host::Host, state: &State) -> Result<()> {
    let pin = LoadedPin::reopen(state, &args.pin, host, args.allow_unsafe_local_trust)?;
    let inputs = Inputs::parse(read_text(&args.inputs)?)?;
    let mut context = pin.context(&args.pin, &inputs, host, args.on_behalf_of.as_deref())?;
    if let Some(signature) = &args.inputs_signature {
        if host.revoked_principals.contains(&context.on_behalf_of) {
            return Err(refused("inputs signer is revoked"));
        }
        pin.trust
            .verify_principal(
                &Proof {
                    signer: context.on_behalf_of.clone(),
                    signature: signature.clone(),
                },
                inputs.bytes.as_bytes(),
            )
            .map_err(refused)?;
    } else if host.require_inputs_signature {
        return Err(refused("host policy requires --inputs-signature"));
    }
    let mut store = state.store(true)?;
    let export = super::otlp::Export::observe(&mut store);
    approval::check_run(&context, &pin.trust, &host.revoked_principals, now()?).map_err(refused)?;
    if let (Some(nonce), Some(signature)) = (&args.requester_nonce, &args.requester_signature) {
        let challenge = approval::inspect_auth_challenge(&store, nonce).map_err(refused)?;
        context.run_id.clone_from(&challenge.run().run_id);
        let proof = Proof {
            signer: context.on_behalf_of.clone(),
            signature: signature.clone(),
        };
        challenge
            .verify(
                &context,
                &proof,
                &pin.trust,
                &host.revoked_principals,
                now()?,
            )
            .map_err(refused)?;
        cluster_slot::bind(state, &context, host)?;
        state.put("inputs", &inputs.id, inputs.bytes.as_bytes())?;
        approval::admit_requester(
            &mut store,
            &context,
            nonce,
            &proof,
            &pin.trust,
            &host.revoked_principals,
            now()?,
        )
        .map_err(refused)?;
    } else {
        execution::BoundExecution::bind(state, &mut context, &pin, host)?;
        cluster_slot::bind(state, &context, host)?;
        state.put("inputs", &inputs.id, inputs.bytes.as_bytes())?;
        approval::admit_local_actor(
            &mut store,
            context.clone(),
            &pin.trust,
            &host.revoked_principals,
            now()?,
        )
        .map_err(refused)?;
    }
    let slot = cluster_slot::Slot::open(state, &mut store, &context, host)
        .map_err(|error| refused(format!("AFL run {}: {}", context.run_id, error.message)))?;
    #[cfg(test)]
    if slot.is_some() {
        cluster_slot::pause_fixture("slot-open");
        if matches!(
            std::env::var("AF_TEST_AFL_PAUSE_CLUSTER").as_deref(),
            Ok("journal-authorized" | "journal-published" | "journal-project-writer")
        ) {
            store
                .record_checkpoint(
                    &context.run_id,
                    &FrameKey::new("fk1:cluster-publication-fixture").unwrap(),
                    b"fixture transaction",
                )
                .map_err(refused)?;
        }
    }
    #[cfg(test)]
    if slot.is_some() && std::env::var_os("AF_TEST_AFL_CRASH_WITH_SLOT").is_some() {
        std::process::exit(86);
    }
    advance(
        state,
        &mut store,
        &context,
        &pin,
        &inputs,
        host,
        slot.as_ref(),
        None,
    )
    .map_err(|error| error.for_run(&context.run_id))?
    .execution_result(args.json, state, &store, export)
}

pub(super) fn start(args: &Start) -> i32 {
    let run = || start_run(args, &host::Host::load()?, &State::locate(false)?);
    finish("start", &args.pin, args.json, run())
}

pub(super) fn run_oneshot(args: &oneshot::RunArgs) -> i32 {
    oneshot::run_oneshot(args)
}

pub(super) fn trace(args: &oneshot::TraceArgs) -> i32 {
    oneshot::trace(args)
}

#[derive(Serialize)]
struct Status<'a> {
    schema: &'static str,
    run_id: &'a str,
    workflow_id: &'a str,
    pin_digest: &'a str,
    status: &'static str,
    active_frames: Vec<String>,
    pending_decisions: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outputs: Option<Value>,
    // Optional in-place extension to `afl/status@1` (`schemas/afl-status-v1.json`)
    // under explicit owner exception to ADR-0145 clause 2.
    #[serde(skip_serializing_if = "Option::is_none")]
    revise_states: Option<Vec<reducer::ReviseLoopState>>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum TerminalOutcome {
    Succeeded { outputs: Value },
    Cancelled { reason: String },
    Escalated { reason: String },
    Failed { reason: String },
}

impl TerminalOutcome {
    pub(super) fn status_label(&self) -> &'static str {
        match self {
            Self::Succeeded { .. } => "succeeded",
            Self::Cancelled { .. } => "cancelled",
            Self::Escalated { .. } => "escalated",
            Self::Failed { .. } => "failed",
        }
    }
}

impl<'a> Status<'a> {
    fn new(context: &'a RunContext, status: &'static str) -> Self {
        Self {
            schema: "afl/status@1",
            run_id: &context.run_id,
            workflow_id: &context.workflow,
            pin_digest: &context.pin_digest,
            status,
            active_frames: Vec::new(),
            pending_decisions: Vec::new(),
            reason: None,
            outputs: None,
            revise_states: None,
        }
    }

    fn terminal(context: &'a RunContext, outcome: TerminalOutcome) -> Self {
        let status = outcome.status_label();
        let (reason, outputs) = match outcome {
            TerminalOutcome::Succeeded { outputs } => (None, Some(outputs)),
            TerminalOutcome::Cancelled { reason }
            | TerminalOutcome::Escalated { reason }
            | TerminalOutcome::Failed { reason } => (Some(reason), None),
        };
        Self {
            reason,
            outputs,
            ..Self::new(context, status)
        }
    }

    fn execution_result(
        &self,
        machine: bool,
        state: &State,
        store: &Store,
        export: Option<super::otlp::Export>,
    ) -> Result<()> {
        self.emit(machine)?;
        if let Some(export) = export
            && io::stdout().lock().flush().is_ok()
        {
            export.send(&state.store_path(), store, self.run_id);
        }
        if self.status == "failed" {
            return Err(Failure {
                exit: 1,
                message: String::new(),
                unavailable: false,
            });
        }
        Ok(())
    }

    fn emit(&self, machine: bool) -> Result<()> {
        let value = serde_json::to_value(self).map_err(invalid)?;
        let status = value["status"].as_str().expect("run status tag");
        emit(
            machine,
            self,
            &format!(
                "{} {status}\n{}",
                crate::terminal_text(self.run_id),
                serde_json::to_string_pretty(&value).map_err(invalid)?
            ),
        )
    }
}

pub(super) const TERMINAL_FRAME: &str = "fk1:$cli_terminal";

fn terminal_frame() -> FrameKey {
    FrameKey::new(TERMINAL_FRAME).expect("reserved structural frame")
}

const TERMINAL_SCHEMA: &str = "afl/cli-terminal@1";

fn settled_subrun_outcome(child: afl_engine::subrun::SubrunOutcome) -> Result<TerminalOutcome> {
    let reason = child.output_summary;
    match child.status.as_str() {
        "succeeded" => {
            let outputs: Value = serde_json::from_str(&reason).map_err(refused)?;
            if digest(&af_contracts::canonical_json::canonicalize(&outputs).map_err(refused)?)
                != child.outputs_digest
            {
                return Err(refused("invalid subrun output binding"));
            }
            Ok(TerminalOutcome::Succeeded { outputs })
        }
        "cancelled" => Ok(TerminalOutcome::Cancelled { reason }),
        "failed" => Ok(TerminalOutcome::Failed { reason }),
        _ => Err(refused("invalid subrun status")),
    }
}

fn terminal<'a>(store: &Store, context: &'a RunContext) -> Result<Option<Status<'a>>> {
    let child = match approval::recorded_subrun_status(store, &context.run_id).map_err(refused)? {
        Some(RecordedSubrunStatus::Unadmitted) => return Ok(None),
        Some(RecordedSubrunStatus::Settled(child)) => Some(child),
        Some(RecordedSubrunStatus::Admitted) | None => None,
    };
    if let Some(child) = child {
        return Ok(Some(Status::terminal(
            context,
            settled_subrun_outcome(child)?,
        )));
    }
    store
        .checkpoint(&context.run_id, &terminal_frame())
        .map_err(refused)?
        .map(|bytes| {
            decode_terminal(&bytes, &context.run_id, &context.pin_digest)
                .map(|outcome| Status::terminal(context, outcome))
        })
        .transpose()
}

fn decode_terminal(bytes: &[u8], run_id: &str, pin_digest: &str) -> Result<TerminalOutcome> {
    let mut document: serde_json::Map<String, Value> =
        serde_json::from_slice(bytes).map_err(refused)?;
    if document.remove("schema") != Some(json!(TERMINAL_SCHEMA))
        || document.remove("run_id") != Some(json!(run_id))
        || document.remove("pin_digest") != Some(json!(pin_digest))
    {
        return Err(refused("invalid run status binding"));
    }
    serde_json::from_value(Value::Object(document)).map_err(refused)
}

/// Read the terminal result or project a durable denial from the same Store snapshot.
pub(super) fn observed_outcome(
    store: &Store,
    snapshot: &RunSnapshot,
) -> Result<Option<TerminalOutcome>> {
    if let Some(terminal) = snapshot
        .checkpoints
        .iter()
        .find(|cp| cp.frame.as_str() == TERMINAL_FRAME)
    {
        return decode_terminal(&terminal.bytes, &snapshot.run_id, &snapshot.pin_digest).map(Some);
    }
    let mut cancellation = None;
    for decision in &snapshot.decisions {
        if decision.status != DecisionDisposition::Denied {
            continue;
        }
        let key = DecisionKey {
            run_id: snapshot.run_id.clone(),
            frame: decision.frame.clone(),
            step_id: decision.step_id.clone(),
            nonce: decision.nonce.clone(),
        };
        approval::inspect_denial(store, &key, &snapshot.pin_digest).map_err(refused)?;
        let checkpoint = snapshot.checkpoints.iter().find(|cp| cp.frame == key.frame);
        let reason = checkpoint
            .map(|cp| reducer::checkpoint_cancellation(&cp.bytes))
            .transpose()
            .map_err(refused)?;
        if decision.op_id == approval::STRUCTURAL_DECISION_OP {
            let reason = match reason {
                None => approval::DECLINED.into(),
                Some(Some(reason)) => reason,
                Some(None) => return Err(refused("structural denial checkpoint did not cancel")),
            };
            cancellation.get_or_insert(TerminalOutcome::Cancelled { reason });
        }
    }
    Ok(cancellation)
}

#[allow(clippy::too_many_arguments)]
fn advance<'a>(
    state: &State,
    store: &mut Store,
    context: &'a RunContext,
    pin: &LoadedPin,
    inputs: &Inputs,
    host: &host::Host,
    slot: Option<&cluster_slot::Slot>,
    response: Option<(&DecisionKey, DecisionResponse)>,
) -> Result<Status<'a>> {
    let run = &context.run_id;
    if let Some(slot) = slot {
        slot.check().map_err(refused)?;
    }
    if let Some(status) = terminal(store, context)? {
        if let Some(slot) = slot
            && slot.run_id() == run
        {
            slot.complete()?;
        }
        return Ok(status);
    }
    #[cfg(test)]
    tests::interrupt_at_commit(store);
    let admission = approval::Admission {
        trust: &pin.trust,
        revoked: &host.revoked_principals,
        now_ms: now()?,
    };
    let result = if let Some(execution) = execution::BoundExecution::open(state, context)? {
        let mut runtime = execution.runtime(state, host, pin, context, response)?;
        runtime.cluster_slot = slot;
        crate::interrupt::forwarding(&runtime.cancellation, || {
            pin.program.execute_admitted(
                store,
                AdmittedExecution {
                    run: context,
                    inputs: &inputs.values,
                    policy: &pin.policy,
                    env: &pin.env,
                    execution: execution.policy(),
                },
                &runtime,
            )
        })
    } else {
        pin.program.replay_admitted(
            store,
            run,
            &inputs.values,
            &pin.policy,
            &pin.env,
            &admission,
        )
    };
    let outcome = match result {
        Ok(reducer::Outcome::Succeeded(outputs)) => TerminalOutcome::Succeeded { outputs },
        Ok(reducer::Outcome::Cancelled(reason)) => TerminalOutcome::Cancelled { reason },
        Ok(reducer::Outcome::Escalated(reason)) => TerminalOutcome::Escalated { reason },
        Ok(reducer::Outcome::Waiting(key)) => {
            return decisions::status(store, &key, context, host);
        }
        Ok(reducer::Outcome::WaitingMonitor(wait)) => {
            return Ok(Status {
                active_frames: vec![wait.frame_key.as_str().into()],
                ..Status::new(context, "waiting_monitor")
            });
        }
        Ok(reducer::Outcome::Suspended(key)) => {
            let mut status = Status::new(context, "suspended_call");
            status.active_frames.push(key.frame.as_str().to_owned());
            return Ok(status);
        }
        Err(reducer::Error::DecisionRequired(path)) => {
            let key = approval::waiting_decision(store, run)
                .map_err(refused)?
                .ok_or_else(|| refused(reducer::Error::DecisionRequired(path)))?;
            return decisions::status(store, &key, context, host);
        }
        Err(error) => terminal_reducer_error(error)?,
    };
    let mut document = serde_json::to_value(&outcome).map_err(invalid)?;
    document["schema"] = json!(TERMINAL_SCHEMA);
    document["run_id"] = json!(run);
    document["pin_digest"] = json!(context.pin_digest);
    store
        .record_checkpoint(
            run,
            &terminal_frame(),
            &serde_json::to_vec(&document).map_err(invalid)?,
        )
        .map_err(refused)?;
    if let Some(slot) = slot
        && slot.run_id() == run
    {
        slot.complete()?;
    }
    Ok(Status::terminal(context, outcome))
}

fn terminal_reducer_error(error: reducer::Error) -> Result<TerminalOutcome> {
    if error.stops_teardown() {
        return Err(refused(error));
    }
    Ok(TerminalOutcome::Failed {
        reason: error.to_string(),
    })
}

fn load_run_pin(
    state: &State,
    store: &mut Store,
    id: &str,
    host: &host::Host,
    allow_unsafe: bool,
    record_time: bool,
) -> Result<(RunContext, LoadedPin)> {
    let root = approval::admitted_root_id(store, id).map_err(refused)?;
    let header = approval::recorded_run(store, id).map_err(refused)?;
    let retain_cluster_time = !record_time && cluster_slot::bound(state, &root)?;
    let admission_time = |store: &mut Store| {
        let observed = now()?;
        if record_time {
            store.record_run_utc_upper(&root, observed).map_err(refused)
        } else if retain_cluster_time {
            store.run_utc_upper(&root, observed).map_err(refused)
        } else {
            Ok(observed)
        }
    };
    let pin = LoadedPin::reopen_with_trust(state, &header.pin_digest, |trust| {
        host.verify(trust, allow_unsafe, admission_time(store)?)
    })?;
    let context = approval::read_run(store, id, &pin.trust).map_err(refused)?;
    if context.workflow != pin.program.ir().workflow_id {
        return Err(refused("run workflow differs from the Pin"));
    }
    if context.started_by != host.actor(pin.unsafe_local)? {
        return Err(refused(
            "the current host principal differs from the run starter",
        ));
    }
    Ok((context, pin))
}

fn run_inputs(state: &State, context: &RunContext) -> Result<Inputs> {
    Inputs::parse(state.get("inputs", &context.inputs_digest)?)
        .map_err(|error| refused(error.message))
}

fn reconcile_revoked(state: &State, store: &mut Store, id: &str, host: &host::Host) -> Result<()> {
    let revoked = &host.revoked_principals;
    if revoked.is_empty() {
        return Ok(());
    }
    let challenge = approval::recorded_run_challenge(store, id).map_err(refused)?;
    let context = challenge.run();
    if !revoked.contains(&context.started_by) && !revoked.contains(&context.on_behalf_of) {
        return Ok(());
    }
    let Some(binding) = execution::BoundExecution::open(state, context)? else {
        return Ok(());
    };
    let operation = afl_engine::subrun::SUBRUN_OP_ID;
    if binding.policy().operations.get(operation) != builtin_subrun(operation).as_ref() {
        return Ok(());
    }
    if context.started_by != host.actor(false)? {
        return Err(refused(
            "the current host principal differs from the run starter",
        ));
    }
    let (pin, _) = LoadedPin::locator(state, &context.pin_digest)?;
    let trust_bytes = read_text(&pin.trust)?;
    if digest(trust_bytes.as_bytes()) != pin.trust_document_digest {
        return Err(refused("trust document differs from the signed run Pin"));
    }
    // Check signatures and scope at the authenticated challenge's issuance.
    // This trust is consumed only by reconciliation and never by advance.
    let (trust, _) = host.verify(&trust_bytes, false, challenge.issued_at_ms())?;
    let _slot = cluster_slot::Slot::open(state, store, context, host)?;
    let clock = binding.settlement_clock(host)?;
    reducer::execution::reconcile_revoked_subruns(
        store,
        context,
        &trust,
        revoked,
        binding.policy(),
        clock,
    )
    .map_err(refused)?;
    Err(refused(approval::Error::Trust(
        "unresolved or revoked requester or starter",
    )))
}

pub(super) fn resume(args: &Resume) -> i32 {
    let run = || {
        let state = State::locate(false)?;
        let mut store = state.store(false)?;
        let export = super::otlp::Export::observe(&mut store);
        let mut host = host::Host::load()?;
        let root = approval::admitted_root_id(&store, &args.run.run_id).map_err(refused)?;
        let bound_grant = match oneshot::load_run_grant_binding(&state, &root)? {
            Some((grant, readonly_ws)) => {
                crate::auth::verify_bound_grant_active(
                    &grant.grant_id,
                    &root,
                    &["*".to_owned()],
                    None,
                    crate::auth::GrantMode::ReadOnly,
                )
                .map_err(refused)?;
                host.attach_user_grant(grant.clone())?;
                host.readonly_workspace_override = readonly_ws;
                Some(grant)
            }
            None => None,
        };
        let allow_unsafe_resume = args.allow_unsafe_local_trust || bound_grant.is_some();
        reconcile_revoked(&state, &mut store, &root, &host)?;
        let clustered = cluster_slot::bound(&state, &root)?;
        let (context, mut pin) = load_run_pin(
            &state,
            &mut store,
            &args.run.run_id,
            &host,
            allow_unsafe_resume,
            !clustered,
        )?;
        if root == context.run_id {
            let slot = cluster_slot::Slot::open(&state, &mut store, &context, &host)?;
            if slot.is_some() {
                (_, pin) = load_run_pin(
                    &state,
                    &mut store,
                    &context.run_id,
                    &host,
                    allow_unsafe_resume,
                    true,
                )?;
            }
            let at = store.record_run_utc_upper(&root, now()?).map_err(refused)?;
            approval::check_run(&context, &pin.trust, &host.revoked_principals, at)
                .map_err(refused)?;
            let inputs = run_inputs(&state, &context)?;
            let adv = advance(
                &state,
                &mut store,
                &context,
                &pin,
                &inputs,
                &host,
                slot.as_ref(),
                None,
            );
            let status_doc = match adv {
                Ok(doc) => {
                    if let Some(grant) = &bound_grant {
                        let is_terminal = terminal(&store, &context)?.is_some();
                        oneshot::reconcile_bound_grant_for_run(
                            &state.store_path(),
                            grant,
                            &context.run_id,
                            is_terminal,
                        )?;
                    }
                    doc
                }
                Err(err) => {
                    oneshot::settle_ended_grant(&store, &state, &context, bound_grant.as_ref());
                    return Err(err);
                }
            };
            return status_doc.execution_result(args.run.json, &state, &store, export);
        }
        let (parent, mut parent_pin) = load_run_pin(
            &state,
            &mut store,
            &root,
            &host,
            allow_unsafe_resume,
            !clustered,
        )?;
        let slot = cluster_slot::Slot::open(&state, &mut store, &parent, &host)?;
        if slot.is_some() {
            (_, parent_pin) =
                load_run_pin(&state, &mut store, &root, &host, allow_unsafe_resume, true)?;
        }
        let at = store.record_run_utc_upper(&root, now()?).map_err(refused)?;
        approval::check_run(&parent, &parent_pin.trust, &host.revoked_principals, at)
            .map_err(refused)?;
        if terminal(&store, &context)?.is_none() {
            let inputs = run_inputs(&state, &parent)?;
            let adv = advance(
                &state,
                &mut store,
                &parent,
                &parent_pin,
                &inputs,
                &host,
                slot.as_ref(),
                None,
            );
            match adv {
                Ok(_) => {
                    if let Some(grant) = &bound_grant {
                        let is_terminal = terminal(&store, &parent)?.is_some();
                        oneshot::reconcile_bound_grant_for_run(
                            &state.store_path(),
                            grant,
                            &parent.run_id,
                            is_terminal,
                        )?;
                    }
                }
                Err(err) => {
                    oneshot::settle_ended_grant(&store, &state, &parent, bound_grant.as_ref());
                    return Err(err);
                }
            }
        }
        terminal(&store, &context)?
            .unwrap_or_else(|| Status::new(&context, "running"))
            .execution_result(args.run.json, &state, &store, export)
    };
    finish("resume", &args.run.run_id, args.run.json, run())
}

pub(super) fn status(args: &StatusArgs) -> i32 {
    observe_with(&args.run, "status", args.revise_state)
}

pub(super) fn observe(args: &RunId, verb: &str) -> i32 {
    observe_with(args, verb, false)
}

fn extract_trust_owners(trust_bytes: &str) -> Result<afl_ir::OwnerGroups> {
    let mut table: toml::Table = toml::from_str(trust_bytes).map_err(refused)?;
    if table.get("schema").and_then(toml::Value::as_str) == Some("afl/unsafe-local-trust@1") {
        let inner = table
            .get("trust")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| refused("invalid unsafe local trust document"))?;
        table = toml::from_str(inner).map_err(refused)?;
    }
    match table.remove("owners") {
        Some(value) => value.try_into().map_err(refused),
        None => Ok(afl_ir::OwnerGroups::new()),
    }
}

fn load_pinned_ir(state: &State, pin_digest: &str) -> Result<Option<afl_ir::Ir>> {
    let pin_path = state.object("pin", pin_digest)?;
    match fs::symlink_metadata(&pin_path) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(refused(err)),
    }
    let (pin, public) = LoadedPin::locator(state, pin_digest)?;
    if let Some(public) = public {
        let ir_bytes = state.verified_object("publication-ir", &public.ir_digest)?;
        let ir: afl_ir::Ir = serde_json::from_slice(&ir_bytes).map_err(refused)?;
        if ir.ir_digest != pin.ir_digest {
            return Err(refused("publication IR digest differs from the pin"));
        }
        return Ok(Some(ir));
    }
    let Ok(loaded) = package::load(&pin.source, LockMode::Pinned(&pin.closure_digest)) else {
        return Ok(None);
    };
    let Ok(trust_bytes) = read_text(&pin.trust) else {
        return Ok(None);
    };
    if digest(trust_bytes.as_bytes()) != pin.trust_document_digest {
        return Ok(None);
    }
    let Ok(owners) = extract_trust_owners(&trust_bytes) else {
        return Ok(None);
    };
    let Ok(program) = Program::compile_pinned(&loaded, &pin.source.to_string_lossy(), &owners)
    else {
        return Ok(None);
    };
    if program.ir().ir_digest != pin.ir_digest {
        return Ok(None);
    }
    Ok(Some(program.into_ir()))
}

struct ObservedStatus {
    context: RunContext,
    status: &'static str,
    active_frames: Vec<String>,
    pending_decisions: Vec<Value>,
    reason: Option<String>,
    outputs: Option<Value>,
    revise_states: Option<Vec<reducer::ReviseLoopState>>,
}

impl ObservedStatus {
    fn as_status(&self) -> Status<'_> {
        Status {
            schema: "afl/status@1",
            run_id: &self.context.run_id,
            workflow_id: &self.context.workflow,
            pin_digest: &self.context.pin_digest,
            status: self.status,
            active_frames: self.active_frames.clone(),
            pending_decisions: self.pending_decisions.clone(),
            reason: self.reason.clone(),
            outputs: self.outputs.clone(),
            revise_states: self.revise_states.clone(),
        }
    }
}

fn observe_in_store(
    state: &State,
    store: &Store,
    run_id: &str,
    revise_state: bool,
    on_snapshot: impl FnOnce(),
) -> Result<ObservedStatus> {
    store
        .with_read_transaction(run_id, |snapshot| {
            let context = approval::recorded_run(store, run_id).map_err(refused)?;
            let subrun_status =
                approval::recorded_subrun_status(store, &context.run_id).map_err(refused)?;
            let status_doc = match subrun_status {
                Some(RecordedSubrunStatus::Settled(child)) => {
                    Status::terminal(&context, settled_subrun_outcome(child)?)
                }
                Some(RecordedSubrunStatus::Unadmitted) => Status::new(&context, "running"),
                Some(RecordedSubrunStatus::Admitted) | None => {
                    if let Some(snapshot) = snapshot.as_ref() {
                        if let Some(terminal_cp) = snapshot
                            .checkpoints
                            .iter()
                            .find(|cp| cp.frame.as_str() == TERMINAL_FRAME)
                        {
                            Status::terminal(
                                &context,
                                decode_terminal(
                                    &terminal_cp.bytes,
                                    &snapshot.run_id,
                                    &snapshot.pin_digest,
                                )?,
                            )
                        } else if let Some(outcome) = observed_outcome(store, snapshot)?
                            && !decisions::replaced(store, &context)?
                        {
                            // A run that was replaced before it ended has no outcome of its own.
                            Status::terminal(&context, outcome)
                        } else {
                            decisions::observe(store, Some(snapshot), &context)?
                        }
                    } else {
                        decisions::observe(store, None, &context)?
                    }
                }
            };
            on_snapshot();
            let revise_states = if revise_state {
                let states = match snapshot.as_ref() {
                    Some(snapshot) => {
                        let pinned_ir = load_pinned_ir(state, &context.pin_digest)?;
                        reducer::inspect_revise_states_with_ir(
                            &snapshot.checkpoints,
                            pinned_ir.as_ref(),
                        )
                        .map_err(refused)?
                    }
                    None => Vec::new(),
                };
                Some(states)
            } else {
                None
            };
            let Status {
                status,
                active_frames,
                pending_decisions,
                reason,
                outputs,
                ..
            } = status_doc;
            Ok(ObservedStatus {
                context,
                status,
                active_frames,
                pending_decisions,
                reason,
                outputs,
                revise_states,
            })
        })
        .map_err(refused)?
}

fn observe_with(args: &RunId, verb: &str, revise_state: bool) -> i32 {
    let run = || {
        let state = State::locate(false)?;
        let store = state.store_readonly()?;
        let observed = observe_in_store(&state, &store, &args.run_id, revise_state, || {})?;
        observed.as_status().emit(args.json)
    };
    finish(verb, &args.run_id, args.json, run())
}

pub(super) fn decide(args: &Decide) -> i32 {
    finish(
        "decide",
        &args.run.run_id,
        args.run.json,
        decisions::run(args),
    )
}

pub(super) fn restart(args: &Restart) -> i32 {
    restart::run(args)
}

pub(super) fn artifact(command: &ArtifactCommand) -> i32 {
    match command {
        ArtifactCommand::List(args) => finish(
            "artifact list",
            &args.run_id,
            args.json,
            artifact_list(args),
        ),
        ArtifactCommand::Export(args) => finish(
            "artifact export",
            &args.run_id,
            args.json,
            artifact_export(args),
        ),
    }
}

fn collect_artifact_refs(
    value: &Value,
    source_prefix: &str,
    found: &mut BTreeMap<String, Vec<String>>,
) {
    match value {
        Value::String(raw) if raw.starts_with("artifact:") => {
            if ArtifactRef::parse(raw).is_some() {
                let sources = found.entry(raw.clone()).or_default();
                if !sources.iter().any(|existing| existing == source_prefix) {
                    sources.push(source_prefix.to_owned());
                }
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                collect_artifact_refs(item, &format!("{source_prefix}[{idx}]"), found);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields {
                let path = if source_prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{source_prefix}.{key}")
                };
                collect_artifact_refs(item, &path, found);
            }
        }
        _ => {}
    }
}

#[derive(Serialize)]
struct ArtifactEntry {
    artifact_ref: String,
    digest: String,
    media_type: String,
    size: u64,
    exportable: bool,
    sources: Vec<String>,
}

fn sanitize_artifact_store_error(action: &str, error: afl_engine::storage::Error) -> Failure {
    match error {
        afl_engine::storage::Error::Sqlite(sqlite_err) => match sqlite_err.sqlite_error_code() {
            Some(code) => refused(format!("{action} ({code:?})")),
            None => refused(action),
        },
        afl_engine::storage::Error::Io(io_err) => refused(format!("{action} ({})", io_err.kind())),
        other => refused(other),
    }
}

fn sanitize_artifact_approval_error(action: &str, error: approval::Error) -> Failure {
    match error {
        approval::Error::Store(store_err) => sanitize_artifact_store_error(action, store_err),
        other => refused(other),
    }
}

fn open_artifact_store(state: &State) -> Result<Store> {
    Store::open(state.store_path())
        .map_err(|error| sanitize_artifact_store_error("cannot open AFL run Store", error))
}

fn recorded_run_artifact_refs(
    store: &Store,
    context: &RunContext,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(status) = terminal(store, context)?
        && let Some(outputs) = &status.outputs
    {
        collect_artifact_refs(outputs, "outputs", &mut found);
    }
    for effect in store
        .list_run_effects(&context.run_id)
        .map_err(|error| sanitize_artifact_store_error("cannot read AFL run Store", error))?
    {
        if let afl_engine::storage::EffectState::Completed(result_bytes) = effect.state
            && let Ok(result_value) = serde_json::from_slice::<Value>(&result_bytes)
        {
            collect_artifact_refs(
                &result_value,
                &format!("effect:{}", effect.request.frame.as_str()),
                &mut found,
            );
        }
    }
    Ok(found)
}

fn artifact_list(args: &RunId) -> Result<()> {
    let state = State::locate(false)?;
    let store = open_artifact_store(&state)?;
    let context = approval::recorded_run(&store, &args.run_id)
        .map_err(|error| sanitize_artifact_approval_error("cannot read AFL run Store", error))?;
    let found = recorded_run_artifact_refs(&store, &context)?;
    let artifacts = local_git::LocalArtifacts {
        state: &state,
        run: &context.run_id,
    };
    let mut entries = Vec::with_capacity(found.len());
    for (raw, sources) in found {
        if let Some(parsed) = ArtifactRef::parse(&raw) {
            let exportable = match artifacts.lookup_run_artifact(&parsed)? {
                local_git::RunArtifactLookup::Present(_) => true,
                local_git::RunArtifactLookup::Absent
                | local_git::RunArtifactLookup::UnsupportedMedia => false,
            };
            entries.push(ArtifactEntry {
                artifact_ref: raw.clone(),
                digest: parsed.digest.to_owned(),
                media_type: parsed.media_type.to_owned(),
                size: parsed.size,
                exportable,
                sources,
            });
        }
    }
    let doc = json!({
        "schema": "afl/artifact-list@1",
        "run_id": context.run_id,
        "artifacts": entries,
    });
    let mut text_lines = vec![format!(
        "{} ({} artifacts)",
        crate::terminal_text(&context.run_id),
        entries.len()
    )];
    for entry in &entries {
        let sources = entry
            .sources
            .iter()
            .map(|source| crate::terminal_text(source))
            .collect::<Vec<_>>()
            .join(", ");
        text_lines.push(format!(
            "  {} [{}] ({})",
            crate::terminal_text(&entry.artifact_ref),
            if entry.exportable {
                "exportable"
            } else {
                "external"
            },
            sources
        ));
    }
    emit(args.json, &doc, &text_lines.join("\n"))
}

#[cfg(target_os = "macos")]
fn macos_root_system_alias(root: &impl std::os::fd::AsFd, name: &std::ffi::OsStr) -> Result<bool> {
    use rustix::fs::{AtFlags, FileType, statat};
    use std::ffi::OsStr;

    let target = match name.as_encoded_bytes() {
        b"tmp" => "/private/tmp",
        b"var" => "/private/var",
        _ => return Ok(false),
    };
    let stat = statat(root, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| refused(io::Error::from(err)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Symlink {
        return Ok(false);
    }
    let spelling =
        nix::fcntl::readlinkat(root, name).map_err(|err| refused(io::Error::from(err)))?;
    if stat.st_uid != 0
        || (spelling.as_os_str() != OsStr::new(target)
            && spelling.as_os_str() != OsStr::new(&target[1..]))
    {
        return Err(refused(format!(
            "refusing to write exported artifact through symlink '/{}'",
            name.to_string_lossy()
        )));
    }
    Ok(true)
}

fn open_export_parent_dir(destination: &Path) -> Result<(fs::File, std::ffi::OsString)> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, open, openat, statat};
    use std::path::Component;

    let raw_bytes = destination.as_os_str().as_encoded_bytes();
    if raw_bytes.is_empty() || raw_bytes.last() == Some(&b'/') {
        return Err(refused(format!(
            "export destination '{}' must name a regular file, not a directory",
            destination.display()
        )));
    }
    let mut components = destination.components();
    let file_name = match components.next_back() {
        Some(Component::Normal(name)) if !name.is_empty() => name.to_os_string(),
        _ => {
            return Err(refused(format!(
                "export destination '{}' must name a regular file",
                destination.display()
            )));
        }
    };
    // A trailing dot (e.g. `dir/.`) requests a directory even though `components()` strips `.`.
    if raw_bytes.rsplit(|byte| *byte == b'/').next() != Some(file_name.as_encoded_bytes()) {
        return Err(refused(format!(
            "export destination '{}' must name a regular file, not a directory",
            destination.display()
        )));
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let is_absolute = destination.is_absolute();
    let mut dir = if is_absolute {
        open("/", dir_flags, Mode::empty()).map_err(|err| refused(io::Error::from(err)))?
    } else {
        open(".", dir_flags, Mode::empty()).map_err(|err| refused(io::Error::from(err)))?
    };
    #[cfg(target_os = "macos")]
    let mut at_root = is_absolute;
    for component in components {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                dir = openat(&dir, "..", dir_flags, Mode::empty())
                    .map_err(|err| refused(io::Error::from(err)))?;
                #[cfg(target_os = "macos")]
                {
                    at_root = false;
                }
            }
            Component::Normal(part) => {
                #[cfg(target_os = "macos")]
                if at_root && macos_root_system_alias(&dir, part)? {
                    dir = openat(&dir, "private", dir_flags, Mode::empty())
                        .map_err(|err| refused(io::Error::from(err)))?;
                    dir = openat(&dir, part, dir_flags, Mode::empty())
                        .map_err(|err| refused(io::Error::from(err)))?;
                    at_root = false;
                    continue;
                }
                #[cfg(target_os = "macos")]
                {
                    at_root = false;
                }
                dir = match openat(&dir, part, dir_flags, Mode::empty()) {
                    Ok(next) => next,
                    Err(err) if err == rustix::io::Errno::LOOP => {
                        return Err(refused(format!(
                            "refusing to write exported artifact through symlink in destination '{}'",
                            destination.display()
                        )));
                    }
                    Err(err) if err == rustix::io::Errno::NOTDIR => {
                        if statat(&dir, part, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                            FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                        }) {
                            return Err(refused(format!(
                                "refusing to write exported artifact through symlink in destination '{}'",
                                destination.display()
                            )));
                        }
                        return Err(refused(io::Error::from(err)));
                    }
                    Err(err) => return Err(refused(io::Error::from(err))),
                };
            }
            Component::Prefix(_) => {
                return Err(refused(format!(
                    "unsupported export destination '{}'",
                    destination.display()
                )));
            }
        }
    }
    Ok((fs::File::from(dir), file_name))
}

fn check_export_target_at(
    parent_dir: &fs::File,
    file_name: &std::ffi::OsStr,
    destination: &Path,
    force: bool,
) -> Result<()> {
    use rustix::fs::{AtFlags, FileType, statat};

    match statat(parent_dir, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(err) if err == rustix::io::Errno::NOENT => Ok(()),
        Err(err) => Err(refused(io::Error::from(err))),
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => Err(refused(format!(
                "refusing to write exported artifact through symlink '{}'",
                destination.display()
            ))),
            FileType::Directory => Err(refused(format!(
                "export destination '{}' is a directory",
                destination.display()
            ))),
            FileType::RegularFile => {
                if force {
                    Ok(())
                } else {
                    Err(refused(format!(
                        "export destination '{}' already exists (pass --force to overwrite)",
                        destination.display()
                    )))
                }
            }
            _ => Err(refused(format!(
                "refusing to replace non-regular export destination '{}'",
                destination.display()
            ))),
        },
    }
}

struct StagedExport<'a> {
    parent_dir: &'a fs::File,
    name: std::ffi::OsString,
    armed: bool,
}

impl Drop for StagedExport<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = rustix::fs::unlinkat(self.parent_dir, &self.name, rustix::fs::AtFlags::empty());
        }
    }
}

fn create_staged_export<'a>(parent_dir: &'a fs::File) -> Result<(fs::File, StagedExport<'a>)> {
    use rustix::fs::{Mode, OFlags, openat};

    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    for _ in 0..32 {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(refused)?;
        let name = std::ffi::OsString::from(format!(
            ".af-export-{}.tmp",
            af_contracts::hex::encode(&random)
        ));
        match openat(parent_dir, &name, flags, mode) {
            Ok(fd) => {
                return Ok((
                    fs::File::from(fd),
                    StagedExport {
                        parent_dir,
                        name,
                        armed: true,
                    },
                ));
            }
            Err(err) if err == rustix::io::Errno::EXIST => continue,
            Err(err) => return Err(refused(io::Error::from(err))),
        }
    }
    Err(refused(
        "failed to allocate unique staging file for artifact export",
    ))
}

fn write_exported_artifact(destination: &Path, bytes: &[u8], force: bool) -> Result<()> {
    use rustix::fs::{AtFlags, RenameFlags, linkat, renameat, renameat_with, unlinkat};

    let (parent_dir, file_name) = open_export_parent_dir(destination)?;
    check_export_target_at(&parent_dir, &file_name, destination, force)?;
    let (mut staged_file, mut staged_guard) = create_staged_export(&parent_dir)?;
    staged_file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(refused)?;
    staged_file.write_all(bytes).map_err(refused)?;
    staged_file.sync_all().map_err(refused)?;
    drop(staged_file);

    if force {
        // Re-check the destination via the held directory descriptor immediately before rename
        // so non-regular targets (symlink, directory, FIFO, Unix socket, device) are never replaced.
        check_export_target_at(&parent_dir, &file_name, destination, true)?;
        renameat(&parent_dir, &staged_guard.name, &parent_dir, &file_name)
            .map_err(|err| refused(io::Error::from(err)))?;
        staged_guard.armed = false;
    } else {
        match renameat_with(
            &parent_dir,
            &staged_guard.name,
            &parent_dir,
            &file_name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {
                staged_guard.armed = false;
            }
            Err(err) if err == rustix::io::Errno::EXIST => {
                return Err(refused(format!(
                    "export destination '{}' already exists (pass --force to overwrite)",
                    destination.display()
                )));
            }
            Err(err)
                if err == rustix::io::Errno::NOSYS
                    || err == rustix::io::Errno::NOTSUP
                    || err == rustix::io::Errno::OPNOTSUPP
                    || err == rustix::io::Errno::INVAL =>
            {
                match linkat(
                    &parent_dir,
                    &staged_guard.name,
                    &parent_dir,
                    &file_name,
                    AtFlags::empty(),
                ) {
                    Ok(()) => {
                        unlinkat(&parent_dir, &staged_guard.name, AtFlags::empty())
                            .map_err(|e| refused(io::Error::from(e)))?;
                        staged_guard.armed = false;
                    }
                    Err(link_err) if link_err == rustix::io::Errno::EXIST => {
                        return Err(refused(format!(
                            "export destination '{}' already exists (pass --force to overwrite)",
                            destination.display()
                        )));
                    }
                    Err(link_err) => return Err(refused(io::Error::from(link_err))),
                }
            }
            Err(err) => return Err(refused(io::Error::from(err))),
        }
    }
    parent_dir.sync_all().map_err(refused)?;
    Ok(())
}

fn artifact_export(args: &ArtifactExportArgs) -> Result<()> {
    let parsed = ArtifactRef::parse(&args.artifact_ref).ok_or_else(|| {
        invalid(format!(
            "invalid ArtifactRef '{}' (expected artifact:sha256:<hex>@<media_type>:<size>)",
            args.artifact_ref
        ))
    })?;
    let to_stdout = args
        .out
        .as_deref()
        .is_none_or(|path| path == Path::new("-"));
    if to_stdout && args.json {
        return Err(invalid(
            "--json requires --out <path> so JSON metadata does not mix with raw artifact bytes",
        ));
    }
    let state = State::locate(false)?;
    let store = open_artifact_store(&state)?;
    let context = approval::recorded_run(&store, &args.run_id)
        .map_err(|error| sanitize_artifact_approval_error("cannot read AFL run Store", error))?;
    let recorded = recorded_run_artifact_refs(&store, &context)?;
    if !recorded.contains_key(&args.artifact_ref) {
        return Err(refused(format!(
            "sealed artifact '{}' is not recorded in run '{}'",
            args.artifact_ref, context.run_id
        )));
    }
    let artifacts = local_git::LocalArtifacts {
        state: &state,
        run: &context.run_id,
    };
    let bytes = artifacts.resolve_run_artifact(&parsed)?;
    if to_stdout {
        let mut stdout = io::stdout().lock();
        stdout.write_all(&bytes).map_err(refused)?;
        stdout.flush().map_err(refused)?;
        return Ok(());
    }
    let destination = args.out.as_deref().expect("checked non-stdout");
    write_exported_artifact(destination, &bytes, args.force)?;
    let doc = json!({
        "schema": "afl/artifact-export@1",
        "run_id": context.run_id,
        "artifact_ref": args.artifact_ref,
        "digest": parsed.digest,
        "media_type": parsed.media_type,
        "size": parsed.size,
        "output": destination,
    });
    emit(
        args.json,
        &doc,
        &format!(
            "Exported {} ({} bytes) to {}",
            parsed.digest,
            parsed.size,
            crate::terminal_text(&destination.to_string_lossy())
        ),
    )
}

#[derive(Serialize)]
struct DoctorCheck {
    name: String,
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

fn check_store_ancestor_dir(
    path: &Path,
    meta: &fs::Metadata,
    euid: u32,
) -> std::result::Result<(), (String, String)> {
    if meta.file_type().is_symlink() {
        return Err((
            format!(
                "ancestor '{}' is a symlink; AFL Store refuses symlinked ancestors",
                path.display()
            ),
            format!(
                "use the canonical physical path instead of '{}'",
                path.display()
            ),
        ));
    }
    if !meta.is_dir() {
        return Err((
            format!("ancestor '{}' is not a directory", path.display()),
            format!(
                "remove the non-directory at '{}' or point --state-dir / XDG_STATE_HOME at a private 0700 directory",
                path.display()
            ),
        ));
    }
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    let trusted_owner = uid == 0 || uid == euid;
    let shared_writes = mode & 0o022 != 0;
    let sticky = mode & 0o1000 != 0;
    if !trusted_owner {
        return Err((
            format!(
                "ancestor '{}' is owned by uid {uid} (expected uid 0 or {euid}) with mode {mode:04o}",
                path.display()
            ),
            format!("move XDG_STATE_HOME under a directory owned by uid {euid}"),
        ));
    }
    if shared_writes && !sticky {
        return Err((
            format!(
                "ancestor directory '{}' is owned by uid {uid} with mode {mode:04o} (group/world writable; causes Store Error::NotPrivate)",
                path.display()
            ),
            format!(
                "run `chmod 0700 '{}'` or place XDG_STATE_HOME under a 0700 directory",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_macos_store_alias(name: &std::ffi::OsStr) -> std::result::Result<bool, (String, String)> {
    let expected = match name.as_encoded_bytes() {
        b"tmp" => "/private/tmp",
        b"var" => "/private/var",
        _ => return Ok(false),
    };
    let alias_path = Path::new("/").join(name);
    let meta = fs::symlink_metadata(&alias_path).map_err(|err| {
        (
            format!("cannot inspect '{}': {err}", alias_path.display()),
            format!("use the canonical physical path under '{expected}'"),
        )
    })?;
    if !meta.file_type().is_symlink() {
        return Ok(false);
    }
    let target = fs::read_link(&alias_path).map_err(|err| {
        (
            format!("cannot read macOS alias '{}': {err}", alias_path.display()),
            format!("use the canonical physical path under '{expected}'"),
        )
    })?;
    let target_ok = target == Path::new(expected) || target == Path::new(&expected[1..]);
    if meta.uid() != 0 || !target_ok {
        return Err((
            format!(
                "macOS Store path alias '{}' has uid {} and target '{}' (expected uid 0 -> '{}')",
                alias_path.display(),
                meta.uid(),
                target.display(),
                expected
            ),
            format!("use the canonical physical path under '{expected}'"),
        ));
    }
    Ok(true)
}

fn check_store_ancestors(store_dir: &Path) -> std::result::Result<String, (String, String)> {
    let absolute = std::path::absolute(store_dir).map_err(|err| {
        (
            format!("cannot resolve '{}': {err}", store_dir.display()),
            "provide an accessible absolute state directory".to_owned(),
        )
    })?;
    let euid = nix::unistd::geteuid().as_raw();
    let mut current = PathBuf::from("/");
    let root_meta = fs::symlink_metadata(&current).map_err(|err| {
        (
            format!("cannot inspect '{}': {err}", current.display()),
            "verify filesystem root permissions".to_owned(),
        )
    })?;
    let components: Vec<std::path::Component<'_>> = absolute.components().skip(1).collect();
    if components.is_empty() {
        check_afl_state_dir_metadata(&current, &root_meta, euid)?;
        return Ok(format!(
            "Store path '{}' satisfies private ownership and permissions",
            absolute.display()
        ));
    }
    check_store_ancestor_dir(&current, &root_meta, euid)?;

    #[cfg(target_os = "macos")]
    let mut at_root = true;

    for (index, component) in components.iter().enumerate() {
        let is_final = index + 1 == components.len();
        #[cfg(target_os = "macos")]
        {
            if at_root {
                if let std::path::Component::Normal(name) = component
                    && verify_macos_store_alias(name)?
                {
                    current.push("private");
                    let private_meta = fs::symlink_metadata(&current).map_err(|err| {
                        (
                            format!("cannot inspect '{}': {err}", current.display()),
                            format!(
                                "create a private 0700 directory at '{}'",
                                absolute.display()
                            ),
                        )
                    })?;
                    check_store_ancestor_dir(&current, &private_meta, euid)?;
                }
                at_root = false;
            }
        }
        current.push(component.as_os_str());
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let remaining_normal = components[index + 1..]
                    .iter()
                    .all(|c| matches!(c, std::path::Component::Normal(_)));
                if !remaining_normal {
                    return Err((
                        format!(
                            "Store path '{}' contains a non-normal component after absent ancestor '{}'",
                            absolute.display(),
                            current.display()
                        ),
                        "use a clean canonical state directory path without '..'".to_owned(),
                    ));
                }
                return Ok(format!(
                    "Store path '{}' does not exist yet (first absent component '{}'); all existing ancestors satisfy private ownership and permissions",
                    absolute.display(),
                    current.display()
                ));
            }
            Err(err) => {
                return Err((
                    format!("cannot inspect '{}': {err}", current.display()),
                    format!(
                        "create a private 0700 directory at '{}'",
                        absolute.display()
                    ),
                ));
            }
        };
        if is_final {
            check_afl_state_dir_metadata(&current, &meta, euid)?;
        } else {
            check_store_ancestor_dir(&current, &meta, euid)?;
        }
    }
    Ok(format!(
        "Store path '{}' and all ancestors satisfy private ownership and permissions",
        absolute.display()
    ))
}

pub(super) fn doctor(args: &DoctorArgs) -> i32 {
    let run = || -> Result<(bool, bool)> {
        let mut checks = Vec::new();
        let mut has_error = false;
        let mut has_warn = false;
        let euid = nix::unistd::geteuid().as_raw();

        // 1. Private Store & ancestor permissions.
        let state_dir = match &args.state_dir {
            Some(dir) => Ok(dir.clone()),
            None => crate::xdg_state_root().map(|root| root.join("afl")),
        };
        match state_dir {
            Ok(dir) => match check_store_ancestors(&dir) {
                Ok(detail) => checks.push(DoctorCheck {
                    name: "store.permissions".into(),
                    status: "ok",
                    detail,
                    hint: None,
                }),
                Err((detail, hint)) => {
                    has_error = true;
                    checks.push(DoctorCheck {
                        name: "store.permissions".into(),
                        status: "error",
                        detail,
                        hint: Some(hint),
                    });
                }
            },
            Err(err) => {
                has_error = true;
                checks.push(DoctorCheck {
                    name: "store.permissions".into(),
                    status: "error",
                    detail: format!("cannot resolve AFL state directory: {err}"),
                    hint: Some("set XDG_STATE_HOME or HOME to a private 0700 directory".into()),
                });
            }
        }

        // 2. Host admission & system profiles.
        match host::Host::load() {
            Ok(host) => {
                let profile_count = host.system_profiles.len();
                if host.admission_loaded() {
                    let mut missing = Vec::new();
                    if !host.has_trust_anchor() {
                        missing.push("trust anchor ([anchor])".to_owned());
                    }
                    if !host.has_actor_for_euid(euid) {
                        missing.push(format!("principal mapping for uid {euid} ([actors])"));
                    }
                    if missing.is_empty() {
                        checks.push(DoctorCheck {
                            name: "host.admission".into(),
                            status: "ok",
                            detail: format!(
                                "loaded host admission (configured signed admission: trust anchor and principal for uid {euid} present; {profile_count} system provider profile(s))"
                            ),
                            hint: None,
                        });
                    } else {
                        has_warn = true;
                        checks.push(DoctorCheck {
                            name: "host.admission".into(),
                            status: "warn",
                            detail: format!(
                                "loaded host admission, but signed runs are not ready (missing: {}; {profile_count} system provider profile(s))",
                                missing.join(", ")
                            ),
                            hint: Some(
                                "add the missing signed-run prerequisite(s) to /etc/af/host-admission.toml, or use grant-bound local `af lang run`"
                                    .into(),
                            ),
                        });
                    }
                } else if profile_count > 0 {
                    has_warn = true;
                    checks.push(DoctorCheck {
                        name: "host.admission".into(),
                        status: "warn",
                        detail: format!(
                            "host admission file is absent (profile-only operation with {profile_count} system provider profile(s); signed runs unavailable without trust anchor and principal for uid {euid})"
                        ),
                        hint: Some(
                            "create root-owned /etc/af/host-admission.toml with [anchor] and [actors] for signed runs, or continue with grant-bound local `af lang run`"
                                .into(),
                        ),
                    });
                } else {
                    has_warn = true;
                    checks.push(DoctorCheck {
                        name: "host.admission".into(),
                        status: "warn",
                        detail: format!(
                            "host admission file is absent (0 system provider profile(s); signed runs unavailable without trust anchor and principal for uid {euid}; grant-only local runs require enrolled user provider profiles and an active grant)"
                        ),
                        hint: Some(
                            "create root-owned /etc/af/host-admission.toml for signed runs, or enroll a local provider profile (`af worker enroll-provider`) and authorize a grant (`af auth grant`)"
                                .into(),
                        ),
                    });
                }

                // 3. Admitted local_repositories canonicality & ownership vs isolated Git (`GIT_CONFIG_GLOBAL=/dev/null`).
                if let Some(exec) = &host.execution {
                    for (slug, repo_cfg) in exec.local_repositories() {
                        let check_name = format!("local_repository.{slug}");
                        match local_git::check_repository_preflight(
                            repo_cfg.repository(),
                            repo_cfg.git(),
                            euid,
                        ) {
                            Ok(detail) => checks.push(DoctorCheck {
                                name: check_name,
                                status: "ok",
                                detail,
                                hint: None,
                            }),
                            Err((detail, hint)) => {
                                has_error = true;
                                checks.push(DoctorCheck {
                                    name: check_name,
                                    status: "error",
                                    detail,
                                    hint: Some(hint),
                                });
                            }
                        }

                        if let Some(patch_dir) = repo_cfg.patch_directory() {
                            let patch_check = format!("local_repository.{slug}.patch_directory");
                            match local_git::check_patch_directory(patch_dir, true) {
                                Ok(()) => checks.push(DoctorCheck {
                                    name: patch_check,
                                    status: "ok",
                                    detail: format!(
                                        "patch directory '{}' is canonical and satisfies root-controlled directory checks",
                                        patch_dir.display()
                                    ),
                                    hint: None,
                                }),
                                Err(err) => {
                                    has_error = true;
                                    checks.push(DoctorCheck {
                                        name: patch_check,
                                        status: "error",
                                        detail: err.message,
                                        hint: Some(format!(
                                            "ensure '{}' is canonical and that it and all ancestors are root-owned and not group/world writable",
                                            patch_dir.display()
                                        )),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                has_error = true;
                checks.push(DoctorCheck {
                    name: "host.admission".into(),
                    status: "error",
                    detail: err.message,
                    hint: Some(
                        "verify /etc/af/host-admission.toml and /etc/af/providers.d/*.toml ownership (root:root, non-group-writable) and TOML syntax"
                            .into(),
                    ),
                });
            }
        }

        let doc = json!({
            "schema": "afl/doctor@1",
            "ok": !has_error,
            "checks": checks,
        });
        let mut lines = Vec::with_capacity(checks.len() + 1);
        let summary = if has_error {
            "issues found"
        } else if has_warn {
            "ok (with warnings)"
        } else {
            "ok"
        };
        lines.push(format!("AFL doctor: {summary}"));
        for check in &checks {
            lines.push(format!(
                "  [{}] {}: {}",
                check.status,
                check.name,
                crate::terminal_text(&check.detail)
            ));
            if let Some(hint) = &check.hint {
                lines.push(format!("       hint: {}", crate::terminal_text(hint)));
            }
        }
        emit(args.json, &doc, &lines.join("\n"))?;
        Ok((has_error, has_warn))
    };
    match run() {
        Ok((false, _)) => 0,
        Ok((true, _)) => 1,
        Err(error) => finish("doctor", "host", args.json, Err(error)),
    }
}

#[cfg(test)]
mod start_error_tests {
    use super::{
        LoadedPin, LockMode, State, TerminalOutcome, digest, fs, invalid, package, refused,
        terminal_reducer_error,
    };
    use afl_engine::reducer::Error;

    #[test]
    fn state_io_failures_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("state");
        fs::write(&parent, b"not a directory").unwrap();
        let path = parent.join("afl");
        for create in [false, true] {
            assert!(matches!(
                State::open(path.clone(), create),
                Err(error) if error.unavailable
            ));
        }

        let bytes = b"pin";
        let id = digest(bytes);
        assert!(
            State(path.clone())
                .put("pin", &id, bytes)
                .unwrap_err()
                .unavailable
        );
        fs::remove_file(&parent).unwrap();
        let state = State::open(path, true).unwrap();
        state.put("pin", &id, bytes).unwrap();
        state.put("pin", &id, bytes).unwrap();
    }

    #[test]
    fn pin_reopen_distinguishes_package_io_from_bad_content() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fixture.afl");
        let artifact = dir.path().join("packages/fixture/1/payload");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(
            &source,
            "afl 1\nimport \"@ext/fixture@1\" as ext\nworkflow fixture { outputs { done: true } }\n",
        )
        .unwrap();
        fs::write(
            artifact.with_file_name("afl-package.toml"),
            format!(
                "schema = 'afl-package/1'\npackage = '@ext/fixture@1'\n[[artifacts]]\npath = 'payload'\ndigest = '{}'\n",
                digest(b"payload")
            ),
        )
        .unwrap();
        fs::write(&artifact, b"payload").unwrap();
        let loaded = package::load(&source, LockMode::Generate).unwrap();
        let expected = loaded.closure_digest();
        let lock = dir.path().join("afl.lock");
        let fail = || {
            let unused = dir.path().join("unused");
            let Err(error) = LoadedPin::load(
                source.clone(),
                unused.clone(),
                unused,
                None,
                Some(expected),
                |_| panic!("trust verification preceded package verification"),
            ) else {
                panic!("expected the package load to fail");
            };
            error
        };

        let missing_lock = fail();
        assert!(
            missing_lock.unavailable && missing_lock.message.starts_with("cannot read afl.lock:")
        );
        fs::write(&lock, loaded.lock_bytes()).unwrap();
        fs::remove_file(&artifact).unwrap();
        let missing_artifact = fail();
        assert!(
            missing_artifact.unavailable
                && missing_artifact
                    .message
                    .starts_with("cannot read artifact ")
        );
        fs::write(&artifact, b"different").unwrap();
        let mismatch = fail();
        assert!(!mismatch.unavailable && mismatch.message.starts_with("artifact digest mismatch"));
    }

    #[test]
    fn a_refusal_after_start_admission_names_the_recorded_run() {
        let refusal = refused("AFL decision expired").for_run("run-fixture");
        assert_eq!(refusal.exit, 3);
        assert_eq!(refusal.message, "AFL run run-fixture: AFL decision expired");

        let failure = invalid("invalid output").for_run("run-fixture");
        assert_eq!(failure.exit, 1);
        assert_eq!(failure.message, "invalid output");
    }

    #[test]
    fn invalid_checkpoints_are_refused_and_unsettled_obligations_are_terminal() {
        for detail in ["checkpoint schema", "checkpoint object encoding"] {
            let error = Error::Invalid(detail);
            let message = error.to_string();
            let Err(failure) = terminal_reducer_error(error) else {
                panic!("expected a refusal for {detail}");
            };
            assert_eq!(failure.exit, 3);
            assert_eq!(failure.message, message);
        }
        assert!(matches!(
            terminal_reducer_error(Error::ObligationUnsettled("finish".into())),
            Ok(TerminalOutcome::Failed { reason }) if reason.contains("finish")
        ));
    }
}
