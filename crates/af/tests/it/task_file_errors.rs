//! A malformed Task file is refused by the field a person wrote: its path in the file, the
//! shape it takes and the value it holds, never the parser's raw text alone. A wrong duration
//! flag is refused before the file is read.

use std::path::Path;
use std::process::Output;

use serde_json::{Value, json};

fn af(dir: &Path, args: &[&str]) -> Output {
    crate::common::af()
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn ticket() -> Value {
    json!({
        "schema": "af.task-file/1",
        "task_id": "ticket-1",
        "kind": "software",
        "goal": "Add a flag",
        "strategy": "light",
        "limits": {
            "tokens": 6000000,
            "max_attempts": 3,
            "wall_ms": 600000,
            "verification": {"tokens": 1000, "attempts": 1, "wall_ms": 60000}
        }
    })
}

/// `af task plan --file NAME` over `bytes`, refused with exit 1: what it said.
fn refused(dir: &Path, name: &str, bytes: &[u8]) -> String {
    std::fs::write(dir.join(name), bytes).unwrap();
    let state = dir.join("state");
    let output = af(
        dir,
        &[
            "task",
            "plan",
            "--file",
            name,
            "--state",
            state.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", err(&output));
    assert!(!state.exists(), "a refused file created state");
    err(&output)
}

#[test]
fn malformed_task_files_name_the_field_and_its_shape() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();

    // A number written as text.
    let mut tokens = ticket();
    tokens["limits"]["tokens"] = json!("6000000");
    let said = refused(dir, "tokens.json", tokens.to_string().as_bytes());
    assert!(
        said.contains(
            "task file tokens.json: limits.tokens must be an integer from 0 to \
             9007199254740991, got \"6000000\" (string)"
        ),
        "{said}"
    );

    // A misspelt field, in a TOML file.
    let said = refused(
        dir,
        "goals.toml",
        b"schema = \"af.task-file/1\"\ntask_id = \"ticket-1\"\nkind = \"software\"\n\
          goals = \"Add a flag\"\nstrategy = \"light\"\n",
    );
    assert!(
        said.contains(
            "task file goals.toml: goals is not a Task file field; its fields are schema, \
             task_id, kind, goal"
        ),
        "{said}"
    );

    // A nested field missing.
    let mut reserve = ticket();
    reserve["limits"]["verification"]
        .as_object_mut()
        .unwrap()
        .remove("attempts");
    let said = refused(dir, "reserve.json", reserve.to_string().as_bytes());
    assert!(
        said.contains(
            "task file reserve.json: limits.verification.attempts is missing; the reserve \
             holds tokens, attempts, wall_ms"
        ),
        "{said}"
    );

    // Not JSON at all: the parser's words, under the file's name.
    let said = refused(dir, "broken.json", b"{\"schema\": ");
    assert!(
        said.contains("task file broken.json is not valid JSON: "),
        "{said}"
    );

    // A wrong identity is named by its field too.
    let mut identity = ticket();
    identity["task_id"] = json!("-leading-dash");
    let said = refused(dir, "identity.json", identity.to_string().as_bytes());
    assert!(
        said.contains("task file identity.json: task_id \"-leading-dash\" is not a Task ID"),
        "{said}"
    );
}

#[test]
fn a_zero_duration_flag_is_refused_before_the_task_file_is_read() {
    let dir = tempfile::tempdir().unwrap();
    // The file does not exist: a refusal that read it first would say so instead.
    let output = af(
        dir.path(),
        &[
            "review",
            "run",
            "--file",
            "missing.json",
            "--timeout-secs",
            "0",
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{}", err(&output));
    assert!(
        err(&output).contains("--timeout-secs must be positive"),
        "{}",
        err(&output)
    );
    assert!(!err(&output).contains("missing.json"), "{}", err(&output));
    // `af task start` refuses it as a usage error, before anything at all.
    let output = af(
        dir.path(),
        &[
            "task",
            "start",
            "--file",
            "missing.json",
            "--timeout-secs",
            "0",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{}", err(&output));
}

/// A `--goal` file that cannot be opened is refused by its path with the fix, and under
/// `--json` with the command that plans the continuation once the file is there.
#[test]
fn a_missing_goal_file_names_its_path_and_the_fix() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scratch = root.join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let scratch = scratch.canonicalize().unwrap();
    let (repo, state) = crate::task_cli::fixture_named(root, "pagination");
    let planned = crate::common::af()
        .current_dir(&repo)
        .args(["task", "plan", "--file", "ticket.json", "--state"])
        .arg(&state)
        .env("TMPDIR", &scratch)
        .output()
        .unwrap();
    assert!(planned.status.success(), "{}", err(&planned));
    let goal = root.join("goal.md");
    let shown = goal.display().to_string();
    let args = [
        "task",
        "run",
        "fix-2",
        "--from",
        "pagination-cli",
        "--goal",
        &shown,
        "--state",
        state.to_str().unwrap(),
    ];
    let run = |json: bool| {
        let mut command = crate::common::af();
        command
            .args(args)
            .current_dir(&repo)
            .env("NO_COLOR", "1")
            .env("TMPDIR", &scratch);
        if json {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", err(&output));
        output
    };
    let cleanup = format!(
        "af: removed 1 stale sandbox directory left by exited processes under {}",
        scratch.display()
    );
    let stale = scratch.join("af-sandbox-2000000000-missing-goal");
    let ordinary = err(&run(false));
    let diagnostic = ordinary.trim_end_matches('\n');
    assert!(
        diagnostic.starts_with(&format!("af task: cannot open goal file {shown}: ")),
        "{ordinary}"
    );
    assert!(
        diagnostic.ends_with(
            "; write the goal there, or pass --goal FILE naming an existing Markdown file"
        ),
        "{ordinary}"
    );
    assert_eq!(ordinary.lines().count(), 1, "{ordinary}");

    std::fs::create_dir(&stale).unwrap();
    std::fs::write(stale.join("leftover"), b"abandoned").unwrap();
    assert_eq!(err(&run(false)), format!("{ordinary}{cleanup}\n"));
    assert!(!stale.exists());

    std::fs::create_dir(&stale).unwrap();
    let json = run(true);
    let document: Value = serde_json::from_slice(&json.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("error-v2.json"), &document);
    assert_eq!(document["cause"], "input_unreadable", "{document}");
    assert_eq!(document["command"], "af task");
    assert_eq!(document["exit_code"], 1);
    assert_eq!(
        document["error"],
        diagnostic.strip_prefix("af task: ").unwrap()
    );
    assert_eq!(
        document["details"],
        json!({"file": shown, "what": "goal file"})
    );
    assert_eq!(
        document["next_action"],
        format!(
            "af task run fix-2 --from pagination-cli --goal {shown} --state {}",
            state.display()
        )
    );
    assert_eq!(err(&json), format!("{ordinary}{cleanup}\n"));
    assert!(!stale.exists());
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn an_independent_client_refuses_a_test_home_after_cleanup_claims_it() {
    use af_sandbox::removal::set_before_final_unlink;
    use af_sandbox::stale::{TEST_HOME_LEASE, sweep_stale_sandboxes_in};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let home = root.join("af-check-2000000000-test-home-claimed");
    let alias = root.join("alias");
    let alias_with_trailing_slash = alias.join("");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(home.file_name().unwrap(), &alias).unwrap();

    let mut paths = vec![home.clone(), alias.clone(), alias_with_trailing_slash];
    let over_limit = if cfg!(target_os = "linux") {
        let mut previous = alias;
        for hops in 2..=41 {
            let path = root.join(format!("alias-{hops}"));
            symlink(previous.file_name().unwrap(), &path).unwrap();
            previous = path;
            if matches!(hops, 39 | 40) {
                assert_eq!(previous.canonicalize().unwrap(), home);
                paths.push(previous.clone());
            }
        }
        paths.push(root.join("alias-40/"));
        assert_eq!(
            fs::metadata(&previous).unwrap_err().raw_os_error(),
            Some(nix::libc::ELOOP)
        );
        Some(previous)
    } else {
        None
    };

    let client = |path: &Path| {
        crate::common::af()
            .arg("--version")
            .env("HOME", path)
            .output()
            .unwrap()
    };
    let assert_started = move |path: &Path| {
        let started = client(path);
        assert!(
            started.status.success(),
            "HOME={}: {}",
            path.display(),
            err(&started)
        );
    };
    for path in paths.iter().chain(&over_limit) {
        assert_started(path);
    }

    let marker = home.join(TEST_HOME_LEASE);
    fs::write(&marker, []).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o400)).unwrap();
    for path in &paths {
        assert_started(path);
    }
    let claimed = af_sandbox::removal::claim_name(
        std::process::id(),
        af_sandbox::Identity::of(&home).unwrap(),
    );
    let observed = std::rc::Rc::new(std::cell::Cell::new(false));
    let witness = observed.clone();
    let claimed_paths = paths.clone();
    set_before_final_unlink(Some(Box::new(move |name| {
        if name == claimed {
            witness.set(true);
            assert!(!home.exists(), "HOME must already have been moved");
            for path in &claimed_paths {
                let refused = client(path);
                assert_eq!(
                    refused.status.code(),
                    Some(1),
                    "HOME={}: {}",
                    path.display(),
                    err(&refused)
                );
                let diagnostic = err(&refused);
                assert!(
                    diagnostic.contains(&format!("af: cannot hold test home {}", path.display())),
                    "{diagnostic}"
                );
                assert!(
                    diagnostic.contains("test home cleanup is in progress"),
                    "{diagnostic}"
                );
                assert!(refused.stdout.is_empty());
            }
            if let Some(path) = &over_limit {
                assert_started(path);
            }
        }
    })));
    let report = sweep_stale_sandboxes_in(&root);
    set_before_final_unlink(None);
    assert!(observed.get(), "the sweep must claim the test home");
    assert_eq!((report.removed, report.failed), (1, 0));
    for path in &paths {
        assert_started(path);
    }
}
