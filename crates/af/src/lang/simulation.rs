use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use afl_ir::package::{self, LockMode};
use afl_sim::{CaseReport, ProviderCosts, Suite};
use clap::Args;
use serde::Serialize;

#[derive(Debug, Args)]
pub(crate) struct TestArgs {
    /// Simulation suites or AFL sources with neighboring .afl.sim.json suites
    #[arg(required = true)]
    files: Vec<PathBuf>,
    /// Inject deterministic loss of simulated remote completion receipts
    #[arg(long)]
    faults: bool,
    /// Read offline provider cost ceilings for simulated paid attempts
    #[arg(long)]
    env: Option<PathBuf>,
    /// Inclusive seed range, in N..M form
    #[arg(long, default_value = "1..1", value_parser = seed_range)]
    seed: RangeInclusive<u64>,
    /// Print step selectors and result fields for authoring mocks
    #[arg(long, conflicts_with_all = ["faults", "seed", "env"])]
    scaffold_mocks: bool,
    /// Print a machine-readable report
    #[arg(long)]
    json: bool,
}

fn seed_range(text: &str) -> Result<RangeInclusive<u64>, String> {
    let error = || "expected an inclusive seed range N..M".to_owned();
    let (from, to) = text.split_once("..").ok_or_else(error)?;
    let from: u64 = from.parse().map_err(|_| error())?;
    let to: u64 = to.parse().map_err(|_| error())?;
    if from > to {
        return Err(error());
    }
    Ok(from..=to)
}

#[derive(Serialize)]
struct Report {
    schema: &'static str,
    faults: bool,
    seed_start: u64,
    seed_end: u64,
    passed: usize,
    failed: usize,
    suites: Vec<SuiteReport>,
}

#[derive(Serialize)]
struct SuiteReport {
    file: PathBuf,
    ir_digest: Option<String>,
    error: Option<String>,
    cases: Vec<CaseReport>,
}

struct LoadError {
    exit: i32,
    message: String,
}

fn load(args: &Path) -> Result<(Suite, afl_ir::Ir), LoadError> {
    let suite_path = if args.extension().is_some_and(|ext| ext == "afl") {
        args.with_extension("afl.sim.json")
    } else {
        args.to_path_buf()
    };
    let text = read_regular(&suite_path, 2)?;
    let suite = Suite::parse(&text).map_err(|error| LoadError {
        exit: 2,
        message: error.to_string(),
    })?;
    let scenario = Path::new(&suite.scenario);
    if !scenario
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
        || scenario.extension().is_none_or(|ext| ext != "afl")
    {
        return Err(LoadError {
            exit: 2,
            message: "E0801: scenario must name a relative .afl source".into(),
        });
    }
    let parent = suite_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let source = parent.join(scenario);
    let root = parent.canonicalize().map_err(|error| LoadError {
        exit: 1,
        message: error.to_string(),
    })?;
    if let Ok(resolved) = source.canonicalize() {
        if !resolved.starts_with(root) {
            return Err(LoadError {
                exit: 2,
                message: "E0801: scenario escapes the suite directory".into(),
            });
        }
        if args.extension().is_some_and(|ext| ext == "afl")
            && args.canonicalize().ok().as_ref() != Some(&resolved)
        {
            return Err(LoadError {
                exit: 2,
                message: "E0801: suite names a different AFL source".into(),
            });
        }
    }
    let ir = compile(&source, Some(&suite))?;
    Ok((suite, ir))
}

fn read_regular(path: &Path, exit: i32) -> Result<String, LoadError> {
    let error = |message: &str| LoadError {
        exit,
        message: format!("{}: {message}", path.display()),
    };
    let meta = std::fs::symlink_metadata(path).map_err(|e| error(&e.to_string()))?;
    if !meta.is_file() {
        return Err(error("expected a regular file"));
    }
    std::fs::read_to_string(path).map_err(|e| error(&e.to_string()))
}

fn compile(path: &Path, suite: Option<&Suite>) -> Result<afl_ir::Ir, LoadError> {
    let loaded = package::load(path, LockMode::Check).map_err(|error| LoadError {
        exit: super::load_exit(&error),
        message: error.to_string(),
    })?;
    if let Some(suite) = suite {
        suite.check_policy(&loaded).map_err(|error| LoadError {
            exit: 3,
            message: error.to_string(),
        })?;
    }
    // Suite owners are case-local mocks, never authenticated static authority.
    loaded
        .compile(&path.to_string_lossy(), None)
        .map(|compiled| compiled.ir)
        .map_err(|diagnostics| LoadError {
            exit: 1,
            message: diagnostics
                .diagnostics
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        })
}

pub(super) fn dev(file: &Path, json: bool) -> i32 {
    run(&TestArgs {
        files: vec![file.to_path_buf()],
        faults: false,
        env: None,
        seed: 1..=1,
        scaffold_mocks: false,
        json,
    })
}

pub(super) fn run(args: &TestArgs) -> i32 {
    if args.scaffold_mocks {
        let mut scaffolds = Vec::new();
        for path in &args.files {
            match compile(path, None) {
                Ok(ir) => scaffolds.push(serde_json::json!({
                    "source": path, "ir_digest": ir.ir_digest, "mocks": afl_sim::scaffold(&ir)
                })),
                Err(error) => {
                    return super::fail("test", path, args.json, &error.message, error.exit);
                }
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&scaffolds).expect("scaffold serializes")
        );
        return 0;
    }
    let pins = match args
        .env
        .as_deref()
        .map(super::config::simulation_costs)
        .transpose()
    {
        Ok(pins) => pins,
        Err(error) => return super::fail("test", &args.files[0], args.json, &error, 3),
    };
    let costs = pins
        .as_ref()
        .map_or(ProviderCosts::LocalMocks, ProviderCosts::Pinned);
    let mut report = Report {
        schema: "afl/sim-test-report@1",
        faults: args.faults,
        seed_start: *args.seed.start(),
        seed_end: *args.seed.end(),
        passed: 0,
        failed: 0,
        suites: Vec::new(),
    };
    let mut load_exit = 0;
    for path in &args.files {
        let mut entry = SuiteReport {
            file: path.clone(),
            ir_digest: None,
            error: None,
            cases: Vec::new(),
        };
        match load(path) {
            Ok((suite, ir)) => {
                for seed in args.seed.clone() {
                    for case in suite.run_with_costs(&ir, seed, args.faults, costs) {
                        if case.passed {
                            report.passed += 1;
                        } else {
                            report.failed += 1;
                        }
                        entry.cases.push(case);
                    }
                }
                entry.ir_digest = Some(ir.ir_digest);
            }
            Err(error) => {
                // A static verification error takes precedence, then a missing binding.
                if load_exit == 0 || error.exit == 1 || (error.exit == 3 && load_exit == 2) {
                    load_exit = error.exit;
                }
                entry.error = Some(error.message);
            }
        }
        report.suites.push(entry);
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("simulation report serializes")
        );
    } else {
        for suite in &report.suites {
            if let Some(error) = &suite.error {
                eprintln!("{}", crate::terminal_text(error));
            }
            for case in suite.cases.iter().filter(|case| !case.passed) {
                eprintln!("{}", crate::terminal_text(&case.failure_summary()));
            }
        }
        println!("{} passed, {} failed", report.passed, report.failed);
    }
    if load_exit != 0 {
        load_exit
    } else if report.failed > 0 {
        2
    } else {
        0
    }
}
