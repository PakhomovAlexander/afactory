//! Offline AFL commands. Dispatch before self-management and storage setup.

use std::{io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf};

use afl_ir::{
    package::{self, LoadError, LoadedSource, LockMode},
    trust::VerifiedTrust,
};
use clap::{Args, Subcommand, ValueEnum};

mod compiled;
mod config;
mod github;
mod guide;
mod lifecycle;
pub(crate) use lifecycle::oneshot::RunArgs;
pub(crate) use lifecycle::provider_profiles;
pub(crate) use lifecycle::{admit_afl_state_dir, inference_harness, journal_worker_main};
mod otlp;
mod run_report;
mod scaffold;
mod simulation;
mod tools;
mod trust;
mod watch;
mod worker;

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create the offline AFL quickstart
    Init(InitArgs),
    /// Resolve reproducible AFL package locks
    Pkg {
        #[command(subcommand)]
        command: PackageCommand,
    },
    /// Verify AFL source or compiled identity IR offline, like check
    Validate(ValidateArgs),
    /// Verify AFL source or compiled identity IR offline
    Check(SourceArgs),
    /// Verify offline and print identity IR with its source map as JSON
    Compile(SourceArgs),
    /// Run AFL simulation suites offline
    Test(simulation::TestArgs),
    /// Inspect offline agent tool authority
    Tools {
        #[command(subcommand)]
        command: tools::Command,
    },
    /// Verify source and run its neighboring simulation suite
    Dev {
        /// AFL source file with a neighboring .afl.sim.json suite
        file: PathBuf,
        /// Print diagnostics or the simulation report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Explain an AFL diagnostic
    Explain {
        /// AFL diagnostic code, such as E0506
        code: String,
        /// Print the diagnostic explanation as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show the AFL catalog or a language construct
    Help {
        /// Language construct to explain; omit to list the AFL catalog
        construct: Option<String>,
        /// Print the AFL catalog or construct reference as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a disposable development trust document
    TrustDevInit(lifecycle::TrustDevInit),
    /// Emit the exact canonical bytes for offline root and policy-admin signatures
    TrustPreimage {
        /// Trust document to sign
        file: PathBuf,
    },
    /// Issue a single-use requester challenge for exact inputs
    AuthChallenge(lifecycle::Challenge),
    /// Verify and pin a workflow and its authority
    Pin(lifecycle::PinArgs),
    /// Admit and run an exact pinned workflow
    Start(lifecycle::Start),
    /// One-shot workflow execution: lock, authorize via `af auth`, pin, start, and persist trace
    Run(lifecycle::oneshot::RunArgs),
    /// Inspect durable per-step trace, timings, tokens, and outputs for an AFL run
    Trace(lifecycle::oneshot::TraceArgs),
    /// Show machine-readable provider capabilities, grant verbs, tools, and enrolled profiles
    ProviderInfo(lifecycle::provider_profiles::ProviderInfoArgs),
    /// Check local AFL Store permissions, host admission, and repository ownership preflight
    Doctor(lifecycle::DoctorArgs),
    /// Report durable run state as afl/status@1 without advancing the run
    Status(lifecycle::StatusArgs),
    /// Report afl/status@1 at the current completion or external wait boundary
    Wait(lifecycle::RunId),
    /// Watch an AFL run live (read-only) from the local store
    Watch(watch::WatchArgs),
    /// Inspect afl/decision@3 or submit its detached signed receipt on stdin
    Decide(lifecycle::Decide),
    /// Revalidate the pin and replay the run
    Resume(lifecycle::Resume),
    /// Inspect or export digest-verified sealed artifacts produced by an AFL run
    Artifact {
        #[command(subcommand)]
        command: lifecycle::ArtifactCommand,
    },
    /// Migrate and restart a live run onto a new pin using 4-state cutover
    Restart(lifecycle::Restart),
    /// Open or reconcile a prepared and signed GitHub pull request
    #[command(
        override_usage = "af lang open-pr [OPTIONS] --repo <REPO> --source <SOURCE> --ir <IR>\n       --pin-digest <PIN_DIGEST> --repository <REPOSITORY> --base-branch <BASE_BRANCH>\n       --base-sha <BASE_SHA> --head-sha <HEAD_SHA> --trust <TRUST> --trust-anchor <TRUST_ANCHOR>\n       --revoked <REVOKED> --publisher-key <PUBLISHER_KEY> --publisher-login <PUBLISHER_LOGIN>\n       --pin <PIN> --publisher-secret <PUBLISHER_SECRET> --store <STORE>\n       --consumer-frame <CONSUMER_FRAME> --gate-frame <GATE_FRAME> --issue <ISSUE>\n       --prepared <PREPARED> --signed <SIGNED>"
    )]
    OpenPr(Box<run_report::OpenPr>),
    /// Apply or reconcile a prepared and signed GitHub merge on the publication host
    #[command(
        override_usage = "af lang merge [OPTIONS] --repo <REPO> --source <SOURCE> --ir <IR>\n       --pin-digest <PIN_DIGEST> --repository <REPOSITORY> --base-branch <BASE_BRANCH>\n       --base-sha <BASE_SHA> --head-sha <HEAD_SHA> --trust <TRUST> --trust-anchor <TRUST_ANCHOR>\n       --revoked <REVOKED> --publisher-key <PUBLISHER_KEY> --publisher-login <PUBLISHER_LOGIN>\n       --store <STORE> --consumer-frame <CONSUMER_FRAME> --pull-request <PULL_REQUEST>\n       --prepared <PREPARED> --signed <SIGNED> --merge-login <MERGE_LOGIN> <BODY>"
    )]
    Merge(Box<run_report::Merge>),
    /// Create and verify portable signed AFL publication evidence
    RunReport {
        #[command(subcommand)]
        command: run_report::Command,
    },
    /// Run a remote AFL pool worker server holding authoritative launch.lock
    Worker(worker::WorkerArgs),
    /// Validate an offline af/schedules@1 configuration file (including IANA timezone rules)
    CheckSchedules {
        /// Path to `.af/schedules.toml`
        file: PathBuf,
        /// Print validation result as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Destination AFL source file (or project root directory when `--autonomous` is set)
    file: PathBuf,
    /// Built-in quickstart recipe (required unless `--autonomous` is set)
    #[arg(long, required_unless_present = "autonomous")]
    from: Option<String>,
    /// Scaffold a generic autonomous SDLC project (`.af/project.toml`, `.af/schedules.toml`, `.af/trust.example.toml`, `.af/workflows/*.afl`)
    #[arg(long, conflicts_with = "from")]
    autonomous: bool,
    /// Repository slug (`<owner>/<repo>`) for `--autonomous` scaffolding
    #[arg(long, requires = "autonomous")]
    repository: Option<String>,
    /// Print the created paths as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum PackageCommand {
    /// Rebuild afl.lock from an AFL source file, without accessing a registry
    Lock {
        /// AFL source file next to the lock
        file: PathBuf,
        /// Print the lock path and closure digest as JSON
        #[arg(long)]
        json: bool,
    },
    /// Report availability of adding external packages
    Add(DeferredPackage),
    /// Report availability of exporting offline bundles
    Export(DeferredPackage),
    /// Report availability of mirroring offline bundles
    Mirror(DeferredPackage),
    /// Report availability of importing offline bundles
    Import(DeferredPackage),
}

