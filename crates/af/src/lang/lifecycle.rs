use std::{
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt},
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
use afl_ir::package::{self, LockMode};
use clap::{ArgGroup, Args};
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
pub(crate) mod provider_profiles;
mod publication;
mod readonly_connectors;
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
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(refused("AFL state must be a private user-owned directory"));
        }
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

fn terminal<'a>(store: &Store, context: &'a RunContext) -> Result<Option<Status<'a>>> {
    let child = match approval::recorded_subrun_status(store, &context.run_id).map_err(refused)? {
        Some(RecordedSubrunStatus::Unadmitted) => return Ok(None),
        Some(RecordedSubrunStatus::Settled(child)) => Some(child),
        Some(RecordedSubrunStatus::Admitted) | None => None,
    };
    if let Some(child) = child {
        let reason = child.output_summary;
        let terminal = match child.status.as_str() {
            "succeeded" => {
                let outputs: Value = serde_json::from_str(&reason).map_err(refused)?;
                if digest(&af_contracts::canonical_json::canonicalize(&outputs).map_err(refused)?)
                    != child.outputs_digest
                {
                    return Err(refused("invalid subrun output binding"));
                }
                TerminalOutcome::Succeeded { outputs }
            }
            "cancelled" => TerminalOutcome::Cancelled { reason },
            "failed" => TerminalOutcome::Failed { reason },
            _ => return Err(refused("invalid subrun status")),
        };
        return Ok(Some(Status::terminal(context, terminal)));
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
                        let is_terminal = matches!(
                            doc.status,
                            "succeeded" | "failed" | "cancelled" | "escalated"
                        );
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
                    if let Some(grant) = &bound_grant {
                        let is_terminal = store
                            .inspect_run(&context.run_id)
                            .ok()
                            .flatten()
                            .and_then(|snapshot| observed_outcome(&store, &snapshot).ok().flatten())
                            .is_some();
                        if is_terminal {
                            oneshot::reconcile_bound_grant_for_run(
                                &state.store_path(),
                                grant,
                                &context.run_id,
                                true,
                            )?;
                        }
                    }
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
                Ok(doc) => {
                    if let Some(grant) = &bound_grant {
                        let is_terminal = matches!(
                            doc.status,
                            "succeeded" | "failed" | "cancelled" | "escalated"
                        );
                        oneshot::reconcile_bound_grant_for_run(
                            &state.store_path(),
                            grant,
                            &parent.run_id,
                            is_terminal,
                        )?;
                    }
                }
                Err(err) => {
                    if let Some(grant) = &bound_grant {
                        let is_terminal = store
                            .inspect_run(&parent.run_id)
                            .ok()
                            .flatten()
                            .and_then(|snapshot| observed_outcome(&store, &snapshot).ok().flatten())
                            .is_some();
                        if is_terminal {
                            oneshot::reconcile_bound_grant_for_run(
                                &state.store_path(),
                                grant,
                                &parent.run_id,
                                true,
                            )?;
                        }
                    }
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

pub(super) fn observe(args: &RunId, verb: &str) -> i32 {
    let run = || {
        let store = State::locate(false)?.store(false)?;
        let context = approval::recorded_run(&store, &args.run_id).map_err(refused)?;
        let status = if let Some(status) = terminal(&store, &context)? {
            status
        } else {
            store
                .inspect_run_with(&context.run_id, |snapshot| {
                    // A run that was replaced before it ended has no outcome of its own.
                    match observed_outcome(&store, &snapshot)? {
                        Some(outcome) if !decisions::replaced(&store, &context)? => {
                            Ok(Status::terminal(&context, outcome))
                        }
                        _ => decisions::observe(&store, Some(&snapshot), &context),
                    }
                })
                .map_err(refused)?
                .unwrap_or_else(|| decisions::observe(&store, None, &context))?
        };
        status.emit(args.json)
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
