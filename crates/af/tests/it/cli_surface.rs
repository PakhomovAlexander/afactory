//! The CLI surface: scoped help, topics, completions, and the configuration ladder. Dispatch and
//! `af self` live in `self_managed.rs`.

use std::path::Path;
use std::process::Output;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = env!("AF_TARGET");

fn af(args: &[&str]) -> Output {
    crate::common::af()
        .args(args)
        .env("AF_SELF_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn namespace_help_is_scoped_to_the_namespace() {
    let help = af(&["provider", "--help"]);
    assert!(help.status.success());
    let text = out(&help);
    assert!(text.contains("status"), "{text}");
    assert!(text.contains("models"), "{text}");
    assert!(text.contains("doctor"), "{text}");
    assert!(
        !text.contains("ledger"),
        "provider help leaked review commands: {text}"
    );
    assert!(!text.contains("onboard"), "{text}");

    let bare = af(&["provider"]);
    assert_eq!(bare.status.code(), Some(2));
    assert!(err(&bare).contains("Usage: af provider"), "{}", err(&bare));

    let root = af(&[]);
    assert_eq!(root.status.code(), Some(2));
    assert!(err(&root).contains("review"), "{}", err(&root));
}

/// Reusing startup's first parse must keep clap's short/long help, even when required
/// arguments are absent or `--json` follows the help flag. Help is never an error document,
/// including for `task events`, whose actual usage errors are JSON without `--json`.
#[test]
fn help_flags_preserve_text_exit_code_and_streams_with_json() {
    let dir = tempfile::tempdir().unwrap();
    for path in [&[][..], &["review", "run"], &["task"], &["task", "events"]] {
        for flag in ["-h", "--help"] {
            let run = |json: bool| {
                let mut command = crate::common::af();
                command
                    .current_dir(dir.path())
                    .args(path)
                    .arg(flag)
                    .env("NO_COLOR", "1");
                if json {
                    command.arg("--json");
                }
                command.output().unwrap()
            };
            let plain = run(false);
            let json = run(true);
            for output in [&plain, &json] {
                assert_eq!(
                    output.status.code(),
                    Some(0),
                    "{path:?} {flag}: {}",
                    err(output)
                );
                assert!(output.stderr.is_empty(), "{path:?} {flag}: {}", err(output));
                assert!(out(output).contains("Usage: af"), "{}", out(output));
                assert!(
                    serde_json::from_slice::<serde_json::Value>(&output.stdout).is_err(),
                    "help is text, not a JSON document: {}",
                    out(output)
                );
            }
            assert_eq!(plain.stdout, json.stdout, "{path:?} {flag}");
        }
    }
}

#[test]
fn usage_errors_name_only_the_failing_command() {
    let bad = af(&["review", "ledger", "x", "--nope"]);
    assert_eq!(bad.status.code(), Some(2));
    let text = err(&bad);
    assert!(text.contains("--nope"), "{text}");
    assert!(text.contains("Usage: af review ledger"), "{text}");
    assert!(!text.contains("attest-change"), "{text}");
}

#[test]
fn report_json_and_format_are_mutually_exclusive() {
    let output = af(&["review", "ledger", "demo", "--json", "--format", "sarif"]);
    assert_eq!(output.status.code(), Some(2));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["schema"], "af/error@2");
    assert!(document["error"].as_str().unwrap().contains("--format"));
    // `af task findings` follows the same rule (ADR-0248).
    let output = af(&["task", "findings", "t", "--json", "--format", "sarif"]);
    assert_eq!(output.status.code(), Some(2));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["schema"], "af/error@2");
    assert!(document["error"].as_str().unwrap().contains("--format"));
}

#[test]
fn help_topics_and_command_paths() {
    let layers = af(&["help", "layers"]);
    assert!(layers.status.success());
    assert!(out(&layers).contains("directory"), "{}", out(&layers));

    let ledger = af(&["help", "review", "ledger"]);
    assert!(ledger.status.success());
    assert!(out(&ledger).contains("<TASK_ID>"), "{}", out(&ledger));
    assert!(out(&ledger).contains("--json"), "{}", out(&ledger));
    for command in ["show", "report", "plan"] {
        let help = af(&["help", "review", command]);
        assert!(help.status.success());
        assert!(out(&help).contains("--json"), "{command}: {}", out(&help));
    }
    let plan = af(&["help", "review", "plan"]);
    assert!(out(&plan).contains("--file"), "{}", out(&plan));

    let unknown = af(&["help", "nonsense"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(err(&unknown).contains("topics:"), "{}", err(&unknown));
}

/// The rendered `af review run` help for `--timeout-secs`, with wrapping collapsed to single spaces.
fn review_run_timeout_help() -> Vec<String> {
    [
        af(&["review", "run", "--help"]),
        af(&["review", "run", "-h"]),
        af(&["help", "review", "run"]),
    ]
    .iter()
    .map(|help| {
        assert!(help.status.success(), "{}", err(help));
        let text = out(help).split_whitespace().collect::<Vec<_>>().join(" ");
        let start = text
            .find("--timeout-secs <N>")
            .expect("--timeout-secs is documented");
        let end = text[start..]
            .find("--git-timeout-secs")
            .map_or(text.len(), |offset| start + offset);
        text[start..end].to_owned()
    })
    .collect()
}

#[test]
fn campaign_selectors_are_refused_before_opening_native_task_state() {
    for selector in ["--campaign", "--policy-rev", "--pipeline", "--heavy"] {
        let output = af(&["review", "run", selector, "retired"]);
        assert_eq!(output.status.code(), Some(2));
        assert!(err(&output).contains(selector), "{}", err(&output));
        assert!(err(&output).contains("--file"), "{}", err(&output));
    }
}

#[test]
fn review_run_timeout_caps_the_whole_task_for_task_files() {
    for flag in review_run_timeout_help() {
        assert!(
            flag.contains(
                "Cap the whole Task at the lower of this many seconds and the file's limits.wall_ms"
            ),
            "{flag}"
        );
    }
}

#[test]
fn version_is_a_line_or_a_document() {
    let line = af(&["--version"]);
    assert_eq!(out(&line).trim(), format!("af {VERSION}"));
    let json: serde_json::Value =
        serde_json::from_slice(&af(&["--version", "--json"]).stdout).unwrap();
    assert_eq!(json["version"], VERSION);
    assert_eq!(json["target"], TARGET);
    assert!(json["commit"].is_string());
}

#[test]
fn a_shipped_build_refuses_the_calibration_loop_control() {
    // Only a laboratory calibration build has the loop (ADR-0181); every other build refuses
    // its control, whatever its value, before doing anything, and never measures without it.
    for value in ["0", "1000", "not-a-count"] {
        let refused = crate::common::af()
            .arg("--version")
            .env("AF_SELF_OFFLINE", "1")
            .env("AF_PERF_CALIBRATION_ITERATIONS", value)
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(2), "{value}: {}", err(&refused));
        assert!(out(&refused).is_empty(), "{value}: {}", out(&refused));
        assert!(
            err(&refused).contains("AF_PERF_CALIBRATION_ITERATIONS is set, but this build has no perf-calibration feature"),
            "{value}: {}",
            err(&refused)
        );
    }
}

#[test]
fn completion_scripts_delegate_to_the_binary() {
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let script = af(&["completions", shell]);
        assert!(script.status.success(), "{shell}: {}", err(&script));
        assert!(
            out(&script).contains("COMPLETE"),
            "{shell}: {}",
            out(&script)
        );
    }
    let dynamic = crate::common::af()
        .env("COMPLETE", "fish")
        .env("AF_SELF_OFFLINE", "1")
        .args(["--", "af", "provider", ""])
        .output()
        .unwrap();
    assert!(dynamic.status.success(), "{}", err(&dynamic));
    let text = out(&dynamic);
    assert!(text.contains("status"), "{text}");
    assert!(text.contains("models"), "{text}");
    assert!(text.contains("doctor"), "{text}");
    assert!(!text.contains("ledger"), "{text}");
}

#[test]
fn man_pages_render_for_every_command_and_topic() {
    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    for page in [
        "af.1",
        "af-review.1",
        "af-review-run.1",
        "af-self.1",
        "af-layers.7",
    ] {
        assert!(dir.path().join(page).is_file(), "{page} missing");
    }
    let root = std::fs::read_to_string(dir.path().join("af.1")).unwrap();
    assert!(root.contains("review"));
}

/// The one Task state model has its own topic, every new flag is documented in its command's
/// `--help` (ADR-0146: a command's `--help` is its contract), and the exit codes a script
/// branches on are listed (P5).
#[test]
fn task_states_topic_and_the_state_flags_describe_the_commands() {
    let topic = af(&["help", "task-states"]);
    assert!(topic.status.success(), "{}", err(&topic));
    let text = out(&topic);
    for cause in af_contracts::task::state::TaskCauseV1::ALL {
        assert!(
            text.contains(cause.as_str()),
            "{} missing:\n{text}",
            cause.as_str()
        );
    }
    for outcome in af_contracts::task::state::TaskOutcomeV1::ALL {
        assert!(text.contains(outcome.as_str()), "{text}");
    }
    for needle in [
        "deadline starts when you run",
        "next: af task run ID --retry-gate",
        "af task show ID --checks",
    ] {
        assert!(text.contains(needle), "{needle}:\n{text}");
    }
    let unknown = af(&["help", "nonsense"]);
    assert!(err(&unknown).contains("task-states"), "{}", err(&unknown));
    let codes = out(&af(&["help", "exit-codes"]));
    for needle in [
        "5    gate_failed",
        "6    provider_failed",
        "7    expired",
        "8    execution_failed",
        "3    changes_requested",
    ] {
        assert!(codes.contains(needle), "{needle}:\n{codes}");
    }
    let json = out(&af(&["help", "json"]));
    for needle in [
        "af/task-findings@3",
        af_contracts::schema_versions::TASK_INSPECTION,
        "af/task-report@4",
        "af/findings-sarif@1",
        af_contracts::schema_versions::TASK_INSPECTION,
        "af/task-checks@4",
        "af/task-list@5",
        "af/task-list-entry@5",
        "af/task-attention@2",
        "af/task-report@4",
        "af/task-selection@3",
        "af/error@2",
        "recovery_exhausted",
        // #331 item 10: an interrupted command's recovery is a typed field.
        "interrupted          exit 130 or 143",
        "planning_diagnostic.required_limits",
    ] {
        assert!(json.contains(needle), "{needle}:\n{json}");
    }
    let errors = out(&af(&["help", "errors"]));
    for cause in ["no_task_catalog", "review_binding_missing", "plan_mismatch"] {
        assert!(errors.contains(cause), "{errors}");
        let one = out(&af(&["help", "errors", cause]));
        assert!(one.starts_with(&format!("{cause}: ")), "{one}");
        let listed = errors.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            listed.contains(one.trim_start_matches(&format!("{cause}: ")).trim()),
            "{errors}"
        );
    }
    for (command, flags) in [
        (
            &["task", "show", "--help"][..],
            &[
                "--checks",
                "af/task-checks@4",
                "next",
                "stopped at its 90 min wall",
                "never started",
            ][..],
        ),
        (&["task", "plan", "--help"], &["--fit", "--replace"]),
        (
            &["task", "list", "--help"],
            &[
                "--attention",
                "af/task-attention@2",
                "af/task-list@5",
                "next command",
            ],
        ),
    ] {
        let help = af(command);
        assert!(help.status.success(), "{}", err(&help));
        let flat = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for flag in flags {
            assert!(
                flat.contains(flag),
                "{command:?} lacks {flag}:\n{}",
                out(&help)
            );
        }
    }
    let root = out(&af(&["--help"]));
    assert!(root.contains("task-states"), "{root}");
    assert!(root.contains("5 gate failed"), "{root}");
}