#[derive(Debug, Args)]
pub(crate) struct DeferredPackage {
    /// Package selector or bundle path for the requested operation
    arg: PathBuf,
    /// Print the availability diagnostic as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ValidateArgs {
    #[command(flatten)]
    source: SourceArgs,
    /// Request offline bundle validation (Stage 5)
    #[arg(long)]
    bundle_only: bool,
    /// Request worker pool fit analysis (Stage 4)
    #[arg(long)]
    fit: bool,
    /// Request writing validation outputs (Stage 5)
    #[arg(long)]
    write: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum InputFormat {
    Afl,
    Ir,
}

#[derive(Debug, Args)]
pub(crate) struct SourceArgs {
    /// AFL source, supported identity IR, or `-` to read from stdin
    file: PathBuf,
    /// Input format when reading from stdin `-` (`afl` or `ir`)
    #[arg(long, value_enum)]
    input_format: Option<InputFormat>,
    /// Print diagnostics and verification status as JSON
    #[arg(long)]
    json: bool,
    /// Optimizer mode
    #[arg(long, value_enum, default_value = "none")]
    opt: Optimizer,
    /// Read an offline policy file
    #[arg(long)]
    policy: Option<PathBuf>,
    /// Read an offline environment file without resolving credentials
    #[arg(long)]
    env: Option<PathBuf>,
    #[command(flatten)]
    trust: trust::TrustArgs,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Optimizer {
    None,
    Default,
    Size,
    Speculative,
}

pub(crate) fn run(command: &Command) -> i32 {
    match command {
        Command::TrustDevInit(args) => lifecycle::trust_dev_init(args),
        Command::TrustPreimage { file } => lifecycle::trust_preimage(file),
        Command::AuthChallenge(args) => lifecycle::auth_challenge(args),
        Command::Pin(args) => lifecycle::pin(args),
        Command::Start(args) => lifecycle::start(args),
        Command::Run(args) => lifecycle::run_oneshot(args),
        Command::Trace(args) => lifecycle::trace(args),
        Command::ProviderInfo(args) => lifecycle::provider_profiles::run_provider_info(args),
        Command::Doctor(args) => lifecycle::doctor(args),
        Command::Status(args) => lifecycle::status(args),
        Command::Wait(args) => lifecycle::observe(args, "wait"),
        Command::Watch(args) => watch::run(args),
        Command::Decide(args) => lifecycle::decide(args),
        Command::Resume(args) => lifecycle::resume(args),
        Command::Artifact { command } => lifecycle::artifact(command),
        Command::Init(args) => init(args),
        Command::Test(args) => simulation::run(args),
        Command::Pkg {
            command: PackageCommand::Lock { file, json },
        } => lock(file, *json),
        Command::Check(args) => verify(args, "check"),
        Command::Validate(args) => {
            let feature = if args.bundle_only {
                Some(("--bundle-only", "Stage 5"))
            } else if args.fit {
                Some(("--fit", "Stage 4"))
            } else if args.write {
                Some(("--write", "Stage 5"))
            } else {
                None
            };
            if let Some((feature, stage)) = feature {
                return deferred(&args.source.file, args.source.json, feature, stage);
            }
            verify(&args.source, "validate")
        }
        Command::Dev { file, json } => simulation::dev(file, *json),
        Command::Help { construct, json } => guide::help(construct.as_deref(), *json),
        Command::Explain { code, json } => guide::explain(code, *json),
        Command::Restart(args) => lifecycle::restart(args),
        Command::Pkg { command } => {
            let (args, feature) = match command {
                PackageCommand::Add(args) => (args, "pkg add"),
                PackageCommand::Export(args) => (args, "pkg export"),
                PackageCommand::Mirror(args) => (args, "pkg mirror"),
                PackageCommand::Import(args) => (args, "pkg import"),
                PackageCommand::Lock { .. } => unreachable!("lock dispatched above"),
            };
            deferred(&args.arg, args.json, feature, "Stage 5")
        }
        Command::Compile(args) => verify(args, "compile"),
        Command::Tools { command } => tools::run(command),
        Command::OpenPr(args) => run_report::open_pr(args),
        Command::Merge(args) => run_report::merge(args),
        Command::RunReport { command } => run_report::run(command),
        Command::Worker(args) => worker::run(args),
        Command::CheckSchedules { file, json } => check_schedules(file, *json),
    }
}

fn init(args: &InitArgs) -> i32 {
    let result = if args.autonomous {
        scaffold::init_autonomous(&args.file, args.repository.as_deref())
    } else {
        scaffold::init(&args.file, args.from.as_deref().unwrap_or_default())
    };
    match result {
        Ok(files) => {
            if args.json {
                println!("{}", serde_json::json!({"files": files}));
            } else {
                for file in files {
                    println!("Created {}", crate::terminal_text(&file.to_string_lossy()));
                }
            }
            0
        }
        Err(error) => fail("init", &args.file, args.json, &error, 1),
    }
}

fn check_schedules(file: &std::path::Path, json: bool) -> i32 {
    let raw = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) => {
            return fail(
                "check-schedules",
                file,
                json,
                &format!("cannot read {}: {error}", file.display()),
                1,
            );
        }
    };
    match afl_engine::scheduler::SchedulesConfig::parse_toml(&raw) {
        Ok(cfg) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "schema": cfg.schema,
                        "triggers": cfg.triggers.len(),
                    })
                );
            } else {
                println!(
                    "Valid {} with {} trigger(s): {}",
                    cfg.schema,
                    cfg.triggers.len(),
                    crate::terminal_text(&file.to_string_lossy())
                );
            }
            0
        }
        Err(error) => fail("check-schedules", file, json, &error.to_string(), 3),
    }
}

