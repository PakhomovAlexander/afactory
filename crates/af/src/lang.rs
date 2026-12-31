//! Offline AFL commands. Dispatch before self-management and storage setup.

use std::{io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf};

use afl_ir::{
    package::{self, LoadError, LoadedSource, LockMode},
    trust::VerifiedTrust,
};
use clap::{Args, Subcommand, ValueEnum};

mod compiled;
mod config;
mod execution;
mod github;
mod guide;
mod lifecycle;
pub(crate) mod managed;
pub(crate) use lifecycle::oneshot::RunArgs;
pub(crate) use lifecycle::provider_profiles;
pub(crate) use lifecycle::{admit_afl_state_dir, inference_harness, journal_worker_main};
mod otlp;
mod run_report;
mod scaffold;
mod simulation;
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
    /// Run through AFactory. If admission is missing, stop without interpreting the source or IR elsewhere.
    Run(lifecycle::oneshot::RunArgs),
    /// Inspect durable per-step trace, timings, tokens, and outputs for an AFL run
    Trace(lifecycle::oneshot::TraceArgs),
    /// Show machine-readable provider capabilities, grant verbs, tools, and enrolled profiles
    ProviderInfo(lifecycle::provider_profiles::ProviderInfoArgs),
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
    /// Check or export committed AFL execution evidence without running a workflow
    Execution {
        #[command(subcommand)]
        command: execution::Command,
    },
    /// Run a remote AFL pool worker server holding authoritative launch.lock
    Worker(worker::WorkerArgs),
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Destination AFL source file
    file: PathBuf,
    /// Built-in quickstart recipe
    #[arg(long)]
    from: String,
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
    let protected = match command {
        Command::Run(a) => a.job.is_some(),
        Command::Start(a) => a.job.is_some(),
        _ => false,
    };
    if (protected || managed::enrolled())
        && let Some(code) = lifecycle::protected::dispatch(command)
    {
        return code;
    }
    match command {
        Command::TrustDevInit(args) => lifecycle::trust_dev_init(args),
        Command::TrustPreimage { file } => lifecycle::trust_preimage(file),
        Command::AuthChallenge(args) => lifecycle::auth_challenge(args),
        Command::Pin(args) => lifecycle::pin(args),
        Command::Start(args) => lifecycle::start(args),
        Command::Run(args) => lifecycle::run_oneshot(args),
        Command::Trace(args) => lifecycle::trace(args),
        Command::ProviderInfo(args) => lifecycle::provider_profiles::run_provider_info(args),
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
        Command::OpenPr(args) => run_report::open_pr(args),
        Command::Merge(args) => run_report::merge(args),
        Command::RunReport { command } => run_report::run(command),
        Command::Execution { command } => execution::run(command),
        Command::Worker(args) => worker::run(args),
    }
}

fn init(args: &InitArgs) -> i32 {
    match scaffold::init(&args.file, &args.from) {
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
    let mut artifact = match compiled::Input::parse(&bytes) {
        Ok(artifact) => artifact,
        Err(error) => return invalid(format!("invalid compiled input: {error}")),
    };
    if artifact.schema != compiled::SCHEMA {
        return invalid(format!("expected {}", compiled::SCHEMA));
    }
    if let Err(error) = artifact.ir.check_identity() {
        return invalid(error);
    }
    if artifact.source_map.schema != "afl/sourcemap@1"
        || artifact.source_map.ir_digest != artifact.ir.ir_digest
    {
        return invalid("IR source map does not identify this IR".into());
    }
    if artifact.source_map.source_digest != afl_ir::source_digest(&artifact.source) {
        return invalid("embedded AFL source does not match the source map digest".into());
    }
    let loaded = match package::load_embedded(
        std::mem::take(&mut artifact.source).into_owned(),
        &artifact.closure_digest,
        &artifact.closure,
        std::mem::take(&mut artifact.package_files).into_owned(),
    ) {
        Ok(loaded) => loaded,
        Err(error) => return load_error(verb, &args.file, args.json, error),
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
    let allowed_repos = match check_config(args, |key, value| {
        loaded.check_declared_policy_integer(key, value)
    }) {
        Ok(repos) => repos,
        Err(error) => return fail(verb, &args.file, args.json, &error, 3),
    };
    let compiled = match match trust {
        Some(trust) => loaded.compile_with_trust(source_label, trust),
        None => loaded.compile(source_label, None),
    } {
        Ok(compiled) => compiled,
        Err(diagnostics) => return emit_diagnostics(&diagnostics, args.json),
    };
    if let Some((artifact, bytes)) = expected {
        if artifact.ir != compiled.ir {
            return invalid_ir(
                args,
                bytes,
                "IR does not match verified identity lowering of the embedded source".into(),
            );
        }
        if artifact.source_map != compiled.source_map {
            return invalid_ir(
                args,
                bytes,
                "IR source map does not match the verified source spans".into(),
            );
        }
    }
    if let Some(trust) = trust
        && let Err(error) = trust.check_program(&compiled.ir, allowed_repos.as_deref())
    {
        return fail(verb, &args.file, args.json, &error, 3);
    }
    if verb != "compile" {
        return verified(
            args.json,
            &compiled.source_map.source_digest,
            &compiled.ir.ir_digest,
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
) -> Result<Option<Vec<String>>, String> {
    if let Some(path) = &args.env {
        config::environment(path)?;
    }
    args.policy
        .as_deref()
        .map(|path| config::policy(path, check_integer))
        .transpose()
        .map(|policy| policy.and_then(|policy| policy.allowed_repos))
}

fn verified(json: bool, source_digest: &str, ir_digest: &str) -> i32 {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "schema": "afl/diagnostics@1", "source_digest": source_digest,
                "error_count": 0, "warning_count": 0, "diagnostics": []
            })
        );
    } else {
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