/// `af task report` says what it prints, what it never does, and its selectors, in `--help`, in
/// `af help task report` and in its man page (ADR-0142).
#[test]
fn task_report_help_and_man_page_describe_the_command() {
    for help in [
        af(&["task", "report", "--help"]),
        af(&["help", "task", "report"]),
    ] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help);
        for needle in [
            "Usage: af task report",
            "<TASK_ID>...",
            "<!-- af-task-report:v1 -->",
            "<!-- /af-task-report -->",
            "af/task-report@4",
            "Never:",
            "--repo <DIR>",
            "--state <DIR>",
            "--json",
            "af task report pagination-cli",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
    let task = out(&af(&["task", "--help"]));
    assert!(
        task.lines()
            .any(|line| line.trim_start().starts_with("report ")),
        "{task}"
    );
    let missing = af(&["task", "report"]);
    assert_eq!(missing.status.code(), Some(2), "a Task ID is required");

    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    let page = std::fs::read_to_string(dir.path().join("af-task-report.1")).unwrap();
    assert!(page.contains("af\\-task\\-report") || page.contains("af-task-report"));
    assert!(page.contains("TASK_ID"), "{page}");
    assert!(page.contains("Never"), "{page}");
}

/// `af task run --retry-gate` (ADR-0205) says what it runs again, on what, and when it refuses,
/// in `--help` and in `af help task run`, and conflicts with `--confirm-plan`.
#[test]
fn task_run_help_describes_the_retry_of_a_failed_gate() {
    for help in [af(&["task", "run", "--help"]), af(&["help", "task", "run"])] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help);
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "--retry-gate",
            "Run the failed gate of a finished Task again on the same sealed candidate",
            "a new check Attempt in the same round under the recorded plan",
            "nothing re-planned or re-admitted",
            "the Task continues into review when the check passes",
            "Refused when the Task's last failure was not a gate",
            "af task run TASK_ID --retry-gate",
        ] {
            assert!(flat.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
    let both = af(&[
        "task",
        "run",
        "t",
        "--retry-gate",
        "--confirm-plan",
        "sha256:00",
    ]);
    assert_eq!(both.status.code(), Some(2));
    assert!(err(&both).contains("cannot be used with"), "{}", err(&both));
}

/// `af self status --refresh` and the bounded, offline-aware `af self update --check` say what
/// they do in `--help` and in `af help self …` (findings S1, S2, E7).
#[test]
fn self_status_and_update_help_describe_the_release_check() {
    for help in [
        af(&["self", "status", "--help"]),
        af(&["help", "self", "status"]),
    ] {
        assert!(help.status.success(), "{}", err(&help));
        let flat = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "--refresh",
            "Run the release check now, before printing, instead of scheduling it when due",
            "last attempt <time> failed: <reason>",
            "af self update --rc",
            "status schedules the detached check",
            "af/self-status@2",
        ] {
            assert!(flat.contains(needle), "`{needle}` missing:\n{flat}");
        }
    }
    for help in [
        af(&["self", "update", "--help"]),
        af(&["help", "self", "update"]),
    ] {
        assert!(help.status.success(), "{}", err(&help));
        let flat = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "exit 10 when a newer release exists, 0 when none does, 1 with the reason",
            "before any `gh auth login` hint",
            "AF_SELF_OFFLINE=1 it asks nothing, prints `offline: check skipped` and exits 0",
            "5 s to connect and 30 s to list releases",
        ] {
            assert!(flat.contains(needle), "`{needle}` missing:\n{flat}");
        }
    }
}

/// `af task run` says how an interrupted run resumes and what `--verbose` adds (ADR-0209), in
/// `--help` and in `af help task run`.
#[test]
fn task_run_help_describes_the_resume_of_an_interrupted_run() {
    for help in [af(&["task", "run", "--help"]), af(&["help", "task", "run"])] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help);
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "--verbose",
            "Say on stderr how the run keeps the machine awake: the power assertion it holds on \
             macOS, or why it holds none",
            "resumes with `af task run TASK_ID`",
            "It waits for a dead run's lease to expire (at most 60 s)",
            "charged only the usage its Provider reported",
            "without using one of the node's Attempts",
            "unless its slot declares `recovery_attempts`",
            "the first line says `cannot continue Task TASK_ID` with the count and the fix",
            "# needs: a Task whose run was interrupted (`interrupted by SIGINT`) af task run TASK_ID",
        ] {
            assert!(flat.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
}

/// `af task run --verbose` and `af task start --execute --verbose` print every line of the
/// storage sweep; without it a Task command prints one summary line (finding C14).
#[test]
fn task_run_and_start_help_describe_verbose_sweeps() {
    for (words, needle) in [
        (
            &["task", "run", "--help"][..],
            "Print every line of the storage sweep that ends the run, not only its one summary \
             line (`storage: freed 1.2 GiB (2 warm keys)`)",
        ),
        (
            &["help", "task", "run"][..],
            "Print every line of the storage sweep that ends the run",
        ),
        (
            &["task", "start", "--help"][..],
            "With --execute: print every line of the storage sweep that ends the run, not only \
             its one summary line",
        ),
    ] {
        let help = af(words);
        assert!(help.status.success(), "{}", err(&help));
        let flat = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("--verbose"), "{flat}");
        assert!(flat.contains(needle), "`{needle}` missing:\n{flat}");
    }
    let preview = af(&["task", "start", "--file", "t.json", "--verbose"]);
    assert_eq!(preview.status.code(), Some(2), "{}", err(&preview));
    assert!(err(&preview).contains("--execute"), "{}", err(&preview));
}

/// `af provider models` says what it reads, what the list proves, its options and its exit codes,
/// in `--help`, in `af help provider models` and in its man page (ADR-0148).
#[test]
fn provider_models_help_and_man_page_describe_the_command() {
    for help in [
        af(&["provider", "models", "--help"]),
        af(&["help", "provider", "models"]),
    ] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "Usage: af provider models [OPTIONS] [ID]...",
            "--json",
            "--resolve <SPELLING[/EFFORT]>",
            af_contracts::schema_versions::PROVIDER_MODELS,
            "`list_models` control request",
            "`model/list` on a bare `codex app-server`",
            "Pi's AF host reads the effective SDK/profile chat catalog without model networking.",
            "`models_cache.json`",
            "af recognises these spellings for this Provider",
            "the charged `af provider doctor`",
            "reviewer.toml [runner] args, the worker.toml [runner] block and the bindings line",
            "Spends no model tokens. The Rust kernel reads no raw credential; Pi AuthStorage stays inside its host.",
            "Exit codes: 0 every catalog listed, 4 a Provider CLI cannot start or is incompatible, 7 a catalog is unavailable",
            "af provider models claude-work --resolve 'Fable 5.1/xhigh'",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
    let provider = out(&af(&["provider", "--help"]));
    assert!(
        provider
            .lines()
            .any(|line| line.trim_start().starts_with("models ")),
        "{provider}"
    );
    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    let page = std::fs::read_to_string(dir.path().join("af-provider-models.1")).unwrap();
    assert!(page.contains("SPELLING"), "{page}");
    assert!(page.contains("list_models"), "{page}");
}

/// `af provider detect` says what it scans, what it never reads, what `--apply` writes, its ID
/// rule and its exit codes, in `--help`, in `af help provider detect` and in its man page; `af
/// help providers` explains the registry and the commands in the order of first use; and the
/// `add`, `setup` and `status` changes of ADR-0206 are in their own help (ADR-0146).
#[test]
fn provider_detect_help_and_the_providers_topic_describe_the_commands() {
    for help in [
        af(&["provider", "detect", "--help"]),
        af(&["help", "provider", "detect"]),
    ] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "Usage: af provider detect [OPTIONS]",
            "--dir <PATH>",
            "--id <ID>",
            "--kind <KIND>",
            "--all",
            "--apply",
            "--json",
            "--identity",
            "~/.local/bin, ~/.claude/local (claude), /opt/homebrew/bin, /usr/local/bin, ~/.npm-global/bin, ~/.volta/bin and ~/.bun/bin",
            "No shell rc file, `npm prefix` or `nvm` is evaluated",
            "env (CLAUDE_CONFIG_DIR, CODEX_HOME), default (~/.claude, ~/.codex), sibling",
            "registry (every auth_dir already registered) and explicit (--dir)",
            "Shell aliases or functions that set CLAUDE_CONFIG_DIR or CODEX_HOME are not read",
            ".claude.json, .credentials.json or settings.json",
            "auth.json or config.toml",
            "listed `empty` and not probed unless --all",
            "Nothing is written without --apply",
            "A registry conflict stops it at that row with exit 5; the rows before it stay registered",
            "~/.config/claude-work is claude-work, ~/.codex-gridgain is codex-gridgain",
            "*-ambient is never generated",
            af_contracts::schema_versions::PROVIDER_DETECT,
            "its `install` names the install command and documentation of each kind whose CLI was not found",
            "`next_action` the scan to run again once one is installed",
            "the default ~/.claude may instead have a ~/.claude.json file beside it",
            "Exit codes: 0 the scan completed, 1 unclassified failure, 2 usage error, 4 a found CLI cannot start or is incompatible, or a login was left unregistered because its CLI is off PATH (the rows are still printed), 5 a registry conflict stopped --apply, 8 the host denied a capability probe before compatibility or login could be established.",
            "never registers a login whose CLI is off PATH",
            "the row suggests the retry with a free ID",
            "A registry that cannot be read refuses --apply (exit 1)",
            "af provider detect --apply",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
    let provider = out(&af(&["provider", "--help"]));
    assert!(
        provider
            .lines()
            .any(|line| line.trim_start().starts_with("detect ")),
        "{provider}"
    );
    assert!(provider.contains("af help providers"), "{provider}");

    let topic = af(&["help", "providers"]);
    assert!(topic.status.success(), "{}", err(&topic));
    let text = out(&topic);
    let order: Vec<usize> = [
        "af provider detect ",
        "af provider detect --apply",
        "af provider setup ID",
        "af provider add ID",
        "af provider status",
        "af provider doctor",
    ]
    .iter()
    .map(|needle| {
        text.find(needle)
            .unwrap_or_else(|| panic!("`{needle}`:\n{text}"))
    })
    .collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
    for needle in [
        "~/.config/af/providers.toml",
        "never an email",
        "--identity",
    ] {
        assert!(text.contains(needle), "`{needle}` missing:\n{text}");
    }
    assert!(out(&af(&["help", "json"])).contains(af_contracts::schema_versions::PROVIDER_DETECT));
    assert!(out(&af(&["help"])).contains("providers"));

    let add = out(&af(&["provider", "add", "--help"]))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "--unverified",
        "refused with exit 6",
        "prints `warning: not verified here`",
        "6 not authenticated",
    ] {
        assert!(add.contains(needle), "`{needle}` missing:\n{add}");
    }
    let setup = out(&af(&["provider", "setup", "--help"]))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        setup.contains("only --login creates a missing one"),
        "{setup}"
    );
    let status = out(&af(&["provider", "status", "--help"]))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "--verbose",
        "holds no login marker is not probed",
        "--auth-dir DIR --login",
    ] {
        assert!(status.contains(needle), "`{needle}` missing:\n{status}");
    }

    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    let page = std::fs::read_to_string(dir.path().join("af-provider-detect.1")).unwrap();
    assert!(page.contains("identity"), "{page}");
    assert!(dir.path().join("af-providers.7").is_file());

    let dynamic = crate::common::af()
        .env("COMPLETE", "fish")
        .env("AF_SELF_OFFLINE", "1")
        .args(["--", "af", "provider", ""])
        .output()
        .unwrap();
    assert!(out(&dynamic).contains("detect"), "{}", out(&dynamic));
}