fn lock(file: &std::path::Path, json: bool) -> i32 {
    if file.extension().and_then(|ext| ext.to_str()) != Some("afl") {
        return fail("pkg lock", file, json, "expected an .afl source file", 1);
    }
    let loaded = match package::load(file, LockMode::Generate) {
        Ok(loaded) => loaded,
        Err(error) => return load_error("pkg lock", file, json, error),
    };
    match scaffold::write_lock(file, &loaded.lock_bytes()) {
        Ok(path) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"lock": path, "closure_digest": loaded.closure_digest()})
                );
            } else {
                println!(
                    "Locked {} ({})",
                    crate::terminal_text(&path.to_string_lossy()),
                    loaded.closure_digest()
                );
            }
            0
        }
        Err(error) => fail(
            "pkg lock",
            file,
            json,
            &format!("cannot write afl.lock: {error}"),
            3,
        ),
    }
}

fn load_error(verb: &str, file: &std::path::Path, json: bool, error: LoadError) -> i32 {
    if let LoadError::Diagnostics(diagnostics) = error {
        return emit_diagnostics(&diagnostics, json);
    }
    fail(verb, file, json, &error.to_string(), load_exit(&error))
}

fn load_exit(error: &LoadError) -> i32 {
    match error {
        LoadError::Source(_) | LoadError::Diagnostics(_) => 1,
        LoadError::Package(_) => 3,
    }
}

fn fail(verb: &str, file: &std::path::Path, json: bool, message: &str, exit: i32) -> i32 {
    let message = format!("{}: {message}", file.display());
    if json {
        println!(
            "{}",
            crate::error_document::document(&format!("af lang {verb}"), &message, exit, None)
        );
    } else {
        eprintln!("{}", crate::terminal_text(&message));
    }
    exit
}

