//! Source-only AFL commands. Dispatch before self-management and storage setup.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Verify an AFL source file offline
    Check(SourceArgs),
    /// Verify and emit identity IR with its source map
    Compile(SourceArgs),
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
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Optimizer {
    None,
}

pub(crate) fn run(command: &Command) -> i32 {
    let (args, emit) = match command {
        Command::Check(args) => (args, false),
        Command::Compile(args) => (args, true),
    };
    let result = std::fs::read_to_string(&args.file);
    let file = args.file.to_string_lossy();
    let source = match result {
        Ok(source) => source,
        Err(error) => {
            let message = format!("cannot read AFL source: {error}");
            if args.json {
                let verb = if emit { "compile" } else { "check" };
                let message = format!("{file}: {message}");
                println!(
                    "{}",
                    crate::error_document::document(&format!("af lang {verb}"), &message, 1, None)
                );
            } else {
                eprintln!("{}: E0101: {message}", crate::terminal_text(&file));
            }
            return 1;
        }
    };
    match afl_ir::compile(&file, &source) {
        Ok(compiled) => {
            if emit {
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