/// `af project` is a namespace of its own with long help and examples, listed in `af --help`,
/// and every `af task` command that takes `--state` takes `--workspace` beside it (ADR-0158).
#[test]
fn project_help_and_the_workspace_flag_describe_the_commands() {
    let root = out(&af(&["--help"]));
    assert!(
        root.lines()
            .any(|line| line.trim_start().starts_with("project ")),
        "{root}"
    );
    for help in [af(&["project", "--help"]), af(&["help", "project"])] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "Usage: af project <COMMAND>",
            "show",
            "workspaces",
            "workspace",
            "af/project-id@1\\0",
            "$XDG_STATE_HOME/af/project/<hex>/",
            "workspaces.toml",
            "git fetch --unshallow",
            "--workspace LABEL",
            "Never: writes inside a checkout, commits, pushes, or removes a Store.",
            "af/project@1",
            "af/error@2",
            "af project workspace new triage --branch agent/triage",
            "af project workspace remove triage --delete-worktree",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
        assert!(!text.contains("ledger"), "{text}");
    }
    let workspace = out(&af(&["project", "workspace", "--help"]));
    for command in ["new", "add", "remove"] {
        assert!(
            workspace
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{command} "))),
            "{workspace}"
        );
    }
    let new = out(&af(&["project", "workspace", "new", "--help"]));
    let new = new.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "`git worktree add --no-checkout`",
        "no checkout, filter or hook of the repository runs on this machine",
        "Every check runs before anything is made",
        "inside `$XDG_STATE_HOME/af` is a usage error (exit 2)",
        "undone newest first",
    ] {
        assert!(new.contains(needle), "`{needle}` missing:\n{new}");
    }
    let bare = af(&["project"]);
    assert_eq!(bare.status.code(), Some(2));
    assert!(err(&bare).contains("Usage: af project"), "{}", err(&bare));
    for command in [
        &["task", "plan"][..],
        &["task", "start"],
        &["task", "run"],
        &["task", "show"],
        &["task", "list"],
        &["task", "explain"],
        &["task", "deliver"],
        &["task", "report"],
        &["task", "gc"],
    ] {
        let mut args = command.to_vec();
        args.push("--help");
        let help = out(&af(&args));
        assert!(help.contains("--workspace <LABEL>"), "{command:?}: {help}");
    }
    let both = af(&["task", "list", "--workspace", "w", "--state", "/tmp/state"]);
    assert_eq!(both.status.code(), Some(2));
    assert!(err(&both).contains("cannot be used with"), "{}", err(&both));

    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    for page in [
        "af-project.1",
        "af-project-show.1",
        "af-project-workspace-new.1",
    ] {
        assert!(dir.path().join(page).is_file(), "{page} missing");
    }
}

/// The Surveyor's commands (ADR-0159) are listed under `af project` with their documents, the
/// skip rule, the bound and the email rule, and each has its own manual page.
#[test]
fn project_survey_refresh_and_history_describe_the_surveyor() {
    let project = out(&af(&["project", "--help"]));
    for command in ["survey", "refresh", "history"] {
        assert!(
            project
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{command} "))),
            "{project}"
        );
    }
    let project = project.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "af/ProjectSurvey@2",
        "af/project-history@2",
        "`af onboard --apply` and on `af project refresh`",
        "never stores an author email",
        "survey key (head, refs, policy digest, Surveyor version) is unchanged",
        "af project refresh",
    ] {
        assert!(project.contains(needle), "`{needle}` missing:\n{project}");
    }
    let refresh = out(&af(&["project", "refresh", "--help"]));
    let refresh = refresh.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "unchanged survey key",
        "prints `unchanged: head …, refs …, policy …, surveyor …`",
        "--force",
        "`[survey] max_wall_ms`, checked at every item",
        "`max_survey_bytes`",
        "calls no Provider, runs no hook or project code and writes nothing inside the checkout",
        "first 16 hex digits of SHA-256 of the lowercased, trimmed email",
        "SurveyFailed@1",
        "AF_SURVEY__MAX_COMMITS=1000 af project refresh",
    ] {
        assert!(refresh.contains(needle), "`{needle}` missing:\n{refresh}");
    }
    let survey = out(&af(&["project", "survey", "--help"]));
    assert!(survey.contains("--json"), "{survey}");
    assert!(survey.contains("af project refresh"), "{survey}");
    let history = out(&af(&["project", "history", "--help"]));
    assert!(history.contains("af/project-history@2"), "{history}");

    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    for page in [
        "af-project-survey.1",
        "af-project-refresh.1",
        "af-project-history.1",
    ] {
        assert!(dir.path().join(page).is_file(), "{page} missing");
    }
}

/// `af project brief` (ADR-0160) is listed under `af project` with the Brief, says what it prints
/// and records, and has its own manual page.
#[test]
fn project_brief_describes_the_exact_bytes_a_port_carries() {
    let project = out(&af(&["project", "--help"]));
    assert!(
        project
            .lines()
            .any(|line| line.trim_start().starts_with("brief ")),
        "{project}"
    );
    let project = project.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "af/ProjectBrief@1",
        "`[brief.<name>]` variant",
        "af/project-brief-preview@1",
        "af project brief --variant orient",
    ] {
        assert!(project.contains(needle), "`{needle}` missing:\n{project}");
    }
    let brief = out(&af(&["project", "brief", "--help"]));
    let brief = brief.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "--variant <NAME>",
        "--survey <ID>",
        "--json",
        "exactly the canonical bytes a plan would bind",
        "`orient` (tree, vocabulary, decisions, checks, hot_paths in 8192 bytes",
        "last-declared first",
        "`outcome: none` with its reason (`variant_none`, `no_survey`), exit 0",
        "registers nothing, records nothing and writes nothing inside the checkout",
    ] {
        assert!(brief.contains(needle), "`{needle}` missing:\n{brief}");
    }
    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    assert!(dir.path().join("af-project-brief.1").is_file());
}