fn verify(args: &SourceArgs, verb: &str) -> i32 {
    if !matches!(args.opt, Optimizer::None) {
        return deferred(&args.file, args.json, "optimizing IR", "Stage 6");
    }
    let trust = match trust::load(&args.trust) {
        Ok(trust) => trust,
        Err(error) => return fail(verb, &args.file, args.json, &error, 3),
    };
    let file = args.file.to_string_lossy();
    let is_stdin = args.file == std::path::Path::new("-");
    if is_stdin {
        if matches!(args.input_format, Some(InputFormat::Ir)) {
            if verb == "compile" {
                return fail(
                    verb,
                    &args.file,
                    args.json,
                    "--input-format=ir is supported only for check and validate",
                    1,
                );
            }
            return verify_ir(args, verb, trust.as_ref());
        }
        let mut source = String::new();
        if let Err(error) = std::io::stdin()
            .take(compiled::MAX_BYTES as u64 + 1)
            .read_to_string(&mut source)
        {
            return fail(
                verb,
                &args.file,
                args.json,
                &format!("cannot read stdin: {error}"),
                1,
            );
        }
        if source.len() > compiled::MAX_BYTES {
            return fail(verb, &args.file, args.json, "stdin exceeds 128 MiB", 1);
        }
        let cwd = match std::env::current_dir() {
            Ok(dir) => dir,
            Err(error) => {
                return fail(
                    verb,
                    &args.file,
                    args.json,
                    &format!("cannot determine working directory: {error}"),
                    1,
                );
            }
        };
        let mode = if verb == "compile" {
            LockMode::Compile
        } else {
            LockMode::Check
        };
        let loaded = match package::load_stdin(&cwd, source, mode) {
            Ok(loaded) => loaded,
            Err(error) => return load_error(verb, &args.file, args.json, error),
        };
        return verify_loaded(args, verb, &loaded, "<stdin>", trust.as_ref(), None);
    }
    if args.input_format.is_some() {
        return fail(
            verb,
            &args.file,
            args.json,
            "--input-format applies only when reading from stdin `-`",
            1,
        );
    }
    if verb != "compile" && file.ends_with(".ir.json") {
        return verify_ir(args, verb, trust.as_ref());
    }
    if args
        .file
        .extension()
        .is_none_or(|extension| extension != "afl")
    {
        return fail(
            verb,
            &args.file,
            args.json,
            "expected an .afl source file",
            1,
        );
    }
    let mode = if verb == "compile" {
        LockMode::Compile
    } else {
        LockMode::Check
    };
    let loaded = match package::load(&args.file, mode) {
        Ok(loaded) => loaded,
        Err(error) => return load_error(verb, &args.file, args.json, error),
    };
    verify_loaded(args, verb, &loaded, &file, trust.as_ref(), None)
}

fn verify_ir(args: &SourceArgs, verb: &str, trust: Option<&VerifiedTrust>) -> i32 {
    let bytes = match (|| -> std::io::Result<String> {
        let mut bytes = String::new();
        if args.file == std::path::Path::new("-") {
            std::io::stdin()
                .take(compiled::MAX_BYTES as u64 + 1)
                .read_to_string(&mut bytes)?;
        } else {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
                .open(&args.file)?;
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("expected a regular IR file"));
            }
            file.take(compiled::MAX_BYTES as u64 + 1)
                .read_to_string(&mut bytes)?;
        }
        if bytes.len() > compiled::MAX_BYTES {
            return Err(std::io::Error::other("IR exceeds 128 MiB"));
        }
        Ok(bytes)
    })() {
        Ok(bytes) => bytes,
        Err(error) => {
            return fail(
                verb,
                &args.file,
                args.json,
                &format!("cannot read IR: {error}"),
                1,
            );
        }
    };
    let invalid = |message| invalid_ir(args, &bytes, message);
    let (artifact, loaded) = match compiled::load_transport(&bytes) {
        Ok(result) => result,
        Err(compiled::TransportError::Invalid(message)) => return invalid(message),
        Err(compiled::TransportError::Package(error)) => {
            return load_error(verb, &args.file, args.json, error);
        }
    };
    let file = args.file.to_string_lossy();
    verify_loaded(
        args,
        verb,
        &loaded,
        artifact.source_map.file().unwrap_or(&file),
        trust,
        Some((&artifact, &bytes)),
    )
}

