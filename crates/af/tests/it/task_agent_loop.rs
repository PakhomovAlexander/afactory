//! The agent loop's verbs end to end (ADR-0211), over Stores the CLI fixture pipelines build:
//! `af task findings` over a reviewed Task whose reviewer reports two findings; `af task
//! materialize` and `af task diff` over a candidate that adds, deletes and changes the mode of
//! files; delivering a verified verification Task of another Task's retained candidate; `af task
//! report --pr-body` through `scripts/check-pr-report.py`; and one background run that `af task
//! run --detach` starts, `af task status`, `af task wait` and `af task events` follow, and `af
//! task cancel` stops, after which a foreground run resumes it and prints its progress lines and
//! last line.

#[cfg(target_os = "linux")]
use af_store::Cas;
use af_store::EventStore;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::{schemas, task_cli, task_gc, task_interrupt};

fn workspace() -> PathBuf {
    std::env::var_os("AF_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

#[cfg(target_os = "linux")]
fn wake_wait_for_child_record(state: &Path) {
    let until = Instant::now() + Duration::from_secs(60);
    while !state.join("runs/gc-older-1.json").exists() {
        assert!(
            Instant::now() < until,
            "detached child did not persist its ordinary run record"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_registration_launch_crashes_immediate_finish_and_codex_queue_are_durable() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_gc::fixture(root.path());
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    let owner = root.path().join("owner");
    std::fs::create_dir(&owner).unwrap();
    std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = owner.canonicalize().unwrap();
    let binary = owner.join("codex-fixture");
    let calls = owner.join("native-argv");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", calls.display()),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = owner.join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // Match Codex's deployed pathname socket: directory protection, not socket mode,
    // excludes other users. Exercise grant, pre-detach registration and real peer preflight.
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o777)).unwrap();
    let grant = owner.join("grant.json");
    let wake = |args: &[&str]| {
        crate::common::af()
            .current_dir(&repo)
            .args(["task", "wake", "--state"])
            .arg(&state)
            .args(args)
            .output()
            .unwrap()
    };
    let route = document(
        &wake(&[
            "grant",
            "gc-older",
            "--host",
            "codex",
            "--session",
            "existing-thread",
            "--executable",
            binary.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--grant-file",
            grant.to_str().unwrap(),
        ]),
        0,
        None,
    );
    assert!(route.get("capability").is_none());
    let denied = af(
        &repo,
        &state,
        &[
            "task",
            "run",
            "gc-older",
            "--execute",
            "--detach",
            "--wake-route",
            "/absent-owner-grant",
        ],
    );
    assert!(!denied.status.success());
    assert!(
        !state.join("runs").exists(),
        "registration refusal launches no run"
    );
    let barrier = root.path().join("barriers");
    let before = barrier.join("wake-before-launch-1");
    std::fs::create_dir_all(&before).unwrap();
    let spawn = || {
        crate::common::af()
            .current_dir(&repo)
            .args([
                "task",
                "run",
                "gc-older",
                "--execute",
                "--detach",
                "--json",
                "--state",
            ])
            .arg(&state)
            .arg("--wake-route")
            .arg(&grant)
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barrier)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let wait_ready = |point: &Path| {
        let until = Instant::now() + Duration::from_secs(60);
        while !point.join("ready").exists() {
            assert!(
                Instant::now() < until,
                "wake launch barrier did not become ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut parent = spawn();
    wait_ready(&before);
    let inspected = document(&wake(&["inspect"]), 0, Some("task-wake-status-v2.json"));
    assert_eq!(inspected["subscriptions"].as_array().unwrap().len(), 1);
    assert_eq!(
        inspected["subscriptions"][0]["registration"]["launch_intent"],
        true
    );
    assert!(!state.join("runs").exists());
    parent.kill().unwrap();
    parent.wait().unwrap();
    let before_events = EventStore::open_read_only(state.join("events.sqlite"))
        .unwrap()
        .replay(&af_store::store::task::task_run_id("gc-older").unwrap())
        .unwrap();
    document(&wake(&["drain"]), 0, None);
    assert!(
        !state.join("runs").exists(),
        "driver must not respawn committed launch intent"
    );
    assert!(!calls.exists());
    assert_eq!(
        before_events,
        EventStore::open_read_only(state.join("events.sqlite"))
            .unwrap()
            .replay(&af_store::store::task::task_run_id("gc-older").unwrap())
            .unwrap()
    );
    std::fs::remove_dir_all(&before).unwrap();
    let after = barrier.join("wake-after-launch-1");
    std::fs::create_dir_all(&after).unwrap();
    let mut parent = spawn();
    wait_ready(&after);
    wake_wait_for_child_record(&state);
    // Child finishes while the detach parent cannot return. No parent callback extracts it.
    document(
        &af(
            &repo,
            &state,
            &["task", "wait", "gc-older", "--timeout", "60", "--json"],
        ),
        0,
        Some("task-status-v3.json"),
    );
    parent.kill().unwrap();
    parent.wait().unwrap();
    document(&wake(&["drain"]), 0, None);
    let sent = std::fs::read_to_string(&calls).unwrap();
    let argv: Vec<_> = sent.lines().collect();
    assert_eq!(
        &argv[..4],
        ["queue", "--thread", "existing-thread", "--message"]
    );
    assert!(argv[4].starts_with("AF Task wake metadata. Task: gc-older;"));
    assert!(!argv[4].contains("Implement offset/limit"));
    assert_eq!(argv[5], "--remote");
    assert_eq!(argv[6], format!("unix://{}", socket.display()));
    let inspected = document(&wake(&["inspect"]), 0, Some("task-wake-status-v2.json"));
    assert_eq!(
        inspected["uncertain_session_fences"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let unknown = inspected["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["state"] == "admission_unknown")
        .unwrap();
    assert_eq!(unknown["receipts"].as_array().unwrap().len(), 3);
    std::fs::remove_file(&calls).unwrap();
    document(&wake(&["drain"]), 0, None);
    assert!(
        !calls.exists(),
        "lost native response never causes another queue call"
    );
    expect(&wake(&["revoke", "--route", grant.to_str().unwrap()]), 0);
    let denied = af(
        &repo,
        &state,
        &[
            "task",
            "run",
            "gc-older",
            "--execute",
            "--detach",
            "--wake-route",
            grant.to_str().unwrap(),
        ],
    );
    assert!(
        !denied.status.success(),
        "revoked grant refuses detached dispatch"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_original_session_peer_and_endpoint_substitution_refuse_without_native_calls() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_gc::fixture(root.path());
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    let owner = root.path().join("owner");
    std::fs::create_dir(&owner).unwrap();
    std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = owner.canonicalize().unwrap();
    let binary = owner.join("native-fixture");
    let sentinel = owner.join("called");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\ntouch '{}'\n", sentinel.display()),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let installed = owner.join("extension.ts");
    std::fs::write(&installed, "// reviewed stand-in; no native host").unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let wake = |args: &[&str]| {
        crate::common::af()
            .current_dir(&repo)
            .args(["task", "wake", "--state"])
            .arg(&state)
            .args(args)
            .output()
            .unwrap()
    };
    let grant = owner.join("pi.json");
    document(
        &wake(&[
            "grant",
            "gc-older",
            "--host",
            "pi",
            "--session",
            "original",
            "--executable",
            binary.to_str().unwrap(),
            "--extension",
            installed.to_str().unwrap(),
            "--grant-file",
            grant.to_str().unwrap(),
        ]),
        0,
        None,
    );
    assert!(
        !wake(&[
            "pi-next",
            "--route",
            grant.to_str().unwrap(),
            "--session",
            "other"
        ])
        .status
        .success()
    );
    let wrong_peer = wake(&[
        "pi-next",
        "--route",
        grant.to_str().unwrap(),
        "--session",
        "original",
    ]);
    assert!(!wrong_peer.status.success());
    assert!(err(&wrong_peer).contains("peer"));
    assert!(!sentinel.exists());
    let endpoint = owner.join("endpoint");
    std::fs::create_dir(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = endpoint.join("native.sock");
    // An inert socket inode is sufficient for owner-selected endpoint metadata. This
    // negative fixture performs no IPC: substitution must refuse before any connection.
    nix::sys::stat::mknod(
        &socket,
        nix::sys::stat::SFlag::S_IFSOCK,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        0,
    )
    .unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o777)).unwrap();
    let grant = owner.join("codex.json");
    let codex_grant = || {
        wake(&[
            "grant",
            "gc-older",
            "--host",
            "codex",
            "--session",
            "thread",
            "--executable",
            binary.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--grant-file",
            grant.to_str().unwrap(),
        ])
    };
    // A permissive socket is safe only behind the admitted private directory. Refuse
    // both readable and writable group/other parents before creating grant authority.
    for mode in [0o755, 0o770, 0o777] {
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(mode)).unwrap();
        let denied = codex_grant();
        assert!(!denied.status.success());
        assert!(err(&denied).contains("owner-private"));
        assert!(!grant.exists());
    }
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o700)).unwrap();
    document(&codex_grant(), 0, None);
    document(
        &wake(&["register", "gc-older", "--route", grant.to_str().unwrap()]),
        0,
        None,
    );
    // Revalidate the parent on route use, not just initial grant installation.
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o777)).unwrap();
    let denied = wake(&["register", "gc-older", "--route", grant.to_str().unwrap()]);
    assert!(!denied.status.success());
    assert!(err(&denied).contains("owner-private"));
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Retain the original socket inode at a different path so the replacement cannot reuse it.
    let original = endpoint.join("original.sock");
    std::fs::rename(&socket, &original).unwrap();
    std::os::unix::fs::symlink(&original, &socket).unwrap();
    assert!(
        !wake(&["register", "gc-older", "--route", grant.to_str().unwrap()])
            .status
            .success(),
        "a symlink to the pinned inode is not an admitted canonical endpoint"
    );
    std::fs::remove_file(&socket).unwrap();
    nix::sys::stat::mknod(
        &socket,
        nix::sys::stat::SFlag::S_IFSOCK,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        0,
    )
    .unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        !wake(&["register", "gc-older", "--route", grant.to_str().unwrap()])
            .status
            .success()
    );
    assert!(!state.join("runs").exists());
    assert!(!sentinel.exists());
    let capabilities = document(
        &wake(&["capabilities"]),
        0,
        Some("task-wake-capabilities-v1.json"),
    );
    assert_eq!(capabilities["claude"], "unavailable_live_tests_deferred");
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_detached_pi_receiver_authenticates_parent_and_replays_without_resend() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_gc::fixture(root.path());
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    let owner = root.path().join("owner");
    std::fs::create_dir(&owner).unwrap();
    std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = owner.canonicalize().unwrap();
    // A recording host process, never a real Pi host. Copy its small interpreter so the
    // kernel's parent executable identity has explicit owner installation provenance.
    let binary = owner.join("interactive-host-standin");
    std::fs::copy(std::fs::canonicalize("/bin/sh").unwrap(), &binary).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let installed = owner.join("extension.ts");
    std::fs::write(&installed, "// recording host fixture; no native calls").unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let grant = owner.join("grant.json");
    let wake = |args: &[&str]| {
        crate::common::af()
            .current_dir(&repo)
            .args(["task", "wake", "--state"])
            .arg(&state)
            .args(args)
            .output()
            .unwrap()
    };
    document(
        &wake(&[
            "grant",
            "gc-older",
            "--host",
            "pi",
            "--session",
            "original",
            "--executable",
            binary.to_str().unwrap(),
            "--extension",
            installed.to_str().unwrap(),
            "--grant-file",
            grant.to_str().unwrap(),
        ]),
        0,
        None,
    );
    let barrier = root.path().join("barriers");
    let before = barrier.join("wake-before-launch-1");
    std::fs::create_dir_all(&before).unwrap();
    let spawn = || {
        crate::common::af()
            .current_dir(&repo)
            .args([
                "task",
                "run",
                "gc-older",
                "--execute",
                "--detach",
                "--state",
            ])
            .arg(&state)
            .arg("--wake-route")
            .arg(&grant)
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barrier)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let ready = |point: &Path| {
        let until = Instant::now() + Duration::from_secs(60);
        while !point.join("ready").exists() {
            assert!(
                Instant::now() < until,
                "wake launch barrier did not become ready"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut parent = spawn();
    ready(&before);
    let status = document(&wake(&["inspect"]), 0, Some("task-wake-status-v2.json"));
    assert_eq!(
        status["subscriptions"][0]["registration"]["launch_intent"],
        true
    );
    assert!(
        !state.join("runs").exists(),
        "registration must precede launch"
    );
    parent.kill().unwrap();
    parent.wait().unwrap();
    document(&wake(&["drain"]), 0, None);
    assert!(
        !state.join("runs").exists(),
        "driver cannot respawn launch intent"
    );
    std::fs::remove_dir_all(&before).unwrap();
    let after = barrier.join("wake-after-launch-1");
    std::fs::create_dir_all(&after).unwrap();
    let mut parent = spawn();
    ready(&after);
    wake_wait_for_child_record(&state);
    document(
        &af(
            &repo,
            &state,
            &["task", "wait", "gc-older", "--timeout", "60", "--json"],
        ),
        0,
        Some("task-status-v3.json"),
    );
    // The authoritative completion precedes detach returning; lose that parent's response.
    parent.kill().unwrap();
    parent.wait().unwrap();
    // No foreground drain after completion: the authenticated hook must catch up itself.
    let pull = || {
        let environment = crate::common::af();
        let mut shell = Command::new(&binary);
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                shell.env(name, value);
            }
        }
        // The trailing exit keeps the shell as the authenticated parent, rather than
        // letting it optimize its final command into exec.
        shell.current_dir(&repo).arg("-c").arg("\"$1\" task wake --state \"$2\" pi-next --route \"$3\" --session original; result=$?; exit $result")
            .arg("recording-pi-host").arg(crate::common::af_binary()).arg(&state).arg(&grant).output().unwrap()
    };
    let packet = document(&pull(), 0, Some("task-wake-pi-next-v1.json"));
    assert!(
        packet["message"]
            .as_str()
            .unwrap()
            .starts_with("AF Task wake metadata. Task: gc-older;")
    );
    assert_eq!(packet["session"], "original");
    assert_eq!(packet["turn_started"], Value::Null);
    assert_eq!(packet["reported"], Value::Null);
    // Discard the first return, reopen another authenticated host process: no native retry.
    let replay = document(&pull(), 0, Some("task-wake-pi-next-v1.json"));
    assert_eq!(replay["message"], Value::Null);
    let status = document(&wake(&["inspect"]), 0, Some("task-wake-status-v2.json"));
    assert_eq!(status["deliveries"][0]["state"], "admission_unknown");
    assert_eq!(
        status["deliveries"][0]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[cfg(target_os = "linux")]
struct WakePiFixture {
    _root: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    machine: PathBuf,
    owner: PathBuf,
    binary: PathBuf,
    extension: PathBuf,
}

#[cfg(target_os = "linux")]
impl WakePiFixture {
    fn new() -> Self {
        Self::configured(|_| {})
    }
    fn configured(configure: impl FnOnce(&Path)) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        static PRISTINE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let pristine = PRISTINE.get_or_init(|| {
            let home = crate::common::private_home_env()[0].1.clone();
            let template = tempfile::tempdir_in(home).unwrap();
            let (repo, _) = task_gc::fixture(template.path());
            let _ = template.keep();
            repo
        });
        let repo = root.path().join("repo");
        let state = root.path().join("state");
        crate::common::copy_fixture(pristine, &repo);
        configure(&repo);
        expect(
            &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
            0,
        );
        let owner = root.path().join("owner");
        std::fs::create_dir(&owner).unwrap();
        std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = owner.canonicalize().unwrap();
        let binary = owner.join("interactive-pi-standin");
        std::fs::copy(std::fs::canonicalize("/bin/sh").unwrap(), &binary).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let extension = owner.join("extension.ts");
        std::fs::write(&extension, "// recording fixture, no host calls").unwrap();
        std::fs::set_permissions(&extension, std::fs::Permissions::from_mode(0o600)).unwrap();
        let account = root.path().join("machine");
        std::fs::create_dir(&account).unwrap();
        std::fs::set_permissions(&account, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            machine: account.join(".local/state"),
            _root: root,
            repo,
            state,
            owner,
            binary,
            extension,
        }
    }
    fn wake(&self, state: &Path, args: &[&str]) -> Command {
        let mut command = crate::common::af();
        command
            .current_dir(&self.repo)
            .env("XDG_STATE_HOME", &self.machine)
            .env(
                "AF_TEST_WAKE_ACCOUNT_HOME",
                self.machine.parent().unwrap().parent().unwrap(),
            )
            .args(["task", "wake", "--state"])
            .arg(state)
            .args(args);
        command
    }
    fn authority(&self) -> PathBuf {
        let identity =
            af_store::content_id(&serde_json::json!({"domain":"af/wake-machine-session-store/1"}))
                .unwrap();
        self.machine
            .join("af/task/local")
            .join(identity.strip_prefix("sha256:").unwrap())
    }
    fn grant(&self, state: &Path, file: &Path) -> Command {
        self.grant_session(state, file, "original")
    }
    fn grant_session(&self, state: &Path, file: &Path, session: &str) -> Command {
        self.wake(
            state,
            &[
                "grant",
                "gc-older",
                "--host",
                "pi",
                "--session",
                session,
                "--executable",
                self.binary.to_str().unwrap(),
                "--extension",
                self.extension.to_str().unwrap(),
                "--grant-file",
                file.to_str().unwrap(),
            ],
        )
    }
    fn pull(&self, grant: &Path) -> Value {
        self.pull_session(grant, "original")
    }
    fn pull_session(&self, grant: &Path, session: &str) -> Value {
        let output = self.pull_command(grant, session).output().unwrap();
        document(&output, 0, Some("task-wake-pi-next-v1.json"))
    }
    fn pull_command(&self, grant: &Path, session: &str) -> Command {
        let mut host = Command::new(&self.binary);
        for (name, value) in crate::common::af().get_envs() {
            if let Some(value) = value {
                host.env(name, value);
            }
        }
        // Keep the actual pinned interpreter as the child's authenticated parent.
        host.current_dir(&self.repo).env("XDG_STATE_HOME", &self.machine)
            .env("AF_TEST_WAKE_ACCOUNT_HOME", self.machine.parent().unwrap().parent().unwrap())
            .args(["-c", "\"$1\" task wake --state \"$2\" pi-next --route \"$3\" --session \"$4\"; result=$?; exit $result", "recording-pi"])
            .arg(crate::common::af_binary()).arg(&self.state).arg(grant).arg(session);
        host
    }
    fn register(&self, grant: &Path) -> String {
        document(&self.grant(&self.state, grant).output().unwrap(), 0, None);
        let registration = document(
            &self
                .wake(
                    &self.state,
                    &["register", "gc-older", "--route", grant.to_str().unwrap()],
                )
                .output()
                .unwrap(),
            0,
            None,
        );
        registration["subscription"]["subscription_id"]
            .as_str()
            .unwrap()
            .into()
    }
    fn pause_poll(&self, grant: &Path, point: &str) -> (task_interrupt::ChildGuard, PathBuf) {
        let barriers = self.owner.join("barriers");
        let barrier = barriers.join(point);
        std::fs::create_dir_all(&barrier).unwrap();
        let child = self
            .pull_command(grant, "original")
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = task_interrupt::ChildGuard(Some(child));
        await_observation_read(&mut child, &barrier.join("ready"));
        (child, barrier)
    }
    fn no_wake_effects(&self, id: &str) {
        let store = EventStore::open(self.state.join("events.sqlite")).unwrap();
        let retained = store.inspect_wake(id).unwrap();
        assert!(retained.checkpoint.is_none());
        assert!(retained.envelopes.is_empty());
        assert!(store.wake_deliveries().unwrap().is_empty());
        assert!(
            store
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    fn finish(&self) {
        expect(
            &af(
                &self.repo,
                &self.state,
                &["task", "run", "gc-older", "--execute"],
            ),
            0,
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_clock_capture_precedes_checked_append() {
    clock_capture_contention(false, "wake-clock-captured-1", None);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_clock_capture_precedes_new_checkpoint() {
    clock_capture_contention(true, "wake-clock-captured-1", None);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_clock_races_refuse_invalid_clocks_and_future_checked_evidence() {
    std::thread::scope(|scope| {
        for checkpoint in [false, true] {
            scope.spawn(move || {
                for invalid in ["future", "rollback", "zero"] {
                    clock_capture_contention(checkpoint, "wake-clock-captured-1", Some(invalid));
                }
            });
        }
        // A valid append inside/after projection must not conceal its impossible policy time
        // when raw currentness goes through the fresh serialized validation branch.
        for point in [
            "wake-final-state-captured-1",
            "wake-source-observed-1",
            "wake-before-commit-1",
        ] {
            clock_capture_contention(false, point, Some("future"));
        }
    });
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_serialized_clock_is_monotonic_across_all_samples() {
    // History is older than every sampled clock, including the rollback below initial.
    // A future-evidence refusal cannot accidentally satisfy these assertions.
    for final_offset in [1i64, -1, 2, 3] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let initial = checked_wake_clock(&f.state) + 1000;
        let roots = f.owner.join("barriers");
        let captured = roots.join("wake-clock-captured-1");
        let source = roots.join("wake-final-state-captured-1");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(roots.join("clock-ms"), initial.to_string()).unwrap();
        let (mut poll, _) = f.pause_poll(&grant, "wake-clock-captured-1");
        std::fs::write(roots.join("clock-ms"), (initial + 2).to_string()).unwrap();
        std::fs::write(captured.join("proceed"), []).unwrap();
        await_observation_read(&mut poll, &source.join("ready"));
        expect(
            &crate::common::af()
                .current_dir(&f.repo)
                .args(["task", "run", "gc-older", "--execute", "--state"])
                .arg(&f.state)
                .env("AF_TEST_CLOCK_FIXED_MS", (initial - 10).to_string())
                .output()
                .unwrap(),
            0,
        );
        let final_clock = initial.checked_add_signed(final_offset).unwrap();
        assert!(checked_wake_clock(&f.state) < final_clock);
        std::fs::write(roots.join("clock-ms"), final_clock.to_string()).unwrap();
        std::fs::write(source.join("proceed"), []).unwrap();
        let output = poll.0.take().unwrap().wait_with_output().unwrap();
        if final_offset < 2 {
            assert!(
                !output.status.success(),
                "rollback {final_offset}: {}",
                out(&output)
            );
        } else {
            assert_empty_pi_poll(&output);
        }
        f.no_wake_effects(&id);
        if final_offset >= 2 {
            let packet = f
                .pull_command(&grant, "original")
                .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &roots)
                .output()
                .unwrap();
            assert!(document(&packet, 0, Some("task-wake-pi-next-v1.json"))["message"].is_string());
            assert_empty_pi_poll(
                &f.pull_command(&grant, "original")
                    .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &roots)
                    .output()
                    .unwrap(),
            );
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_clock_capture_cannot_mask_invalid_current_evidence() {
    invalid_current_evidence("wake-clock-captured-1", &["history", "revoked"]);
}

#[cfg(target_os = "linux")]
fn checked_wake_clock(state: &Path) -> u64 {
    use af_store::store::task as stored;
    EventStore::open(state.join("events.sqlite"))
        .unwrap()
        .replay(&stored::task_run_id("gc-older").unwrap())
        .unwrap()
        .iter()
        .map(|event| {
            if stored::is_execution_started(event) {
                stored::read_execution_started(event).unwrap().now_unix_ms
            } else if stored::is_provider_event(event) {
                stored::read_provider_event(event).unwrap().now_unix_ms
            } else if stored::gate_retry::is_gate_retried(event) {
                stored::gate_retry::read_gate_retried(event)
                    .unwrap()
                    .now_unix_ms
            } else {
                stored::read_task_transition(event).unwrap().now_unix_ms
            }
        })
        .max()
        .unwrap()
        + 1
}

#[cfg(target_os = "linux")]
fn clock_capture_contention(checkpoint: bool, point: &str, invalid: Option<&str>) {
    let f = WakePiFixture::new();
    let grant = f.owner.join("grant.json");
    let id = f.register(&grant);
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 1000;
    let barriers = f.owner.join("barriers");
    std::fs::create_dir_all(&barriers).unwrap();
    std::fs::write(barriers.join("clock-ms"), clock.to_string()).unwrap();
    let (mut poll, barrier) = f.pause_poll(&grant, point);
    let expected = if checkpoint {
        let second = f.owner.join("second-clock");
        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("clock-ms"), (clock + 1).to_string()).unwrap();
        assert_empty_pi_poll(
            &f.pull_command(&grant, "original")
                .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &second)
                .output()
                .unwrap(),
        );
        Some(
            EventStore::open(f.state.join("events.sqlite"))
                .unwrap()
                .inspect_wake(&id)
                .unwrap()
                .checkpoint
                .unwrap(),
        )
    } else {
        expect(
            &crate::common::af()
                .current_dir(&f.repo)
                .args(["task", "run", "gc-older", "--execute", "--state"])
                .arg(&f.state)
                .env("AF_TEST_CLOCK_FIXED_MS", (clock + 1).to_string())
                .output()
                .unwrap(),
            0,
        );
        None
    };
    let coherent_clock = match invalid {
        Some("future") => clock,
        Some("rollback") => clock - 1,
        Some("zero") => 0,
        None => (clock + 2).max(checked_wake_clock(&f.state)),
        _ => unreachable!(),
    };
    std::fs::write(barriers.join("clock-ms"), coherent_clock.to_string()).unwrap();
    std::fs::write(barrier.join("proceed"), []).unwrap();
    let output = poll.0.take().unwrap().wait_with_output().unwrap();
    if invalid.is_some() {
        assert!(
            !output.status.success(),
            "{point}/{invalid:?}: {}",
            out(&output)
        );
    } else {
        assert_empty_pi_poll(&output);
    }
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    assert_eq!(store.inspect_wake(&id).unwrap().checkpoint, expected);
    assert!(store.inspect_wake(&id).unwrap().envelopes.is_empty());
    assert!(store.wake_deliveries().unwrap().is_empty());
    assert!(
        store
            .wake_uncertainty()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    if invalid.is_some() {
        return;
    }
    if checkpoint {
        expect(
            &crate::common::af()
                .current_dir(&f.repo)
                .args(["task", "run", "gc-older", "--execute", "--state"])
                .arg(&f.state)
                .env("AF_TEST_CLOCK_FIXED_MS", (clock + 2).to_string())
                .output()
                .unwrap(),
            0,
        );
        std::fs::write(
            barriers.join("clock-ms"),
            (clock + 3).max(checked_wake_clock(&f.state)).to_string(),
        )
        .unwrap();
    }
    let packet = f
        .pull_command(&grant, "original")
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .output()
        .unwrap();
    assert!(
        document(&packet, 0, Some("task-wake-pi-next-v1.json"))["message"]
            .as_str()
            .unwrap()
            .contains("Task: gc-older;")
    );
    assert_empty_pi_poll(
        &f.pull_command(&grant, "original")
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .output()
            .unwrap(),
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_reads_single_link_during_public_process_publication() {
    use std::os::unix::fs::MetadataExt;
    for check in [
        None,
        Some("wake-recorder-check-1"),
        Some("wake-recorder-check-2"),
    ] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let mut poll = check.map(|point| f.pause_poll(&grant, point));
        let barriers = f.owner.join("publication");
        let barrier = barriers.join("run-published-1");
        std::fs::create_dir_all(&barrier).unwrap();
        let runner = crate::common::af()
            .current_dir(&f.repo)
            .args(["task", "run", "gc-older", "--execute", "--state"])
            .arg(&f.state)
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut runner = task_interrupt::ChildGuard(Some(runner));
        await_observation_read(&mut runner, &barrier.join("ready"));
        if let Some((child, check_barrier)) = &mut poll {
            std::fs::write(check_barrier.join("proceed"), []).unwrap();
            assert_empty_pi_poll(&child.0.take().unwrap().wait_with_output().unwrap());
            f.no_wake_effects(&id);
        } else {
            assert_empty_pi_poll(&f.pull_command(&grant, "original").output().unwrap());
        }
        assert_eq!(
            std::fs::metadata(f.state.join("runs/gc-older-1.json"))
                .unwrap()
                .nlink(),
            1
        );
        assert!(
            EventStore::open(f.state.join("events.sqlite"))
                .unwrap()
                .inspect_wake(&id)
                .unwrap()
                .envelopes
                .is_empty()
        );
        std::fs::write(barrier.join("proceed"), []).unwrap();
        expect(&runner.0.take().unwrap().wait_with_output().unwrap(), 0);
        assert!(
            f.pull(&grant)["message"]
                .as_str()
                .unwrap()
                .contains("Task: gc-older;")
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_foreign_hard_link_during_public_process_publication() {
    let f = WakePiFixture::new();
    let grant = f.owner.join("grant.json");
    let id = f.register(&grant);
    let barriers = f.owner.join("publication");
    let barrier = barriers.join("run-published-1");
    std::fs::create_dir_all(&barrier).unwrap();
    let runner = crate::common::af()
        .current_dir(&f.repo)
        .args(["task", "run", "gc-older", "--execute", "--state"])
        .arg(&f.state)
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut runner = task_interrupt::ChildGuard(Some(runner));
    await_observation_read(&mut runner, &barrier.join("ready"));
    let foreign = f.owner.join("foreign-link");
    std::fs::hard_link(f.state.join("runs/gc-older-1.json"), &foreign).unwrap();
    let output = f.pull_command(&grant, "original").output().unwrap();
    assert!(!output.status.success(), "{}", out(&output));
    f.no_wake_effects(&id);
    std::fs::remove_file(foreign).unwrap();
    std::fs::write(barrier.join("proceed"), []).unwrap();
    expect(&runner.0.take().unwrap().wait_with_output().unwrap(), 0);
    assert!(
        f.pull(&grant)["message"]
            .as_str()
            .unwrap()
            .contains("Task: gc-older;")
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_defers_public_run_recorder_contention() {
    for point in [
        "wake-final-state-captured-1",
        "wake-source-observed-1",
        "wake-before-commit-1",
    ] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let (mut child, barrier) = f.pause_poll(&grant, point);
        // Public writer: first selected process recorder and authoritative checked completion.
        f.finish();
        std::fs::write(barrier.join("proceed"), []).unwrap();
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        assert_empty_pi_poll(&output);
        f.no_wake_effects(&id);
        assert!(
            f.pull(&grant)["message"]
                .as_str()
                .unwrap()
                .starts_with("AF Task wake metadata. Task: gc-older;")
        );
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        assert_eq!(store.wake_deliveries().unwrap().len(), 1);
        assert_eq!(
            store.inspect_wake(&id).unwrap().envelopes[0]
                .observation
                .kind,
            af_contracts::task::wake::WakeKindV1::Completed
        );
        assert_eq!(f.pull(&grant)["message"], Value::Null);
    }
}

#[cfg(target_os = "linux")]
fn assert_empty_pi_poll(output: &Output) {
    assert_eq!(
        document(output, 0, Some("task-wake-pi-next-v1.json")),
        serde_json::json!({
            "schema":"af/task-wake-pi-next@1", "session":"original", "message":null,
            "delivery_id":null, "admission":"unknown_if_packet_returned", "turn_started":null,
            "reported":null
        })
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_defers_both_atomic_recorder_checks_before_run_lease() {
    for point in ["wake-recorder-check-1", "wake-recorder-check-2"] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let (mut poll, barrier) = f.pause_poll(&grant, point);
        let run_barriers = f.owner.join("run-barriers");
        let run_barrier = run_barriers.join("run-recorded-1");
        std::fs::create_dir_all(&run_barrier).unwrap();
        let runner = crate::common::af()
            .current_dir(&f.repo)
            .args(["task", "run", "gc-older", "--execute", "--state"])
            .arg(&f.state)
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &run_barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut runner = task_interrupt::ChildGuard(Some(runner));
        await_observation_read(&mut runner, &run_barrier.join("ready"));
        // begin() has written the real process recorder but cannot yet take its lease.
        std::fs::write(barrier.join("proceed"), []).unwrap();
        assert_empty_pi_poll(&poll.0.take().unwrap().wait_with_output().unwrap());
        f.no_wake_effects(&id);
        std::fs::write(run_barrier.join("proceed"), []).unwrap();
        expect(&runner.0.take().unwrap().wait_with_output().unwrap(), 0);
        assert!(
            f.pull(&grant)["message"]
                .as_str()
                .unwrap()
                .contains("Task: gc-older;")
        );
        assert_eq!(f.pull(&grant)["message"], Value::Null);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_defers_public_cancellation_recorder_contention() {
    public_cancellation_contention(None);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_public_cancellation_cannot_mask_corruption() {
    for fault in ["checkpoint", "corrupt", "nonprivate", "foreign", "revoked"] {
        public_cancellation_contention(Some(fault));
    }
}

#[cfg(target_os = "linux")]
fn public_cancellation_contention(fault: Option<&str>) {
    public_cancellation_contention_at_publication(fault, false);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_reads_single_link_during_public_cancellation_publication() {
    public_cancellation_contention_at_publication(None, true);
}

#[cfg(target_os = "linux")]
fn cancellation_wake_fixture() -> WakePiFixture {
    WakePiFixture::configured(|repo| {
        let worker = repo.join(".af/task-packages/fixture/implementer/worker.py");
        let original = std::fs::read_to_string(&worker).unwrap();
        let ready = repo.parent().unwrap().join("worker-ready");
        let resume = repo.parent().unwrap().join("worker-resume");
        let hold = format!(
            "import os,time\nif not os.path.exists({resume:?}):\n    open({ready:?},'w').close()\n    while not os.path.exists({resume:?}): time.sleep(0.01)\n",
            resume = resume.to_str().unwrap(),
            ready = ready.to_str().unwrap()
        );
        std::fs::write(
            worker,
            original.replace(
                "request=json.load(sys.stdin)\n",
                &format!("request=json.load(sys.stdin)\n{hold}"),
            ),
        )
        .unwrap();
        task_interrupt::commit_fixture(repo);
    })
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_validates_retained_checkpoint_before_cancellation_rebuild() {
    for fault in [
        None,
        Some("scope"),
        Some("boundary"),
        Some("progress"),
        Some("source"),
        Some("provenance"),
    ] {
        retained_cancellation_checkpoint(fault, None);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_cancellation_rebuild_revalidates_replacement_at_commit() {
    for fault in ["scope", "boundary", "progress", "source", "provenance"] {
        retained_cancellation_checkpoint(Some(fault), Some("wake-before-commit-1"));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_genuine_future_semantics_with_unchanged_run_facts() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        let f = cancellation_wake_fixture();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let runner = crate::common::af()
            .current_dir(&f.repo)
            .args(["task", "run", "gc-older", "--execute", "--state"])
            .arg(&f.state)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut runner = task_interrupt::ChildGuard(Some(runner));
        await_observation_read(&mut runner, &f.repo.parent().unwrap().join("worker-ready"));
        assert_eq!(f.pull(&grant)["message"], Value::Null);
        let mut store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        let before = store.inspect_wake(&id).unwrap();
        let mut checkpoint: Value =
            serde_json::from_str(before.checkpoint.as_ref().unwrap()).unwrap();
        std::fs::write(f.repo.parent().unwrap().join("worker-resume"), []).unwrap();
        expect(&runner.0.take().unwrap().wait_with_output().unwrap(), 0);
        let process: af_contracts::task::agent_loop::TaskRunProcessV1 =
            serde_json::from_slice(&std::fs::read(f.state.join("runs/gc-older-1.json")).unwrap())
                .unwrap();
        process.validate().unwrap();
        assert_eq!(process.task_id, "gc-older");
        assert!(!f.state.join("runs/gc-older-1.cancel.json").exists());
        let cas = Cas::open(f.state.join("cas")).unwrap();
        let actual = af_runtime::wake::project_with_run_facts(
            &store,
            &cas,
            &before.registration.subscription,
            None,
            checked_wake_clock(&f.state),
            // CLI recorder_facts emits only joined cancellations. Process-only records
            // are validated separately and supply no lifecycle facts.
            &[],
        )
        .unwrap();
        assert!(actual.caught_up);
        assert!(actual.observations.iter().any(|observation| {
            observation.kind == af_contracts::task::wake::WakeKindV1::Completed
                && observation.result_id.is_some()
        }));
        let completed = serde_json::to_value(actual.checkpoint).unwrap();
        assert_eq!(
            checkpoint["run_facts_digest"],
            completed["run_facts_digest"]
        );
        assert_ne!(checkpoint["prior_semantic"], completed["prior_semantic"]);
        // Genuine later episode/revision/state suppresses completion in the old fast path.
        checkpoint["prior_semantic"] = completed["prior_semantic"].clone();
        let paused = point.map(|point| f.pause_poll(&grant, point));
        let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
        db.execute(
            "UPDATE wake_subscriptions_v1 SET checkpoint=?2,checkpoint_digest=?3 WHERE id=?1",
            rusqlite::params![
                id,
                serde_json::to_string(&checkpoint).unwrap(),
                serde_json::to_string(
                    &serde_json::json!({"schema":"af/task-wake-checkpoint-seal@1",
                    "tag":af_store::content_id(&checkpoint).unwrap()})
                )
                .unwrap()
            ],
        )
        .unwrap();
        let snapshot = || {
            db.query_row("SELECT checkpoint,checkpoint_digest,through_sequence,source_sequence FROM wake_subscriptions_v1 WHERE id=?1", [&id],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))).unwrap()
        };
        let forged = snapshot();
        if point == Some("wake-final-state-captured-1") {
            let lease = store
                .take_task_lease(&cas, "gc-older", "seal-contention", 60_000)
                .unwrap();
            store.release_task_lease(&cas, &lease).unwrap();
        }
        let output = if let Some((mut poll, barrier)) = paused {
            std::fs::write(barrier.join("proceed"), []).unwrap();
            poll.0.take().unwrap().wait_with_output().unwrap()
        } else {
            f.pull_command(&grant, "original").output().unwrap()
        };
        assert!(!output.status.success(), "{}", out(&output));
        assert_eq!(snapshot(), forged);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM wake_outbox_v1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(store.wake_deliveries().unwrap().is_empty());
        assert_eq!(store.wake_uncertainty().unwrap(), serde_json::json!([]));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_complete_retained_continuation_tampering() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        for fault in [
            "semantic_state",
            "semantic_episode",
            "semantic_revision",
            "observations_increased",
            "clock_observed",
            "observed_time",
            "facts_digest",
        ] {
            retained_cancellation_checkpoint(Some(fault), point);
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_retained_history_lease_id() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        retained_cancellation_checkpoint(Some("lease_id"), point);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_retained_history_lease_role() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        retained_cancellation_checkpoint(Some("lease_role"), point);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_retained_history_lease_stale() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        retained_cancellation_checkpoint(Some("lease_stale"), point);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_refuses_retained_history_prefix() {
    for point in [
        None,
        Some("wake-before-commit-1"),
        Some("wake-final-state-captured-1"),
    ] {
        retained_cancellation_checkpoint(Some("prefix"), point);
    }
}

#[cfg(target_os = "linux")]
fn retained_cancellation_checkpoint(fault: Option<&str>, point: Option<&str>) {
    let f = cancellation_wake_fixture();
    let grant = f.owner.join("grant.json");
    let id = f.register(&grant);
    let runner = crate::common::af()
        .current_dir(&f.repo)
        .args(["task", "run", "gc-older", "--execute", "--state"])
        .arg(&f.state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut runner = task_interrupt::ChildGuard(Some(runner));
    await_observation_read(&mut runner, &f.repo.parent().unwrap().join("worker-ready"));
    // Persist the actual checked continuation BEFORE cancellation changes run facts.
    assert_eq!(f.pull(&grant)["message"], Value::Null);
    let mut store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let before = store.inspect_wake(&id).unwrap();
    assert!(before.checkpoint.is_some());
    assert!(before.envelopes.is_empty());
    expect(&af(&f.repo, &f.state, &["task", "cancel", "gc-older"]), 0);
    assert!(
        !runner
            .0
            .take()
            .unwrap()
            .wait_with_output()
            .unwrap()
            .status
            .success()
    );
    assert!(f.state.join("runs/gc-older-1.cancel.json").is_file());
    let paused = point.map(|point| f.pause_poll(&grant, point));
    let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
    let mut checkpoint: Value = serde_json::from_str(before.checkpoint.as_ref().unwrap()).unwrap();
    match fault {
        Some("semantic_none") => checkpoint["prior_semantic"] = Value::Null,
        Some("semantic_episode") => {
            if checkpoint["prior_semantic"].is_null() {
                checkpoint["prior_semantic"] = serde_json::json!([2, format!("sha256:{}", "f".repeat(64)),
                    {"phase":"finished", "outcome":"verified", "cause":null, "waiting_reason":null}]);
            } else {
                checkpoint["prior_semantic"][0] = 99.into();
            }
        }
        Some("semantic_revision") => {
            checkpoint["prior_semantic"] = serde_json::json!([1, format!("sha256:{}", "f".repeat(64)),
                {"phase":"finished", "outcome":"verified", "cause":null, "waiting_reason":null}]);
        }
        Some("semantic_state") => {
            checkpoint["prior_semantic"] = serde_json::json!([1, format!("sha256:{}", "a".repeat(64)),
                {"phase":"finished", "outcome":"verified", "cause":null, "waiting_reason":null}]);
        }
        Some("observations_increased") => {
            checkpoint["observations"] = (checkpoint["observations"].as_u64().unwrap() + 1).into()
        }
        Some("clock_observed") => {
            checkpoint["clock_observed"] = (!checkpoint["clock_observed"].as_bool().unwrap()).into()
        }
        Some("observed_time") => {
            checkpoint["observed_unix_ms"] =
                (checkpoint["observed_unix_ms"].as_u64().unwrap() + 1).into()
        }
        Some("facts_digest") => {
            checkpoint["run_facts_digest"] = format!("sha256:{}", "f".repeat(64)).into()
        }
        Some("lease_id") => checkpoint["lease_boundary"]["event_id"] = "f".repeat(26).into(),
        Some("lease_role") => {
            use af_contracts::{EventType, task::event::TaskChangeV1};
            let events = store
                .replay_window(
                    &before.registration.subscription.task.task_run_id,
                    0,
                    checkpoint["through"]["sequence"].as_u64().unwrap() + 1,
                )
                .unwrap();
            let event = events
                .iter()
                .find(|event| {
                    event.event_type == EventType::TaskTransitionV7
                        && !matches!(
                            af_store::store::task::read_task_transition(event)
                                .unwrap()
                                .change,
                            TaskChangeV1::Opened { .. }
                                | TaskChangeV1::LeaseTaken { .. }
                                | TaskChangeV1::LeaseRenewed { .. }
                                | TaskChangeV1::LeaseReleased {}
                        )
                })
                .unwrap();
            checkpoint["lease_boundary"] = serde_json::json!({
                "sequence":event.sequence, "event_id":event.event_id
            });
        }
        Some("lease_stale") => {
            assert!(checkpoint["lease_boundary"]["sequence"].as_u64().unwrap() > 0);
            checkpoint["lease_boundary"] = serde_json::json!({
                "sequence":0, "event_id":before.registration.subscription.task.opening_event_id
            });
        }
        Some("prefix") => checkpoint["prefix_digest"] = format!("sha256:{}", "f".repeat(64)).into(),
        Some("scope") => {
            checkpoint["configuration_digest"] = format!("sha256:{}", "f".repeat(64)).into()
        }
        Some("boundary") => checkpoint["through"]["event_id"] = "f".repeat(26).into(),
        Some("progress") => {
            db.execute(
                "UPDATE wake_subscriptions_v1 SET through_sequence=0 WHERE id=?1",
                [&id],
            )
            .unwrap();
        }
        Some("source") => {
            db.execute(
                "UPDATE wake_subscriptions_v1 SET source_sequence=0 WHERE id=?1",
                [&id],
            )
            .unwrap();
        }
        Some("provenance") => {
            db.execute(
                "UPDATE wake_subscriptions_v1 SET valid=0 WHERE id=?1",
                [&id],
            )
            .unwrap();
        }
        None => {}
        _ => unreachable!(),
    }
    // Column-only corruption must retain the exact checkpoint bytes: otherwise the cursor
    // CAS alone would force deferral and miss an unchecked normal commit replacement.
    let text = if matches!(
        fault,
        Some(
            "scope"
                | "boundary"
                | "lease_id"
                | "lease_role"
                | "lease_stale"
                | "prefix"
                | "semantic_none"
                | "semantic_episode"
                | "semantic_revision"
                | "semantic_state"
                | "observations_increased"
                | "clock_observed"
                | "observed_time"
                | "facts_digest"
        )
    ) {
        serde_json::to_string(&checkpoint).unwrap()
    } else {
        before.checkpoint.as_ref().unwrap().clone()
    };
    if fault.is_some() {
        // A well-shaped seal containing the old recomputable checksum is not provenance.
        let seal = serde_json::json!({"schema":"af/task-wake-checkpoint-seal@1",
            "tag":af_store::content_id(&checkpoint).unwrap()});
        db.execute(
            "UPDATE wake_subscriptions_v1 SET checkpoint=?2,checkpoint_digest=?3 WHERE id=?1",
            rusqlite::params![id, text, serde_json::to_string(&seal).unwrap()],
        )
        .unwrap();
    }
    let snapshot = || {
        db.query_row("SELECT checkpoint,checkpoint_digest,through_sequence,source_sequence,valid FROM wake_subscriptions_v1 WHERE id=?1", [&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?))).unwrap()
    };
    let retained = snapshot();
    if point == Some("wake-final-state-captured-1") {
        // A genuine checked writer invalidates the captured source and reaches the narrow
        // serialized deferral validator before the page can attempt a replacement.
        let cas = Cas::open(f.state.join("cas")).unwrap();
        let lease = store
            .take_task_lease(&cas, "gc-older", "retained-history-fixture", 60_000)
            .unwrap();
        store.release_task_lease(&cas, &lease).unwrap();
    }
    let output = if let Some((mut poll, barrier)) = paused {
        std::fs::write(barrier.join("proceed"), []).unwrap();
        poll.0.take().unwrap().wait_with_output().unwrap()
    } else {
        f.pull_command(&grant, "original").output().unwrap()
    };
    if let Some(fault) = fault {
        assert!(
            !output.status.success(),
            "retained {fault}: {}",
            out(&output)
        );
        assert_eq!(snapshot(), retained);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM wake_outbox_v1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(store.wake_deliveries().unwrap().is_empty());
        assert!(
            store
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
    } else {
        document(&output, 0, Some("task-wake-pi-next-v1.json"));
        std::fs::write(f.repo.parent().unwrap().join("worker-resume"), []).unwrap();
        f.finish();
        f.pull(&grant);
        let after = store.inspect_wake(&id).unwrap();
        let rebuilt: Value = serde_json::from_str(after.checkpoint.as_ref().unwrap()).unwrap();
        assert_ne!(rebuilt["run_facts_digest"], checkpoint["run_facts_digest"]);
        assert!(
            after
                .envelopes
                .iter()
                .any(|e| e.observation.kind == af_contracts::task::wake::WakeKindV1::Completed)
        );
        assert!(
            after
                .envelopes
                .windows(2)
                .all(|pair| pair[0].observation.causal.sequence
                    <= pair[1].observation.causal.sequence)
        );
        assert_eq!(
            f.pull(&grant)["message"],
            Value::Null,
            "native uncertainty fences resend"
        );
    }
}

#[cfg(target_os = "linux")]
fn public_cancellation_contention_at_publication(fault: Option<&str>, publication: bool) {
    let f = cancellation_wake_fixture();
    let grant = f.owner.join("grant.json");
    let id = f.register(&grant);
    let runner = crate::common::af()
        .current_dir(&f.repo)
        .args(["task", "run", "gc-older", "--execute", "--state"])
        .arg(&f.state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut runner = task_interrupt::ChildGuard(Some(runner));
    await_observation_read(&mut runner, &f.repo.parent().unwrap().join("worker-ready"));
    let (mut poll, barrier) = f.pause_poll(&grant, "wake-before-commit-1");
    let mut admitted_at_publication = false;
    if publication {
        use std::os::unix::fs::MetadataExt;
        let roots = f.owner.join("cancel-publication");
        let published = roots.join("cancel-published-1");
        std::fs::create_dir_all(&published).unwrap();
        let cancel = crate::common::af()
            .current_dir(&f.repo)
            .args(["task", "cancel", "gc-older", "--state"])
            .arg(&f.state)
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &roots)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut cancel = task_interrupt::ChildGuard(Some(cancel));
        await_observation_read(&mut cancel, &published.join("ready"));
        let output = f.pull_command(&grant, "original").output().unwrap();
        let packet = document(&output, 0, Some("task-wake-pi-next-v1.json"));
        admitted_at_publication = packet["message"].is_string();
        assert_eq!(
            std::fs::metadata(f.state.join("runs/gc-older-1.cancel.json"))
                .unwrap()
                .nlink(),
            1
        );
        std::fs::write(published.join("proceed"), []).unwrap();
        expect(&cancel.0.take().unwrap().wait_with_output().unwrap(), 0);
    } else {
        expect(&af(&f.repo, &f.state, &["task", "cancel", "gc-older"]), 0);
    }
    let stopped = runner.0.take().unwrap().wait_with_output().unwrap();
    assert!(!stopped.status.success());
    let cancellation = f.state.join("runs/gc-older-1.cancel.json");
    assert!(cancellation.is_file());
    match fault {
        Some("checkpoint") => {
            rusqlite::Connection::open(f.state.join("events.sqlite"))
                .unwrap()
                .execute(
                    "UPDATE wake_subscriptions_v1 SET checkpoint='{}' WHERE id=?1",
                    [&id],
                )
                .unwrap();
        }
        Some("corrupt") => std::fs::write(&cancellation, b"corrupt").unwrap(),
        Some("nonprivate") => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cancellation, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }
        Some("foreign") => {
            let mut c: Value =
                serde_json::from_slice(&std::fs::read(&cancellation).unwrap()).unwrap();
            c["pid"] = (c["pid"].as_u64().unwrap() + 1).into();
            std::fs::write(&cancellation, serde_json::to_vec(&c).unwrap()).unwrap();
        }
        Some("revoked") => {
            document(
                &f.wake(&f.state, &["revoke", "--route", grant.to_str().unwrap()])
                    .output()
                    .unwrap(),
                0,
                None,
            );
        }
        None => {}
        _ => unreachable!(),
    }
    std::fs::write(barrier.join("proceed"), []).unwrap();
    let output = poll.0.take().unwrap().wait_with_output().unwrap();
    if let Some(fault) = fault {
        assert!(
            !output.status.success(),
            "cancellation/{fault}: {}",
            out(&output)
        );
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        assert!(store.wake_deliveries().unwrap().is_empty());
        assert!(
            store
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        return;
    }
    assert_empty_pi_poll(&output);
    if !publication {
        f.no_wake_effects(&id);
    }
    std::fs::write(f.repo.parent().unwrap().join("worker-resume"), []).unwrap();
    f.finish();
    let packet = f.pull(&grant);
    if admitted_at_publication {
        assert_eq!(
            packet["message"],
            Value::Null,
            "publication-time native intent fences resend"
        );
    } else {
        assert!(
            packet["message"]
                .as_str()
                .unwrap()
                .contains("Task: gc-older;")
        );
    }
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    assert!(
        store
            .inspect_wake(&id)
            .unwrap()
            .envelopes
            .iter()
            .any(|e| e.observation.kind == af_contracts::task::wake::WakeKindV1::Completed)
    );
    assert_eq!(
        f.pull(&grant)["message"],
        Value::Null,
        "native intent still fences resend"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_inner_contention_cannot_mask_invalid_current_evidence() {
    invalid_current_evidence("wake-final-state-captured-1", &["history", "revoked"]);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_outer_contention_cannot_mask_invalid_current_evidence() {
    invalid_current_evidence("wake-source-observed-1", &["history", "revoked"]);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_commit_contention_cannot_mask_invalid_current_evidence() {
    invalid_current_evidence(
        "wake-before-commit-1",
        &[
            "history",
            "checkpoint",
            "checkpoint_scope",
            "checkpoint_clock",
            "revoked",
            "corrupt",
            "foreign",
            "nonprivate",
            "missing_process",
            "bad_lease",
            "expired",
            "closed",
            "identity",
            "task_column",
            "checkpoint_columns",
        ],
    );
}

#[cfg(target_os = "linux")]
fn invalid_current_evidence(point: &str, faults: &[&str]) {
    use std::os::unix::fs::PermissionsExt;
    for &fault in faults {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        let id = f.register(&grant);
        let (mut poll, barrier) = f.pause_poll(&grant, point);
        f.finish(); // genuine valid recorder activity alongside every invalidating change
        let process = f.state.join("runs/gc-older-1.json");
        let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
        match fault {
            "task_column" => {
                db.execute(
                    "UPDATE wake_subscriptions_v1 SET task_id='other-task' WHERE id=?1",
                    [&id],
                )
                .unwrap();
            }
            "checkpoint_columns" => {
                db.execute("UPDATE wake_subscriptions_v1 SET through_sequence=0,source_sequence=0 WHERE id=?1", [&id]).unwrap();
            }
            "history" => {
                db.execute("UPDATE events SET payload=json_set(payload,'$.corrupt',true) WHERE run_id=?1 AND sequence=0", [af_store::store::task::task_run_id("gc-older").unwrap()]).unwrap();
            }
            "checkpoint_scope" | "checkpoint_clock" => {
                let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
                let cas = Cas::open(f.state.join("cas")).unwrap();
                let registration = store.inspect_wake(&id).unwrap().registration;
                let projection = af_runtime::wake::project(
                    &store,
                    &cas,
                    &registration.subscription,
                    None,
                    checked_wake_clock(&f.state),
                )
                .unwrap();
                let mut checkpoint = serde_json::to_value(&projection.checkpoint).unwrap();
                if fault == "checkpoint_scope" {
                    checkpoint["configuration_digest"] =
                        format!("sha256:{}", "f".repeat(64)).into();
                } else {
                    checkpoint["observed_unix_ms"] =
                        (registration.subscription.expires_unix_ms - 1).into();
                }
                // A recomputed checksum is not authenticated provenance. Keep the
                // closed seal shape and require refusal at inspection and polling.
                let seal = serde_json::to_string(&serde_json::json!({
                    "schema": "af/task-wake-checkpoint-seal@1",
                    "tag": af_store::content_id(&checkpoint).unwrap()
                }))
                .unwrap();
                let through = checkpoint["through"]["sequence"].as_u64().unwrap();
                db.execute("UPDATE wake_subscriptions_v1 SET checkpoint=?2,checkpoint_digest=?3,through_sequence=?4,source_sequence=?4 WHERE id=?1",
                    rusqlite::params![id, serde_json::to_string(&checkpoint).unwrap(), seal, i64::try_from(through).unwrap()]).unwrap();
                assert!(store.inspect_wake(&id).is_err(), "{point}/{fault}");
            }
            "checkpoint" => {
                db.execute(
                    "UPDATE wake_subscriptions_v1 SET checkpoint='{}' WHERE id=?1",
                    [&id],
                )
                .unwrap();
            }
            "revoked" => {
                document(
                    &f.wake(&f.state, &["revoke", "--route", grant.to_str().unwrap()])
                        .output()
                        .unwrap(),
                    0,
                    None,
                );
            }
            "corrupt" => std::fs::write(&process, b"corrupt").unwrap(),
            "foreign" => {
                let mut p: Value =
                    serde_json::from_slice(&std::fs::read(&process).unwrap()).unwrap();
                p["task_id"] = "gc-older-foreign".into();
                std::fs::write(&process, serde_json::to_vec(&p).unwrap()).unwrap();
            }
            "nonprivate" => {
                std::fs::set_permissions(&process, std::fs::Permissions::from_mode(0o644)).unwrap()
            }
            "missing_process" | "bad_lease" => {
                let p: af_contracts::task::agent_loop::TaskRunProcessV1 =
                    serde_json::from_slice(&std::fs::read(&process).unwrap()).unwrap();
                let request = af_contracts::task::agent_loop::TaskCancelRequestV1 {
                    schema: af_contracts::task::agent_loop::TASK_CANCEL_REQUEST_V1.into(),
                    task_id: p.task_id,
                    run: if fault == "missing_process" { 2 } else { 1 },
                    epoch: 999,
                    writer: p.writer,
                    pid: p.pid,
                    host: p.host.clone(),
                    requester: af_contracts::task::agent_loop::TaskCancelRequesterV1 {
                        user: "fixture".into(),
                        host: p.host,
                        pid: std::process::id(),
                    },
                    requested_unix_ms: p.started_unix_ms,
                };
                request.validate().unwrap();
                let path = f
                    .state
                    .join(format!("runs/gc-older-{}.cancel.json", request.run));
                std::fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            "closed" => {
                db.execute(
                    "INSERT INTO wake_closed_v1 VALUES(?1,'expired_unextracted',1)",
                    [&id],
                )
                .unwrap();
            }
            "expired" | "identity" => {
                let raw: String = db
                    .query_row(
                        "SELECT registration FROM wake_subscriptions_v1 WHERE id=?1",
                        [&id],
                        |r| r.get(0),
                    )
                    .unwrap();
                let mut r: af_store::store::wake::WakeRegistration =
                    serde_json::from_str(&raw).unwrap();
                if fault == "expired" {
                    r.subscription.expires_unix_ms = r.subscription.registered_unix_ms + 1;
                } else {
                    r.subscription.task.opening_event_id = "1".repeat(26);
                }
                r.subscription.configuration_digest =
                    af_store::store::wake::configuration_digest(&r.subscription).unwrap();
                r.validate().unwrap();
                db.execute(
                    "UPDATE wake_subscriptions_v1 SET registration=?2 WHERE id=?1",
                    rusqlite::params![id, serde_json::to_string(&r).unwrap()],
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let snapshot = || {
            db.query_row("SELECT checkpoint,checkpoint_digest,through_sequence,source_sequence FROM wake_subscriptions_v1 WHERE id=?1", [&id],
                |r| Ok((r.get::<_,Option<String>>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<i64>>(2)?,r.get::<_,Option<i64>>(3)?))).unwrap()
        };
        let before = snapshot();
        std::fs::write(barrier.join("proceed"), []).unwrap();
        let output = poll.0.take().unwrap().wait_with_output().unwrap();
        assert!(
            !output.status.success(),
            "{point}/{fault}: {}",
            out(&output)
        );
        assert_eq!(snapshot(), before, "{point}/{fault}");
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        assert!(
            store.wake_deliveries().unwrap().is_empty(),
            "{point}/{fault}"
        );
        assert!(
            store
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM wake_outbox_v1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_defers_checked_observation_and_checkpoint_contention() {
    for point in [
        "wake-final-state-captured-1",
        "wake-source-observed-1",
        "wake-before-commit-1",
    ] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("grant.json");
        document(&f.grant(&f.state, &grant).output().unwrap(), 0, None);
        let registration = document(
            &f.wake(
                &f.state,
                &["register", "gc-older", "--route", grant.to_str().unwrap()],
            )
            .output()
            .unwrap(),
            0,
            None,
        );
        let id = registration["subscription"]["subscription_id"]
            .as_str()
            .unwrap();
        let cas = Cas::open(f.state.join("cas")).unwrap();
        let mut writer = EventStore::open(f.state.join("events.sqlite")).unwrap();
        let lease = writer
            .take_task_lease(&cas, "gc-older", "heartbeat-fixture", 600_000)
            .unwrap();
        let barriers = f.owner.join("barriers");
        let barrier = barriers.join(point);
        std::fs::create_dir_all(&barrier).unwrap();
        let child = f
            .pull_command(&grant, "original")
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = task_interrupt::ChildGuard(Some(child));
        await_observation_read(&mut child, &barrier.join("ready"));
        let checkpoint = if point != "wake-before-commit-1" {
            // A genuine checked heartbeat changes the observation after projection.
            writer.renew_task_lease(&cas, &lease, 600_000).unwrap();
            None
        } else {
            // No history change: a second authenticated public poll commits the first
            // checkpoint while this page still expects None. This isolates cursor CAS.
            assert_eq!(f.pull(&grant)["message"], Value::Null);
            Some(writer.inspect_wake(id).unwrap().checkpoint.unwrap())
        };
        std::fs::write(barrier.join("proceed"), []).unwrap();
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        let packet = document(&output, 0, Some("task-wake-pi-next-v1.json"));
        assert_eq!(packet["message"], Value::Null);
        assert_eq!(packet["delivery_id"], Value::Null);
        assert_eq!(
            writer.inspect_wake(id).unwrap().checkpoint,
            checkpoint,
            "deferred work commits no stale checkpoint or envelopes"
        );
        assert!(writer.inspect_wake(id).unwrap().envelopes.is_empty());
        assert!(
            writer.wake_deliveries().unwrap().is_empty(),
            "no transport/native attempt"
        );
        assert!(
            writer
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        writer.release_task_lease(&cas, &lease).unwrap();
        assert_eq!(
            f.pull(&grant)["message"],
            Value::Null,
            "attachment can keep polling"
        );
        f.finish();
        let packet = f.pull(&grant);
        assert!(
            packet["message"]
                .as_str()
                .unwrap()
                .starts_with("AF Task wake metadata. Task: gc-older;")
        );
        assert_eq!(writer.wake_deliveries().unwrap().len(), 1);
        assert_eq!(
            f.pull(&grant)["message"],
            Value::Null,
            "real native intent still fences resend"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_does_not_defer_corruption_or_revoked_authority() {
    for corrupt in [false, true] {
        for point in [
            "wake-final-state-captured-1",
            "wake-source-observed-1",
            "wake-before-commit-1",
        ] {
            let f = WakePiFixture::new();
            let grant = f.owner.join("grant.json");
            document(&f.grant(&f.state, &grant).output().unwrap(), 0, None);
            document(
                &f.wake(
                    &f.state,
                    &["register", "gc-older", "--route", grant.to_str().unwrap()],
                )
                .output()
                .unwrap(),
                0,
                None,
            );
            let barriers = f.owner.join("barriers");
            let barrier = barriers.join(point);
            std::fs::create_dir_all(&barrier).unwrap();
            let child = f
                .pull_command(&grant, "original")
                .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut child = task_interrupt::ChildGuard(Some(child));
            await_observation_read(&mut child, &barrier.join("ready"));
            if corrupt {
                let connection = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
                connection.execute("UPDATE events SET payload=json_set(payload,'$.corrupt',true) WHERE run_id=?1 AND sequence=0",
                    [af_store::store::task::task_run_id("gc-older").unwrap()]).unwrap();
            } else {
                document(
                    &f.wake(&f.state, &["revoke", "--route", grant.to_str().unwrap()])
                        .output()
                        .unwrap(),
                    0,
                    None,
                );
            }
            std::fs::write(barrier.join("proceed"), []).unwrap();
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            assert!(
                !output.status.success(),
                "invalid authority/corruption is terminal: {}",
                out(&output)
            );
            let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
            assert!(store.wake_deliveries().unwrap().is_empty());
            assert!(
                store
                    .wake_uncertainty()
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_ignores_prefix_related_task_recorders_but_refuses_selected_corruption() {
    use af_contracts::task::agent_loop::*;
    use std::os::unix::fs::PermissionsExt;
    let f = WakePiFixture::new();
    // Use actual public Task writers, not invented recorder filenames alone.
    for id in ["gc-older-fix", "gc-older-fix-2"] {
        let mut file: Value =
            serde_json::from_slice(&std::fs::read(f.repo.join("gc-older.json")).unwrap()).unwrap();
        file["task_id"] = id.into();
        let name = format!("{id}.json");
        std::fs::write(f.repo.join(&name), serde_json::to_vec(&file).unwrap()).unwrap();
        expect(
            &af(&f.repo, &f.state, &["task", "plan", "--file", &name]),
            0,
        );
        expect(&af(&f.repo, &f.state, &["task", "run", id, "--execute"]), 0);
        let process: TaskRunProcessV1 = serde_json::from_slice(
            &std::fs::read(f.state.join(format!("runs/{id}-1.json"))).unwrap(),
        )
        .unwrap();
        let cancel = TaskCancelRequestV1 {
            schema: TASK_CANCEL_REQUEST_V1.into(),
            task_id: id.into(),
            run: process.run,
            epoch: EventStore::open(f.state.join("events.sqlite"))
                .unwrap()
                .task_projection(&Cas::open(f.state.join("cas")).unwrap(), id)
                .unwrap()
                .unwrap()
                .lease_epoch(),
            writer: process.writer,
            pid: process.pid,
            host: process.host.clone(),
            requester: TaskCancelRequesterV1 {
                user: "fixture".into(),
                host: process.host,
                pid: std::process::id(),
            },
            requested_unix_ms: process.started_unix_ms,
        };
        cancel.validate().unwrap();
        let path = f.state.join(format!("runs/{id}-1.cancel.json"));
        std::fs::write(&path, serde_json::to_vec(&cancel).unwrap()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let grant = f.owner.join("grant.json");
    document(&f.grant(&f.state, &grant).output().unwrap(), 0, None);
    document(
        &f.wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .output()
        .unwrap(),
        0,
        None,
    );
    assert_eq!(f.pull(&grant)["message"], Value::Null);
    f.finish();
    let process = std::fs::read(f.state.join("runs/gc-older-1.json")).unwrap();
    let mut foreign: Value = serde_json::from_slice(&process).unwrap();
    foreign["task_id"] = "gc-older-fix".into();
    // A selected malformed run number, corrupt process/cancellation, foreign contents,
    // and nonprivate matching recorder all remain terminal; none create native intent.
    for (name, bytes, mode) in [
        ("gc-older-01.json", process.clone(), 0o600),
        ("gc-older-1.json", b"corrupt".to_vec(), 0o600),
        ("gc-older-1.cancel.json", b"corrupt".to_vec(), 0o600),
        (
            "gc-older-1.json",
            serde_json::to_vec(&foreign).unwrap(),
            0o600,
        ),
        ("gc-older-1.json", process.clone(), 0o644),
    ] {
        let path = f.state.join("runs").join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let refused = f.pull_command(&grant, "original").output().unwrap();
        assert!(
            !refused.status.success(),
            "matching recorder must refuse: {name}"
        );
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        assert!(store.wake_deliveries().unwrap().is_empty());
        assert!(
            store
                .wake_uncertainty()
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(f.state.join("runs/gc-older-1.json"), &process).unwrap();
        std::fs::set_permissions(
            f.state.join("runs/gc-older-1.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    assert!(
        f.pull(&grant)["message"]
            .as_str()
            .unwrap()
            .starts_with("AF Task wake metadata. Task: gc-older;")
    );
    assert_eq!(f.pull(&grant)["message"], Value::Null);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_poll_selects_first_registration_committed_during_poll() {
    let f = WakePiFixture::new();
    let grant = f.owner.join("grant.json");
    document(&f.grant(&f.state, &grant).output().unwrap(), 0, None);
    let barriers = f.owner.join("selection-barriers");
    let point = barriers.join("wake-pi-selection-1");
    std::fs::create_dir_all(&point).unwrap();
    let child = f
        .pull_command(&grant, "original")
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = task_interrupt::ChildGuard(Some(child));
    await_observation_read(&mut child, &point.join("ready"));
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    assert!(store.wake_registrations().unwrap().is_empty());
    // A real public writer commits the first registration after the authenticated poll
    // starts, immediately before its serialized route selection. No timing decides order.
    let registration = document(
        &f.wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .output()
        .unwrap(),
        0,
        Some("task-wake-registration-v1.json"),
    );
    assert_eq!(store.wake_registrations().unwrap().len(), 1);
    std::fs::write(point.join("proceed"), []).unwrap();
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    // The extension keeps polling only on successful, well-formed responses. A planned
    // Task has no completion yet; the newly reserved registration is nevertheless usable.
    let packet = document(&output, 0, Some("task-wake-pi-next-v1.json"));
    assert_eq!(packet["message"], Value::Null);
    assert_eq!(packet["session"], "original");
    assert!(
        store
            .inspect_wake(
                registration["subscription"]["subscription_id"]
                    .as_str()
                    .unwrap()
            )
            .unwrap()
            .extracted_through
            .is_some(),
        "the poll must reconcile the registration selected by its transaction"
    );
    // Fresh authenticated host processes continue polling without a reconnect repair or
    // a foreground drain. Completion must be extracted and returned exactly once.
    assert_eq!(f.pull(&grant)["message"], Value::Null);
    f.finish();
    let packet = f.pull(&grant);
    assert!(
        packet["message"]
            .as_str()
            .unwrap()
            .starts_with("AF Task wake metadata. Task: gc-older;")
    );
    let delivery = store.wake_deliveries().unwrap().remove(0);
    assert_eq!(packet["delivery_id"], delivery.envelope.delivery_id);
    assert_eq!(
        delivery.envelope.observation.kind,
        af_contracts::task::wake::WakeKindV1::Completed
    );
    assert_eq!(f.pull(&grant)["message"], Value::Null);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_machine_session_cannot_reset_through_shell_roots() {
    let f = WakePiFixture::new();
    let grant = f.owner.join("original.json");
    f.register(&grant);
    f.finish();
    assert!(f.pull(&grant)["message"].is_string());
    let store = EventStore::open_read_only(f.state.join("events.sqlite")).unwrap();
    let before = serde_json::to_value(store.wake_deliveries().unwrap()).unwrap();
    let uncertainty = store.wake_uncertainty().unwrap();
    assert_eq!(uncertainty.as_array().unwrap().len(), 1);
    assert_eq!(before[0]["state"], "admission_unknown");
    let second = f._root.path().join("second");
    std::fs::create_dir(&second).unwrap();
    let (repo, state) = task_gc::fixture(&second);
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    for index in 0..3 {
        let alternate = f.owner.join(format!("shell-{index}"));
        std::fs::create_dir(&alternate).unwrap();
        let mut command = f.grant(&state, &f.owner.join(format!("second-{index}.json")));
        command.env("HOME", &alternate);
        if index == 0 {
            command.env("XDG_STATE_HOME", alternate.join("state"));
        } else {
            command.env_remove("XDG_STATE_HOME");
        }
        let refused = command.output().unwrap();
        assert!(
            !refused.status.success(),
            "alternate shell must retain original-session fence: {}",
            out(&refused)
        );
        assert!(
            err(&refused).contains("already belongs to another wake Store"),
            "{}",
            err(&refused)
        );
        assert!(
            EventStore::open_read_only(state.join("events.sqlite"))
                .unwrap()
                .wake_deliveries()
                .unwrap()
                .is_empty()
        );
        // The same Store remains usable across exactly the same shell changes and restart.
        let output = f
            .pull_command(&grant, "original")
            .env("HOME", &alternate)
            .env("XDG_STATE_HOME", alternate.join("other-state"))
            .output()
            .unwrap();
        assert_empty_pi_poll(&output);
        assert_eq!(
            serde_json::to_value(store.wake_deliveries().unwrap()).unwrap(),
            before
        );
        assert_eq!(store.wake_uncertainty().unwrap(), uncertainty);
    }
    // Ordinary default Store selection (no --state), with a different HOME and XDG root,
    // must consult exactly the same account authority as explicit Store selection.
    let mut default = crate::common::af();
    default
        .current_dir(&f.repo)
        .env(
            "AF_TEST_WAKE_ACCOUNT_HOME",
            f.machine.parent().unwrap().parent().unwrap(),
        )
        .env("HOME", &second)
        .env("XDG_STATE_HOME", second.join("default-state"));
    let build = |args: &[&str]| {
        let mut command = crate::common::af();
        for (name, value) in default.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command.current_dir(&f.repo).args(args).output().unwrap()
    };
    expect(&build(&["task", "plan", "--file", "gc-older.json"]), 0);
    let refused = build(&[
        "task",
        "wake",
        "grant",
        "gc-older",
        "--host",
        "pi",
        "--session",
        "original",
        "--executable",
        f.binary.to_str().unwrap(),
        "--extension",
        f.extension.to_str().unwrap(),
        "--grant-file",
        f.owner.join("default.json").to_str().unwrap(),
    ]);
    assert!(!refused.status.success());
    assert!(
        err(&refused).contains("already belongs to another wake Store"),
        "{}",
        err(&refused)
    );
    assert_eq!(
        serde_json::to_value(store.wake_deliveries().unwrap()).unwrap(),
        before
    );
    assert_eq!(store.wake_uncertainty().unwrap(), uncertainty);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_machine_session_concurrent_first_grants_converge_across_roots() {
    let f = WakePiFixture::new();
    let second = f._root.path().join("second");
    std::fs::create_dir(&second).unwrap();
    let (repo, state) = task_gc::fixture(&second);
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    let mut children = Vec::new();
    let mut points = Vec::new();
    for (index, state) in [&f.state, &state].into_iter().enumerate() {
        let barriers = f.owner.join(format!("grant-barriers-{index}"));
        let point = barriers.join("wake-machine-binding-1");
        std::fs::create_dir_all(&point).unwrap();
        let child = f
            .grant(state, &f.owner.join(format!("first-{index}.json")))
            .env("XDG_STATE_HOME", f.owner.join(format!("shell-{index}")))
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = task_interrupt::ChildGuard(Some(child));
        await_observation_read(&mut child, &point.join("ready"));
        children.push(child);
        points.push(point);
    }
    // Both grants reach the boundary before either can initialize/bind machine authority.
    for point in points {
        std::fs::write(point.join("proceed"), []).unwrap();
    }
    let outputs: Vec<_> = children
        .iter_mut()
        .map(|child| child.0.take().unwrap().wait_with_output().unwrap())
        .collect();
    assert_eq!(
        outputs.iter().filter(|o| o.status.success()).count(),
        1,
        "{outputs:?}"
    );
    let winner = usize::from(!outputs[0].status.success());
    let states = [&f.state, &state];
    document(
        &f.grant(states[winner], &f.owner.join("same-store-restart.json"))
            .output()
            .unwrap(),
        0,
        None,
    );
    let refused = f
        .grant(
            states[1 - winner],
            &f.owner.join("other-store-restart.json"),
        )
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &f.owner)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        err(&refused).contains("already belongs to another wake Store"),
        "{}",
        err(&refused)
    );
    let authority = EventStore::open_read_only(f.authority().join("events.sqlite")).unwrap();
    let key = af_store::content_id(
        &serde_json::json!({"domain":"af/wake-session/1", "host":"pi", "session":"original"}),
    )
    .unwrap();
    authority
        .check_wake_session_store(
            &key,
            &EventStore::open_read_only(states[winner].join("events.sqlite"))
                .unwrap()
                .wake_incarnation()
                .unwrap(),
        )
        .unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_machine_session_authority_damage_refuses_without_reset() {
    use std::os::unix::fs::PermissionsExt;
    let f = WakePiFixture::new();
    let grant = f.owner.join("grant.json");
    let id = f.register(&grant);
    assert_eq!(f.pull(&grant)["message"], Value::Null);
    let store = EventStore::open_read_only(f.state.join("events.sqlite")).unwrap();
    let before = serde_json::to_value(store.inspect_wake(&id).unwrap()).unwrap();
    let database = f.authority().join("events.sqlite");
    let retained = f.owner.join("retained-authority.sqlite");
    std::fs::rename(&database, &retained).unwrap();
    let refused = f.pull_command(&grant, "original").output().unwrap();
    assert!(
        !refused.status.success(),
        "missing authority must not be recreated on use"
    );
    assert!(!database.exists());
    let refused = f
        .grant(&f.state, &f.owner.join("missing-authority.json"))
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "grant must not recreate missing authority either"
    );
    assert!(!database.exists());
    std::os::unix::fs::symlink(&retained, &database).unwrap();
    assert!(
        !f.pull_command(&grant, "original")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::remove_file(&database).unwrap();
    std::fs::write(&database, "malformed authority").unwrap();
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        !f.pull_command(&grant, "original")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::remove_file(&database).unwrap();
    std::fs::rename(&retained, &database).unwrap();
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        !f.pull_command(&grant, "original")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        serde_json::to_value(store.inspect_wake(&id).unwrap()).unwrap(),
        before
    );
    assert!(store.wake_deliveries().unwrap().is_empty());
    assert!(
        store
            .wake_uncertainty()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    f.finish();
    assert!(f.pull(&grant)["message"].is_string());
    assert_eq!(f.pull(&grant)["message"], Value::Null);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_codex_socket_rejects_replaceable_higher_ancestry() {
    use std::os::unix::fs::PermissionsExt;
    let f = WakePiFixture::new();
    let outer = f.owner.join("outer");
    let inner = outer.join("private");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = inner.join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o777)).unwrap();
    let binary = f.owner.join("recording-queue");
    let called = f.owner.join("native-called");
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            called.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let grant = f.owner.join("codex.json");
    let grant_command = || {
        f.wake(
            &f.state,
            &[
                "grant",
                "gc-older",
                "--host",
                "codex",
                "--session",
                "thread",
                "--executable",
                binary.to_str().unwrap(),
                "--socket",
                socket.to_str().unwrap(),
                "--grant-file",
                grant.to_str().unwrap(),
            ],
        )
    };
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o777)).unwrap();
    let refused = grant_command().output().unwrap();
    assert!(
        !refused.status.success(),
        "higher writable ancestry must refuse before route admission"
    );
    assert!(!grant.exists());
    // Sticky trusted parents protect the owner-owned private child. Socket mode 0777
    // remains supported; executable mode policy is deliberately separate.
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o1777)).unwrap();
    document(&grant_command().output().unwrap(), 0, None);
    document(
        &f.wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .output()
        .unwrap(),
        0,
        None,
    );
    f.finish();
    let barriers = f.owner.join("native-barriers");
    let point = barriers.join("wake-native-preflight-1");
    std::fs::create_dir_all(&point).unwrap();
    let child = f
        .wake(&f.state, &["drain", "--max-batches", "1"])
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = task_interrupt::ChildGuard(Some(child));
    await_observation_read(&mut child, &point.join("ready"));
    // Permission change after grant/transport but before native preflight must refuse
    // before committing native intent or launching the reconnecting queue executable.
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(point.join("proceed"), []).unwrap();
    let output = child.0.take().unwrap().wait_with_output().unwrap();
    assert!(
        err(&output).contains("replaceable or foreign directory ancestry"),
        "{}",
        err(&output)
    );
    assert!(!called.exists());
    let store = EventStore::open_read_only(f.state.join("events.sqlite")).unwrap();
    assert!(
        store
            .wake_uncertainty()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        store.wake_deliveries().unwrap().iter().all(|d| d.state
            != af_contracts::task::wake::delivery::WakeDeliveryStateV1::AdmissionUnknown)
    );
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Socket identity still matters even after the ancestor becomes safe again.
    std::fs::rename(&inner, outer.join("retained-original")).unwrap();
    std::fs::create_dir(&inner).unwrap();
    std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let refused = f
        .wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!called.exists());
    assert!(
        store
            .wake_uncertainty()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_machine_session_publication_syncs_existing_ancestry_before_binding() {
    let f = WakePiFixture::new();
    let identity =
        af_store::content_id(&serde_json::json!({"domain":"af/wake-machine-session-store/1"}))
            .unwrap();
    let registry = f
        .machine
        .join("af/task/local")
        .join(identity.strip_prefix("sha256:").unwrap());
    let objects = registry.join("cas/objects");
    let chain: Vec<_> = objects.ancestors().map(Path::to_path_buf).collect();
    let record = f.owner.join("syncs");
    let key = af_store::content_id(
        &serde_json::json!({"domain":"af/wake-session/1","host":"pi","session":"original"}),
    )
    .unwrap();
    // Fail every link in turn. All later attempts encounter preexisting directories left
    // by the earlier failure, so syncing only newly created ancestors cannot pass.
    for (index, directory) in chain.iter().enumerate() {
        std::fs::write(&record, "").unwrap();
        let grant = f.owner.join(format!("failed-{index}.json"));
        let refused = f
            .grant(&f.state, &grant)
            .env("AF_TEST_WAKE_FAIL_DIRECTORY_SYNC", directory)
            .env("AF_TEST_WAKE_DIRECTORY_SYNCS", &record)
            .output()
            .unwrap();
        assert!(
            !refused.status.success(),
            "a failed sync must refuse the grant"
        );
        assert!(
            err(&refused).contains("syncing machine wake directory"),
            "{}",
            err(&refused)
        );
        let synced: Vec<_> = std::fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect();
        assert_eq!(synced, chain[..index]);
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        let capability: af_contracts::task::wake::delivery::WakeGrantV1 =
            serde_json::from_slice(&std::fs::read(&grant).unwrap()).unwrap();
        assert!(
            store.wake_route(&capability.route_id, 1).is_err(),
            "no usable route before publication"
        );
        let machine = EventStore::open_read_only(registry.join("events.sqlite")).unwrap();
        assert!(
            machine
                .check_wake_session_store(&key, &store.wake_incarnation().unwrap())
                .is_err(),
            "no acknowledged binding before publication"
        );
    }
    // Model losing the still-unpublished directory entry. There was no acknowledged
    // binding or usable route to lose. Recovery must publish the newly recreated chain.
    std::fs::remove_dir_all(f.machine.join("af")).unwrap();
    let grant = f.owner.join("usable.json");
    std::fs::write(&record, "").unwrap();
    document(
        &f.grant(&f.state, &grant)
            .env("AF_TEST_WAKE_DIRECTORY_SYNCS", &record)
            .output()
            .unwrap(),
        0,
        None,
    );
    let synced: Vec<_> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(PathBuf::from)
        .collect();
    assert_eq!(
        synced, chain,
        "acknowledgement publishes every directory entry through root"
    );
    let refused = f
        .wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .env(
            "AF_TEST_WAKE_FAIL_DIRECTORY_SYNC",
            registry.parent().unwrap(),
        )
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "preexisting routes also require publication"
    );
    assert!(err(&refused).contains("syncing machine wake directory"));
    assert!(
        EventStore::open(f.state.join("events.sqlite"))
            .unwrap()
            .wake_registrations()
            .unwrap()
            .is_empty()
    );
    document(
        &f.wake(
            &f.state,
            &["register", "gc-older", "--route", grant.to_str().unwrap()],
        )
        .output()
        .unwrap(),
        0,
        None,
    );
    f.finish();
    assert!(f.pull(&grant)["message"].is_string());
    assert_eq!(
        f.pull(&grant)["message"],
        Value::Null,
        "restart preserves native uncertainty"
    );
    // Another real Task Store cannot bind this original session after reopening both
    // databases. No host call, fabricated receipt or simulated power loss is involved.
    let second_root = f._root.path().join("second");
    std::fs::create_dir(&second_root).unwrap();
    let (repo, state) = task_gc::fixture(&second_root);
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
        0,
    );
    let refused = f
        .grant(&state, &f.owner.join("second.json"))
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        err(&refused).contains("already belongs to another wake Store"),
        "{}",
        err(&refused)
    );
    let machine = EventStore::open_read_only(registry.join("events.sqlite")).unwrap();
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    machine
        .check_wake_session_store(&key, &store.wake_incarnation().unwrap())
        .unwrap();
    assert_eq!(
        store.wake_uncertainty().unwrap().as_array().unwrap().len(),
        1
    );
    assert_eq!(f.pull(&grant)["message"], Value::Null);
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_next_rotates_registrations_and_recovers_earlier_unclaimed_backoff() {
    use af_contracts::task::wake::{WAKE_SUBSCRIPTION_V1, WakeBoundaryV1, WakeSubscriptionV1};
    use af_store::store::wake::{CatchUp, WakeRegistration, configuration_digest};
    let f = WakePiFixture::new();
    let grant = f.owner.join("grant.json");
    let granted = document(&f.grant(&f.state, &grant).output().unwrap(), 0, None);
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let cas = crate::common::open_existing_task_cas(f.state.join("cas")).unwrap();
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let route = store
        .wake_route(granted["route_id"].as_str().unwrap(), clock)
        .unwrap();
    // Use the public registration writer for deterministic reverse IDs, without depending
    // on random CLI nonces or mutating a registration's checked identity in SQLite.
    let mut keys = [
        format!("sha256:{}", "a".repeat(64)),
        format!("sha256:{}", "b".repeat(64)),
    ];
    keys.sort_by_cached_key(|key| {
        af_store::content_id(&serde_json::json!({
            "domain":"af/wake-subscription/1", "store":route.task.store_incarnation, "key":key,
        }))
        .unwrap()
    });
    let register = |key: &str| {
        let mut subscription = WakeSubscriptionV1 {
            schema: WAKE_SUBSCRIPTION_V1.into(),
            subscription_id: key.into(),
            registration_key: key.into(),
            configuration_digest: key.into(),
            task: route.task.clone(),
            recipient_ref: route.route_id.clone(),
            registered_unix_ms: clock,
            expires_unix_ms: route.expires_unix_ms,
            max_observations: 128,
        };
        subscription.configuration_digest = configuration_digest(&subscription).unwrap();
        let projection = store.task_projection(&cas, "gc-older").unwrap().unwrap();
        let prefix = store
            .replay_window(
                &subscription.task.task_run_id,
                projection.next_sequence - 1,
                1,
            )
            .unwrap()
            .remove(0);
        let r = WakeRegistration {
            schema: "af/task-wake-registration@1".into(),
            subscription,
            policy: CatchUp::FromOpening,
            registered_prefix: WakeBoundaryV1 {
                sequence: prefix.sequence,
                event_id: prefix.event_id,
            },
            launch_intent: false,
        };
        store.register_wake(&cas, &r).unwrap()
    };
    let a = register(&keys[1]);
    f.finish();
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        af_runtime::wake::journal::reconcile(&store, &cas, &a.subscription.subscription_id, clock)
            .unwrap()
    );
    let earlier = store
        .inspect_wake(&a.subscription.subscription_id)
        .unwrap()
        .envelopes
        .remove(0);
    let claim = store.claim_wake(&earlier, clock).unwrap().unwrap();
    store.backoff_wake(&claim, clock).unwrap();
    // Freeze this persisted deadline until explicitly made due, so CLI startup speed
    // never decides whether backoff is still active. Preserve attempts and all evidence.
    let mut record = store.wake_deliveries().unwrap().remove(0);
    record.next_attempt_unix_ms = earlier.expires_unix_ms;
    let save_deadline = |record: &af_contracts::task::wake::delivery::WakeDeliveryV1| {
        rusqlite::Connection::open(f.state.join("events.sqlite"))
            .unwrap()
            .execute(
                "UPDATE wake_delivery_v1 SET record=?1 WHERE id=?2",
                rusqlite::params![
                    serde_json::to_string(record).unwrap(),
                    record.envelope.delivery_id
                ],
            )
            .unwrap();
    };
    save_deadline(&record);
    let b = register(&keys[0]);
    assert!(b.subscription.subscription_id < a.subscription.subscription_id);
    // Poll only the public attached path in fresh authenticated processes. B may be
    // accepted, but the earlier committed A packet must prevent native overtaking.
    for _ in 0..2 {
        assert_eq!(f.pull(&grant)["message"], Value::Null);
    }
    assert!(
        store
            .wake_deliveries()
            .unwrap()
            .iter()
            .any(
                |r| r.envelope.subscription_id == b.subscription.subscription_id
                    && r.state
                        == af_contracts::task::wake::delivery::WakeDeliveryStateV1::InboxAccepted
            )
    );
    assert!(
        store
            .wake_uncertainty()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .wake_deliveries()
            .unwrap()
            .iter()
            .find(|r| r.envelope.delivery_id == earlier.delivery_id)
            .unwrap()
            .attempts,
        1
    );
    record.next_attempt_unix_ms = 0;
    save_deadline(&record);
    drop(store);
    drop(cas);
    // At most one existing source/transport visit per poll: a complete fair cycle
    // reaches A despite B's smaller ID. No foreground drain is used anywhere.
    let mut delivered = Vec::new();
    for _ in 0..2 {
        let packet = f.pull(&grant);
        if packet["delivery_id"].is_string() {
            delivered.push(packet["delivery_id"].clone());
        }
    }
    assert_eq!(delivered, vec![Value::String(earlier.delivery_id.clone())]);
    let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let retained = store.wake_deliveries().unwrap();
    let earlier_record = retained
        .iter()
        .find(|r| r.envelope.delivery_id == earlier.delivery_id)
        .unwrap();
    assert_eq!(earlier_record.attempts, 2);
    assert_eq!(earlier_record.receipts.len(), 3);
    assert_eq!(
        store.wake_uncertainty().unwrap().as_array().unwrap().len(),
        1
    );
    assert_eq!(
        f.pull(&grant)["message"],
        Value::Null,
        "uncertain native intent cannot be resent or overtaken"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_pi_traversal_isolates_routes_and_foreground_drain_across_restart() {
    use af_contracts::task::wake::delivery::WakeDeliveryStateV1;
    use af_contracts::task::wake::{WAKE_SUBSCRIPTION_V1, WakeBoundaryV1, WakeSubscriptionV1};
    use af_store::store::wake::{CatchUp, WakeRegistration, configuration_digest};
    let f = WakePiFixture::new();
    let grants = [
        f.owner.join("route-one.json"),
        f.owner.join("route-two.json"),
    ];
    let sessions = ["original-one", "original-two"];
    let mut store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let cas = crate::common::open_existing_task_cas(f.state.join("cas")).unwrap();
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let routes: Vec<_> = grants
        .iter()
        .zip(sessions)
        .map(|(grant, session)| {
            let granted = document(
                &f.grant_session(&f.state, grant, session).output().unwrap(),
                0,
                None,
            );
            store
                .wake_route(granted["route_id"].as_str().unwrap(), clock)
                .unwrap()
        })
        .collect();
    assert_ne!(routes[0].route_id, routes[1].route_id);
    // Pick registration keys by their actual public-writer-derived IDs: A < B < C.
    // Route one owns A,B, route two owns C; B commits its packet first.
    let mut keys: Vec<_> = (0..3)
        .map(|n| af_store::content_id(&serde_json::json!({"key":n})).unwrap())
        .collect();
    keys.sort_by_cached_key(|key| {
        af_store::content_id(&serde_json::json!({
            "domain":"af/wake-subscription/1", "store":routes[0].task.store_incarnation,"key":key,
        }))
        .unwrap()
    });
    let register = |route: &af_contracts::task::wake::delivery::WakeRouteV1, key: &str| {
        let mut subscription = WakeSubscriptionV1 {
            schema: WAKE_SUBSCRIPTION_V1.into(),
            subscription_id: key.into(),
            registration_key: key.into(),
            configuration_digest: key.into(),
            task: route.task.clone(),
            recipient_ref: route.route_id.clone(),
            registered_unix_ms: clock,
            expires_unix_ms: route.expires_unix_ms,
            max_observations: 128,
        };
        subscription.configuration_digest = configuration_digest(&subscription).unwrap();
        let projection = store.task_projection(&cas, "gc-older").unwrap().unwrap();
        let prefix = store
            .replay_window(
                &subscription.task.task_run_id,
                projection.next_sequence - 1,
                1,
            )
            .unwrap()
            .remove(0);
        store
            .register_wake(
                &cas,
                &WakeRegistration {
                    schema: "af/task-wake-registration@1".into(),
                    subscription,
                    policy: CatchUp::FromOpening,
                    registered_prefix: WakeBoundaryV1 {
                        sequence: prefix.sequence,
                        event_id: prefix.event_id,
                    },
                    launch_intent: false,
                },
            )
            .unwrap()
    };
    let b = register(&routes[0], &keys[1]);
    f.finish();
    let observed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        af_runtime::wake::journal::reconcile(
            &store,
            &cas,
            &b.subscription.subscription_id,
            observed
        )
        .unwrap()
    );
    let earlier = store
        .inspect_wake(&b.subscription.subscription_id)
        .unwrap()
        .envelopes
        .remove(0);
    let claim = store.claim_wake(&earlier, observed).unwrap().unwrap();
    store.backoff_wake(&claim, observed).unwrap();
    let mut record = store.wake_deliveries().unwrap().remove(0);
    // Freeze only the persisted due time, avoiding a wall-clock race during process startup.
    let save_deadline = |record: &af_contracts::task::wake::delivery::WakeDeliveryV1| {
        rusqlite::Connection::open(f.state.join("events.sqlite"))
            .unwrap()
            .execute(
                "UPDATE wake_delivery_v1 SET record=?1 WHERE id=?2",
                rusqlite::params![
                    serde_json::to_string(record).unwrap(),
                    record.envelope.delivery_id
                ],
            )
            .unwrap();
    };
    record.next_attempt_unix_ms = earlier.expires_unix_ms;
    save_deadline(&record);
    let a = register(&routes[0], &keys[0]);
    let c = register(&routes[1], &keys[2]);
    assert!(a.subscription.subscription_id < b.subscription.subscription_id);
    assert!(b.subscription.subscription_id < c.subscription.subscription_id);
    drop(store);
    // Every poll is a fresh, authenticated CLI process. Alternating scopes used to select
    // A,C,A,C forever, leaving B's earlier unclaimed packet stranded behind backoff.
    let mut other_packets = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            f.pull_session(&grants[0], sessions[0])["message"],
            Value::Null
        );
        let packet = f.pull_session(&grants[1], sessions[1]);
        assert_eq!(packet["session"], sessions[1]);
        if packet["delivery_id"].is_string() {
            other_packets.push(packet["delivery_id"].clone());
        }
    }
    assert_eq!(
        other_packets.len(),
        1,
        "the other original session progresses independently"
    );
    store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let retained = store.wake_deliveries().unwrap();
    assert!(retained.iter().any(
        |r| r.envelope.subscription_id == a.subscription.subscription_id
            && r.state == WakeDeliveryStateV1::InboxAccepted
    ));
    assert_eq!(
        retained
            .iter()
            .find(|r| r.envelope.delivery_id == earlier.delivery_id)
            .unwrap()
            .attempts,
        1
    );
    // A competing foreground visit starts at A, but cannot reset either route's position.
    document(
        &f.wake(&f.state, &["drain", "--max-batches", "1"])
            .output()
            .unwrap(),
        0,
        None,
    );
    let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
    let selected: String = db
        .query_row(
            "SELECT subscription_id FROM wake_route_traversal_v1 WHERE route_id=?1",
            [&routes[0].route_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(selected, b.subscription.subscription_id);
    drop(db);
    // Leave the other scope as the last visitor before B becomes due. With the old
    // shared cursor this restores after=C and the A,C starvation, even after a drain.
    assert_eq!(
        f.pull_session(&grants[1], sessions[1])["message"],
        Value::Null
    );
    record.next_attempt_unix_ms = 0;
    save_deadline(&record);
    drop(store);
    // Restart and alternate again, with no further drain: a complete two-visit route-local
    // cycle must transport B and admit exactly its earlier packet before A.
    let mut delivered = Vec::new();
    for _ in 0..2 {
        let packet = f.pull_session(&grants[0], sessions[0]);
        assert_eq!(packet["session"], sessions[0]);
        if packet["delivery_id"].is_string() {
            delivered.push(packet["delivery_id"].clone());
        }
        assert_eq!(
            f.pull_session(&grants[1], sessions[1])["message"],
            Value::Null
        );
    }
    assert_eq!(delivered, vec![Value::String(earlier.delivery_id.clone())]);
    store = EventStore::open(f.state.join("events.sqlite")).unwrap();
    let retained = store.wake_deliveries().unwrap();
    let earlier_record = retained
        .iter()
        .find(|r| r.envelope.delivery_id == earlier.delivery_id)
        .unwrap();
    assert_eq!(earlier_record.attempts, 2);
    assert_eq!(earlier_record.receipts.len(), 3);
    assert_eq!(earlier_record.state, WakeDeliveryStateV1::AdmissionUnknown);
    assert_eq!(
        store.wake_uncertainty().unwrap().as_array().unwrap().len(),
        2
    );
    for (grant, session) in grants.iter().zip(sessions) {
        assert_eq!(
            f.pull_session(grant, session)["message"],
            Value::Null,
            "neither session may resend or overtake its retained uncertain intent"
        );
    }
}

fn af(repo: &Path, state: &Path, args: &[&str]) -> Output {
    crate::common::af()
        .current_dir(repo)
        .args(args)
        .arg("--state")
        .arg(state)
        .output()
        .unwrap()
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// stdout of a command that must exit `code`.
fn expect(output: &Output, code: i32) -> String {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}\n{}",
        out(output),
        err(output)
    );
    out(output)
}

/// The one JSON document of a command that must exit `code`, valid against `schema` when named.
fn document(output: &Output, code: i32, schema: Option<&str>) -> Value {
    let text = expect(output, code);
    let value: Value =
        serde_json::from_str(text.trim()).unwrap_or_else(|_| panic!("not one document: {text}"));
    if let Some(schema) = schema {
        schemas::valid(&schemas::validator(schema), &value);
    }
    value
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Pin every package of the catalog at `repo` from its tree, and commit.
fn pin_and_commit(repo: &Path, message: &str) {
    let path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for (name, pin) in catalog["packages"].as_table_mut().unwrap() {
        let package = repo.join(pin["path"].as_str().unwrap());
        pin["digest"] =
            toml::Value::String(af_pipeline_config::lock::package_digest(name, &package).unwrap());
    }
    std::fs::write(&path, toml::to_string(&catalog).unwrap()).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", message]);
}

/// A read-only verification Pipeline of kind `verification`: the gate and the evaluator over
/// the bound source, whose Snapshot is the source itself.
const VERIFY_PIPELINE: &str = r#"schema = "af.pipeline/6"
name = "fixture/verify"
version = "1.0.0"
max_attempts = 2
max_parallel = 1

[contract.inputs.requirements]
artifact_type = "af/Requirements@1"
cardinality = "one"
optional = false
covers = []

[contract.inputs.requirements.affinity]
kind = "unbound"

[contract.inputs.source]
artifact_type = "af/SourceTree@1"
cardinality = "one"
optional = false
covers = []

[contract.inputs.source.affinity]
kind = "unbound"

[contract.outputs.snapshot]
artifact_type = "af/SourceTree@1"
cardinality = "one"
optional = false
covers = []

[contract.outputs.snapshot.affinity]
kind = "same_as"
input = "source"

[contract.outputs.verification]
artifact_type = "af/VerificationResult@1"
cardinality = "one"
optional = false
covers = ["verified"]

[contract.outputs.verification.affinity]
kind = "same_as"
input = "source"

[accepts]
kinds = ["verification"]

[accepts.required_facts]

[slots.evaluator]
worker = "fixture/evaluator"
role = "evaluate"
input_type = "af/EvaluationInput@1"
output_type = "af/TaskEvaluation@1"
min_attempts = 1
max_attempts = 1
allow_local_replacement = true
independent_from = []

[[nodes]]
id = "check"

[nodes.operator]
op = "check"
checks = ["pagination"]

[nodes.inputs.source]
kind = "input"
port = "source"

[[nodes]]
id = "evaluate"

[nodes.operator]
op = "verify"
slot = "evaluator"

[nodes.inputs.checks]
kind = "node"
node = "check"
port = "result"

[nodes.inputs.requirements]
kind = "input"
port = "requirements"

[nodes.inputs.source]
kind = "input"
port = "source"

[nodes.when]
node = "check"
outcome = "passed"

[[nodes]]
id = "accept"

[nodes.operator]
op = "accept"

[nodes.inputs.checks]
kind = "node"
node = "check"
port = "result"

[nodes.inputs.evaluation]
kind = "node"
node = "evaluate"
port = "result"

[nodes.inputs.source]
kind = "input"
port = "source"

[outputs.snapshot]
kind = "node"
node = "accept"
port = "snapshot"

[outputs.verification]
kind = "node"
node = "accept"
port = "result"

[coverage.verified]
kind = "node"
node = "accept"
port = "result"
"#;

/// `bound-inputs` with a `bugs` reviewer that reports a major and a minor finding under a
/// `blocker` gate, so the round completes and `chain-base` verifies; an implementer that also
/// adds `added.txt`, deletes `README.md` and makes `successor-history.json` executable; and the
/// `fixture/verify` Pipeline with the `verification` kind, all in one commit.
fn reviewed(root: &Path) -> (PathBuf, PathBuf) {
    let (repo, state) = task_gc::fixture(root);
    let bugs = repo.join(".af/task-packages/fixture/bugs/worker.py");
    let script = std::fs::read_to_string(&bugs).unwrap();
    let reports = "'reports':[{'severity':'major','file':'pagination.py','line':1,\
        'title':'Reject negative offset','body':'A negative offset slices from the end.',\
        'fix':'Raise ValueError for a negative offset.','confidence':0.99},\
        {'severity':'minor','file':'pagination.py','line':2,'title':'Name the default limit',\
        'body':'The default limit 2 is unexplained.','fix':'Name it.','confidence':0.9}]";
    assert!(script.contains("'reports':[]"), "{script}");
    std::fs::write(&bugs, script.replace("'reports':[]", reports)).unwrap();
    let implementer = repo.join(".af/task-packages/fixture/implementer/worker.py");
    let script = std::fs::read_to_string(&implementer).unwrap();
    let marker = "print(json.dumps(";
    assert_eq!(script.matches(marker).count(), 1, "{script}");
    let changes = "import os\nopen('added.txt','w').write('added\\n')\nos.remove('README.md')\n\
                   os.chmod('successor-history.json', 0o755)\n";
    std::fs::write(
        &implementer,
        script.replacen(marker, &format!("{changes}{marker}"), 1),
    )
    .unwrap();
    let verify = repo.join(".af/task-packages/fixture/verify");
    std::fs::create_dir_all(&verify).unwrap();
    std::fs::write(verify.join("pipeline.toml"), VERIFY_PIPELINE).unwrap();
    let kind = repo.join(".af/task-packages/fixture/verification-kind");
    std::fs::create_dir_all(&kind).unwrap();
    std::fs::write(
        kind.join("kind.toml"),
        "schema = \"af.task-kind/3\"\nname = \"fixture/verification-kind\"\nversion = \
         \"1.0.0\"\nkind = \"verification\"\nprofile = \"implementation\"\n",
    )
    .unwrap();
    let path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    catalog["review"]["gate"] = toml::Value::String("blocker".into());
    for (name, place) in [
        ("fixture/verify", ".af/task-packages/fixture/verify"),
        (
            "fixture/verification-kind",
            ".af/task-packages/fixture/verification-kind",
        ),
    ] {
        let mut pin = toml::map::Map::new();
        pin.insert("version".into(), toml::Value::String("1.0.0".into()));
        pin.insert("digest".into(), toml::Value::String(String::new()));
        pin.insert("path".into(), toml::Value::String(place.into()));
        catalog["packages"]
            .as_table_mut()
            .unwrap()
            .insert(name.into(), toml::Value::Table(pin));
    }
    let mut kinds = toml::map::Map::new();
    kinds.insert(
        "verification".into(),
        toml::Value::String("fixture/verification-kind".into()),
    );
    catalog
        .as_table_mut()
        .unwrap()
        .insert("kinds".into(), toml::Value::Table(kinds));
    std::fs::write(&path, toml::to_string(&catalog).unwrap()).unwrap();
    let file = serde_json::json!({"schema":"af.task-file/1","task_id":"chain-verify",
        "kind":"verification","goal":"Verify the reviewed candidate read-only",
        "inputs":{"source":{"task":"chain-base","port":"snapshot"}},
        "pipeline":{"name":"fixture/verify","fallback":"refuse"},"strategy":"small","facts":{},
        "limits":{"tokens":1000,"max_attempts":3,"wall_ms":60000,
            "verification":{"tokens":200,"attempts":2,"wall_ms":10000}}});
    std::fs::write(
        repo.join("verify.json"),
        serde_json::to_vec_pretty(&file).unwrap(),
    )
    .unwrap();
    pin_and_commit(&repo, "agent loop fixture");
    (repo, state)
}

/// A linked worktree of `repo` at its HEAD, for `materialize` to write into.
fn worktree(repo: &Path, path: &Path) -> PathBuf {
    git(
        repo,
        &["worktree", "add", "-q", "--detach", path.to_str().unwrap()],
    );
    std::fs::canonicalize(path).unwrap()
}

/// Replace every Snapshot or artifact ID in `text` with `sha256:…`, for a stable snapshot.
fn ids_elided(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("sha256:") {
        out.push_str(&rest[..at]);
        out.push_str("sha256:…");
        let tail = &rest[at + 7..];
        let hex = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
        rest = &tail[hex..];
    }
    out.push_str(rest);
    out
}

/// Item 1: per reviewer each finding with its severity, confidence, title, location, evidence
/// and fix, grouped by severity, then the evaluator's verdict; one `af/task-findings@3` under
/// `--json`; a Task without a review round says so with its state; a round it did not record is
/// refused by its number.
#[test]
fn findings_print_each_reviewers_findings_by_severity_and_the_evaluators_verdict() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = reviewed(root.path());
    task_gc::start(&repo, &state, "base.json");
    let initial = expect(&af(&repo, &state, &["task", "status", "chain-base"]), 0);
    assert!(!initial.contains("last Gate here:"), "{initial}");
    task_gc::start(&repo, &state, "gc-older.json");
    let history = expect(&af(&repo, &state, &["task", "status", "gc-older"]), 0);
    assert!(history.contains("last Gate here:"), "{history}");
    let previous = document(
        &af(&repo, &state, &["task", "report", "chain-base", "--json"]),
        0,
        Some("task-report-v4.json"),
    );
    let recorded_check = previous["tasks"][0]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|node| node["checks"].as_array().unwrap())
        .any(|check| {
            let Some(ms) = check["elapsed_ms"].as_u64() else {
                return false;
            };
            let seconds = ms.saturating_add(500) / 1_000;
            let duration = match seconds {
                0..60 => format!("{seconds} s"),
                60..3_600 => format!("{} min", seconds / 60),
                _ if seconds % 3_600 / 60 == 0 => format!("{} h", seconds / 3_600),
                _ => format!("{} h {} min", seconds / 3_600, seconds % 3_600 / 60),
            };
            history.contains(&format!("{}: {duration}", check["name"].as_str().unwrap()))
        });
    assert!(
        recorded_check,
        "the hint must use a recorded check span: {history}"
    );
    let plan = expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-newer.json"]),
        0,
    );
    assert!(plan.contains("last Gate here:"), "{plan}");

    let text = expect(&af(&repo, &state, &["task", "findings", "chain-base"]), 0);
    let expected = "\
Task chain-base: finished/verified; review round 1 of 1 (pass) on sha256:…
  bugs: 1 major, 1 minor
  correctness: no findings
  coverage: every reviewer ran (2 reviewers); 4 paths reviewed

major
  [bugs] Reject negative offset, confidence 0.99, open
    at pagination.py:1
    > A negative offset slices from the end.
    fix: Raise ValueError for a negative offset.

minor
  [bugs] Name the default limit, confidence 0.90, open
    at pagination.py:2
    > The default limit 2 is unexplained.
    fix: Name it.

evaluator (evaluate_goal): passed
  Verified offset and limit on the sealed source
next: af task deliver chain-base --branch af/chain-base --worktree ../chain-base --confirm chain-base
";
    // The next command carries the `--state` the command was given.
    let expected = expected.replace(
        "--confirm chain-base\n",
        &format!("--confirm chain-base --state {}\n", state.display()),
    );
    assert_eq!(ids_elided(&text), expected);

    let value = document(
        &af(&repo, &state, &["task", "findings", "chain-base", "--json"]),
        0,
        Some("task-findings-v3.json"),
    );
    assert_eq!(value["schema"], "af/task-findings@3");
    assert_eq!(value["rounds"], 1);
    let round = &value["round"];
    assert_eq!(
        round["counts"],
        serde_json::json!({"blocker":0,"major":1,"minor":1})
    );
    let bugs = &round["reviewers"][0];
    assert_eq!(bugs["reviewer"], "bugs");
    assert_eq!(bugs["findings"].as_array().unwrap().len(), 2);
    assert_eq!(
        bugs["findings"][0]["evidence"],
        "A negative offset slices from the end."
    );
    assert_eq!(
        bugs["findings"][0]["fix"],
        "Raise ValueError for a negative offset."
    );
    assert_eq!(round["reviewers"][1]["findings"], serde_json::json!([]));
    // Item 1 of ADR-0248: each finding is handed over as a prompt, on the reviewed Snapshot.
    let prompt = &bugs["findings"][0]["agent_prompt"];
    assert_eq!(prompt["location"]["file"], "pagination.py");
    assert_eq!(prompt["location"]["line"], 1);
    assert_eq!(prompt["location"]["snapshot_id"], round["snapshot_id"]);
    assert_eq!(prompt["evidence"], "A negative offset slices from the end.");
    assert_eq!(
        prompt["requested_change"],
        "Raise ValueError for a negative offset."
    );
    assert!(
        prompt["verification"]
            .as_str()
            .unwrap()
            .contains("af/TaskFixReceipt@1"),
        "{prompt}"
    );
    assert!(
        prompt["text"]
            .as_str()
            .unwrap()
            .contains("Location: pagination.py:1 on Snapshot sha256:"),
        "{prompt}"
    );
    // Item 2: both reviewers ran, and every path the round changed is reviewed.
    let coverage = &round["coverage"];
    assert_eq!(
        coverage["reviewers"],
        serde_json::json!([
            {"reviewer": "bugs", "state": "reviewed", "reason": null},
            {"reviewer": "correctness", "state": "reviewed", "reason": null},
        ])
    );
    let paths = coverage["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 4, "{coverage}");
    assert!(
        paths.iter().all(|path| path["state"] == "reviewed"),
        "{coverage}"
    );
    assert!(
        paths.iter().any(|path| path["path"] == "pagination.py"),
        "{coverage}"
    );
    // Item 4: nothing is verified fixed without a verification record.
    assert_eq!(round["verified_fixed"], serde_json::json!([]));
    assert_eq!(value["evaluation"]["outcome"], "passed");
    let typed: af_contracts::task::agent_loop::TaskFindingsV2 =
        serde_json::from_value(value.clone()).unwrap();
    typed.validate().unwrap();
    assert_eq!(
        serde_json::to_value(&typed).unwrap(),
        value,
        "the document is the typed contract"
    );
    let first = document(
        &af(
            &repo,
            &state,
            &["task", "findings", "chain-base", "--round", "1", "--json"],
        ),
        0,
        None,
    );
    assert_eq!(first, value);

    // Item 3: the same findings as one SARIF 2.1.0 log, with its required structure.
    let sarif = document(
        &af(
            &repo,
            &state,
            &["task", "findings", "chain-base", "--format", "sarif"],
        ),
        0,
        Some("findings-sarif-v1.json"),
    );
    assert_eq!(sarif["version"], "2.1.0");
    assert!(
        sarif["$schema"]
            .as_str()
            .unwrap()
            .ends_with("sarif-schema-2.1.0.json")
    );
    let run = &sarif["runs"][0];
    assert_eq!(run["tool"]["driver"]["name"], "af");
    assert_eq!(run["properties"]["schema"], "af/findings-sarif@1");
    assert_eq!(run["properties"]["task_id"], "chain-base");
    assert_eq!(run["invocations"][0]["executionSuccessful"], true);
    let results = run["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for (result, level, line) in [(&results[0], "warning", 1), (&results[1], "note", 2)] {
        assert_eq!(result["ruleId"], "af-review/bugs");
        assert_eq!(result["level"], level);
        assert!(
            result["message"]["text"]
                .as_str()
                .unwrap()
                .contains("Requested change:")
        );
        let location = &result["locations"][0]["physicalLocation"];
        assert_eq!(location["artifactLocation"]["uri"], "pagination.py");
        assert_eq!(location["region"]["startLine"], line);
    }
    let both = af(
        &repo,
        &state,
        &[
            "task",
            "findings",
            "chain-base",
            "--json",
            "--format",
            "sarif",
        ],
    );
    assert_eq!(both.status.code(), Some(2), "{}", err(&both));

    // A Task whose Pipeline has no review says so, with the state it reached.
    let plain = expect(&af(&repo, &state, &["task", "findings", "gc-older"]), 0);
    assert!(
        plain.starts_with(
            "Task gc-older: finished/verified; it recorded no review round, so there are no \
             review findings\n"
        ),
        "{plain}"
    );
    let none = document(
        &af(&repo, &state, &["task", "findings", "gc-older", "--json"]),
        0,
        Some("task-findings-v3.json"),
    );
    assert_eq!(
        (none["rounds"].clone(), none["round"].clone()),
        (0.into(), Value::Null)
    );

    // A round the Task did not record is refused by its number, with what to name instead.
    let missing = af(
        &repo,
        &state,
        &["task", "findings", "chain-base", "--round", "2"],
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        err(&missing).contains("recorded 1 review round, so --round 2"),
        "{}",
        err(&missing)
    );
    let missing = af(
        &repo,
        &state,
        &["task", "findings", "chain-base", "--round", "2", "--json"],
    );
    let error = document(&missing, 1, None);
    assert_eq!(error["schema"], "af/error@2");
    let unknown = af(&repo, &state, &["task", "findings", "nope"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        err(&unknown).contains("Task nope not found"),
        "{}",
        err(&unknown)
    );
}

/// Items 2, 3 and 7: the candidate is materialized into a worktree, where `git status` shows
/// exactly its additions, deletions and mode change; `af task diff` equals `git diff` of that
/// tree; a dirty worktree is refused unless `--force`; and the verification Task of the
/// retained candidate delivers it, the delivery recording both Tasks.
#[test]
fn a_candidate_is_materialized_diffed_and_delivered_through_its_verification() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = reviewed(root.path());
    task_gc::start(&repo, &state, "base.json");

    // Materialize into a clean worktree at the source commit.
    let into = worktree(&repo, &root.path().join("review-wt"));
    let materialized = document(
        &af(
            &repo,
            &state,
            &[
                "task",
                "materialize",
                "chain-base",
                "--into",
                into.to_str().unwrap(),
                "--json",
            ],
        ),
        0,
        Some("task-materialized-v1.json"),
    );
    assert_eq!(materialized["verified"], true);
    assert_eq!(
        (
            materialized["written"].clone(),
            materialized["deleted"].clone(),
            materialized["mode"].clone()
        ),
        (
            serde_json::json!(["added.txt", "pagination.py"]),
            serde_json::json!(["README.md"]),
            serde_json::json!(["successor-history.json"])
        ),
        "{materialized:#}"
    );
    let status = git(&into, &["status", "--porcelain=v1"]);
    let mut lines: Vec<&str> = status.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            " D README.md",
            " M pagination.py",
            " M successor-history.json",
            "?? added.txt"
        ],
        "{status}"
    );
    assert_eq!(
        git(&into, &["diff", "--summary", "successor-history.json"]).trim(),
        "mode change 100644 => 100755 successor-history.json"
    );

    // The diff of the candidate equals `git diff` of the materialized tree.
    git(&into, &["add", "-A"]);
    let expected = git(&into, &["diff", "--cached", "-M"]);
    let diff = expect(&af(&repo, &state, &["task", "diff", "chain-base"]), 0);
    assert_eq!(diff, expected);
    assert_eq!(
        expect(
            &af(&repo, &state, &["task", "diff", "chain-base", "--stat"]),
            0
        ),
        git(&into, &["diff", "--cached", "-M", "--stat"])
    );
    assert_eq!(
        expect(
            &af(
                &repo,
                &state,
                &["task", "diff", "chain-base", "--name-only"]
            ),
            0
        ),
        git(&into, &["diff", "--cached", "-M", "--name-only"])
    );
    let json = document(
        &af(&repo, &state, &["task", "diff", "chain-base", "--json"]),
        0,
        Some("task-diff-v1.json"),
    );
    assert_eq!(json["patch"], expected);
    let statuses: Vec<(String, String)> = json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().into(),
                f["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    for (path, status) in [
        ("README.md", "deleted"),
        ("added.txt", "added"),
        ("pagination.py", "modified"),
        ("successor-history.json", "modified"),
    ] {
        assert!(
            statuses.contains(&(path.into(), status.into())),
            "{path} {status}: {statuses:?}"
        );
    }
    // Nothing the diff ran touched a worktree.
    assert!(git(&repo, &["status", "--porcelain"]).is_empty());

    // A worktree with uncommitted changes is refused, and --force overwrites them.
    git(&into, &["reset", "-q", "--hard"]);
    git(&into, &["clean", "-qfd"]);
    std::fs::write(into.join("pagination.py"), "local edit\n").unwrap();
    let dirty = af(
        &repo,
        &state,
        &[
            "task",
            "materialize",
            "chain-base",
            "--into",
            into.to_str().unwrap(),
        ],
    );
    assert_eq!(dirty.status.code(), Some(1));
    assert!(
        err(&dirty).contains("has uncommitted changes"),
        "{}",
        err(&dirty)
    );
    assert!(err(&dirty).contains("--force"), "{}", err(&dirty));
    assert_eq!(
        std::fs::read_to_string(into.join("pagination.py")).unwrap(),
        "local edit\n"
    );
    let forced = expect(
        &af(
            &repo,
            &state,
            &[
                "task",
                "materialize",
                "chain-base",
                "--into",
                into.to_str().unwrap(),
                "--force",
            ],
        ),
        0,
    );
    assert!(forced.contains("written 2, deleted 1, mode 1"), "{forced}");
    assert!(
        forced.contains(&format!("next: git -C {} status", into.display())),
        "{forced}"
    );
    assert!(forced.contains("af task report chain-base"), "{forced}");

    // A Snapshot the Task never recorded is refused, naming the ones it did.
    let other = format!("sha256:{}", "0".repeat(64));
    let named = af(
        &repo,
        &state,
        &["task", "diff", "chain-base", "--snapshot", &other],
    );
    assert_eq!(named.status.code(), Some(1));
    assert!(
        err(&named).contains("recorded no Snapshot"),
        "{}",
        err(&named)
    );

    // The verification Task binds the retained candidate, verifies it read-only and delivers
    // it on chain-base's committed source; the record names both Tasks.
    let verify = document(
        &af(
            &repo,
            &state,
            &[
                "task",
                "start",
                "--execute",
                "--file",
                "verify.json",
                "--json",
            ],
        ),
        0,
        None,
    );
    assert_eq!(verify["result"]["acceptance"], "satisfied", "{verify:#}");
    let delivered = root.path().join("delivered");
    let receipt = document(
        &af(
            &repo,
            &state,
            &[
                "task",
                "deliver",
                "chain-verify",
                "--branch",
                "af/chain-verify",
                "--worktree",
                delivered.to_str().unwrap(),
                "--confirm",
                "chain-verify",
                "--json",
            ],
        ),
        0,
        None,
    );
    assert_eq!(receipt["outcome"]["kind"], "delivered", "{receipt:#}");
    assert_eq!(receipt["task_id"], "chain-verify");
    assert!(!delivered.join("README.md").exists());
    assert_eq!(
        std::fs::read_to_string(delivered.join("added.txt")).unwrap(),
        "added\n"
    );
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let store = EventStore::open_read_only(state.join("events.sqlite")).unwrap();
    let task = store
        .task_projection(&cas, "chain-verify")
        .unwrap()
        .unwrap();
    let (record_id, record) = task.deliveries.last().unwrap();
    assert_eq!(
        record.status,
        af_contracts::task::delivery::TaskDeliveryStatusV1::Delivered
    );
    let envelope = cas.get_artifact(record_id).unwrap();
    let proofs: Vec<af_contracts::task::delivery::TaskDeliveryProofV1> = envelope
        .input_artifacts
        .iter()
        .filter_map(|id| cas.get_optional_artifact(id).ok().flatten())
        .filter(|artifact| artifact.artifact_type == "af/TaskDeliveryProof@1")
        .map(|artifact| serde_json::from_value(artifact.payload).unwrap())
        .collect();
    assert_eq!(proofs.len(), 1, "{envelope:?}");
    assert_eq!(proofs[0].verification_task_id, "chain-verify");
    assert_eq!(proofs[0].candidate_task_id, "chain-base");
    let base = store.task_projection(&cas, "chain-base").unwrap().unwrap();
    assert_eq!(
        Some(&proofs[0].candidate_source_snapshot_id),
        base.revision.inputs["source"].snapshot_id.as_ref()
    );
    let proof_value = serde_json::to_value(&proofs[0]).unwrap();
    schemas::valid(
        &schemas::validator("task-delivery-proof-v1.json"),
        &proof_value,
    );
    drop(store);
    // The delivered tree is the materialized one: the candidate, on chain-base's source commit.
    assert_eq!(
        git(&delivered, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        std::fs::read(delivered.join("pagination.py")).unwrap(),
        std::fs::read(into.join("pagination.py")).unwrap()
    );
    let text = expect(&af(&repo, &state, &["task", "show", "chain-verify"]), 0);
    assert!(
        text.starts_with("Task chain-verify: finished/verified"),
        "{text}"
    );
}

/// Item 2's refusal of an unverified candidate, and `af task deliver` naming `materialize
/// --allow-unverified` in its own refusal: a candidate whose gate failed.
#[test]
fn an_unverified_candidate_is_refused_unless_allowed_and_deliver_names_the_way() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(root.path(), "pagination");
    let implementer = repo.join(".af/task-packages/fixture/implementer/worker.py");
    std::fs::write(
        &implementer,
        "import json,sys\njson.load(sys.stdin)\nopen('notes.txt','w').write('unfinished\\n')\n\
         print(json.dumps({'schema':'af.worker-reply/1','outputs':{'report':[{'summary':'Left \
         pagination unfinished'}]}}))\n",
    )
    .unwrap();
    pin_and_commit(&repo, "unfinished implementer");
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    // --quiet keeps the progress lines back, never the last line.
    let run = af(
        &repo,
        &state,
        &["task", "run", "pagination-cli", "--execute", "--quiet"],
    );
    assert_eq!(run.status.code(), Some(5), "{}\n{}", out(&run), err(&run));
    assert!(
        !err(&run).contains("af task run: implement"),
        "{}",
        err(&run)
    );
    assert!(
        err(&run)
            .lines()
            .last()
            .unwrap()
            .starts_with("Task pagination-cli: finished/gate_failed/"),
        "{}",
        err(&run)
    );
    let into = worktree(&repo, &root.path().join("wt"));
    let refused = af(
        &repo,
        &state,
        &[
            "task",
            "materialize",
            "pagination-cli",
            "--into",
            into.to_str().unwrap(),
        ],
    );
    assert_eq!(refused.status.code(), Some(1));
    let said = err(&refused);
    assert!(said.contains("is not its verified result"), "{said}");
    assert!(said.contains("--allow-unverified"), "{said}");
    assert!(!into.join("notes.txt").exists(), "a refusal wrote nothing");
    let allowed = af(
        &repo,
        &state,
        &[
            "task",
            "materialize",
            "pagination-cli",
            "--into",
            into.to_str().unwrap(),
            "--allow-unverified",
        ],
    );
    let text = expect(&allowed, 0);
    assert!(err(&allowed).contains("unverified candidate: review it before merging"));
    assert!(
        text.contains("an unverified candidate of Task pagination-cli"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(into.join("notes.txt")).unwrap(),
        "unfinished\n"
    );
    let deliver = af(
        &repo,
        &state,
        &[
            "task",
            "deliver",
            "pagination-cli",
            "--branch",
            "af/refused",
            "--worktree",
            root.path().join("refused").to_str().unwrap(),
            "--confirm",
            "pagination-cli",
        ],
    );
    assert_eq!(deliver.status.code(), Some(1));
    assert!(
        err(&deliver).contains("only a verified Task can be delivered"),
        "{}",
        err(&deliver)
    );
    assert!(
        err(&deliver).contains("af task materialize pagination-cli --into DIR --allow-unverified"),
        "{}",
        err(&deliver)
    );
}

/// Item 6: `--pr-body` preserves the template's prose and slots in the report and lines blocks.
#[test]
fn the_pr_body_is_the_template_with_both_blocks_and_the_checker_accepts_it() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = reviewed(root.path());
    task_gc::start(&repo, &state, "base.json");
    task_gc::start(&repo, &state, "gc-older.json");
    std::fs::create_dir_all(repo.join(".github")).unwrap();
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    let template = std::fs::read_to_string(workspace().join(".github/PULL_REQUEST_TEMPLATE.md"))
        .unwrap()
        .replace("## What\n", "## What\n\nPaginate the listing.\n")
        .replace("## Why\n", "## Why\n\nLarge listings time out.\n");
    std::fs::write(repo.join(".github/PULL_REQUEST_TEMPLATE.md"), template).unwrap();
    std::fs::copy(
        workspace().join("scripts/pr-lines.py"),
        repo.join("scripts/pr-lines.py"),
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "template and lines script"]);
    // Without origin/main the script cannot count, and no body is printed: a body without its
    // lines block is one the pull request check refuses.
    let refused = af(
        &repo,
        &state,
        &["task", "report", "chain-base", "gc-older", "--pr-body"],
    );
    assert_eq!(refused.status.code(), Some(1), "{}", err(&refused));
    assert!(out(&refused).is_empty(), "{}", out(&refused));
    let said = err(&refused);
    assert!(said.contains("--base REF"), "{said}");
    assert!(
        said.contains("af task report chain-base gc-older --pr-body"),
        "the command to run again, with a base: {said}"
    );
    for line in said.lines() {
        assert!(crate::common::fits_or_unbreakable(line, 100), "{line}");
    }
    // GA final fix item 3: a script that prints only the begin marker gets no body either; the
    // refusal names the end marker it lacks.
    // The copy keeps the workspace file's mode, read-only in a sealed gate tree: replace it.
    std::fs::remove_file(repo.join("scripts/pr-lines.py")).unwrap();
    std::fs::write(
        repo.join("scripts/pr-lines.py"),
        "print('<!-- af-pr-lines:v1 -->')\n",
    )
    .unwrap();
    let begun = af(
        &repo,
        &state,
        &["task", "report", "chain-base", "gc-older", "--pr-body"],
    );
    assert_eq!(begun.status.code(), Some(1), "{}", err(&begun));
    assert!(out(&begun).is_empty(), "{}", out(&begun));
    let said = err(&begun).replace('\n', " ");
    assert!(
        said.contains("printed an incomplete lines added block")
            && said.contains("no end marker `<!-- /af-pr-lines -->` after it"),
        "{said}"
    );
    assert!(
        said.contains("python3 -I scripts/pr-lines.py --repo ."),
        "{said}"
    );
    std::fs::copy(
        workspace().join("scripts/pr-lines.py"),
        repo.join("scripts/pr-lines.py"),
    )
    .unwrap();
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let body = expect(
        &af(
            &repo,
            &state,
            &["task", "report", "chain-base", "gc-older", "--pr-body"],
        ),
        0,
    );
    assert!(
        body.starts_with("## What\n\nPaginate the listing.\n"),
        "{body}"
    );
    assert!(
        body.contains("## Why\n\nLarge listings time out.\n"),
        "{body}"
    );
    let receipt = body.find("#### Receipt").unwrap();
    let pipeline = body.find("**fixture/").unwrap();
    let rounds = body.find("| Round |").unwrap();
    assert!(receipt < pipeline && pipeline < rounds, "{body}");
    for field in [
        "Outcome:",
        "Checks:",
        "Unresolved findings:",
        "Tokens:",
        "Active time:",
    ] {
        assert!(body.contains(field), "{field}: {body}");
    }
    assert!(
        body.contains("Unresolved findings: 0 blocker, 1 major, 1 minor"),
        "{body}"
    );
    assert!(
        body.contains("<!-- af-pr-lines:v1 -->\n**Lines added: "),
        "{body}"
    );
    assert!(body.contains("## Checklist"), "{body}");
    // The base named on the command line is the script's.
    let based = expect(
        &af(
            &repo,
            &state,
            &[
                "task",
                "report",
                "chain-base",
                "gc-older",
                "--pr-body",
                "--base",
                "origin/main",
            ],
        ),
        0,
    );
    assert_eq!(based, body);
    let file = root.path().join("body.md");
    std::fs::write(&file, &body).unwrap();
    let check = Command::new("python3")
        .arg("-IS")
        .arg(workspace().join("scripts/check-pr-report.py"))
        .arg("--body")
        .arg(&file)
        .arg("--repo")
        .arg(&repo)
        .arg("--diff")
        .arg("origin/main")
        .arg("HEAD")
        .output()
        .unwrap();
    // This multi-Task fixture includes an unresolved major finding, so the checker refuses it (#1347).
    assert!(
        !check.status.success() && err(&check).contains("unresolved blocking/major findings"),
        "{}\n{}\n{body}",
        out(&check),
        err(&check)
    );
    let resolved = body.replace(
        "Unresolved findings: 0 blocker, 1 major, 1 minor",
        "Unresolved findings: 0 blocker, 0 major, 1 minor",
    );
    std::fs::write(&file, &resolved).unwrap();
    let check_resolved = Command::new("python3")
        .arg("-IS")
        .arg(workspace().join("scripts/check-pr-report.py"))
        .arg("--body")
        .arg(&file)
        .arg("--repo")
        .arg(&repo)
        .arg("--diff")
        .arg("origin/main")
        .arg("HEAD")
        .output()
        .unwrap();
    assert!(
        check_resolved.status.success(),
        "{}\n{}\n{resolved}",
        out(&check_resolved),
        err(&check_resolved)
    );

    // GA second fix item 1: a script that prints the title without its table gets no body, and
    // the checker refuses the same block in a description.
    std::fs::remove_file(repo.join("scripts/pr-lines.py")).unwrap();
    std::fs::write(
        repo.join("scripts/pr-lines.py"),
        "print('<!-- af-pr-lines:v1 -->')\nprint('**Lines added: 1**')\n\
         print('<!-- /af-pr-lines -->')\n",
    )
    .unwrap();
    let titled = af(
        &repo,
        &state,
        &["task", "report", "chain-base", "gc-older", "--pr-body"],
    );
    assert_eq!(titled.status.code(), Some(1), "{}", err(&titled));
    assert!(out(&titled).is_empty(), "{}", out(&titled));
    let said = err(&titled).replace('\n', " ");
    assert!(
        said.contains("its block's title is not followed by the table"),
        "{said}"
    );
    let begin = body.find("<!-- af-pr-lines:v1 -->").unwrap();
    let end = body.find("<!-- /af-pr-lines -->").unwrap();
    let title_only = format!(
        "{}<!-- af-pr-lines:v1 -->\n**Lines added: 1**\n{}",
        &body[..begin],
        &body[end..]
    );
    std::fs::write(&file, &title_only).unwrap();
    let checked = checker(&file, &repo, None);
    assert!(!checked.status.success(), "{}", out(&checked));
    assert!(
        err(&checked).contains("the lines added block is not what `scripts/pr-lines.py` prints"),
        "{}",
        err(&checked)
    );

    // A branch that adds no line: the script's `**Lines added: none**` alone, which the checker
    // accepts as the block of the pull request's commits.
    std::fs::remove_file(repo.join("scripts/pr-lines.py")).unwrap();
    std::fs::copy(
        workspace().join("scripts/pr-lines.py"),
        repo.join("scripts/pr-lines.py"),
    )
    .unwrap();
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let none = expect(
        &af(
            &repo,
            &state,
            &["task", "report", "chain-base", "gc-older", "--pr-body"],
        ),
        0,
    );
    assert!(
        none.contains("<!-- af-pr-lines:v1 -->\n**Lines added: none**\n<!-- /af-pr-lines -->\n"),
        "{none}"
    );
    let none_resolved = none.replace(
        "Unresolved findings: 0 blocker, 1 major, 1 minor",
        "Unresolved findings: 0 blocker, 0 major, 1 minor",
    );
    std::fs::write(&file, &none_resolved).unwrap();
    let checked = checker(&file, &repo, Some(("origin/main", "HEAD")));
    assert!(
        checked.status.success(),
        "{}\n{}\n{none_resolved}",
        out(&checked),
        err(&checked)
    );
    // A template of one's own takes the block where its markers are.
    let template = root.path().join("template.md");
    std::fs::write(
        &template,
        "Intro\n\n<!-- af-task-report:v1 -->\n<!-- /af-task-report -->\n\n<!-- af-pr-lines:v1 \
         -->\n<!-- /af-pr-lines -->\n",
    )
    .unwrap();
    let own = expect(
        &af(
            &repo,
            &state,
            &[
                "task",
                "report",
                "chain-base",
                "--pr-body",
                "--template",
                template.to_str().unwrap(),
            ],
        ),
        0,
    );
    assert!(
        own.starts_with("Intro\n\n<!-- af-task-report:v1 -->\n### af task report"),
        "{own}"
    );
    let conflict = af(
        &repo,
        &state,
        &["task", "report", "chain-base", "--pr-body", "--json"],
    );
    assert_eq!(conflict.status.code(), Some(2));
}

/// `scripts/check-pr-report.py --body FILE` of this workspace, counting the lines added in
/// `repo` from `diff` (BASE, HEAD), or checking the block's shape alone without one.
fn checker(file: &Path, repo: &Path, diff: Option<(&str, &str)>) -> std::process::Output {
    let mut command = Command::new("python3");
    command
        .arg("-IS")
        .arg(workspace().join("scripts/check-pr-report.py"))
        .arg("--body")
        .arg(file)
        .arg("--repo")
        .arg(repo);
    match diff {
        Some((base, head)) => command.arg("--diff").arg(base).arg(head),
        None => command.arg("--no-diff"),
    };
    command.output().unwrap()
}

fn alive(pid: u32) -> bool {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap()),
        None,
    )
    .is_ok()
}

/// Reports the background run and its Worker if the test fails before `cancel` stopped them.
/// Neither is this test's child, so neither is signalled here: the Worker ends by itself once
/// the run is gone, and the run ends at its Attempt walls (issue #331 item 7).
fn leftovers(pids: &[u32]) -> crate::common::recorded::Leftovers {
    crate::common::recorded::Leftovers(
        pids.iter()
            .filter_map(|pid| crate::common::recorded::Recorded::now(i32::try_from(*pid).ok()?))
            .collect(),
    )
}

/// The output of a follower `af task events` that must end by itself: its stdout (`stdout`, the
/// rest of the pipe the caller took) and its stderr are drained as it runs, so a full pipe never
/// holds it, while `try_wait` is polled. The deadline is a fail-safe, never what a test waits
/// for: past `limit` the follower is killed and reaped and the test fails with what it printed,
/// instead of waiting forever when terminal detection regresses.
fn bounded_follower(
    mut follower: std::process::Child,
    stdout: impl std::io::Read + Send + 'static,
    limit: Duration,
) -> Output {
    fn drain(mut pipe: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }
    let stdout = drain(stdout);
    let stderr = drain(follower.stderr.take().unwrap());
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = follower.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = follower.kill();
            follower.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let stdout = stdout.join().unwrap();
    let stderr = stderr.join().unwrap();
    let Some(status) = status else {
        panic!(
            "the follower printed no terminal record within {limit:?}; killed:\n{}\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
    };
    Output {
        status,
        stdout,
        stderr,
    }
}

/// The lines of `af task events`, each one `af/task-event@6` document, its events numbered
/// without a gap from `first` and at most one terminal record, the last line.
fn event_lines(text: &str, first: u64) -> Vec<Value> {
    let schema = schemas::validator("task-event-v6.json");
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not one line: {line}")))
        .collect();
    for (at, line) in lines.iter().enumerate() {
        schemas::valid(&schema, line);
        assert_eq!(line["schema"], "af/task-event@6", "{line}");
        if line["record"] == "terminal" {
            assert_eq!(
                at + 1,
                lines.len(),
                "the terminal record is the last line:\n{text}"
            );
        } else {
            assert_eq!(
                line["sequence"],
                first + at as u64,
                "a gap or repeat:\n{text}"
            );
        }
    }
    lines
}

/// Items 4, 5 and 8: a detached run returns at once with its pid and log, outlives the shell
/// that started it, logs its progress and heartbeat; `status` names it running at its node,
/// by the run that holds the lease even when a newer run recorded itself;
/// `wait --timeout` gives up with 124; `af task events` follows the running Task as JSON lines
/// with the Store's gap-free sequences, stops at `--timeout` naming the `--after` that continues,
/// ends with exactly one terminal record once the Task settles, and `--after N` returns only the
/// rest (ADR-0250); `cancel` refuses a writer of another host, then stops the
/// recorded run and its Worker, leaving the Task cancelled by its requester and resumable; a
/// foreground run resumes it, printing its node lines and its state as stderr's last line; and
/// `wait` returns the Task's exit code.
#[test]
fn a_detached_run_is_followed_cancelled_and_resumed() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(root.path(), "pagination");
    let ready = root.path().join("worker-ready");
    let resume = root.path().join("worker-resume");
    task_interrupt::long_running_implementer(&repo, &ready, &resume);
    let task = task_interrupt::TASK;
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );

    // Detached through a shell that exits as soon as af returned: the run goes on without it.
    let started = Instant::now();
    let environment = crate::common::af();
    let mut shell = Command::new("/bin/sh");
    for (name, value) in environment.get_envs() {
        if let Some(value) = value {
            shell.env(name, value);
        }
    }
    let detached = shell
        .arg("-c")
        .arg("\"$0\" task run \"$1\" --execute --detach --json --state \"$2\"; exit $?")
        .arg(crate::common::af_binary())
        .arg(task)
        .arg(&state)
        .current_dir(&repo)
        .env("AF_TEST_HEARTBEAT_MS", "300")
        .output()
        .unwrap();
    let value = document(&detached, 0, Some("task-detached-v4.json"));
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "returned at once"
    );
    assert_eq!(value["admitted"], true, "{value:#}");
    assert_eq!(value["next_action"], format!("af task wait {task}"));
    let pid = u32::try_from(value["pid"].as_u64().unwrap()).unwrap();
    let mut leftovers = leftovers(&[pid]);
    let log = PathBuf::from(value["log"].as_str().unwrap());
    assert!(log.ends_with(format!("runs/{task}-1.log")), "{log:?}");
    assert!(log.is_file(), "{log:?}");
    assert_eq!(value["state"]["phase"], "running", "{value:#}");
    let until = Instant::now() + Duration::from_secs(60);
    let worker: Vec<u32> = loop {
        if let Ok(text) = std::fs::read_to_string(&ready) {
            let pids: Vec<u32> = text
                .split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect();
            if pids.len() == 2 {
                break pids;
            }
        }
        assert!(
            Instant::now() < until,
            "the Worker did not start: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    leftovers.0.extend(crate::common::recorded::Recorded::now(
        i32::try_from(worker[0]).unwrap(),
    ));
    assert!(alive(pid), "the run outlived the shell that started it");
    // A follower of the running Task, ended by the cancel below.
    let mut follower = crate::common::af()
        .current_dir(&repo)
        .args(["task", "events", task, "--state"])
        .arg(&state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let follower_pid = follower.id();
    leftovers.0.extend(crate::common::recorded::Recorded::now(
        i32::try_from(follower_pid).unwrap(),
    ));

    let status = expect(&af(&repo, &state, &["task", "status", task]), 0);
    assert!(
        status.starts_with(&format!("Task {task}: running, node implement, ")),
        "{status}"
    );
    assert!(status.contains(&format!("pid {pid} on ")), "{status}");
    // A newer run whose lease attempt was refused recorded itself too: the status still names
    // the run that holds the lease.
    let record_path = state.join(format!("runs/{task}-1.json"));
    let mut refused: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    refused["run"] = 2.into();
    refused["pid"] = std::process::id().into();
    refused["writer"] = "cli-refused".into();
    refused["detached"] = false.into();
    refused["log"] = Value::Null;
    let refused_path = state.join(format!("runs/{task}-2.json"));
    std::fs::write(&refused_path, serde_json::to_vec(&refused).unwrap()).unwrap();
    let held = expect(&af(&repo, &state, &["task", "status", task]), 0);
    assert!(held.contains(&format!("run 1 pid {pid} on ")), "{held}");
    let held = document(
        &af(&repo, &state, &["task", "status", task, "--json"]),
        0,
        Some("task-status-v3.json"),
    );
    assert_eq!(held["run"]["pid"], pid, "{held:#}");
    std::fs::remove_file(&refused_path).unwrap();
    for line in status.lines() {
        assert!(line.chars().count() <= 100, "{line}");
    }
    document(
        &af(&repo, &state, &["task", "status", task, "--json"]),
        0,
        Some("task-status-v3.json"),
    );
    // Both readers observe the same live prefix independently. Running their existing
    // one-second observations together leaves the Task's unchanged wall for its resume.
    let (waited, partial) = std::thread::scope(|scope| {
        let waited = scope.spawn(|| af(&repo, &state, &["task", "wait", task, "--timeout", "1"]));
        let partial =
            scope.spawn(|| af(&repo, &state, &["task", "events", task, "--timeout", "1"]));
        (waited.join().unwrap(), partial.join().unwrap())
    });
    assert_eq!(waited.status.code(), Some(124), "{}", err(&waited));
    assert!(
        err(&waited).contains("still runs after"),
        "{}",
        err(&waited)
    );
    // The stream so far: every recorded event, no terminal record, and the --after that goes on.
    assert_eq!(partial.status.code(), Some(124), "{}", err(&partial));
    let so_far = event_lines(&out(&partial), 0);
    assert!(
        so_far.iter().all(|line| line["record"] == "event"),
        "{}",
        out(&partial)
    );
    assert!(
        so_far
            .iter()
            .any(|line| line["change"] == "execution_recorded"
                && line["detail"] == "started"
                && line["node"] == "implement"),
        "{}",
        out(&partial)
    );
    let seen = so_far.last().unwrap()["sequence"].as_u64().unwrap();
    assert!(
        err(&partial).contains(&format!(
            "continue with `af task events {task} --after {seen} --state {}`",
            state.display()
        )),
        "{}",
        err(&partial)
    );

    // The heartbeat reaches the log while the Worker holds.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("af task run: implement running") {
            assert!(text.contains("af task run: implement started ("), "{text}");
            assert!(text.contains("tokens"), "{text}");
            break;
        }
        assert!(Instant::now() < until, "no heartbeat in the log:\n{text}");
        std::thread::sleep(Duration::from_millis(5));
    }

    // A writer the records place on another host is refused with its pid and host.
    let record = std::fs::read_to_string(&record_path).unwrap();
    let mut elsewhere: Value = serde_json::from_str(&record).unwrap();
    elsewhere["host"] = "build-host-elsewhere".into();
    std::fs::write(&record_path, serde_json::to_vec(&elsewhere).unwrap()).unwrap();
    let refused = af(&repo, &state, &["task", "cancel", task]);
    assert_eq!(refused.status.code(), Some(1));
    let said = err(&refused);
    assert!(
        said.contains(&format!("pid {pid} on host build-host-elsewhere")),
        "{said}"
    );
    assert!(alive(pid), "a refusal signals nothing");
    std::fs::write(&record_path, record).unwrap();

    // Reuse the notifier wait already exercised below as a concurrent reader of the live
    // prefix. No extra af process is needed to prove it follows the cancellation commit.
    let waiter = crate::common::af()
        .current_dir(&repo)
        .args([
            "task", "wait", task, "--notify", "--bell", "--json", "--state",
        ])
        .arg(&state)
        .env("PATH", "/a-notifier-that-does-not-exist")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut waiter = task_interrupt::ChildGuard(Some(waiter));
    let mut waiting = std::io::BufReader::new(waiter.0.as_mut().unwrap().stderr.take().unwrap());
    let mut first = String::new();
    std::io::BufRead::read_line(&mut waiting, &mut first).unwrap();
    assert!(first.contains("is running; waiting"), "{first}");
    let cancelled = document(
        &af(&repo, &state, &["task", "cancel", task, "--json"]),
        0,
        Some("task-cancelled-v3.json"),
    );
    let mut notified = waiter.0.take().unwrap().wait_with_output().unwrap();
    notified.stderr.extend_from_slice(first.as_bytes());
    std::io::Read::read_to_end(&mut waiting, &mut notified.stderr).unwrap();
    let waited = document(&notified, 4, Some("task-status-v3.json"));
    assert_eq!(waited["state"]["cause"], "host_cancelled", "{waited}");
    assert_eq!(cancelled["request"]["pid"], pid);
    assert_eq!(
        cancelled["state"],
        serde_json::json!({"phase":"abandoned","outcome":"cancelled","cause":"host_cancelled",
            "next_action":format!("af task run {task} --state {}", state.display())})
    );
    let gone = Instant::now() + Duration::from_secs(15);
    while alive(pid) || alive(worker[1]) {
        assert!(
            Instant::now() < gone,
            "the run or its Worker survived the cancel"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let stdout = follower.stdout.take().unwrap();
    let followed = bounded_follower(follower, stdout, Duration::from_secs(60));
    leftovers
        .0
        .retain(|recorded| recorded.pid() != i32::try_from(follower_pid).unwrap());
    // The writer has stopped. Preserve every settled-state check while independent
    // readers share its fixed prefix rather than consuming the Task wall serially.
    let (shown, whole, rest, waited) = std::thread::scope(|scope| {
        let shown = scope.spawn(|| af(&repo, &state, &["task", "show", task]));
        let whole = scope.spawn(|| af(&repo, &state, &["task", "events", task]));
        let rest = scope.spawn(|| {
            af(
                &repo,
                &state,
                &["task", "events", task, "--after", &seen.to_string()],
            )
        });
        let waited = scope.spawn(|| af(&repo, &state, &["task", "wait", task]));
        (
            shown.join().unwrap(),
            whole.join().unwrap(),
            rest.join().unwrap(),
            waited.join().unwrap(),
        )
    });
    let captured_terminal: Value =
        serde_json::from_str(out(&whole).lines().last().unwrap()).unwrap();
    let captured_last = captured_terminal["last_sequence"].as_u64().unwrap();
    let (beyond, again) = std::thread::scope(|scope| {
        let beyond = scope.spawn(|| {
            af(
                &repo,
                &state,
                &[
                    "task",
                    "events",
                    task,
                    "--after",
                    &(captured_last + 1).to_string(),
                ],
            )
        });
        let again = scope.spawn(|| af(&repo, &state, &["task", "cancel", task]));
        (beyond.join().unwrap(), again.join().unwrap())
    });
    // Every canceled-state reader has finished before resuming. Validate their captured
    // output concurrently with the foreground run, keeping schema assertions off its
    // admission path. The scoped thread is joined even on a panic.
    let (resumed, last) = std::thread::scope(|scope| {
        std::fs::write(&resume, b"").unwrap();
        let resumed = scope.spawn(|| af(&repo, &state, &["task", "run", task]));
        let shown = expect(&shown, 0);
        assert!(
            shown.starts_with(&format!(
                "Task {task}: abandoned/cancelled/host_cancelled\n"
            )),
            "{shown}"
        );
        assert!(shown.contains("cancelled: run 1 by "), "{shown}");
        assert!(
            shown.ends_with(&format!(
                "next: af task run {task} --state {}\n",
                state.display()
            )),
            "{shown}"
        );
        // The follower saw the cancel: every event from 0, then the one terminal record.
        assert_eq!(followed.status.code(), Some(4), "{}", err(&followed));
        let lines = event_lines(&out(&followed), 0);
        let terminal = lines.last().unwrap();
        assert_eq!(terminal["record"], "terminal", "{}", out(&followed));
        assert_eq!(terminal["exit_code"], 4);
        assert_eq!(terminal["state"]["outcome"], "cancelled");
        assert_eq!(
            terminal["state"]["next_action"],
            format!("af task run {task} --state {}", state.display())
        );
        let followed_last = terminal["last_sequence"].as_u64().unwrap();
        assert_eq!(lines[lines.len() - 2]["sequence"], followed_last);
        // Read again from the start, the stream is the follower's, then what the stopped run
        // recorded after it, under the same state.
        assert_eq!(whole.status.code(), Some(4), "{}", err(&whole));
        let whole = event_lines(&out(&whole), 0);
        let whole_terminal = whole.last().unwrap();
        assert_eq!(whole_terminal["state"], terminal["state"]);
        assert_eq!(&whole[..lines.len() - 1], &lines[..lines.len() - 1]);
        let last = whole_terminal["last_sequence"].as_u64().unwrap();
        assert_eq!(last, captured_last);
        // Reconnecting with the last sequence it read, a follower gets only the rest.
        assert_eq!(rest.status.code(), Some(4), "{}", err(&rest));
        let rest_lines = event_lines(&out(&rest), seen + 1);
        assert_eq!(
            &rest_lines[..],
            &whole[usize::try_from(seen).unwrap() + 1..]
        );
        assert_eq!(beyond.status.code(), Some(1), "{}", err(&beyond));
        assert!(
            err(&beyond).contains(&format!("so --after {} names none of them", last + 1)),
            "{}",
            err(&beyond)
        );
        let refusal: Value = serde_json::from_slice(&beyond.stdout).unwrap();
        schemas::valid(&schemas::validator("error-v2.json"), &refusal);
        assert_eq!(again.status.code(), Some(1));
        assert!(err(&again).contains("is not running"), "{}", err(&again));
        assert_eq!(
            waited.status.code(),
            Some(4),
            "a cancelled Task waits as cancelled"
        );
        assert_eq!(notified.status.code(), Some(4), "{}", err(&notified));
        assert!(
            err(&notified).contains("warning: notifier unavailable"),
            "{}",
            err(&notified)
        );
        assert!(
            !err(&notified).contains('\u{7}'),
            "a pipe is not a terminal"
        );

        (resumed.join().unwrap(), last)
    });
    // The foreground run prints its progress on stderr and its state last.
    let stderr = err(&resumed);
    assert_eq!(
        resumed.status.code(),
        Some(0),
        "{}\n{stderr}",
        out(&resumed)
    );
    assert!(
        stderr.contains("af task run: implement started ("),
        "{stderr}"
    );
    assert!(
        stderr.contains("af task run: implement finished ("),
        "{stderr}"
    );
    assert!(stderr.contains("tokens so far)"), "{stderr}");
    assert!(stderr.contains("af task run: check finished ("), "{stderr}");
    // Every node that ran, the kernel's own included, has one start line before each of its
    // finished or failed lines.
    let progress: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("af task run: "))
        .collect();
    let mut open: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut ended = 0;
    for line in &progress {
        let Some((node, rest)) = line.split_once(' ') else {
            continue;
        };
        if rest.starts_with("started (") {
            assert!(open.insert(node), "{node} started twice:\n{stderr}");
        } else if rest.starts_with("finished (") || rest.starts_with("failed (") {
            assert!(open.remove(node), "{node} ended without a start:\n{stderr}");
            ended += 1;
        }
    }
    assert!(ended >= 3, "{stderr}");
    assert!(stderr.contains("af task run: check started ("), "{stderr}");
    assert_eq!(
        stderr.lines().last().unwrap(),
        format!(
            "Task {task}: finished/verified; next: af task deliver {task} --branch af/{task} \
             --worktree ../{task} --confirm {task} --state {}",
            state.display()
        )
    );
    let settled = document(
        &af(&repo, &state, &["task", "wait", task, "--json"]),
        0,
        Some("task-status-v3.json"),
    );
    assert_eq!(settled["state"]["outcome"], "verified");
    // The resumed run's events follow the cancelled stream's last sequence, under one terminal.
    let resumed_events = af(
        &repo,
        &state,
        &["task", "events", task, "--after", &last.to_string()],
    );
    assert_eq!(
        resumed_events.status.code(),
        Some(0),
        "{}",
        err(&resumed_events)
    );
    let lines = event_lines(&out(&resumed_events), last + 1);
    assert!(
        lines.iter().any(|line| line["change"] == "finished"),
        "{}",
        out(&resumed_events)
    );
    assert!(
        lines.iter().any(|line| line["detail"] == "settled"
            && line["result"] == "succeeded"
            && line["charged_tokens"].is_string()),
        "{}",
        out(&resumed_events)
    );
    let terminal = lines.last().unwrap();
    assert_eq!(terminal["record"], "terminal");
    assert_eq!(terminal["exit_code"], 0);
    assert_eq!(terminal["state"], settled["state"]);
    let notified = crate::common::af()
        .current_dir(&repo)
        .args(["task", "wait", task, "--notify", "--bell", "--state"])
        .arg(&state)
        .env("PATH", "/a-notifier-that-does-not-exist")
        .output()
        .unwrap();
    assert_eq!(notified.status.code(), Some(0), "{}", err(&notified));
    assert!(
        err(&notified).contains("warning: notifier unavailable"),
        "{}",
        err(&notified)
    );
    assert!(
        !err(&notified).contains('\u{7}'),
        "a pipe is not a terminal"
    );
    assert_eq!(
        settled["run"]["run"], 2,
        "the resumed run is run 2: {settled:#}"
    );
    leftovers.0.clear();
}

/// Issue #433: a planned Task whose run was starting when `af task events` first polled, and
/// whose process ended before it took the Task, is refused at the poll that finds no run
/// starting, as at a first poll (ADR-0250): exit 1, one `af/error@2` line and no terminal record.
/// The base tree refused only at the first poll, so this follower printed a terminal record of
/// the planned state and exited 0. The run here is a record of this host, written as `af task
/// run` writes it before its lease, for a process the test holds: the follower's first line
/// proves its first poll saw the run starting, and the process is ended and reaped before the
/// next poll reads the record again.
#[test]
fn a_planned_task_whose_starting_run_died_is_refused_at_a_later_poll() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(root.path(), "pagination");
    let task = task_interrupt::TASK;
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    // A process that lives until the test ends it, or until its stdin closes when the test
    // fails first.
    let mut run = Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    std::fs::create_dir_all(state.join("runs")).unwrap();
    std::fs::write(
        state.join(format!("runs/{task}-1.json")),
        serde_json::to_vec(&serde_json::json!({
            "schema": "af/task-run-process@1",
            "task_id": task,
            "run": 1,
            "pid": run.id(),
            "host": af_process::host::host_name().unwrap_or_else(|| "unknown".into()),
            "writer": "cli-starting",
            "started_unix_ms": u64::try_from(started_unix_ms).unwrap(),
            "detached": false,
            "log": null,
        }))
        .unwrap(),
    )
    .unwrap();
    let mut follower = crate::common::af()
        .current_dir(&repo)
        .args(["task", "events", task, "--state"])
        .arg(&state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(follower.stdout.take().unwrap());
    let mut first = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut first).unwrap();
    let first: Value = serde_json::from_str(&first)
        .unwrap_or_else(|_| panic!("not one line at the first poll: {first:?}"));
    assert_eq!(first["schema"], "af/task-event@6", "{first}");
    assert_eq!(first["record"], "event", "{first}");
    run.kill().unwrap();
    run.wait().unwrap();
    let followed = bounded_follower(follower, stdout, Duration::from_secs(60));
    assert_eq!(
        followed.status.code(),
        Some(1),
        "{}\n{}",
        out(&followed),
        err(&followed)
    );
    assert!(
        err(&followed).contains("is planned and no run of it is in progress"),
        "{}",
        err(&followed)
    );
    let lines: Vec<Value> = out(&followed)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("not one line: {line}")))
        .collect();
    let errors: Vec<&Value> = lines
        .iter()
        .filter(|line| line["schema"] == "af/error@2")
        .collect();
    assert_eq!(errors.len(), 1, "{}", out(&followed));
    schemas::valid(&schemas::validator("error-v2.json"), errors[0]);
    assert!(
        lines
            .iter()
            .all(|line| line["schema"] == "af/error@2" || line["record"] == "event"),
        "no terminal record:\n{}",
        out(&followed)
    );
}

/// An unchanged SQLite prefix must not hide an in-place CAS mutation from a running waiter.
/// The first diagnostic is the handoff: the waiter has fully opened the Task before mutation.
#[test]
fn an_unchanged_wait_rechecks_artifact_bytes_before_its_next_observation() {
    use std::io::{BufRead, Read, Seek, Write};
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(root.path(), "pagination");
    let task = task_interrupt::TASK;
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let mut store = EventStore::open(state.join("events.sqlite")).unwrap();
    let lease = store
        .take_task_lease(&cas, task, "wait-integrity", 60_000)
        .unwrap();
    let projection = store.task_projection(&cas, task).unwrap().unwrap();
    let sequence = projection.next_sequence;
    let waiter = crate::common::af()
        .current_dir(&repo)
        .args(["task", "wait", task, "--json", "--state"])
        .arg(&state)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut waiter = task_interrupt::ChildGuard(Some(waiter));
    let mut diagnostic = std::io::BufReader::new(waiter.0.as_mut().unwrap().stderr.take().unwrap());
    let mut first = String::new();
    diagnostic.read_line(&mut first).unwrap();
    assert!(first.contains("is running; waiting"), "{first}");
    let hex = projection.revision_id.strip_prefix("sha256:").unwrap();
    let path = state.join("cas/objects").join(&hex[..2]).join(&hex[2..]);
    let mut object = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let old_times = object.metadata().unwrap();
    let mut byte = [0];
    object.read_exact(&mut byte).unwrap();
    object.rewind().unwrap();
    object.write_all(&[byte[0] ^ 1]).unwrap();
    object
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(old_times.accessed().unwrap())
                .set_modified(old_times.modified().unwrap()),
        )
        .unwrap();
    // No event, lease or metadata timestamp signals the change.
    assert_eq!(
        store
            .len(&af_store::store::task::task_run_id(task).unwrap())
            .unwrap(),
        sequence
    );
    let output = waiter.0.take().unwrap().wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let mut rest = String::new();
    diagnostic.read_to_string(&mut rest).unwrap();
    assert!(
        rest.contains("CAS object") || rest.contains("cas object"),
        "{rest}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("af/error@2"));
    // The writer capability remains untouched; restore its bytes before releasing it.
    object.rewind().unwrap();
    object.write_all(&byte).unwrap();
    store.release_task_lease(&cas, &lease).unwrap();
}

/// Stop the source-built waiter inside a real dependent read, finish its Task through the
/// ordinary CLI on another connection, then let the expired wait make its return decision.
/// The numbered view barriers also force a reconstruction before completing the refreshed view.
fn completion_inside_wait_observation(point: &str, refreshed: bool, initially_running: bool) {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_gc::fixture(root.path());
    task_gc::start(&repo, &state, "gc-older.json");
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-newer.json"]),
        0,
    );
    let task = "gc-newer";
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let mut store = EventStore::open(state.join("events.sqlite")).unwrap();
    let plan_id = store
        .task_projection(&cas, task)
        .unwrap()
        .unwrap()
        .plan_id
        .unwrap();
    let mut lease = initially_running.then(|| {
        store
            .take_task_lease(&cas, task, "observation-fixture", 60_000)
            .unwrap()
    });
    let barriers = root.path().join("observation-barriers");
    let final_barrier = barriers.join(point);
    std::fs::create_dir_all(&final_barrier).unwrap();
    if refreshed {
        std::fs::create_dir_all(barriers.join("view-1")).unwrap();
    }
    let waiter = crate::common::af()
        .current_dir(&repo)
        .args(["task", "wait", task, "--timeout", "1", "--json", "--state"])
        .arg(&state)
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut waiter = task_interrupt::ChildGuard(Some(waiter));
    let mut await_read = |barrier: &Path| {
        let until = Instant::now() + Duration::from_secs(60);
        while !barrier.join("ready").exists() {
            if waiter.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = waiter.0.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "waiter exited before {}: {}\n{}",
                    barrier.display(),
                    out(&output),
                    err(&output)
                );
            }
            assert!(Instant::now() < until, "no read at {}", barrier.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if refreshed {
        let first = barriers.join("view-1");
        await_read(&first);
        store
            .release_task_lease(&cas, lease.as_ref().unwrap())
            .unwrap();
        lease = Some(
            store
                .take_task_lease(&cas, task, "refreshed-fixture", 60_000)
                .unwrap(),
        );
        std::fs::write(first.join("proceed"), []).unwrap();
    }
    await_read(&final_barrier);
    if point.starts_with("view-") {
        // The CLI's minimum timeout is one second. The waiter started its timer before
        // announcing this read; keep it inside construction until that timeout has expired.
        // The barrier, rather than this elapsed-time wait, places completion inside the read.
        std::thread::sleep(Duration::from_secs(1));
    }
    if let Some(lease) = &lease {
        store.release_task_lease(&cas, lease).unwrap();
    }
    // No synthetic result or authority stub: the normal fixture Workers, check and acceptance
    // finish while the waiter is still inside view construction or the indexed history read.
    expect(
        &af(
            &repo,
            &state,
            &["task", "run", task, "--confirm-plan", &plan_id],
        ),
        0,
    );
    std::fs::write(final_barrier.join("proceed"), []).unwrap();
    let output = waiter.0.take().unwrap().wait_with_output().unwrap();
    let waited = document(&output, 0, Some("task-status-v3.json"));
    assert_eq!(waited["state"]["phase"], "finished", "{waited}");
    assert!(
        !err(&output).contains("still runs after"),
        "{}",
        err(&output)
    );
    let current = document(
        &af(&repo, &state, &["task", "status", task, "--json"]),
        0,
        Some("task-status-v3.json"),
    );
    assert_eq!(
        waited, current,
        "the exit and complete document must share one observation"
    );
    assert!(waited["last_gate"].as_str().is_some(), "{waited}");
}

#[test]
fn an_expired_wait_observes_completion_during_its_initial_view() {
    completion_inside_wait_observation("view-1", false, true);
}

#[test]
fn an_expired_wait_observes_completion_during_its_refreshed_view() {
    completion_inside_wait_observation("view-2", true, true);
}

#[test]
fn an_expired_wait_observes_completion_during_final_gate_history_read() {
    completion_inside_wait_observation("gate-history-1", false, true);
}

#[test]
fn a_settled_wait_rechecks_completion_during_final_gate_history_read() {
    completion_inside_wait_observation("gate-history-1", false, false);
}

/// A real history writer commits after the indexed cursor has established its snapshot.
/// Neither an absent bound nor an older, nonwinning bound causes this writer to be replayed
/// in the stale document. Only the discovery observation can detect its new winning check.
fn winning_history_inside_wait_discovery(previously_matching: bool) {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_gc::fixture(root.path());
    let ready = root.path().join("evaluator-ready");
    let proceed = root.path().join("evaluator-proceed");
    std::fs::write(&proceed, []).unwrap();
    let package = repo.join(".af/task-packages/fixture");
    let evaluator = package.join("evaluator/worker.py");
    let original = std::fs::read_to_string(&evaluator).unwrap();
    let marker = "request=json.load(sys.stdin)\n";
    assert_eq!(original.matches(marker).count(), 1);
    let hold = format!(
        "{marker}import os,pathlib,time\nready=pathlib.Path({ready:?})\nproceed=pathlib.Path({proceed:?})\nif not proceed.exists():\n    parent=os.getppid()\n    ready.touch()\n    while not proceed.exists():\n        if os.getppid()!=parent:\n            sys.exit(1)\n        time.sleep(0.01)\n",
        ready = ready.to_str().unwrap(),
        proceed = proceed.to_str().unwrap(),
    );
    std::fs::write(&evaluator, original.replacen(marker, &hold, 1)).unwrap();
    let mut pipeline: toml::Value =
        toml::from_str(&std::fs::read_to_string(package.join("plain/pipeline.toml")).unwrap())
            .unwrap();
    pipeline["name"] = "fixture/history".into();
    // Four ordinary Attempts (implement, two checks, evaluate) and one intentional
    // evaluator cancellation/recovery. Existing Worker/check deadlines stay unchanged.
    pipeline["max_attempts"] = 5.into();
    let nodes = pipeline["nodes"].as_array_mut().unwrap();
    let mut check = nodes
        .iter()
        .find(|node| node["id"].as_str() == Some("check"))
        .unwrap()
        .clone();
    check["id"] = "check-new".into();
    check["operator"]["checks"] =
        toml::Value::Array(vec!["pagination".into(), "zz-history-new".into()]);
    // Use the first verified Snapshot as a dependency: the evaluator must settle before
    // the second check starts. Keep the fixture's existing conditional evaluation intact.
    check["inputs"]["source"]["node"] = "accept".into();
    check["inputs"]["source"]["port"] = "snapshot".into();
    let mut accept = nodes
        .iter()
        .find(|node| node["id"].as_str() == Some("accept"))
        .unwrap()
        .clone();
    accept["id"] = "accept-new".into();
    accept["inputs"]["checks"]["node"] = "check-new".into();
    nodes.push(check);
    nodes.push(accept);
    for port in ["snapshot", "verification"] {
        pipeline["outputs"][port]["node"] = "accept-new".into();
    }
    pipeline["coverage"]["verified"]["node"] = "accept-new".into();
    std::fs::create_dir(package.join("history")).unwrap();
    std::fs::write(
        package.join("history/pipeline.toml"),
        toml::to_string(&pipeline).unwrap(),
    )
    .unwrap();
    let catalog_path = repo.join(".af/task-catalog.toml");
    let mut catalog: toml::Value =
        toml::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    let mut pin = catalog["packages"]["fixture/plain"].clone();
    pin["path"] = ".af/task-packages/fixture/history".into();
    catalog["packages"]
        .as_table_mut()
        .unwrap()
        .insert("fixture/history".into(), pin);
    std::fs::write(catalog_path, toml::to_string(&catalog).unwrap()).unwrap();
    let policy_path = repo.join(".af/code-policy.toml");
    let mut policy: toml::Value =
        toml::from_str(&std::fs::read_to_string(&policy_path).unwrap()).unwrap();
    let mut check = policy["checks"]["pagination"].clone();
    check["name"] = "zz-history-new".into();
    // The original mandatory pagination check remains in both verification receipts. This
    // extra named measurement distinguishes the new winner from the plain Task's history.
    check["required"] = false.into();
    policy["checks"]
        .as_table_mut()
        .unwrap()
        .insert("zz-history-new".into(), check);
    std::fs::write(policy_path, toml::to_string(&policy).unwrap()).unwrap();
    let task = "gc-newer";
    let mut file: Value =
        serde_json::from_slice(&std::fs::read(repo.join("gc-newer.json")).unwrap()).unwrap();
    file["pipeline"]["name"] = "fixture/history".into();
    file["limits"]["max_attempts"] = 5.into();
    file["limits"]["verification"]["attempts"] = 4.into();
    file["limits"]["verification"]["wall_ms"] = 20000.into();
    std::fs::write(
        repo.join("gc-newer.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    file["task_id"] = "history-race".into();
    std::fs::write(
        repo.join("history-race.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    pin_and_commit(&repo, "history discovery race fixture");

    expect(
        &af(
            &repo,
            &state,
            &["task", "plan", "--file", "history-race.json"],
        ),
        0,
    );
    let cas = crate::common::open_existing_task_cas(state.join("cas")).unwrap();
    let mut store = EventStore::open(state.join("events.sqlite")).unwrap();
    let history_plan = store
        .task_projection(&cas, "history-race")
        .unwrap()
        .unwrap()
        .plan_id
        .unwrap();
    if previously_matching {
        std::fs::remove_file(&proceed).unwrap();
        let writer = crate::common::af()
            .current_dir(&repo)
            .args([
                "task",
                "run",
                "history-race",
                "--confirm-plan",
                &history_plan,
                "--state",
            ])
            .arg(&state)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = task_interrupt::ChildGuard(Some(writer));
        await_observation_read(&mut writer, &ready);
        expect(&af(&repo, &state, &["task", "cancel", "history-race"]), 0);
        let cancelled = writer.0.take().unwrap().wait_with_output().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(cancelled.status.signal(), Some(nix::libc::SIGTERM));
        assert!(err(&cancelled).contains("interrupted by SIGTERM"));
        std::fs::write(&proceed, []).unwrap();
    }
    task_gc::start(&repo, &state, "gc-older.json");
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "gc-newer.json"]),
        0,
    );
    let lease = store
        .take_task_lease(&cas, task, "history-observer", 60_000)
        .unwrap();
    let before = store
        .task_projection(&cas, task)
        .unwrap()
        .unwrap()
        .next_sequence;
    let baseline = document(
        &af(&repo, &state, &["task", "status", task, "--json"]),
        0,
        None,
    );
    assert!(
        baseline["last_gate"]
            .as_str()
            .unwrap()
            .starts_with("pagination:"),
        "{baseline}"
    );
    let barriers = root.path().join("history-barriers");
    let barrier = barriers.join("gate-history-1");
    std::fs::create_dir_all(&barrier).unwrap();
    let waiter = crate::common::af()
        .current_dir(&repo)
        .args(["task", "wait", task, "--timeout", "1", "--json", "--state"])
        .arg(&state)
        .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut waiter = task_interrupt::ChildGuard(Some(waiter));
    await_observation_read(&mut waiter, &barrier.join("ready"));
    // This is a new, normally executed check on another Task, not a CAS rewrite or a lease
    // change on the waited Task. The discovery cursor is still live at the artifact barrier.
    expect(
        &af(
            &repo,
            &state,
            &[
                "task",
                "run",
                "history-race",
                "--confirm-plan",
                &history_plan,
            ],
        ),
        0,
    );
    assert_eq!(
        store
            .task_projection(&cas, task)
            .unwrap()
            .unwrap()
            .next_sequence,
        before
    );
    std::fs::write(barrier.join("proceed"), []).unwrap();
    let output = waiter.0.take().unwrap().wait_with_output().unwrap();
    let waited = document(&output, 124, Some("task-status-v3.json"));
    assert_eq!(
        waited["state"], baseline["state"],
        "the waited Task stays running"
    );
    assert!(
        waited["last_gate"]
            .as_str()
            .unwrap()
            .starts_with("zz-history-new:"),
        "{waited}"
    );
    let fresh = document(
        &af(&repo, &state, &["task", "status", task, "--json"]),
        0,
        None,
    );
    // This manually held planned Task has no execution clock; even elapsed_ms stays fixed.
    assert!(waited["elapsed_ms"].is_null());
    assert_eq!(
        waited, fresh,
        "the complete returned document observes the winning history"
    );
    assert_eq!(
        store
            .task_projection(&cas, task)
            .unwrap()
            .unwrap()
            .next_sequence,
        before
    );
    store.release_task_lease(&cas, &lease).unwrap();
}

fn await_observation_read(child: &mut task_interrupt::ChildGuard, ready: &Path) {
    let until = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            panic!(
                "no read at {}: {}\n{}",
                ready.display(),
                out(&output),
                err(&output)
            );
        }
        assert!(Instant::now() < until, "no read at {}", ready.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_expired_wait_rechecks_a_previously_nonwinning_history_task_during_discovery() {
    winning_history_inside_wait_discovery(true);
}

#[test]
fn an_expired_wait_rechecks_a_newly_qualifying_history_task_during_discovery() {
    winning_history_inside_wait_discovery(false);
}

/// A detached run that is neither holding the Task nor admitted when the window passes is not
/// claimed to run: `--detach` exits 4 with `admitted: false` and `af task status ID` next, and
/// the run, held back here as a loaded machine can, still starts and finishes afterwards.
#[test]
fn a_detached_run_not_admitted_in_time_is_not_claimed_to_run() {
    let root = tempfile::tempdir().unwrap();
    let (repo, state) = task_cli::fixture_named(root.path(), "pagination");
    let task = task_interrupt::TASK;
    expect(
        &af(&repo, &state, &["task", "plan", "--file", "ticket.json"]),
        0,
    );
    let detached = crate::common::af()
        .current_dir(&repo)
        .args([
            "task",
            "run",
            task,
            "--execute",
            "--detach",
            "--json",
            "--state",
        ])
        .arg(&state)
        .env("AF_TEST_DETACH_ADMISSION_MS", "200")
        .env("AF_TEST_DETACHED_START_DELAY_MS", "3000")
        .output()
        .unwrap();
    let value = document(&detached, 4, Some("task-detached-v4.json"));
    let pid = u32::try_from(value["pid"].as_u64().unwrap()).unwrap();
    let _leftovers = leftovers(&[pid]);
    assert_eq!(value["admitted"], false, "{value:#}");
    assert_eq!(value["next_action"], format!("af task status {task}"));
    assert_ne!(value["state"]["phase"], "running", "{value:#}");
    let said = err(&detached);
    assert!(said.contains(&format!("`af task status {task}`")), "{said}");
    for line in said.lines() {
        assert!(line.chars().count() <= 100, "{line}");
    }
    // The run goes on: once it starts it takes the Task and finishes it.
    let waited = af(&repo, &state, &["task", "wait", task, "--timeout", "600"]);
    assert_eq!(waited.status.code(), Some(0), "{}", err(&waited));
}

#[cfg(target_os = "linux")]
struct WakeFairFixture {
    _root: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    calls: PathBuf,
    installation_dir: PathBuf,
    grants: Vec<PathBuf>,
    _listeners: Vec<std::os::unix::net::UnixListener>,
}
#[cfg(target_os = "linux")]
impl WakeFairFixture {
    fn new(host: &str) -> Self {
        Self::with_endpoint(host, |path| {
            std::os::unix::net::UnixListener::bind(path).unwrap()
        })
    }
    fn with_endpoint(host: &str, bind: impl Fn(&Path) -> std::os::unix::net::UnixListener) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (repo, state) = task_gc::fixture(root.path());
        let owner = root.path().join("wake-owner");
        std::fs::create_dir(&owner).unwrap();
        std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = owner.canonicalize().unwrap();
        let calls = owner.join("calls");
        let installation_dir = owner.join("installation");
        std::fs::create_dir(&installation_dir).unwrap();
        std::fs::set_permissions(&installation_dir, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let binary = installation_dir.join("host-recording-standin");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut f = Self {
            _root: root,
            repo,
            state,
            calls,
            installation_dir,
            grants: vec![],
            _listeners: vec![],
        };
        for task in ["gc-older", "gc-newer"] {
            expect(
                &af(
                    &f.repo,
                    &f.state,
                    &["task", "plan", "--file", &format!("{task}.json")],
                ),
                0,
            );
            let grant = owner.join(format!("{task}.grant"));
            let session = format!(
                "{task}-{}",
                f._root
                    .path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .trim_start_matches('.')
            );
            let mut args = vec![
                "grant",
                task,
                "--host",
                host,
                "--session",
                &session,
                "--executable",
                binary.to_str().unwrap(),
                "--grant-file",
                grant.to_str().unwrap(),
            ];
            let endpoint;
            if host == "codex" {
                endpoint = owner.join(format!("{task}.sock"));
                f._listeners.push(bind(&endpoint));
                std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o777))
                    .unwrap();
                args.extend(["--socket", endpoint.to_str().unwrap()]);
            } else {
                assert_eq!(host, "pi");
                endpoint = owner.join(format!("{task}.ts"));
                std::fs::write(
                    &endpoint,
                    std::fs::read(workspace().join("scripts/task-wake-extension.ts")).unwrap(),
                )
                .unwrap();
                std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))
                    .unwrap();
                args.extend(["--extension", endpoint.to_str().unwrap()]);
            }
            document(&f.wake(&args), 0, None);
            document(
                &f.wake(&["register", task, "--route", grant.to_str().unwrap()]),
                0,
                None,
            );
            f.grants.push(grant);
        }
        f
    }
    fn wake(&self, args: &[&str]) -> Output {
        crate::common::af()
            .current_dir(&self.repo)
            .args(["task", "wake", "--state"])
            .arg(&self.state)
            .args(args)
            .output()
            .unwrap()
    }
    fn status(&self) -> Value {
        document(
            &self.wake(&["inspect"]),
            0,
            Some("task-wake-status-v2.json"),
        )
    }
    fn drain_one(&self) {
        let result = document(&self.wake(&["drain", "--max-batches", "1"]), 0, None);
        assert_eq!(result["pages"], 1);
        assert_eq!(result["native_batches"], 1);
        assert!(result["deliveries"].as_u64().unwrap() <= 1);
    }
    fn finish(&self, task: &str) {
        expect(
            &af(&self.repo, &self.state, &["task", "run", task, "--execute"]),
            0,
        );
    }
    fn registration_for_route(&self, id: &str) -> Value {
        self.status()["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["registration"]["subscription"]["recipient_ref"] == id)
            .unwrap()
            .clone()
    }
    fn fill_inbox(&self) {
        // Public journal/receiver paths isolate native traversal from extraction scheduling.
        let store = EventStore::open(self.state.join("events.sqlite")).unwrap();
        let cas = crate::common::open_existing_task_cas(self.state.join("cas")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        for r in store.wake_registrations().unwrap() {
            assert!(
                af_runtime::wake::journal::reconcile(
                    &store,
                    &cas,
                    &r.subscription.subscription_id,
                    now
                )
                .unwrap()
            );
            for envelope in store
                .inspect_wake(&r.subscription.subscription_id)
                .unwrap()
                .envelopes
            {
                let claim = store.claim_wake(&envelope, now).unwrap().unwrap();
                store.accept_wake(&claim, now).unwrap();
            }
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_one_batch_extraction_passes_caught_up_subscription_across_processes() {
    let f = WakeFairFixture::new("pi");
    let status = f.status();
    let subscriptions = status["subscriptions"].as_array().unwrap();
    let first = subscriptions[0]["registration"]["subscription"]["subscription_id"]
        .as_str()
        .unwrap();
    let later = subscriptions[1]["registration"]["subscription"]["task"]["task_id"]
        .as_str()
        .unwrap();
    f.drain_one();
    let status = f.status();
    let first_journal = status["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["registration"]["subscription"]["subscription_id"] == first)
        .unwrap();
    assert!(first_journal["extracted_through"].is_u64());
    assert!(first_journal["envelopes"].as_array().unwrap().is_empty());
    f.finish(later);
    // Every invocation is a fresh CLI process; the first subscription remains caught up.
    f.drain_one();
    let status = f.status();
    let journal = status["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["registration"]["subscription"]["task"]["task_id"] == later)
        .unwrap();
    assert_eq!(journal["envelopes"].as_array().unwrap().len(), 1);
    assert_eq!(journal["envelopes"][0]["observation"]["kind"], "completed");
    let retained = journal["envelopes"].clone();
    f.drain_one();
    f.drain_one();
    let status = f.status();
    assert_eq!(
        status["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["registration"]["subscription"]["task"]["task_id"] == later)
            .unwrap()["envelopes"],
        retained
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_one_batch_native_passes_empty_route_and_keeps_uncertainty_fence() {
    let f = WakeFairFixture::new("codex");
    let mut routes = f.status()["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| {
            j["registration"]["subscription"]["recipient_ref"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    routes.sort();
    let later = f.registration_for_route(&routes[1]);
    f.finish(
        later["registration"]["subscription"]["task"]["task_id"]
            .as_str()
            .unwrap(),
    );
    f.fill_inbox();
    f.drain_one();
    assert!(!f.calls.exists(), "first native route has an empty inbox");
    f.drain_one();
    let calls = std::fs::read_to_string(&f.calls).unwrap();
    assert_eq!(calls.lines().filter(|s| *s == "queue").count(), 1);
    f.drain_one();
    f.drain_one();
    assert_eq!(
        std::fs::read_to_string(&f.calls).unwrap(),
        calls,
        "uncertain admission is never resent"
    );
    assert_eq!(
        f.status()["uncertain_session_fences"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_one_batch_native_removal_and_replacement_remain_bounded() {
    for removal in ["revoked", "removed", "substituted"] {
        let f = WakeFairFixture::new("codex");
        let mut routes = f.status()["subscriptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| {
                j["registration"]["subscription"]["recipient_ref"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        routes.sort();
        let first = f.registration_for_route(&routes[0]);
        let later = f.registration_for_route(&routes[1]);
        f.finish(
            later["registration"]["subscription"]["task"]["task_id"]
                .as_str()
                .unwrap(),
        );
        f.fill_inbox();
        let first_task = first["registration"]["subscription"]["task"]["task_id"]
            .as_str()
            .unwrap();
        if removal == "revoked" {
            let grant = f
                .grants
                .iter()
                .find(|p| p.file_name().unwrap() == format!("{first_task}.grant").as_str())
                .unwrap();
            expect(&f.wake(&["revoke", "--route", grant.to_str().unwrap()]), 0);
        } else {
            // Deterministic persisted removal/substitution fault; do not sleep or relax grant validation.
            let sql = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
            if removal == "removed" {
                sql.execute("DELETE FROM wake_routes_v1 WHERE id=?1", [&routes[0]])
                    .unwrap();
            } else {
                let text: String = sql
                    .query_row(
                        "SELECT route FROM wake_routes_v1 WHERE id=?1",
                        [&routes[0]],
                        |r| r.get(0),
                    )
                    .unwrap();
                let mut route: af_contracts::task::wake::delivery::WakeRouteV1 =
                    serde_json::from_str(&text).unwrap();
                route.session = "replacement-session".into();
                sql.execute(
                    "UPDATE wake_routes_v1 SET route=?1 WHERE id=?2",
                    rusqlite::params![serde_json::to_string(&route).unwrap(), &routes[0]],
                )
                .unwrap();
                assert!(
                    EventStore::open(f.state.join("events.sqlite"))
                        .unwrap()
                        .wake_route(&routes[0], 2)
                        .is_err()
                );
            }
        }
        f.drain_one();
        assert!(
            !f.calls.exists(),
            "unavailable first route cannot send: {removal}"
        );
        f.drain_one();
        let calls = std::fs::read_to_string(&f.calls).unwrap();
        assert_eq!(
            calls.lines().filter(|s| *s == "queue").count(),
            1,
            "later route progresses: {removal}"
        );
    }
}

#[cfg(target_os = "linux")]
fn wake_non_listening_endpoint(path: &Path) -> std::os::unix::net::UnixListener {
    let socket = rustix::net::socket(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        None,
    )
    .unwrap();
    rustix::net::bind(&socket, &rustix::net::SocketAddrUnix::new(path).unwrap()).unwrap();
    // Retain the same fd, path and inode when enabling the recording listener later.
    socket.into()
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_native_preflight_backoff_and_exhaustion_prevent_endpoint_contact() {
    use af_contracts::task::wake::delivery::{
        WakeDeliveryReasonV1, WakeDeliveryStateV1, WakeDeliveryV1,
    };
    for exhaust in [false, true] {
        let f = WakeFairFixture::with_endpoint("codex", wake_non_listening_endpoint);
        f.finish("gc-older");
        f.fill_inbox();
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        let mut expected_attempts = 2;
        loop {
            document(&f.wake(&["drain"]), 0, None);
            let mut record = store.wake_deliveries().unwrap().pop().unwrap();
            assert_eq!(record.attempts, expected_attempts);
            assert_eq!(
                record.receipts.len(),
                1,
                "failed connect is pre-admission only"
            );
            assert!(record.next_attempt_unix_ms > record.receipts[0].observed_unix_ms);
            if !exhaust || expected_attempts == 8 {
                assert_eq!(
                    record.state,
                    if exhaust {
                        WakeDeliveryStateV1::Blocked
                    } else {
                        WakeDeliveryStateV1::InboxAccepted
                    }
                );
                assert_eq!(
                    record.reason,
                    Some(if exhaust {
                        WakeDeliveryReasonV1::NativePreflightExhausted
                    } else {
                        WakeDeliveryReasonV1::NativePreflightUnavailable
                    })
                );
                if !exhaust {
                    // Pin a not-due deadline to this subscription's existing finite expiry
                    // so CLI startup speed cannot decide the endpoint assertion. The Store
                    // regressions exercise exact generated deadlines with an explicit clock.
                    record.next_attempt_unix_ms = record.envelope.expires_unix_ms;
                    let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
                    db.execute(
                        "UPDATE wake_delivery_v1 SET record=?1 WHERE id=?2",
                        rusqlite::params![
                            serde_json::to_string(&record).unwrap(),
                            record.envelope.delivery_id
                        ],
                    )
                    .unwrap();
                }
                break;
            }
            // Deterministic clock seam: advance just the persisted due deadline, preserving
            // attempts, packet, receipts and fences. No sleep or retry resets the allowance.
            let mut due: WakeDeliveryV1 = record;
            due.next_attempt_unix_ms = 0;
            let db = rusqlite::Connection::open(f.state.join("events.sqlite")).unwrap();
            db.execute(
                "UPDATE wake_delivery_v1 SET record=?1 WHERE id=?2",
                rusqlite::params![
                    serde_json::to_string(&due).unwrap(),
                    due.envelope.delivery_id
                ],
            )
            .unwrap();
            expected_attempts += 1;
        }
        // Make the endpoint available without replacing its pinned inode. Any forbidden
        // preflight connection will now be observable in this kernel listener's backlog.
        let listener = &f._listeners[0];
        rustix::net::listen(listener, 16).unwrap();
        listener.set_nonblocking(true).unwrap();
        let before = serde_json::to_value(store.wake_deliveries().unwrap()).unwrap();
        for _ in 0..3 {
            document(&f.wake(&["drain"]), 0, None);
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "backoff/exhaustion must be checked before endpoint contact, even after restart"
            );
        }
        assert_eq!(
            serde_json::to_value(store.wake_deliveries().unwrap()).unwrap(),
            before
        );
        assert_eq!(store.wake_uncertainty().unwrap(), serde_json::json!([]));
        assert!(!f.calls.exists(), "no native submission occurred");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_competing_native_preflight_reserves_before_endpoint_and_fences_restart() {
    for disposition in ["native", "revoked", "closed", "ancestry"] {
        let f = WakeFairFixture::new("codex");
        f.finish("gc-older");
        f.fill_inbox();
        let barriers = f._root.path().join("preflight-barriers");
        let point = barriers.join("wake-native-preflight-1");
        std::fs::create_dir_all(&point).unwrap();
        let driver = crate::common::af()
            .current_dir(&f.repo)
            .args(["task", "wake", "--state"])
            .arg(&f.state)
            .args(["drain"])
            .env("AF_TEST_WAIT_OBSERVATION_BARRIER", &barriers)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut driver = task_interrupt::ChildGuard(Some(driver));
        await_observation_read(&mut driver, &point.join("ready"));
        let listener = &f._listeners[0];
        listener.set_nonblocking(true).unwrap();
        let store = EventStore::open(f.state.join("events.sqlite")).unwrap();
        let reserved = store.wake_deliveries().unwrap().pop().unwrap();
        assert_eq!(reserved.attempts, 2);
        assert!(reserved.claim_until_unix_ms > 0);
        document(&f.wake(&["drain"]), 0, None);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "competing driver has no preflight authority while reservation is live"
        );
        if disposition == "ancestry" {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&f.installation_dir, std::fs::Permissions::from_mode(0o777))
                .unwrap();
        } else if disposition == "revoked" {
            expect(
                &f.wake(&["revoke", "--route", f.grants[0].to_str().unwrap()]),
                0,
            );
        } else if disposition == "closed" {
            store
                .maintain_wakes(reserved.envelope.expires_unix_ms)
                .unwrap();
        }
        std::fs::write(point.join("proceed"), []).unwrap();
        expect(&driver.0.take().unwrap().wait_with_output().unwrap(), 0);
        if disposition != "native" {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "revocation/closure during preparation must prevent endpoint contact"
            );
            assert!(!f.calls.exists());
            assert_eq!(store.wake_uncertainty().unwrap(), serde_json::json!([]));
            continue;
        }
        let _authenticated_connection = listener.accept().unwrap();
        assert_eq!(
            std::fs::read_to_string(&f.calls)
                .unwrap()
                .lines()
                .filter(|s| *s == "queue")
                .count(),
            1
        );
        for _ in 0..2 {
            document(&f.wake(&["drain"]), 0, None);
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "uncertain original-session admission fences endpoint contact as well as native submission"
            );
        }
        assert_eq!(
            store.wake_uncertainty().unwrap().as_array().unwrap().len(),
            1
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_optional_account_capability_preserves_ordinary_tasks_and_lookup_errors() {
    let f = WakePiFixture::new();
    let resolver = crate::common::account_resolver(&f.owner);
    for (mode, home) in [("absent", "/unused"), ("home", "/"), ("home", "relative")] {
        let run = |args: &[&str]| {
            crate::common::af()
                .current_dir(&f.repo)
                .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
                .env("LD_PRELOAD", &resolver)
                .env("WAKE_FIXTURE_ACCOUNT_MODE", mode)
                .env("WAKE_FIXTURE_ACCOUNT_HOME", home)
                .args(args)
                .arg("--state")
                .arg(&f.state)
                .output()
                .unwrap()
        };
        // A genuine ordinary plan and token-free run, using private HOME/XDG and Store.
        expect(&run(&["task", "plan", "--file", "gc-older.json"]), 0);
        expect(&run(&["task", "run", "gc-older", "--execute"]), 0);
        let storage = crate::common::af()
            .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
            .env("LD_PRELOAD", &resolver)
            .env("WAKE_FIXTURE_ACCOUNT_MODE", mode)
            .env("WAKE_FIXTURE_ACCOUNT_HOME", home)
            .args(["storage", "--json"])
            .output()
            .unwrap();
        expect(&storage, 0);
        let refused = f
            .grant(&f.state, &f.owner.join("unavailable.json"))
            .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
            .env("LD_PRELOAD", &resolver)
            .env("WAKE_FIXTURE_ACCOUNT_MODE", mode)
            .env("WAKE_FIXTURE_ACCOUNT_HOME", home)
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{}", out(&refused));
        assert!(
            err(&refused).contains("Wake unavailable"),
            "{}",
            err(&refused)
        );
        assert!(!f.owner.join("unavailable.json").exists());
    }
    let error = crate::common::af()
        .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
        .env("LD_PRELOAD", resolver)
        .env("WAKE_FIXTURE_ACCOUNT_MODE", "io_error")
        .args(["storage", "--json"])
        .output()
        .unwrap();
    assert!(!error.status.success());
    assert!(
        err(&error).contains("Reading wake OS account"),
        "{}",
        err(&error)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_account_identity_mismatch_retains_diagnostic() {
    let f = WakePiFixture::new();
    let output = crate::common::af()
        .env_remove("AF_TEST_WAKE_ACCOUNT_HOME")
        .env("LD_PRELOAD", crate::common::account_resolver(&f.owner))
        .env("WAKE_FIXTURE_ACCOUNT_MODE", "uid_mismatch")
        .env("WAKE_FIXTURE_ACCOUNT_HOME", &f.owner)
        .args(["storage", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        err(&output).contains("Wake OS account identity mismatch"),
        "{}",
        err(&output)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_purge_retains_cross_root_uncertainty_and_reserved_first_grant_ancestry() {
    for concurrent in [false, true] {
        let f = WakePiFixture::new();
        let grant = f.owner.join("original.json");
        let custom_state = f.owner.join("custom-state");
        let mut paused = None;
        let mut point = None;
        if concurrent {
            let barriers = f.owner.join("first-grant-barrier");
            let p = barriers.join("wake-machine-binding-1");
            std::fs::create_dir_all(&p).unwrap();
            let child = f
                .grant(&f.state, &grant)
                .env("XDG_STATE_HOME", &custom_state)
                .env("AF_TEST_WAIT_OBSERVATION_BARRIER", barriers)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut child = task_interrupt::ChildGuard(Some(child));
            await_observation_read(&mut child, &p.join("ready"));
            paused = Some(child);
            point = Some(p);
        } else {
            expect(
                &f.grant(&f.state, &grant)
                    .env("XDG_STATE_HOME", &custom_state)
                    .output()
                    .unwrap(),
                0,
            );
            expect(
                &f.wake(
                    &f.state,
                    &["register", "gc-older", "--route", grant.to_str().unwrap()],
                )
                .env("XDG_STATE_HOME", &custom_state)
                .output()
                .unwrap(),
                0,
            );
            f.finish();
            let packet = f
                .pull_command(&grant, "original")
                .env("XDG_STATE_HOME", &custom_state)
                .output()
                .unwrap();
            assert!(document(&packet, 0, None)["message"].is_string());
        }
        let store = EventStore::open_read_only(f.state.join("events.sqlite")).unwrap();
        let before = serde_json::to_value(store.wake_deliveries().unwrap()).unwrap();
        let uncertainty = store.wake_uncertainty().unwrap();
        let sandbox = crate::common::Sandbox::new();
        let real = sandbox.adopt_real_binary();
        std::fs::create_dir_all(f.machine.join("af/disposable")).unwrap();
        let output = sandbox
            .command(&real)
            .args(["self", "uninstall", "--purge"])
            .env(
                "AF_TEST_WAKE_ACCOUNT_HOME",
                f.machine.parent().unwrap().parent().unwrap(),
            )
            .env("XDG_STATE_HOME", &f.machine)
            // Alias and overlap: cache purge must preserve the same reserved ancestry.
            .env("XDG_CACHE_HOME", &f.machine)
            .output()
            .unwrap();
        if concurrent {
            expect(&output, 0);
            assert!(!f.machine.join("af/disposable").exists());
            assert!(
                !real.exists(),
                "ordinary uninstall still removes installed versions"
            );
        } else {
            assert!(!output.status.success());
            assert!(err(&output).contains("purge refused"), "{}", err(&output));
            assert!(real.exists(), "refusal precedes all destruction");
            assert!(f.machine.join("af/disposable").exists());
        }
        if let Some(mut child) = paused {
            std::fs::write(point.unwrap().join("proceed"), []).unwrap();
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            expect(&output, 0);
        }
        let second = f._root.path().join("second");
        std::fs::create_dir(&second).unwrap();
        let (repo, state) = task_gc::fixture(&second);
        expect(
            &af(&repo, &state, &["task", "plan", "--file", "gc-older.json"]),
            0,
        );
        let refused = f
            .grant(&state, &f.owner.join("other-store.json"))
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(
            err(&refused).contains("already belongs to another wake Store"),
            "{}",
            err(&refused)
        );
        assert_eq!(
            serde_json::to_value(store.wake_deliveries().unwrap()).unwrap(),
            before
        );
        assert_eq!(store.wake_uncertainty().unwrap(), uncertainty);
        if !concurrent {
            assert_eq!(before[0]["state"], "admission_unknown");
            assert_empty_pi_poll(&f.pull_command(&grant, "original").output().unwrap());
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn wake_cli_purge_refuses_partial_authority_and_aliased_roots_before_destruction() {
    use std::os::unix::fs::{MetadataExt, symlink};
    for kind in ["directory", "file", "link"] {
        let f = WakePiFixture::new();
        let authority = f.authority();
        af_store::local_fs::create_private_dir_all(authority.parent().unwrap()).unwrap();
        match kind {
            "directory" => std::fs::create_dir(&authority).unwrap(),
            "file" => std::fs::write(&authority, b"incomplete authority").unwrap(),
            "link" => symlink(f.owner.join("missing-authority"), &authority).unwrap(),
            _ => unreachable!(),
        }
        let before = std::fs::symlink_metadata(&authority).unwrap();
        let sandbox = crate::common::Sandbox::new();
        let real = sandbox.adopt_real_binary();
        let alias = f.owner.join("state-alias");
        symlink(&f.machine, &alias).unwrap();
        let output = sandbox
            .command(&real)
            .args(["self", "uninstall", "--purge"])
            .env(
                "AF_TEST_WAKE_ACCOUNT_HOME",
                f.machine.parent().unwrap().parent().unwrap(),
            )
            .env("XDG_CACHE_HOME", &alias)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(err(&output).contains("purge refused"), "{}", err(&output));
        assert!(real.exists(), "no executable removed on refusal");
        let after = std::fs::symlink_metadata(&authority).unwrap();
        assert_eq!(
            (before.dev(), before.ino(), before.mode(), before.len()),
            (after.dev(), after.ino(), after.mode(), after.len())
        );
        assert!(!authority.join("events.sqlite").exists());
    }
}