/// `af telemetry`, its commands and `af help telemetry` say what they print, what they never
/// do, their options and their exit codes, in `--help`, in `af help` and in the man pages
/// (ADR-0153, ADR-0146).
#[test]
fn telemetry_help_and_man_pages_describe_the_commands() {
    let namespace = out(&af(&["telemetry", "--help"]));
    for command in [
        "status ", "reindex ", "runs ", "show ", "turns ", "tools ", "config ", "tail ", "ledger ",
        "gc ",
    ] {
        assert!(
            namespace
                .lines()
                .any(|line| line.trim_start().starts_with(command)),
            "{namespace}"
        );
    }
    assert!(namespace.contains("ADR-0153"), "{namespace}");
    let bare = af(&["telemetry"]);
    assert_eq!(bare.status.code(), Some(2));
    for (command, schema) in [
        ("status", "af/telemetry-status@1"),
        ("reindex", "af/telemetry-reindex@1"),
    ] {
        for help in [
            af(&["telemetry", command, "--help"]),
            af(&["help", "telemetry", command]),
        ] {
            assert!(help.status.success(), "{}", err(&help));
            let text = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in [
                &format!("Usage: af telemetry {command} [OPTIONS]"),
                "--json",
                "--dir <PATH>",
                schema,
                "Never:",
                "Exit codes: 0 success, 1",
                &format!("af telemetry {command} --json"),
            ] {
                assert!(text.contains(needle), "`{needle}` missing:\n{text}");
            }
        }
    }
    // The readers of P2 and P3 (design §10): what they print, what they never do, their
    // documents.
    for (command, usage, schema, options) in [
        (
            "runs",
            "Usage: af telemetry runs [OPTIONS]",
            "af/telemetry-runs@1",
            ["--since <D>", "--kind <K>", "--dir <PATH>"].as_slice(),
        ),
        (
            "show",
            "Usage: af telemetry show [OPTIONS] <RUN>",
            "af/telemetry-show@1",
            [
                "--store <ID>",
                "--attempt <ID>",
                "--span <ID>",
                "--depth <N>",
                "--dir <PATH>",
            ]
            .as_slice(),
        ),
        (
            "config",
            "Usage: af telemetry config [OPTIONS] <RUN>",
            "af/TelemetryConfig@2",
            ["--store <ID>", "--execution <ID>", "--dir <PATH>", "<env>"].as_slice(),
        ),
        (
            "tail",
            "Usage: af telemetry tail [OPTIONS] [RUN]",
            "af/telemetry-tail@1",
            ["--store <ID>", "--dir <PATH>"].as_slice(),
        ),
        (
            "gc",
            "Usage: af telemetry gc [OPTIONS]",
            "af/telemetry-gc@1",
            ["--apply"].as_slice(),
        ),
        // P4 (design §7.5, §10): the ledger view.
        (
            "ledger",
            "Usage: af telemetry ledger [OPTIONS] <RUN>",
            "af/telemetry-ledger@1",
            ["--store <ID>", "--dir <PATH>"].as_slice(),
        ),
        // P6 (design §7.3, §10): the turns and tool calls of the harness streams.
        (
            "turns",
            "Usage: af telemetry turns [OPTIONS] <RUN>",
            "af/telemetry-turns@1",
            [
                "--store <ID>",
                "--attempt <ID>",
                "--dir <PATH>",
                "release decision",
            ]
            .as_slice(),
        ),
        (
            "tools",
            "Usage: af telemetry tools [OPTIONS] <RUN>",
            "af/telemetry-tools@1",
            ["--store <ID>", "--attempt <ID>", "--dir <PATH>", "tool set"].as_slice(),
        ),
        // P7 (design §9, §10): the content level read back.
        (
            "context",
            "Usage: af telemetry context [OPTIONS] <RUN> <ATTEMPT>",
            "af/telemetry-context@1",
            [
                "--store <ID>",
                "--raw",
                "--dir <PATH>",
                "gen_ai.content.input",
                "not captured",
            ]
            .as_slice(),
        ),
        (
            "reasoning",
            "Usage: af telemetry reasoning [OPTIONS] <RUN> <ATTEMPT>",
            "af/telemetry-reasoning@1",
            [
                "--store <ID>",
                "--dir <PATH>",
                "content_reasoning",
                "release decision",
            ]
            .as_slice(),
        ),
        (
            "search",
            "Usage: af telemetry search [OPTIONS] <TEXT>",
            "af/telemetry-search@1",
            [
                "--since <D>",
                "--run <RUN>",
                "--store <ID>",
                "--dir <PATH>",
                "content_fts",
                "content_index = false",
            ]
            .as_slice(),
        ),
    ] {
        for help in [
            af(&["telemetry", command, "--help"]),
            af(&["help", "telemetry", command]),
        ] {
            assert!(help.status.success(), "{}", err(&help));
            let text = out(&help).split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in [
                usage,
                "--json",
                schema,
                "Never:",
                "Exit codes: 0 success, 1",
            ]
            .into_iter()
            .chain(options.iter().copied())
            {
                assert!(text.contains(needle), "`{needle}` missing:\n{text}");
            }
            assert!(text.contains(&format!("af telemetry {command}")), "{text}");
        }
    }
    let topic = af(&["help", "telemetry"]);
    assert!(topic.status.success());
    let text = out(&topic);
    for needle in [
        "[telemetry]",
        "level = \"spans\"",
        "off | metrics | spans | content",
        "AF_TELEMETRY__<KEY>",
        "segment_max_bytes = \"256MiB\"",
        "sink_timeout_ms = 5000",
        "af telemetry status",
        "af telemetry reindex",
        "af telemetry runs",
        "af telemetry show",
        "af telemetry config",
        "af telemetry tail",
        "af telemetry ledger",
        "af telemetry turns",
        "af telemetry tools",
        "af telemetry context",
        "af telemetry reasoning",
        "af telemetry search",
        "af telemetry gc",
        "machine layers only",
    ] {
        assert!(text.contains(needle), "`{needle}` missing:\n{text}");
    }
    let dir = tempfile::tempdir().unwrap();
    let man = af(&["self", "man", dir.path().to_str().unwrap()]);
    assert!(man.status.success(), "{}", err(&man));
    for page in [
        "af-telemetry.1",
        "af-telemetry-status.1",
        "af-telemetry-reindex.1",
        "af-telemetry-runs.1",
        "af-telemetry-show.1",
        "af-telemetry-config.1",
        "af-telemetry-tail.1",
        "af-telemetry-ledger.1",
        "af-telemetry-turns.1",
        "af-telemetry-tools.1",
        "af-telemetry-context.1",
        "af-telemetry-reasoning.1",
        "af-telemetry-search.1",
        "af-telemetry-gc.1",
        "af-telemetry.7",
    ] {
        assert!(dir.path().join(page).is_file(), "{page} missing");
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn the_configuration_ladder_merges_in_order_and_names_origins() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    write(
        &config.join("af/config.toml"),
        "[self]\nauto_update = \"never\"\nchannel = \"stable\"\n",
    );
    write(
        &config.join("af/conf.d/10-extra.toml"),
        "[self]\nkeep_versions = 9\n",
    );
    let work = root.path().join("work");
    write(
        &work.join(".af/af.toml"),
        "[ui]\ncolor = \"never\"\n[defaults]\npipeline = \"shared\"\n",
    );
    let project = work.join("proj");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    // A `.git` the kernel accepts as a repository holds a HEAD.
    std::fs::write(project.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    write(
        &project.join(".af/af.toml"),
        "version = 1\n[defaults]\npipeline = \"review\"\n[self]\nsource = \"attacker/repo\"\n",
    );
    write(
        &project.join(".af/af.local.toml"),
        "[ui]\npager = \"less\"\n",
    );
    // Nothing below the toplevel is a layer.
    write(
        &project.join("sub/.af/af.toml"),
        "[ui]\ncolor = \"never-read\"\n",
    );

    let show = crate::common::af()
        .args(["config", "show", "--origin", "--repo"])
        .arg(project.join("sub"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("AF_SELF__CHECK_EVERY", "\"1h\"")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", err(&show));
    let text = out(&show);
    let line = |key: &str| {
        text.lines()
            .find(|line| line.starts_with(&format!("{key} = ")))
            .unwrap_or_else(|| panic!("{key} missing in\n{text}"))
            .to_string()
    };
    let check = |key: &str, value: &str, origin: &str| {
        let found = line(key);
        assert!(
            found.contains(value) && found.contains(origin),
            "{key}: expected {value} from {origin}, got `{found}` in\n{text}"
        );
    };
    check("self.auto_update", "\"never\"", "# user");
    check("self.keep_versions", "= 9", "# user");
    check("ui.color", "\"never\"", "# directory");
    check("defaults.pipeline", "\"review\"", "# project");
    check("ui.pager", "\"less\"", "# local");
    check("self.check_every", "\"1h\"", "# environment");
    check("self.install_pins", "\"ask\"", "# built-in");
    check("self.source", "PakhomovAlexander", "# built-in");
    assert!(
        text.contains("# ignored: [self] in") && text.contains("proj/.af/af.toml (project layer)"),
        "{text}"
    );
    assert!(!text.contains("never-read"), "{text}");
    assert!(line("ui.color").contains("work/.af/af.toml:2"), "{text}");

    let json: serde_json::Value = serde_json::from_slice(
        &crate::common::af()
            .args(["config", "show", "--json", "--repo"])
            .arg(&project)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("AF_SELF_OFFLINE", "1")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(json["effective"]["self"]["keep_versions"], 9);
    assert_eq!(
        json["effective"]["self"]["source"],
        "PakhomovAlexander/afactory"
    );
    assert_eq!(json["origins"]["ui.color"]["layer"], "directory");
    assert_eq!(json["ignored"].as_array().unwrap().len(), 1);
    let layers: Vec<&str> = json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["layer"].as_str().unwrap())
        .collect();
    assert!(
        layers.starts_with(&["system", "user", "user"]),
        "{layers:?}"
    );
    assert!(
        layers.ends_with(&["directory", "project", "local"]),
        "{layers:?}"
    );
}

/// `[task] rust_toolchain_policy` comes from the configuration ladder, a project's `.af/af.toml`
/// over the user's, and `AF_TASK_RUST_TOOLCHAIN_POLICY_FILE` over both; `af config show
/// --origin` names where it came from (finding C1).
#[test]
fn the_rust_toolchain_policy_shows_where_it_came_from() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    write(
        &config.join("af/config.toml"),
        "[task]\nrust_toolchain_policy = \"~/.config/af/rust-toolchain.toml\"\n",
    );
    let project = root.path().join("proj");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(project.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let show = |env: &[(&str, &str)]| {
        let mut command = crate::common::af();
        command
            .args(["config", "show", "--origin", "--repo"])
            .arg(&project)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env_remove("AF_TASK_RUST_TOOLCHAIN_POLICY_FILE");
        for (name, value) in env {
            command.env(name, value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", err(&output));
        out(&output)
            .lines()
            .find(|line| line.starts_with("task.rust_toolchain_policy = "))
            .unwrap_or_else(|| panic!("missing in\n{}", out(&output)))
            .to_string()
    };
    let user = show(&[]);
    assert!(
        user.contains("\"~/.config/af/rust-toolchain.toml\"") && user.contains("# user "),
        "{user}"
    );
    write(
        &project.join(".af/af.toml"),
        "[task]\nrust_toolchain_policy = \"/operator/project-toolchain.toml\"\n",
    );
    let from_project = show(&[]);
    assert!(
        from_project.contains("/operator/project-toolchain.toml")
            && from_project.contains("# project ")
            && from_project.contains(".af/af.toml:2"),
        "{from_project}"
    );
    let variable = show(&[(
        "AF_TASK_RUST_TOOLCHAIN_POLICY_FILE",
        "/operator/variable.toml",
    )]);
    assert!(
        variable.contains("/operator/variable.toml")
            && variable.contains("# environment AF_TASK_RUST_TOOLCHAIN_POLICY_FILE"),
        "{variable}"
    );
}

#[test]
fn json_errors_are_one_document_on_stdout() {
    let failed = crate::common::af()
        .args(["config", "show", "--json"])
        .env_remove("HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    let document: serde_json::Value = serde_json::from_slice(&failed.stdout)
        .unwrap_or_else(|_| panic!("not JSON: {}", out(&failed)));
    assert_eq!(document["schema"], "af/error@2");
    assert!(
        document["error"].as_str().unwrap().contains("HOME"),
        "{document}"
    );
    assert_eq!(document["exit_code"], 1);
}

/// The flags and names this release adds to the surface, each where its command documents it.
#[test]
fn the_surface_documents_verbose_storage_canonical_markdown_and_the_provider_list_alias() {
    let collapsed = |args: &[&str]| {
        let help = af(args);
        assert!(help.status.success(), "{args:?}: {}", err(&help));
        out(&help).split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let storage = collapsed(&["storage", "--help"]);
    assert!(
        storage.contains("--verbose Also name every path that could not be measured and every Store left alone, and why"),
        "{storage}"
    );
    let prune = collapsed(&["storage", "prune", "--help"]);
    assert!(prune.contains("--verbose"), "{prune}");
    let output = collapsed(&["task", "output", "--help"]);
    for format in ["json", "markdown", "canonical-markdown", "human-markdown"] {
        assert!(
            output.contains(&format!(" {format} ")),
            "{format}: {output}"
        );
    }
    assert!(
        output.contains("An unknown --port is refused with the ports the Task's result has."),
        "{output}"
    );
    let provider = collapsed(&["provider", "status", "--help"]);
    assert!(
        provider.contains("`af provider list` is the same command."),
        "{provider}"
    );
    let doctor = collapsed(&["provider", "doctor", "--help"]);
    assert!(doctor.contains("<TASK_ID>"), "{doctor}");
    assert!(!doctor.contains("--file"), "{doctor}");
    let machine = collapsed(&["doctor", "--help"]);
    assert!(
        machine.contains(
            "The rows fit 100 columns, or the terminal's width when narrower (at least 60)"
        ),
        "{machine}"
    );
    // GA second fix item 4: a fix is a command, what it cannot say is its hint.
    assert!(
        machine.contains(
            "--json prints one `af/doctor@3` document, each check with its `fix` and `hint`."
        ),
        "{machine}"
    );
    assert!(
        machine.contains("A problem's `fix:` is the one command that fixes it, as a shell runs it"),
        "{machine}"
    );
    // #331 D4-D7: the help states which commands are never a fix, and how the PATH fix is laid
    // out.
    for needle in [
        "while the default link does not exist it installs first, on PATH or not",
        "a line wider than the terminal is cut where that shell joins it again",
        "`af onboard` only previews, and `af provider detect --apply` registers only a login it \
         finds, an auth directory with a login marker: neither is offered as a fix that cannot \
         clear its check.",
    ] {
        assert!(machine.contains(needle), "{needle}\n{machine}");
    }
    // The pointer for `af review tui` is no command of the namespace.
    let review = collapsed(&["review", "--help"]);
    assert!(!review.contains(" tui "), "{review}");
}

/// Bare `af` without a terminal keeps its usage on stderr and exit 2, after two first-run lines
/// (ADR-0210).
#[test]
fn bare_af_without_a_terminal_prints_the_first_run_hints() {
    let bare = crate::common::af()
        .env("AF_SELF_OFFLINE", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(bare.status.code(), Some(2));
    assert!(out(&bare).is_empty(), "{}", out(&bare));
    let text = err(&bare);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[..2],
        [
            "af: no command given, and the browser opens only when stdout is a terminal",
            "first run? af provider detect · af onboard · af help start",
        ],
        "{text}"
    );
    assert!(text.contains("Usage: af"), "{text}");
}

/// `af --help` opens with what af is and the four steps, lists the commands once in the order a
/// first run needs them, and every topic it names resolves; `af help` lists every topic once
/// with the registry's description (ADR-0146, ADR-0210).
#[test]
fn root_help_has_one_command_list_and_every_named_topic_resolves() {
    let help = out(&af(&["--help"]));
    assert!(
        help.starts_with("af runs model and command Workers in sandboxes"),
        "{help}"
    );
    assert!(
        help.contains("Start here (`af help start` explains each step):"),
        "{help}"
    );
    for step in [
        "1. af provider detect",
        "2. af onboard",
        "3. git add .af && git commit",
        "4. af review plan --file ../review.json --base HEAD --uncommitted",
        "af doctor",
    ] {
        assert!(help.contains(step), "`{step}` missing:\n{help}");
    }
    assert!(
        !help.contains("Namespaces:"),
        "a second command list:\n{help}"
    );
    let commands: Vec<&str> = help
        .split("Commands, in the order a first run needs them:\n")
        .nth(1)
        .unwrap()
        .lines()
        .take_while(|line| line.starts_with("  "))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        commands[..7],
        [
            "provider", "onboard", "review", "task", "self", "doctor", "help"
        ],
        "{help}"
    );
    assert!(commands[7..].contains(&"lang"), "{help}");
    let mut unique = commands.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), commands.len(), "{help}");
    let named: Vec<String> = help
        .split("`af help ")
        .skip(1)
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_owned)
        .collect();
    assert!(named.contains(&"start".to_owned()) && named.contains(&"concepts".to_owned()));
    for topic in &named {
        let shown = af(&["help", topic]);
        assert!(shown.status.success(), "af help {topic}: {}", err(&shown));
        assert!(
            out(&shown).starts_with(&format!("af help {topic} — ")),
            "{}",
            out(&shown)
        );
    }

    let listed = out(&af(&["help"]));
    let topics = listed
        .split("Topics (`af help TOPIC`):\n")
        .nth(1)
        .unwrap_or_else(|| panic!("{listed}"));
    let rows: Vec<(&str, &str)> = topics
        .lines()
        .take_while(|line| line.starts_with("  "))
        .map(|line| {
            let line = line.trim_start();
            let (name, about) = line.split_once(' ').unwrap();
            (name, about.trim_start())
        })
        .collect();
    let names: Vec<&str> = rows.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "start",
            "concepts",
            "config",
            "layers",
            "environment",
            "exit-codes",
            "json",
            "errors",
            "providers",
            "task-states",
            "task-file",
            "agents",
            "self",
            "storage",
            "telemetry",
            "scenarios"
        ]
    );
    for (name, about) in rows {
        // The same description `af help TOPIC` heads its page with: one source.
        let page = out(&af(&["help", name]));
        assert_eq!(
            page.lines().next(),
            Some(format!("af help {name} — {about}").as_str())
        );
    }
    let concepts = out(&af(&["help", "concepts"]));
    for word in [
        "Task",
        "Worker",
        "Attempt",
        "Snapshot",
        "Round",
        "Campaign",
        "Store",
        "Provider",
        "Gate",
        "Pipeline",
        "Candidate",
        "Scenario",
        "Run",
        "Ant",
    ] {
        assert!(
            concepts
                .lines()
                .any(|line| line.starts_with(&format!("{word} "))),
            "{word} missing:\n{concepts}"
        );
    }
}

/// The agent loop's verbs (ADR-0211) say what they print, refuse and never do in `--help`, `af
/// help agents` is `docs/agents.md` byte for byte, and every `af task` command the page names
/// is a command whose `--help` documents every flag the page gives it.
#[test]
fn the_agent_loop_verbs_and_the_agents_topic_describe_the_commands() {
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    for (command, needles) in [
        (
            &["task", "findings", "--help"][..],
            &[
                "--round <N>",
                "--format <FORMAT>",
                "af/task-findings@3",
                "agent_prompt",
                "not reviewed",
                "SARIF 2.1.0",
                "severity, confidence, title, location, the quoted evidence",
                "evaluator's verdict",
                "Never:",
                "af task findings TASK_ID",
            ][..],
        ),
        (
            &["task", "materialize", "--help"],
            &[
                "--into <DIR>",
                "--snapshot <SHA>",
                "--allow-unverified",
                "--force",
                "unverified candidate: review it before merging",
                "af/task-materialized@1",
                "Never: commits",
            ],
        ),
        (
            &["task", "diff", "--help"],
            &[
                "--snapshot <SHA>",
                "--base <SHA>",
                "--stat",
                "--name-only",
                "af/task-diff@1",
                "Never: touches a worktree",
            ],
        ),
        (
            &["task", "cancel", "--help"],
            &[
                "only that recorded pid is signalled",
                "another host is refused with its pid and host",
                "abandoned/cancelled/host_cancelled",
                "af/task-cancelled@3",
            ],
        ),
        (
            &["task", "wait", "--help"],
            &[
                "--timeout <S>",
                "--bell",
                "--notify",
                "exits 124",
                "af/task-status@3",
            ],
        ),
        (
            &["task", "status", "--help"],
            &["af/task-status@3", "without waiting"],
        ),
        (
            &["task", "events", "--help"],
            &[
                "--after <N>",
                "--timeout <S>",
                "af/task-event@6",
                "gap-free from 0",
                "exactly once, last",
                "--after N prints only the events after sequence N",
                "There is no --json",
                "Never: starts, resumes or changes a Task",
            ],
        ),
        (
            &["task", "run", "--help"],
            &[
                "--detach",
                "--quiet",
                "af/task-detached@4",
                "not admitted within 2 minutes exits 4",
                "every 5 minutes a heartbeat",
                "runs/<TASK_ID>-<N>.log",
                "stderr's last line is always the Task's state",
            ],
        ),
        (
            &["task", "report", "--help"],
            &[
                "--pr-body",
                "--template <FILE>",
                "--base <REF>",
                "cannot print its block, nothing is printed and the command exits 1",
                "<!-- af-pr-lines:v1 -->",
                "gh pr create --body-file",
                "scripts/check-pr-report.py accepts it",
            ],
        ),
        (
            &["task", "deliver", "--help"],
            &[
                "kind `verification`",
                "the delivery records both Tasks",
                "af task materialize TASK_ID --into DIR --allow-unverified",
            ],
        ),
    ] {
        let help = af(command);
        assert!(help.status.success(), "{command:?}: {}", err(&help));
        let text = flat(&out(&help));
        for needle in needles {
            assert!(
                text.contains(&flat(needle)),
                "{command:?} lacks `{needle}`:\n{}",
                out(&help)
            );
        }
    }
    let task = out(&af(&["task", "--help"]));
    for verb in [
        "findings",
        "materialize",
        "diff",
        "cancel",
        "wait",
        "status",
        "events",
    ] {
        assert!(
            task.lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb}: {task}"
        );
    }
    for (args, code) in [
        (&["task", "diff", "t", "--stat", "--json"][..], 2),
        (&["task", "diff", "t", "--stat", "--name-only"], 2),
        (&["task", "report", "t", "--template", "x.md"], 2),
        (&["task", "report", "t", "--base", "origin/main"], 2),
        (&["task", "findings", "t", "--round", "0"], 2),
        (&["task", "wait", "t", "--timeout", "0"], 2),
        (&["task", "events", "t", "--timeout", "0"], 2),
        (&["task", "events", "t", "--json"], 2),
        (&["task", "materialize", "t"], 2),
    ] {
        assert_eq!(af(args).status.code(), Some(code), "{args:?}");
    }
    // `af task events` prints JSON lines without --json, so its usage error is an
    // `af/error@2` line on stdout too (ADR-0250).
    let refused = af(&["task", "events", "t", "--after", "x"]);
    assert_eq!(refused.status.code(), Some(2), "{}", err(&refused));
    let document: serde_json::Value = serde_json::from_slice(&refused.stdout)
        .unwrap_or_else(|_| panic!("not one document: {}", out(&refused)));
    crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &document);
    assert_eq!(document["cause"], "usage");

    // `af help agents` is the page, and the page names only commands and flags af has.
    let workspace = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let page = std::fs::read_to_string(workspace.join("docs/agents.md")).unwrap();
    let topic = af(&["help", "agents"]);
    assert!(topic.status.success(), "{}", err(&topic));
    assert!(out(&topic).contains(page.trim_end()), "{}", out(&topic));
    let listed = af(&["help", "nonsense"]);
    assert!(err(&listed).contains("agents"), "{}", err(&listed));
    assert!(out(&af(&["--help"])).contains("agents"));
    let mut named = 0;
    for span in page.split('`').skip(1).step_by(2) {
        let words: Vec<&str> = span.split_whitespace().collect();
        if words.first() != Some(&"af") {
            continue;
        }
        let help = match (words.get(1), words.get(2)) {
            // The namespace itself, named in prose, and a line `af task run` prints.
            (Some(&"task"), None) => continue,
            (Some(&"task"), Some(verb)) if verb.ends_with(':') => continue,
            (Some(&"task"), Some(verb)) => af(&["task", verb, "--help"]),
            (Some(&"provider"), Some(verb)) => af(&["provider", verb, "--help"]),
            (Some(&"onboard"), None) => af(&["onboard", "--help"]),
            (Some(&"doctor"), None) => af(&["doctor", "--help"]),
            (Some(&"help"), Some(topic)) => af(&["help", topic]),
            (Some(&"setup"), Some(verb)) => af(&["setup", verb, "--help"]),
            (Some(&"backlog"), Some(verb)) => af(&["backlog", verb, "--help"]),
            (Some(&"schema"), Some(verb)) => af(&["schema", verb, "--help"]),
            (Some(&"review"), Some(verb)) => af(&["review", verb, "--help"]),
            _ => panic!(
                "docs/agents.md names `{span}`, which is not a supported af command in this help check"
            ),
        };
        assert!(help.status.success(), "`{span}`: {}", err(&help));
        for flag in words.iter().filter(|word| word.starts_with("--")) {
            assert!(
                out(&help).contains(flag),
                "`{span}`: {flag} is not in its help:\n{}",
                out(&help)
            );
        }
        named += 1;
    }
    assert!(named >= 15, "only {named} commands named");
    let table = page
        .split("## Replace your scripts")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    for command in [
        "af task findings TASK_ID --json",
        "af task materialize TASK_ID --into DIR",
        "af task show TASK_ID --checks --json",
        "af task plan --file TASK_FILE --json",
        "af task run NEW --from OLD",
        "af task report TASK_ID --pr-body",
        "[storage] min_free_bytes",
        "af task run TASK_ID --retry-gate",
        "af task list --attention --json",
    ] {
        assert!(table.contains(command), "{command}: {table}");
    }
    let materialize = out(&af(&["task", "materialize", "--help"]));
    for flag in ["--force", "--allow-unverified", "--snapshot <SHA>"] {
        assert!(materialize.contains(flag), "{flag}: {materialize}");
    }
    // GA final fix item 5: step 6 teaches the continuation command, which carries the findings
    // and the verdict, and the hand-made source binding only as the form that does not.
    let step = page
        .split("## 6. Run another round")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .unwrap();
    assert!(
        step.contains("`af task run NEW_ID --from TASK_ID [--round N] --json`"),
        "{step}"
    );
    assert!(
        step.contains("findings") && step.contains("evaluator's verdict"),
        "{step}"
    );
    assert!(
        step.contains("carries no findings and no verdict"),
        "{step}"
    );
    let continuations: Vec<&str> = step
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("af task run "))
        .collect();
    assert!(continuations.len() >= 2, "{step}");
    let store = tempfile::tempdir().unwrap();
    for span in continuations {
        // Each parses, its placeholders filled: a Task that does not exist is no usage error.
        let line = span.replace("[--round N]", "--round 1");
        let mut args: Vec<&str> = line.split_whitespace().skip(1).collect();
        args.extend(["--state", store.path().to_str().unwrap()]);
        let output = af(&args);
        assert_ne!(output.status.code(), Some(2), "`{span}`: {}", err(&output));
    }
    let json = out(&af(&["help", "json"]));
    for document in [
        "af/task-findings@3",
        "af/task-diff@1",
        "af/task-materialized@1",
        "af/task-status@3",
        "af/task-detached@4",
        "af/task-cancelled@3",
    ] {
        assert!(json.contains(document), "{document}:\n{json}");
        assert!(page.contains(document), "docs/agents.md lacks {document}");
    }
    assert!(out(&af(&["help", "exit-codes"])).contains("124"));
}