fn verify_loaded(
    args: &SourceArgs,
    verb: &str,
    loaded: &LoadedSource,
    source_label: &str,
    trust: Option<&VerifiedTrust>,
    expected: Option<(&compiled::Input<'_>, &str)>,
) -> i32 {
    let (env_config, allowed_repos) = match check_config(args, |key, value| {
        loaded.check_declared_policy_integer(key, value)
    }) {
        Ok(config) => config,
        Err(error) => return fail(verb, &args.file, args.json, &error, 3),
    };
    let compiled = match match trust {
        Some(trust) => loaded.compile_with_trust(source_label, trust),
        None => loaded.compile(source_label, None),
    } {
        Ok(compiled) => compiled,
        Err(diagnostics) => return emit_diagnostics(&diagnostics, args.json),
    };
    if let Some((artifact, bytes)) = expected
        && let Err(message) = artifact.check_lowering(&compiled)
    {
        return invalid_ir(args, bytes, message.into());
    }
    if let Some(trust) = trust
        && let Err(error) = trust.check_program(&compiled.ir, allowed_repos.as_deref())
    {
        return fail(verb, &args.file, args.json, &error, 3);
    }
    if verb != "compile" {
        let warnings = static_prompt_preflight_warnings(
            &compiled.ir,
            &compiled.source_map,
            env_config.as_ref(),
            source_label,
        );
        return verified(
            args.json,
            &compiled.source_map.source_digest,
            &compiled.ir.ir_digest,
            &warnings,
        );
    }
    let artifact = compiled::Input {
        schema: compiled::SCHEMA.into(),
        ir: compiled.ir,
        source_map: compiled.source_map,
        source: loaded.source().into(),
        closure_digest: loaded.closure_digest().into(),
        closure: std::borrow::Cow::Borrowed(loaded.closure()),
        package_files: std::borrow::Cow::Borrowed(loaded.package_files()),
    };
    let encoded = serde_json::to_string_pretty(&artifact).expect("compiled AFL serializes");
    if encoded.len() >= compiled::MAX_BYTES {
        return fail(verb, &args.file, args.json, "IR exceeds 128 MiB", 3);
    }
    println!("{encoded}");
    0
}

fn invalid_ir(args: &SourceArgs, bytes: &str, error: String) -> i32 {
    let diagnostics =
        afl_ir::Diagnostics::single(&args.file.to_string_lossy(), bytes, "E0101", error);
    emit_diagnostics(&diagnostics, args.json)
}

fn check_config(
    args: &SourceArgs,
    check_integer: impl Fn(&str, i64) -> Result<(), String>,
) -> Result<(Option<config::Environment>, Option<Vec<String>>), String> {
    let env_config = args.env.as_deref().map(config::environment).transpose()?;
    let allowed_repos = args
        .policy
        .as_deref()
        .map(|path| config::policy(path, check_integer))
        .transpose()?
        .and_then(|policy| policy.allowed_repos);
    Ok((env_config, allowed_repos))
}

#[derive(Clone, Default)]
struct StaticSegments {
    runs: Vec<String>,
    has_entries: bool,
}

impl StaticSegments {
    fn new() -> Self {
        Self {
            runs: vec![String::new()],
            has_entries: false,
        }
    }

    fn push_known(&mut self, text: &str) {
        if self.runs.is_empty() {
            self.runs.push(String::new());
        }
        self.runs.last_mut().unwrap().push_str(text);
    }

    fn push_unknown(&mut self) {
        if self.runs.is_empty() {
            self.runs.push(String::new());
        }
        self.runs.push(String::new());
    }

    fn append(&mut self, other: Self) {
        let mut iter = other.runs.into_iter();
        if let Some(first) = iter.next() {
            self.push_known(&first);
        }
        for run in iter {
            self.push_unknown();
            self.push_known(&run);
        }
    }

    fn push_prompt_entry(&mut self, entry: Self) {
        if self.has_entries {
            self.push_known("\n\n");
        }
        self.has_entries = true;
        self.append(entry);
    }

    fn matches_auth_material(&self) -> bool {
        self.runs
            .iter()
            .any(|run| !run.is_empty() && af_telemetry::redact::prompt_carries_auth_material(run))
    }
}

fn eval_static_expr(
    expr: &serde_json::Value,
    lets: &std::collections::BTreeMap<&str, &serde_json::Value>,
    depth: usize,
) -> Option<serde_json::Value> {
    if depth > 64 {
        return None;
    }
    let map = expr.as_object()?;
    if let Some(operator) = map.get("binary").and_then(serde_json::Value::as_str) {
        let lhs_expr = map.get("lhs")?;
        let rhs_expr = map.get("rhs")?;
        let lhs = eval_static_expr(lhs_expr, lets, depth + 1);
        if operator == "and" && lhs.as_ref().and_then(serde_json::Value::as_bool) == Some(false) {
            return Some(serde_json::Value::Bool(false));
        }
        if operator == "or" && lhs.as_ref().and_then(serde_json::Value::as_bool) == Some(true) {
            return Some(serde_json::Value::Bool(true));
        }
        let lhs = lhs?;
        let rhs = eval_static_expr(rhs_expr, lets, depth + 1)?;
        return match operator {
            "and" => Some(serde_json::Value::Bool(lhs.as_bool()? && rhs.as_bool()?)),
            "or" => Some(serde_json::Value::Bool(lhs.as_bool()? || rhs.as_bool()?)),
            "eq" => Some(serde_json::Value::Bool(lhs == rhs)),
            "ne" => Some(serde_json::Value::Bool(lhs != rhs)),
            "lt" => Some(serde_json::Value::Bool(lhs.as_i64()? < rhs.as_i64()?)),
            "le" => Some(serde_json::Value::Bool(lhs.as_i64()? <= rhs.as_i64()?)),
            "gt" => Some(serde_json::Value::Bool(lhs.as_i64()? > rhs.as_i64()?)),
            "ge" => Some(serde_json::Value::Bool(lhs.as_i64()? >= rhs.as_i64()?)),
            "add" => Some(serde_json::Value::from(
                lhs.as_i64()?.checked_add(rhs.as_i64()?)?,
            )),
            "sub" => Some(serde_json::Value::from(
                lhs.as_i64()?.checked_sub(rhs.as_i64()?)?,
            )),
            "mul" => Some(serde_json::Value::from(
                lhs.as_i64()?.checked_mul(rhs.as_i64()?)?,
            )),
            "div" => Some(serde_json::Value::from(
                lhs.as_i64()?.checked_div(rhs.as_i64()?)?,
            )),
            "rem" => Some(serde_json::Value::from(
                lhs.as_i64()?.checked_rem(rhs.as_i64()?)?,
            )),
            "concat" => {
                let to_text =
                    |v: &serde_json::Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                Some(serde_json::Value::String(to_text(&lhs) + &to_text(&rhs)))
            }
            "within_member" => Some(serde_json::Value::Bool(rhs.as_array()?.contains(&lhs))),
            "within_subset" => {
                let allowed = rhs.as_array()?;
                Some(serde_json::Value::Bool(
                    lhs.as_array()?.iter().all(|v| allowed.contains(v)),
                ))
            }
            _ => None,
        };
    }
    if let Some(operator) = map.get("unary").and_then(serde_json::Value::as_str) {
        let arg = eval_static_expr(map.get("arg")?, lets, depth + 1)?;
        return match operator {
            "not" => Some(serde_json::Value::Bool(!arg.as_bool()?)),
            "negate" => Some(serde_json::Value::from(arg.as_i64()?.checked_neg()?)),
            _ => None,
        };
    }
    if map.len() != 1 {
        return None;
    }
    let (kind, value) = map.iter().next()?;
    match kind.as_str() {
        "literal" => Some(value.clone()),
        "ref" => {
            let path = value.as_str()?;
            let bound = lets.get(path)?;
            eval_static_expr(bound, lets, depth + 1)
        }
        "coerce" => eval_static_expr(value.get("expression")?, lets, depth + 1),
        "list" | "tuple" => value
            .as_array()?
            .iter()
            .map(|item| eval_static_expr(item, lets, depth + 1))
            .collect::<Option<Vec<_>>>()
            .map(serde_json::Value::Array),
        "record" => value
            .as_object()?
            .iter()
            .map(|(k, v)| Some((k.clone(), eval_static_expr(v, lets, depth + 1)?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .map(serde_json::Value::Object),
        "some" => Some(serde_json::json!({
            "some": eval_static_expr(value, lets, depth + 1)?
        })),
        "member" | "index" | "tuple_index" => {
            let pair = value.as_array()?;
            let [base, index] = pair.as_slice() else {
                return None;
            };
            let base = eval_static_expr(base, lets, depth + 1)?;
            match kind.as_str() {
                "member" => base.get(index.as_str()?).cloned(),
                "tuple_index" => {
                    let pos = usize::try_from(index.as_u64()?).ok()?;
                    base.get(pos).cloned()
                }
                _ => {
                    let idx_val = eval_static_expr(index, lets, depth + 1)?;
                    let pos = usize::try_from(idx_val.as_u64()?).ok()?;
                    base.get(pos).cloned()
                }
            }
        }
        _ => None,
    }
}

fn render_text_expr(
    expr: &serde_json::Value,
    lets: &std::collections::BTreeMap<&str, &serde_json::Value>,
    out: &mut StaticSegments,
    depth: usize,
) {
    if depth > 64 {
        out.push_unknown();
        return;
    }
    if let Some(value) = eval_static_expr(expr, lets, depth) {
        match value {
            serde_json::Value::String(s) => out.push_known(&s),
            other => out.push_known(&other.to_string()),
        }
        return;
    }
    if let Some(map) = expr.as_object() {
        if map.get("binary").and_then(serde_json::Value::as_str) == Some("concat")
            && let (Some(lhs), Some(rhs)) = (map.get("lhs"), map.get("rhs"))
        {
            render_text_expr(lhs, lets, out, depth + 1);
            render_text_expr(rhs, lets, out, depth + 1);
            return;
        }
        if map.len() == 1 {
            if let Some(path) = map.get("ref").and_then(serde_json::Value::as_str)
                && let Some(bound) = lets.get(path)
            {
                render_text_expr(bound, lets, out, depth + 1);
                return;
            }
            if let Some(inner) = map.get("coerce").and_then(|c| c.get("expression")) {
                render_text_expr(inner, lets, out, depth + 1);
                return;
            }
        }
    }
    out.push_unknown();
}

fn render_json_expr(
    expr: &serde_json::Value,
    lets: &std::collections::BTreeMap<&str, &serde_json::Value>,
    out: &mut StaticSegments,
    depth: usize,
) {
    if depth > 64 {
        out.push_unknown();
        return;
    }
    if let Some(value) = eval_static_expr(expr, lets, depth) {
        out.push_known(&value.to_string());
        return;
    }
    let Some(map) = expr.as_object() else {
        out.push_unknown();
        return;
    };
    if map.get("binary").and_then(serde_json::Value::as_str) == Some("concat") {
        let mut text_segs = StaticSegments::new();
        render_text_expr(expr, lets, &mut text_segs, depth + 1);
        out.push_known("\"");
        for (i, run) in text_segs.runs.iter().enumerate() {
            if i > 0 {
                out.push_unknown();
            }
            if !run.is_empty()
                && let Ok(escaped) = serde_json::to_string(run)
            {
                let inner = escaped
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(&escaped);
                out.push_known(inner);
            }
        }
        out.push_known("\"");
        return;
    }
    if map.len() == 1 {
        let (kind, value) = map.iter().next().unwrap();
        match kind.as_str() {
            "ref" => {
                if let Some(path) = value.as_str()
                    && let Some(bound) = lets.get(path)
                {
                    render_json_expr(bound, lets, out, depth + 1);
                    return;
                }
            }
            "coerce" => {
                if let Some(inner) = value.get("expression") {
                    render_json_expr(inner, lets, out, depth + 1);
                    return;
                }
            }
            "record" => {
                if let Some(fields) = value.as_object() {
                    out.push_known("{");
                    for (idx, (k, v)) in fields.iter().enumerate() {
                        if idx > 0 {
                            out.push_known(",");
                        }
                        out.push_known(&serde_json::to_string(k).unwrap_or_default());
                        out.push_known(":");
                        render_json_expr(v, lets, out, depth + 1);
                    }
                    out.push_known("}");
                    return;
                }
            }
            "list" | "tuple" => {
                if let Some(items) = value.as_array() {
                    out.push_known("[");
                    for (idx, item) in items.iter().enumerate() {
                        if idx > 0 {
                            out.push_known(",");
                        }
                        render_json_expr(item, lets, out, depth + 1);
                    }
                    out.push_known("]");
                    return;
                }
            }
            "some" => {
                out.push_known("{\"some\":");
                render_json_expr(value, lets, out, depth + 1);
                out.push_known("}");
                return;
            }
            _ => {}
        }
    }
    out.push_unknown();
}

fn render_filesystem_header(fs: &serde_json::Value) -> Option<StaticSegments> {
    let fs_obj = fs.as_object()?;
    let cwd = fs_obj
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(".");
    let mut seg = StaticSegments::new();
    seg.push_known(&format!(
        "[AF WORKSPACE]\nworkspace_root: \".\"\ncwd: {cwd:?}\nmode: read_only\nentries:"
    ));
    if let Some(entries) = fs_obj.get("entries").and_then(serde_json::Value::as_object) {
        for (path, entry) in entries {
            let kind = entry
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let access = entry
                .get("access")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("read_only");
            seg.push_known(&format!("\n  - {path}: kind={kind} access={access} ref="));
            seg.push_unknown();
        }
    }
    Some(seg)
}

fn resolve_context_path<'a>(
    expr: &'a serde_json::Value,
    lets: &std::collections::BTreeMap<&'a str, &'a serde_json::Value>,
    contexts: &std::collections::BTreeMap<&'a str, &'a afl_ir::Opcode>,
) -> Option<&'a str> {
    let mut current = expr;
    for _ in 0..32 {
        let path = current.get("ref").and_then(serde_json::Value::as_str)?;
        if contexts.contains_key(path) {
            return Some(path);
        }
        current = lets.get(path)?;
    }
    None
}

enum ProviderScreening {
    Native { alias: String, backend: String },
    NonNative,
    Unresolved,
}

fn classify_provider_screening(
    op: &afl_ir::Opcode,
    env_config: Option<&config::Environment>,
) -> ProviderScreening {
    let alias = op.operands["args"]["provider"]["expression"]["ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("env."));
    match (alias, env_config) {
        (Some(alias), Some(env)) => match env.provider(alias) {
            Some(provider)
                if matches!(
                    provider.backend.as_str(),
                    afl_engine::pool::CODEX_SUBSCRIPTION_BACKEND
                        | afl_engine::pool::ANTIGRAVITY_BACKEND
                        | afl_engine::pool::CLAUDE_SUBSCRIPTION_BACKEND
                ) =>
            {
                ProviderScreening::Native {
                    alias: alias.to_owned(),
                    backend: provider.backend.clone(),
                }
            }
            Some(_) => ProviderScreening::NonNative,
            None => ProviderScreening::Unresolved,
        },
        _ => ProviderScreening::Unresolved,
    }
}

fn span_json(
    source_map: &afl_ir::SourceMap,
    op_path: &str,
    source_label: &str,
) -> serde_json::Value {
    source_map
        .spans
        .get(op_path)
        .and_then(|loc| serde_json::to_value(loc).ok())
        .unwrap_or_else(|| {
            serde_json::json!({
                "file": source_label,
                "line": 1,
                "col": 1,
                "byte_start": 0,
                "byte_end": 0
            })
        })
}

fn make_e0806_warning(
    op_path: &str,
    source_map: &afl_ir::SourceMap,
    source_label: &str,
    target: &ProviderScreening,
    context_unresolved: bool,
) -> serde_json::Value {
    let consequence = match (target, context_unresolved) {
        (ProviderScreening::Native { alias, backend }, false) => format!(
            "native CLI provider `{alias}` (`{backend}`) will reject this prompt at runtime"
        ),
        (ProviderScreening::Native { alias, backend }, true) => format!(
            "native CLI provider `{alias}` (`{backend}`) may reject this prompt at runtime (context selection is unresolved)"
        ),
        (_, true) => "native CLI providers may reject this prompt at runtime (provider/context selection is unresolved)".to_owned(),
        (_, false) => "if dispatched to a native CLI provider, it will reject this prompt at runtime".to_owned(),
    };
    serde_json::json!({
        "code": "E0806",
        "severity": "warning",
        "message": format!(
            "[E_REDACT_AUTH_MATERIAL] `{op_path}` renders static prompt text matching AF's auth-material redaction filter; {consequence} (reword without literal auth marker strings)"
        ),
        "primary_span": span_json(source_map, op_path, source_label),
        "fixes": []
    })
}

fn static_prompt_preflight_warnings(
    ir: &afl_ir::Ir,
    source_map: &afl_ir::SourceMap,
    env_config: Option<&config::Environment>,
    source_label: &str,
) -> Vec<serde_json::Value> {
    let lets: std::collections::BTreeMap<&str, &serde_json::Value> = ir
        .opcodes
        .iter()
        .filter(|op| op.op == "let")
        .filter_map(|op| Some((op.path.as_str(), op.operands.get("expression")?)))
        .collect();
    let contexts: std::collections::BTreeMap<&str, &afl_ir::Opcode> = ir
        .opcodes
        .iter()
        .filter(|op| op.op == "context")
        .map(|op| (op.path.as_str(), op))
        .collect();

    let mut warnings = Vec::new();
    let mut warned_paths = std::collections::BTreeSet::<String>::new();

    for op in &ir.opcodes {
        if op.op != "call" || op.operands["operation"] != "@std/agent@1.run@1" {
            continue;
        }
        let target = classify_provider_screening(op, env_config);
        if matches!(target, ProviderScreening::NonNative) {
            continue;
        }
        let args = &op.operands["args"];

        let ctx_expr = args.get("context").and_then(|v| v.get("expression"));
        let ctx_op = ctx_expr
            .and_then(|expr| resolve_context_path(expr, &lets, &contexts))
            .and_then(|path| contexts.get(path).copied());
        let context_unresolved = ctx_expr.is_some() && ctx_op.is_none();

        let mut fs_entry = None;
        let mut ctx_include_entries = Vec::new();
        let mut ctx_only = StaticSegments::new();
        if let Some(ctx) = ctx_op {
            if let Some(fs_val) = ctx.operands.get("filesystem")
                && let Some(header) = render_filesystem_header(fs_val)
            {
                ctx_only.push_prompt_entry(header.clone());
                fs_entry = Some(header);
            }
            if let Some(include_arr) = ctx
                .operands
                .get("include")
                .and_then(serde_json::Value::as_array)
            {
                for item in include_arr {
                    let mut entry = StaticSegments::new();
                    if let Some(expr) = item.get("expression") {
                        render_text_expr(expr, &lets, &mut entry, 0);
                    } else {
                        entry.push_unknown();
                    }
                    ctx_only.push_prompt_entry(entry.clone());
                    ctx_include_entries.push(entry);
                }
            }
        }

        let mut role_entry = None;
        if let Some(role_expr) = args.get("role").and_then(|v| v.get("expression")) {
            let mut seg = StaticSegments::new();
            seg.push_known("Reviewer role: ");
            render_text_expr(role_expr, &lets, &mut seg, 0);
            role_entry = Some(seg);
        }

        let mut input_entry = None;
        if let Some(input_expr) = args.get("input").and_then(|v| v.get("expression")) {
            let mut seg = StaticSegments::new();
            seg.push_known("Review input: ");
            render_json_expr(input_expr, &lets, &mut seg, 0);
            input_entry = Some(seg);
        }

        let mut call_only = StaticSegments::new();
        if let Some(role) = &role_entry {
            call_only.push_prompt_entry(role.clone());
        }
        if let Some(input) = &input_entry {
            call_only.push_prompt_entry(input.clone());
        }

        let mut combined = StaticSegments::new();
        if let Some(fs) = fs_entry {
            combined.push_prompt_entry(fs);
        }
        if let Some(role) = role_entry {
            combined.push_prompt_entry(role);
        }
        if let Some(input) = input_entry {
            combined.push_prompt_entry(input);
        }
        for entry in ctx_include_entries {
            combined.push_prompt_entry(entry);
        }

        let ctx_matched = ctx_op.is_some() && ctx_only.matches_auth_material();
        if ctx_matched
            && let Some(ctx) = ctx_op
            && warned_paths.insert(ctx.path.clone())
        {
            warnings.push(make_e0806_warning(
                &ctx.path,
                source_map,
                source_label,
                &target,
                false,
            ));
        }
        let call_matched = call_only.matches_auth_material();
        let boundary_matched = !ctx_matched && !call_matched && combined.matches_auth_material();
        if (call_matched || boundary_matched) && warned_paths.insert(op.path.clone()) {
            warnings.push(make_e0806_warning(
                &op.path,
                source_map,
                source_label,
                &target,
                context_unresolved,
            ));
        }
    }
    warnings
}

fn verified(
    json: bool,
    source_digest: &str,
    ir_digest: &str,
    warnings: &[serde_json::Value],
) -> i32 {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "schema": "afl/diagnostics@1", "source_digest": source_digest,
                "error_count": 0, "warning_count": warnings.len(), "diagnostics": warnings
            })
        );
    } else {
        for warning in warnings {
            if let Some(msg) = warning.get("message").and_then(serde_json::Value::as_str) {
                let code = warning["code"].as_str().unwrap_or("E0806");
                let span = &warning["primary_span"];
                if let (Some(file), Some(line), Some(col)) = (
                    span.get("file").and_then(serde_json::Value::as_str),
                    span.get("line").and_then(serde_json::Value::as_u64),
                    span.get("col").and_then(serde_json::Value::as_u64),
                ) {
                    eprintln!(
                        "{}:{}:{}: warning[{code}]: {}",
                        crate::terminal_text(file),
                        line,
                        col,
                        crate::terminal_text(msg)
                    );
                } else {
                    eprintln!("warning[{code}]: {}", crate::terminal_text(msg));
                }
            }
        }
        println!("AFL verified ({ir_digest})");
    }
    0
}

fn deferred(file: &std::path::Path, json: bool, feature: &str, stage: &str) -> i32 {
    let diagnostics = afl_ir::Diagnostics::single(
        &file.to_string_lossy(),
        "",
        "E0901",
        format!("{feature} is deferred to {stage}"),
    );
    emit_diagnostics(&diagnostics, json)
}

fn emit_diagnostics(diagnostics: &afl_ir::Diagnostics, json: bool) -> i32 {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(diagnostics).expect("diagnostics serialize")
        );
    } else {
        for diagnostic in &diagnostics.diagnostics {
            eprintln!("{}", crate::terminal_text(&diagnostic.to_string()));
        }
    }
    1
}
