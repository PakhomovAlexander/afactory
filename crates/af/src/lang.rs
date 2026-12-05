//! AFL source and host publication commands. Dispatch before self-management and storage setup.

use std::path::PathBuf;

use afl_ir::package::{self, LoadError, LockMode};
use clap::{Args, Subcommand, ValueEnum};

mod config;
mod github;
mod run_report;
mod scaffold;

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create the offline AFL quickstart
    Init(InitArgs),
    /// Resolve reproducible AFL package locks
    Pkg {
        #[command(subcommand)]
        command: PackageCommand,
    },
    /// Verify an AFL source file offline
    Validate(SourceArgs),
    /// Verify an AFL source file offline
    Check(SourceArgs),
    /// Verify and emit identity IR with its source map
    Compile(SourceArgs),
    /// Apply or reconcile a prepared and signed GitHub merge on the publication host
    Merge(Box<run_report::Merge>),
    /// Create and verify portable signed AFL publication evidence
    RunReport {
        #[command(subcommand)]
        command: run_report::Command,
    },
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    file: PathBuf,
    #[arg(long)]
    from: String,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum PackageCommand {
    /// Rebuild afl.lock from an AFL source file, without accessing a registry
    Lock {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct SourceArgs {
    /// AFL source file
    file: PathBuf,
    /// Print structured diagnostics and status
    #[arg(long)]
    json: bool,
    /// Optimizer mode
    #[arg(long, value_enum, default_value = "none")]
    opt: Optimizer,
    #[arg(long)]
    policy: Option<PathBuf>,
    #[arg(long)]
    env: Option<PathBuf>,
    #[arg(long)]
    trust: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Optimizer {
    None,
}

pub(crate) fn run(command: &Command) -> i32 {
    match command {
        Command::Init(args) => init(args),
        Command::Pkg {
            command: PackageCommand::Lock { file, json },
        } => lock(file, *json),
        Command::Check(args) => verify(args, "check"),
        Command::Validate(args) => verify(args, "validate"),
        Command::Compile(args) => verify(args, "compile"),
        Command::Merge(args) => run_report::merge(args),
        Command::RunReport { command } => run_report::run(command),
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
    let exit = match error {
        LoadError::Source(_) => 1,
        LoadError::Package(_) => 3,
    };
    fail(verb, file, json, &error.to_string(), exit)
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
    if args.trust.is_some() {
        return fail(
            verb,
            &args.file,
            args.json,
            "trust requires an authenticated machine admission policy",
            3,
        );
    }
    let loaded = match package::load(&args.file, LockMode::Check) {
        Ok(loaded) => loaded,
        Err(error) => return load_error(verb, &args.file, args.json, error),
    };
    let config = args
        .policy
        .as_deref()
        .map(|path| config::policy(path, &loaded))
        .transpose()
        .and_then(|_| args.env.as_deref().map(config::environment).transpose());
    if let Err(error) = config {
        return fail(verb, &args.file, args.json, &error, 3);
    }
    match loaded.compile(&args.file.to_string_lossy(), None) {
        Ok(compiled) => {
            if verb == "compile" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&compiled).expect("compiled AFL serializes")
                );
            } else if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "schema": "afl/diagnostics@1", "source_digest": compiled.source_map.source_digest,
                        "error_count": 0, "warning_count": 0, "diagnostics": []
                    })
                );
            } else {
                println!("AFL verified ({})", compiled.ir.ir_digest);
            }
            0
        }
        Err(diagnostics) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&diagnostics).expect("diagnostics serialize")
                );
            } else {
                for diagnostic in diagnostics.diagnostics {
                    eprintln!("{}", crate::terminal_text(&diagnostic.to_string()));
                }
            }
            1
        }
    }
}