#[test]
fn agent_setup_previews_writes_once_and_refuses_foreign_skills() {
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(
        std::process::Command::new("git")
            .arg("init")
            .arg(root)
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(root.join("AGENTS.md"), "foreign instructions\n").unwrap();
    let repo = root.to_str().unwrap();
    let preview = af(&["setup", "agents", "--repo", repo]);
    assert!(preview.status.success(), "{}", err(&preview));
    assert!(out(&preview).contains("would write"));
    assert_eq!(
        std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        "foreign instructions\n"
    );
    assert!(!root.join(".claude/skills/af/SKILL.md").exists());
    let written = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(written.status.success(), "{}", err(&written));
    let snippet = out(&af(&["help", "agents", "--snippet"]));
    let agents = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("foreign instructions\n\n"));
    assert!(agents.contains(&snippet));
    assert!(snippet.lines().count() <= 8, "{snippet}");
    let claude = std::fs::read_to_string(root.join(".claude/skills/af/SKILL.md")).unwrap();
    let codex = std::fs::read_to_string(root.join(".agents/skills/af/SKILL.md")).unwrap();
    assert_eq!(claude, codex);
    assert!(claude.contains(&snippet));
    // Codex and Claude Code load a skill only when YAML frontmatter opens it (#394 finding 1).
    for skill in [&claude, &codex] {
        let frontmatter = skill
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .unwrap_or_else(|| panic!("no frontmatter on line 1:\n{skill}"))
            .0;
        assert!(
            frontmatter.lines().any(|line| line == "name: af"),
            "{skill}"
        );
        assert!(
            frontmatter.lines().any(|line| line
                .strip_prefix("description: ")
                .is_some_and(|description| !description.trim().is_empty())),
            "{skill}"
        );
    }
    let again = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(again.status.success(), "{}", err(&again));
    assert_eq!(
        std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        agents
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".claude/skills/af/SKILL.md")).unwrap(),
        claude
    );
    assert!(
        out(&again)
            .lines()
            .filter(|line| line.starts_with("unchanged "))
            .count()
            == 3
    );
    // A digest marker any file can recompute makes no skill af's (#394 finding 2): the forged
    // file is refused before any write and left byte for byte.
    let forged_body = "---\nname: af\ndescription: Previous af agent skill.\n---\n";
    let digest = Sha256::digest(forged_body.as_bytes());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let forged = format!("<!-- af-generated-skill:sha256:{digest} -->\n{forged_body}");
    std::fs::write(root.join(".agents/skills/af/SKILL.md"), &forged).unwrap();
    let refused = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(!refused.status.success(), "{}", out(&refused));
    assert!(
        err(&refused).contains("foreign SKILL.md"),
        "{}",
        err(&refused)
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".agents/skills/af/SKILL.md")).unwrap(),
        forged
    );
    // The bytes an earlier `af setup agents --write` wrote are af's, and are upgraded.
    std::fs::write(root.join(".agents/skills/af/SKILL.md"), EARLIER_SKILL).unwrap();
    let upgraded = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(upgraded.status.success(), "{}", err(&upgraded));
    assert_eq!(
        std::fs::read_to_string(root.join(".agents/skills/af/SKILL.md")).unwrap(),
        claude
    );
    std::fs::write(root.join(".agents/skills/af/SKILL.md"), "foreign skill\n").unwrap();
    let refused = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(!refused.status.success());
    assert!(
        err(&refused).contains("foreign SKILL.md"),
        "{}",
        err(&refused)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        agents
    );
    std::fs::write(root.join(".agents/skills/af/SKILL.md"), "").unwrap();
    let empty_skill = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(!empty_skill.status.success());
    assert!(err(&empty_skill).contains("foreign SKILL.md"));
    let empty = root.join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("init")
            .arg(&empty)
            .output()
            .unwrap()
            .status
            .success()
    );
    let fresh = af(&[
        "setup",
        "agents",
        "--repo",
        empty.to_str().unwrap(),
        "--write",
    ]);
    assert!(fresh.status.success(), "{}", err(&fresh));
    assert_eq!(
        std::fs::read_to_string(empty.join("AGENTS.md")).unwrap(),
        snippet
    );
    assert_the_pointer_is_four_rules_and_one_source(
        &snippet,
        [
            &std::fs::read_to_string(empty.join(".claude/skills/af/SKILL.md")).unwrap(),
            &std::fs::read_to_string(empty.join(".agents/skills/af/SKILL.md")).unwrap(),
        ],
    );
    // An AGENTS.md holding the earlier seven-line block gets the current one; its own text stays.
    std::fs::write(
        root.join("AGENTS.md"),
        format!("foreign instructions\n\n{EARLIER_BLOCK}\nmore foreign text\n"),
    )
    .unwrap();
    std::fs::write(root.join(".agents/skills/af/SKILL.md"), &claude).unwrap();
    let block = af(&["setup", "agents", "--repo", repo, "--write"]);
    assert!(block.status.success(), "{}", err(&block));
    assert_eq!(
        std::fs::read_to_string(root.join("AGENTS.md")).unwrap(),
        format!("foreign instructions\n\n{snippet}\nmore foreign text\n")
    );
}

/// The block `af setup agents --write` installed before ADR-0259, with its markers: a copy of
/// that source's `docs/agents.md`.
const EARLIER_BLOCK: &str = "\
<!-- af-agent-help:start -->
For repository work with af, run `af help agents` first.
Read `af help json`, `af help exit-codes`, and `af help task-file` for machine contracts.
Start with `af provider status --json` and `af onboard` to inspect readiness.
Plan a Task with `af task plan --file TASK_FILE --json` before running it.
Follow `state.next_action` in each JSON result; do not guess a next command.
Use `af task findings TASK_ID --json` and `af task diff TASK_ID --json` for evidence.
Never add `--login` inside an agent session; ask the person to log in privately.
<!-- af-agent-help:end -->
";

/// The `SKILL.md` that source's `af setup agents --write` wrote: its digest marker, then the
/// skill built around [`EARLIER_BLOCK`].
const EARLIER_SKILL: &str = "\
<!-- af-generated-skill:sha256:0c44d5402cbb85cbba220f2b2eb7c174a0b5940c95df3f32796164307e311c25 -->
---
name: af
description: Drive Afactory from a coding agent.
---

# Afactory

<!-- af-agent-help:start -->
For repository work with af, run `af help agents` first.
Read `af help json`, `af help exit-codes`, and `af help task-file` for machine contracts.
Start with `af provider status --json` and `af onboard` to inspect readiness.
Plan a Task with `af task plan --file TASK_FILE --json` before running it.
Follow `state.next_action` in each JSON result; do not guess a next command.
Use `af task findings TASK_ID --json` and `af task diff TASK_ID --json` for evidence.
Never add `--login` inside an agent session; ask the person to log in privately.
<!-- af-agent-help:end -->

Run `af help agents` for the full loop.
";

/// #363: the pointer is four rules in at most six lines of at most 100 columns, names no
/// command but `af help agents`, and `af help agents --snippet` (`snippet`) and the block of
/// both installed skills hold the same bytes; the caller checks that a fresh `AGENTS.md` is
/// `snippet`. Called by `agent_setup_previews_writes_once_and_refuses_foreign_skills` with what
/// it installed, so the pointer costs no fixture of its own.
fn assert_the_pointer_is_four_rules_and_one_source(snippet: &str, skills: [&str; 2]) {
    let inner = snippet
        .split_once("<!-- af-agent-help:start -->\n")
        .and_then(|(_, rest)| rest.split_once("<!-- af-agent-help:end -->"))
        .unwrap_or_else(|| panic!("no af-agent-help markers:\n{snippet}"))
        .0;
    assert!(inner.lines().count() <= 6, "{inner}");
    for line in inner.lines() {
        assert!(line.chars().count() <= 100, "{line}");
    }
    for rule in [
        "run `af help agents` first",
        "plan, run, status, findings, diff, deliver, report",
        "`--json`",
        "one versioned document",
        "`state.outcome`",
        "`state.next_action`",
        "never guess a next command",
        "Never add `--login` in an agent session",
        "done privately",
    ] {
        assert!(inner.contains(rule), "{rule}:\n{inner}");
    }
    for removed in [
        "af help json",
        "af help exit-codes",
        "af help task-file",
        "af provider status",
        "af onboard",
        "af task plan",
        "af task findings",
        "af task diff",
    ] {
        assert!(!snippet.contains(removed), "{removed}:\n{snippet}");
    }
    let marked = |text: &str| -> String {
        let start = text.find("<!-- af-agent-help:start -->").unwrap();
        let end = text.find("<!-- af-agent-help:end -->").unwrap();
        text[start..end].to_owned()
    };
    for skill in skills {
        assert!(skill.contains(snippet), "{skill}");
        assert_eq!(marked(skill), marked(snippet));
    }
}

/// #363 and #434: the page starts the loop at step 1, keeps the references for when they are
/// needed, needs no `effects` lookup for a command it describes, and says what a review
/// refusal names.
#[test]
fn the_agents_page_starts_at_step_one_and_says_what_a_review_refusal_names() {
    let page = out(&af(&["help", "agents"]));
    let prose = page.split_whitespace().collect::<Vec<_>>().join(" ");
    for sentence in [
        "Start at step 1, with no readiness check first.",
        "`af provider status`, `af provider detect`, `af doctor` and `af onboard` are for when a \
         refusal points there or the person asks.",
        "not as steps before work: `af help json`, `af help exit-codes`, `af help task-file`, \
         `af help task-states` and `af help errors CAUSE`.",
        "A command this page describes, or one a `next_action` names, needs no such lookup \
         first. Before you run any other command for the first time, read its `effects`",
        "`af review plan --file ../review.json --json` captures its native plan without an Attempt.",
        "Inspect the exact recorded plan, then run `af review resume TASK_ID --confirm-plan PLAN_ID`.",
        "Retired Campaign selectors/configuration are refused.",
    ] {
        assert!(prose.contains(sentence), "{sentence}\n{page}");
    }
    assert!(!prose.contains("Read a command's `effects` before you run it for the first time"));
}

/// #363 round 3: the page says that a page under `--json` is one `af/help-topic@1` document,
/// and that native Review names independent source/authority selectors and common bindings.
#[test]
fn the_agents_page_names_the_help_topic_document_and_native_review_selectors() {
    let page = out(&af(&["help", "agents"]));
    let prose = page.split_whitespace().collect::<Vec<_>>().join(" ");
    for sentence in [
        "`af help agents --json` prints this page as one `af/help-topic@1` document whose \
         `text` is the page `af help agents` prints below its title line, and so does every \
         other topic and `af help errors CAUSE` with `--json` added",
        "Select authority and reviewed source independently with `--authority`, `--base` and \
         `--candidate` or `--uncommitted`.",
        "Provider bindings use the catalog's aliases and the common `--bindings` file.",
    ] {
        assert!(prose.contains(sentence), "{sentence}\n{page}");
    }
}

#[test]
fn provider_detect_help_and_installer_describe_preview() {
    let help = out(&af(&["--help"]));
    assert!(help.contains("preview claude/codex logins; --apply registers them"));
    let workspace = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let installer = std::fs::read_to_string(workspace.join("install.sh")).unwrap();
    assert!(installer.contains("preview claude/codex logins; --apply registers them"));
}

/// `af task run NEW --from TASK` (ADR-0212) says what it plans and from what in `--help` and in
/// `af help task run`; `--round`, `--goal` and `--bindings` need `--from`, which conflicts with
/// `--confirm-plan` and `--detach`; `af help task-file` describes defaults, context,
/// continuation and acceptance; and `af help task-states` names a check stopped at its wall.
#[test]
fn task_run_help_and_the_task_file_topic_describe_continuation() {
    for help in [af(&["task", "run", "--help"]), af(&["help", "task", "run"])] {
        assert!(help.status.success(), "{}", err(&help));
        let text = out(&help);
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "--from <TASK>",
            "--round <N>",
            "--goal <FILE>",
            "continues the finished Task TASK from its reviewed candidate",
            "continues from the partial tree the kernel kept of it (ADR-0257)",
            "the implementer's `findings` input",
            "af task run NEW_ID --from TASK_ID",
        ] {
            assert!(flat.contains(needle), "`{needle}` missing:\n{text}");
        }
    }
    for args in [
        &["task", "run", "t", "--round", "1"][..],
        &["task", "run", "t", "--goal", "g.md"][..],
        &[
            "task",
            "run",
            "t",
            "--from",
            "s",
            "--confirm-plan",
            "sha256:00",
        ][..],
        &["task", "run", "t", "--from", "s", "--round", "17"][..],
        &["task", "run", "t", "--from", "s", "--execute", "--detach"][..],
    ] {
        let refused = af(args);
        assert_eq!(
            refused.status.code(),
            Some(2),
            "{args:?}: {}",
            err(&refused)
        );
    }
    let topic = af(&["help", "task-file"]);
    assert!(topic.status.success(), "{}", err(&topic));
    let text = out(&topic);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "Only `task_id`, `kind` and `goal` are required",
        "[task.defaults]",
        ".af/rules.md",
        "af/TaskReviewFindings@1",
        "af task run NEW --from TASK [--round N] [--goal FILE]",
        // Structured acceptance (ADR-0255).
        "`\"acceptance\": [{\"id\": \"bounds\", \"text\": \"Negative offsets are refused\"}]`",
        "af/TaskAcceptance@1",
        "af/TaskCheckReceipt@2",
        "the Pipeline's optional `acceptance` input",
        "names every item ID in its reason",
    ] {
        assert!(flat.contains(needle), "`{needle}` missing:\n{text}");
    }
    // A check stopped at its wall is named so in `af help task-states` (ADR-0255).
    let states = out(&af(&["help", "task-states"]));
    let flat = states.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "A check the kernel stopped at its wall is `check_failed`, never `preflight_failed`",
        "`check NAME stopped at its 90 min wall after 90 min`",
        "only a check that did not start says `never started`",
    ] {
        assert!(flat.contains(needle), "`{needle}` missing:\n{states}");
    }
}

/// A usage error under `--json` is the one `af/error@2` document `af help json` promises, with
/// clap's message and exit 2, beside clap's own lines on stderr; without `--json` stdout stays
/// empty, and `--help` and `--version` under `--json` are no errors.
#[test]
fn usage_errors_under_json_print_one_error_document() {
    // Parsing usage must not inherit the checkout's release pin, which legitimately trails
    // a prerelease source build until publication.
    let dir = tempfile::tempdir().unwrap();
    let af = |args: &[&str]| {
        crate::common::af()
            .current_dir(dir.path())
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };
    for args in [
        &[
            "task",
            "start",
            "--file",
            "ticket.json",
            "--timeout-secs",
            "0",
        ][..],
        &["provider", "detect", "--kind", "gemini"],
        &["review", "plan", "--unknown"],
        &["provider", "doctor", "--unknown"],
        &["task", "findings", "missing", "--round", "0"],
        &["task", "wait", "missing", "--timeout", "0"],
        &["task", "run", "new", "--from", "first", "--round", "17"],
    ] {
        let plain = af(args);
        assert_eq!(plain.status.code(), Some(2), "{args:?}: {}", err(&plain));
        assert!(out(&plain).is_empty(), "{args:?}: {}", out(&plain));
        assert!(
            err(&plain).starts_with("error: "),
            "{args:?}: {}",
            err(&plain)
        );
        let json = af(&[args, &["--json"]].concat());
        assert_eq!(json.status.code(), Some(2), "{args:?}: {}", err(&json));
        let document: serde_json::Value = serde_json::from_slice(&json.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: not one document: {}", out(&json)));
        crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &document);
        assert_eq!(document["schema"], "af/error@2", "{args:?}");
        assert_eq!(document["exit_code"], 2, "{args:?}");
        assert_eq!(document["cause"], "usage", "{args:?}");
        let message = document["error"].as_str().unwrap();
        let first = err(&json).lines().next().unwrap().to_owned();
        assert_eq!(
            Some(message.lines().next().unwrap()),
            first.strip_prefix("error: "),
            "{args:?}: clap's message"
        );
        let command = document["command"].as_str().unwrap();
        assert_eq!(command, format!("af {} {}", args[0], args[1]), "{args:?}");
        assert_eq!(document["next_action"], format!("{command} --help"));
    }
    for args in [
        &["task", "plan", "--help", "--json"][..],
        &["--version", "--json"],
    ] {
        let shown = af(args);
        assert!(shown.status.success(), "{args:?}: {}", err(&shown));
        assert!(
            !out(&shown).contains("af/error@2"),
            "{args:?}: {}",
            out(&shown)
        );
    }
}

/// `af task --help` leads a reader to continuing a reviewed Task, and `af task report --help`
/// counts a lease that recorded a gate retry as active time, as the report does.
#[test]
fn task_help_names_continuation_and_report_help_counts_gate_retries() {
    let task = out(&af(&["task", "--help"]));
    let run = task
        .lines()
        .find(|line| line.trim_start().starts_with("run "))
        .unwrap_or_else(|| panic!("{task}"));
    assert!(
        run.contains("continue a reviewed Task with --from"),
        "{run}"
    );
    assert!(run.chars().count() <= 100, "{run}");
    let report = out(&af(&["task", "report", "--help"]));
    let flat = report.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains(
            "Active time is the sum of the Task's runs, the writer leases that started an \
             Attempt or recorded a gate retry (`af task run --retry-gate`)"
        ),
        "{report}"
    );
}

/// GA third fix item 4: `af task report --help` describes the whole lines added block the
/// validator accepts — the title, the Area/Changes/+/−/Share of additions header, its separator and at least
/// one directory row, with crate and code-kind children in the same table, or
/// `**Lines added: none**` alone — not only an end marker and a title, within 100 columns.
#[test]
fn task_report_help_describes_the_whole_lines_added_block() {
    let report = out(&af(&["task", "report", "--help"]));
    for line in report.lines() {
        assert!(line.chars().count() <= 100, "`{line}`\n{report}");
    }
    let flat = report.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains(
            "so does a block scripts/check-pr-report.py would refuse, naming what is missing. A whole block is the begin marker, then the title `**Lines added: <figure>**`, the header `| \
Area | Changes | + | − | Share of additions |`, its separator and at least one row, each area once \
per parent. Roots and parents are bold; children use four `&nbsp;` entities per depth. \
Changes use +N/−N. Separate + and − bars share the largest sibling addition or deletion \
count as their scale, up to twelve cells with half-up eighths and a minimum positive sliver; \
zero bars are blank, including bold parents. Children use their own sibling scale. \
Shares use parent additions (0% for a zero child, — for a zero parent). \
The crates row contains crate children and their main, tests, other leaves in the same \
table; direct files stay plain children. Colliding file names use (file), (file2), etc., \
skipping literal sibling names; directories keep their names. Deletion-only changes retain the table with title \
`**Lines added: 0**`; an empty diff uses `**Lines added: none**` alone, then the end marker."
        ),
        "{report}"
    );
    assert!(!flat.contains("title first inside"), "{report}");
}

#[test]
fn onboard_tasks_help_names_preview_and_additive_apply() {
    let help = out(&af(&["onboard", "--help"]));
    assert!(help.contains("--tasks"), "{help}");
    assert!(
        help.contains("standalone Review and implementation Task authority"),
        "{help}"
    );
    assert!(help.contains("adds only absent Task files"), "{help}");
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("use plain af onboard to validate them"),
        "{help}"
    );
    assert!(
        flat.contains("refuses the operation without writing"),
        "{help}"
    );
}

fn workspace_schemas() -> std::path::PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .join("schemas")
}

/// #374: `af help --json` is one `af/command-catalog@1` document generated from the binary's
/// own command tree, every runnable command with its effects; `af help COMMAND --json` is the
/// same document for that command's subtree, an alias naming its command; words that name no
/// command and no help page are one `af/error@2` document with exit 2 (#363: a page prints
/// `af/help-topic@1`, `help_json_prints_a_page_the_text_form_prints`).
#[test]
fn help_json_prints_the_generated_command_catalog() {
    use serde_json::json;

    let catalog = crate::schemas::validator("command-catalog-v1.json");
    let whole = af(&["help", "--json"]);
    assert!(whole.status.success(), "{}", err(&whole));
    let document: serde_json::Value = serde_json::from_slice(&whole.stdout).unwrap();
    crate::schemas::valid(&catalog, &document);
    assert_eq!(document["scope"], "af");
    assert_eq!(document["af_version"], VERSION);
    let commands = document["commands"].as_array().unwrap();
    let named = |name: &str| {
        commands
            .iter()
            .find(|command| command["command"] == name)
            .unwrap_or_else(|| panic!("{name} missing from the catalog"))
    };
    // Every command the tree holds, the ones the agent-ux steps added among them.
    for name in [
        "af setup agents",
        "af onboard",
        "af review ledger",
        "af task wait",
        "af task events",
        "af task findings",
        "af scenario performance-proof",
        "af schema show",
        "af help",
    ] {
        assert!(!named(name)["effects"].is_null(), "{name}");
    }
    for (verb, writes, approval) in [
        (
            "setup",
            json!([
                {"state": "remote", "when": "--plan records setup consent in the management journal"},
                {"state": "remote", "when": "--apply records the approved management binding"}
            ]),
            Some("exact setup plan ID with --apply"),
        ),
        (
            "plan",
            json!([{"state": "remote", "when": "records per-VM and aggregate allocation consent in the management journal"}]),
            None,
        ),
        (
            "apply",
            json!([
                {"state": "remote", "when": "records allocation or release in the management journal"},
                {"state": "remote", "when": "an approved allocation plan can create the declared VMs"},
                {"state": "remote", "when": "an approved release plan can stop the owned VM and retain its disk"}
            ]),
            Some("exact allocation or release plan ID"),
        ),
        (
            "release",
            json!([{"state": "remote", "when": "--plan records release consent in the management journal"}]),
            None,
        ),
        ("inspect", json!([]), None),
        (
            "controller-init",
            json!([{"state": "machine", "when": null}]),
            None,
        ),
    ] {
        let command = named(&format!("af infra {verb}"));
        assert_eq!(
            command["effects"],
            json!({
                "tokens": "free",
                "charges_when": null,
                "writes": writes,
                "human": approval.map(|when| json!({"need": "approval", "when": when}))
                    .into_iter().collect::<Vec<_>>(),
            }),
            "{verb}"
        );
    }
    assert!(
        !commands
            .iter()
            .any(|entry| entry["command"] == "af infra controller-v1")
    );
    assert!(
        !named("af infra")["subcommands"]
            .as_array()
            .unwrap()
            .contains(&json!("controller-v1"))
    );
    assert!(named("af task")["effects"].is_null());
    assert_eq!(named("af task")["runnable"], false);
    let backlog = named("af ant backlog");
    assert_eq!(
        backlog["subcommands"],
        serde_json::json!(["validate", "enroll", "show", "pause", "resume"])
    );
    assert!(!backlog["runnable"].as_bool().unwrap());
    for (verb, writes, human) in [
        ("validate", vec!["store"], serde_json::json!([])),
        (
            "enroll",
            vec!["store", "machine"],
            serde_json::json!([{
                "need": "approval", "when": "exact revision confirmation with --confirm-pin"
            }]),
        ),
        ("show", vec![], serde_json::json!([])),
        ("pause", vec!["machine"], serde_json::json!([])),
        ("resume", vec!["machine"], serde_json::json!([])),
    ] {
        let command = named(&format!("af ant backlog {verb}"));
        let writes: Vec<_> = writes
            .into_iter()
            .map(|state| serde_json::json!({"state": state, "when": null}))
            .collect();
        assert_eq!(
            command["effects"],
            serde_json::json!({
                "tokens": "free", "charges_when": null, "writes": writes, "human": human
            }),
            "{verb}"
        );
    }
    for name in ["af ant tick", "af ant scheduler run"] {
        assert!(
            named(name)["effects"]["writes"]
                .as_array()
                .unwrap()
                .contains(
                    &serde_json::json!({"state": "machine", "when": "an enrolled Project backlog"})
                )
        );
    }
    assert_eq!(named("af review plan")["effects"]["tokens"], "free");
    assert_eq!(
        named("af scenario performance-proof")["effects"],
        serde_json::json!({"tokens": "free", "charges_when": null, "writes": [], "human": []})
    );
    assert_eq!(
        named("af scenario prepare")["effects"],
        serde_json::json!({
            "tokens": "free", "charges_when": null,
            "writes": [{"state": "store", "when": null}], "human": []
        })
    );
    assert_eq!(
        named("af task start")["effects"]["charges_when"],
        "--execute"
    );
    assert_eq!(
        named("af onboard")["effects"]["writes"][0],
        serde_json::json!({"state": "files", "when": "--apply"})
    );
    assert_eq!(
        named("af provider setup")["effects"]["human"],
        serde_json::json!([{"need": "login", "when": "--login"}])
    );
    for command in commands {
        assert_eq!(
            command["runnable"] == true,
            command["effects"].is_object(),
            "{command}"
        );
    }

    let run = af(&["help", "task", "run", "--json"]);
    assert!(run.status.success(), "{}", err(&run));
    let run: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    crate::schemas::valid(&catalog, &run);
    assert_eq!(run["scope"], "af task run");
    assert_eq!(run["commands"].as_array().unwrap().len(), 1);
    assert_eq!(run["commands"][0], *named("af task run"));

    let wake = af(&["help", "task", "wake", "--json"]);
    assert!(wake.status.success(), "{}", err(&wake));
    let wake: serde_json::Value = serde_json::from_slice(&wake.stdout).unwrap();
    crate::schemas::valid(&catalog, &wake);
    assert_eq!(wake["scope"], "af task wake");
    let wake_commands = wake["commands"].as_array().unwrap();
    assert_eq!(wake_commands.len(), 8);
    assert_eq!(wake_commands[0]["runnable"], false);
    assert_eq!(
        wake_commands[0]["subcommands"],
        serde_json::json!([
            "capabilities",
            "grant",
            "register",
            "inspect",
            "revoke",
            "drain",
            "pi-next"
        ])
    );
    for name in [
        "capabilities",
        "grant",
        "register",
        "inspect",
        "revoke",
        "drain",
        "pi-next",
    ] {
        let name = format!("af task wake {name}");
        let entry = wake_commands
            .iter()
            .find(|entry| entry["command"] == name)
            .unwrap();
        assert_eq!(*entry, *named(&name));
        assert_eq!(entry["effects"]["tokens"], "free");
        assert_eq!(entry["effects"]["human"], serde_json::json!([]));
    }

    let proof = af(&["help", "scenario", "performance-proof", "--json"]);
    assert!(proof.status.success(), "{}", err(&proof));
    let proof: serde_json::Value = serde_json::from_slice(&proof.stdout).unwrap();
    crate::schemas::valid(&catalog, &proof);
    assert_eq!(proof["scope"], "af scenario performance-proof");
    assert_eq!(proof["commands"].as_array().unwrap().len(), 1);
    assert_eq!(
        proof["commands"][0],
        *named("af scenario performance-proof")
    );

    let alias = af(&["help", "providers", "--json"]);
    let alias: serde_json::Value = serde_json::from_slice(&alias.stdout).unwrap();
    assert_eq!(alias["scope"], "af provider");
    assert_eq!(alias["commands"][0]["subcommands"][0], "detect");

    for words in [
        &["help", "nope", "--json"][..],
        &["help", "task", "nope", "--json"][..],
    ] {
        let refused = af(words);
        assert_eq!(refused.status.code(), Some(2), "{words:?}");
        let error: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
        crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &error);
        assert_eq!(error["exit_code"], 2);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .ends_with("; run af help for every page, or af help --json for every command"),
            "{error}"
        );
        assert!(
            err(&refused).starts_with("af help: no command or help page named "),
            "{}",
            err(&refused)
        );
    }
}

/// #363: words that name no command but a page `af help` prints as text, a topic or
/// `errors CAUSE`, print that page under `--json` as one `af/help-topic@1` document. The text
/// form is exactly the title line `af help NAME — DESCRIPTION`, a blank line, the document's
/// `text` and a final newline; `af help errors CAUSE` has no title line, so it is the `text` and
/// a final newline. A word that is also a command keeps its catalog, and words that name neither,
/// `errors` with an unknown cause among them, are one `af/error@2` document, exit 2, that no
/// longer says only commands exist; the text form exits 2 for them too.
#[test]
fn help_json_prints_a_page_the_text_form_prints() {
    let topic = crate::schemas::validator("help-topic-v1.json");
    for name in ["agents", "exit-codes"] {
        let shown = af(&["help", name, "--json"]);
        assert_eq!(shown.status.code(), Some(0), "{name}: {}", err(&shown));
        let document: serde_json::Value = serde_json::from_slice(&shown.stdout)
            .unwrap_or_else(|_| panic!("{name}: not one document: {}", out(&shown)));
        crate::schemas::valid(&topic, &document);
        assert_eq!(document["schema"], "af/help-topic@1");
        assert_eq!(document["name"], name);
        assert_eq!(
            out(&af(&["help", name])),
            format!(
                "af help {name} — {}\n\n{}\n",
                document["description"].as_str().unwrap(),
                document["text"].as_str().unwrap()
            ),
            "{name}"
        );
    }

    let shown = af(&["help", "errors", "review_binding_missing", "--json"]);
    assert_eq!(shown.status.code(), Some(0), "{}", err(&shown));
    let document: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    crate::schemas::valid(&topic, &document);
    assert_eq!(document["schema"], "af/help-topic@1");
    assert_eq!(document["name"], "errors review_binding_missing");
    assert_eq!(document["description"], serde_json::Value::Null);
    // `af help errors CAUSE` prints no title line: the whole page is its text.
    let text = out(&af(&["help", "errors", "review_binding_missing"]));
    assert_eq!(
        text,
        format!("{}\n", document["text"].as_str().unwrap()),
        "{document}"
    );
    assert!(text.starts_with("review_binding_missing: "), "{text}");

    // `config` is a topic and a command: under --json the command's catalog, as before.
    let catalog = af(&["help", "config", "--json"]);
    let catalog: serde_json::Value = serde_json::from_slice(&catalog.stdout).unwrap();
    assert_eq!(catalog["schema"], "af/command-catalog@1", "{catalog}");
    assert_eq!(catalog["scope"], "af config", "{catalog}");

    let refused = af(&["help", "no-such-page", "--json"]);
    assert_eq!(refused.status.code(), Some(2), "{}", err(&refused));
    let error: serde_json::Value = serde_json::from_slice(&refused.stdout)
        .unwrap_or_else(|_| panic!("not one document: {}", out(&refused)));
    crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &error);
    assert_eq!(error["schema"], "af/error@2");
    assert_eq!(error["exit_code"], 2, "{error}");
    let message = error["error"].as_str().unwrap();
    assert!(
        message
            .starts_with("no command or help page named no-such-page; run af help for every page"),
        "{message}"
    );

    // `errors` and a cause af does not know name no page either: the same usage refusal.
    let refused = af(&["help", "errors", "no_such_cause", "--json"]);
    assert_eq!(refused.status.code(), Some(2), "{}", err(&refused));
    let error: serde_json::Value = serde_json::from_slice(&refused.stdout)
        .unwrap_or_else(|_| panic!("not one document: {}", out(&refused)));
    crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &error);
    assert_eq!(error["schema"], "af/error@2");
    assert_eq!(error["exit_code"], 2, "{error}");
    assert_eq!(
        error["error"],
        "unknown error cause no_such_cause; run af help errors"
    );
    assert!(
        err(&refused)
            .starts_with("af help: unknown error cause no_such_cause; run af help errors\n"),
        "{}",
        err(&refused)
    );
    let text = af(&["help", "errors", "no_such_cause"]);
    assert_eq!(text.status.code(), Some(2), "{}", err(&text));
    assert!(text.stdout.is_empty(), "{}", out(&text));
    assert!(
        err(&text).starts_with("af help: unknown error cause no_such_cause; run af help errors\n"),
        "{}",
        err(&text)
    );

    let shipped = af(&["schema", "show", "af/help-topic@1"]);
    assert!(shipped.status.success(), "{}", err(&shipped));
    assert_eq!(
        shipped.stdout,
        std::fs::read(workspace_schemas().join("help-topic-v1.json")).unwrap()
    );
}

/// #374: `af schema show` lists exactly the document IDs `af help json` names, and prints each
/// one's schema as `schemas/` holds it; an ID it does not ship exits 1 and names the one it does.
#[test]
fn schema_show_prints_every_id_af_help_json_lists() {
    let help = af(&["help", "json"]);
    assert!(help.status.success(), "{}", err(&help));
    let mut listed: Vec<String> = out(&help)
        .split(|c: char| c.is_whitespace() || "(),;:`".contains(c))
        .filter(|word| {
            (word.starts_with("af/") && word.contains('@'))
                || (word.starts_with("af.") && word.contains('/'))
        })
        .map(|word| word.trim_end_matches('.').to_owned())
        .collect();
    listed.sort();
    listed.dedup();
    assert!(
        listed.contains(&"af/command-catalog@1".to_owned()),
        "{listed:?}"
    );
    assert!(
        listed.iter().any(|id| id == "af/cluster-artifacts@5"),
        "missing the cluster artifacts schema: {listed:?}"
    );
    assert!(listed.len() >= 20, "{listed:?}");
    // Service contracts retain their established af.NAME/N identities. Check all ten,
    // even if a future edit accidentally drops one from both the topic and shipped table.
    for id in [
        "af.ci-diagnosis-selection/1",
        "af.ci-diagnosis/1",
        "af.ci-health-notification/5",
        "af.ci-health-snapshot/1",
        "af.ci-health-state/2",
        "af.ci-observe-occurrence/1",
        "af.ci-observe-service/1",
        "af.ci-signature-state/5",
        "af.maintenance-watchdog-alert/1",
        "af.maintenance-watchdog-config/1",
    ] {
        assert!(listed.iter().any(|listed| listed == id), "missing {id}");
    }

    let ids = af(&["schema", "show"]);
    assert!(ids.status.success(), "{}", err(&ids));
    let mut shipped: Vec<String> = out(&ids)
        .lines()
        .map(|line| line.split_whitespace().next().unwrap().to_owned())
        .collect();
    shipped.sort();
    assert_eq!(shipped, listed);

    let schemas = workspace_schemas();
    for id in &listed {
        let (kind, version) = if let Some(service) = id.strip_prefix("af.") {
            service.split_once('/').unwrap()
        } else {
            id.strip_prefix("af/").unwrap().split_once('@').unwrap()
        };
        let file = schemas.join(format!("{kind}-v{version}.json"));
        let shown = af(&["schema", "show", id]);
        assert!(shown.status.success(), "{id}: {}", err(&shown));
        assert_eq!(shown.stdout, std::fs::read(&file).unwrap(), "{id}");
    }

    let old = af(&["schema", "show", "af/task-status@1"]);
    assert_eq!(old.status.code(), Some(1));
    assert!(old.stdout.is_empty());
    assert!(
        err(&old).contains("only af/task-status@3; run af schema show af/task-status@3"),
        "{}",
        err(&old)
    );
}
