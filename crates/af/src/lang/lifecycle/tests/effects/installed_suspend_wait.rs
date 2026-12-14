use super::*;
use rusqlite::{Connection, OpenFlags};
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::ChildStdout;
use std::time::Instant;

const WORKFLOW: &str = r#"afl 1
import "@af/github@2" as github
import "@af/git@1" as git
workflow unavailable {
  inputs { repo: git.RepoSlug within policy.allowed_repos, number: Int<1..5> }
  limits { max_wall: 5m, max_active_wall: 4m }
  obligation cleanup_wait(on: always) { let done = true }
  hook timeout_marker on_timeout(target: issue) for unavailable { let fired = true }
  step issue = call github.fetch_issue@2(repo: in.repo, issue_number: in.number,
    timeout: 10s, execution_mode: "suspend_wait", suspend_timeout: 5s)
  outputs { title: issue.title }
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Completed = 1,
    Pending = 2,
    Timeout = 4,
    EarlyCallback = 5,
}

#[test]
#[ignore = "requires a private host admission namespace and installed binaries"]
fn completed() {
    exercise(Case::Completed);
}

#[test]
#[ignore = "requires a private host admission namespace and installed binaries"]
fn pending_then_resume() {
    exercise(Case::Pending);
}

#[test]
#[ignore = "requires a private host admission namespace and installed binaries"]
fn callback_before_parking() {
    exercise(Case::EarlyCallback);
}

#[test]
#[ignore = "requires a private host admission namespace and installed binaries"]
fn timeout_runs_hook() {
    exercise(Case::Timeout);
}

fn fixture_path(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).unwrap_or_else(|| panic!("set {variable}")))
        .canonicalize()
        .unwrap()
}

fn read_only(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn configure(f: &Fixture, case: Case, database: &Path, early_marker: &str) {
    let dir = f.dir.path();
    let source = dir.join("connector.c");
    f.write(
        "connector.c",
        include_str!("../../../../../tests/fixtures/afl-connector.c"),
    );
    let mut compiler = Command::new("cc");
    if case == Case::EarlyCallback {
        compiler.arg(format!("-DFIXTURE_EARLY_CALLBACK=\"{early_marker}\""));
    }
    assert!(
        compiler
            .arg(source)
            .arg("-o")
            .arg(dir.join("worker"))
            .status()
            .unwrap()
            .success()
    );
    eprintln!(
        "reference connector sha256 {}",
        digest(&fs::read(dir.join("worker")).unwrap())
    );

    f.write(
        "env.toml",
        "schema = \"afl-env/1\"\n[runtime]\nmax_slew_ppm = 100500\n",
    );
    f.write(
        "policy.toml",
        "schema = \"afl/policy@9\"\nallowed_repos = [\"local/example\"]\n",
    );
    f.write("pipeline.afl", WORKFLOW);
    f.write(
        "inputs.json",
        &json!({"repo": "local/example", "number": case as u8}).to_string(),
    );

    let args = json!({
        "type": "object", "additionalProperties": false, "required": ["repo", "issue_number"],
        "properties": { "repo": {"const": "local/example"}, "issue_number": {"const": case as u8} }
    });
    let result = json!({
        "type": "object", "additionalProperties": false,
        "required": ["author", "editors", "title", "requirements_ref"],
        "properties": {
            "author": {"const": APPROVER}, "editors": {"const": [APPROVER]},
            "title": {"type": "string"}, "requirements_ref": {"type": "string"}
        }
    });
    let mut connector = descriptor(
        f,
        READ,
        "read_only",
        &args,
        result,
        json!({"cost_microusd": 7, "tokens": 3}),
    );
    connector["gateway"] = json!({
        "database": database, "max_total_stored_bytes": 256 * 1024 * 1024,
        "max_clock_width_ms": 2000
    });
    let mut host: Value =
        toml::from_str(&fs::read_to_string(dir.join("host.toml")).unwrap()).unwrap();
    host["actors"] = json!({"0": STARTER});
    host["execution"] = json!({
        "clock": {"max_slew_ppm": 100500, "utc_error_ms": 20},
        "run_ceiling": {"cost_microusd": 7, "tokens": 3},
        "connectors": { READ: connector }
    });
    fs::create_dir_all(dir.join("etc/af")).unwrap();
    f.write(
        "etc/af/host-admission.toml",
        &toml::to_string(&host).unwrap(),
    );
}

struct Gateway {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Gateway {
    fn open(executable: &Path, database: &Path) -> Self {
        let mut child = Command::new(executable)
            .args([
                "--exact",
                "suspend_wait_ingress_process",
                "--ignored",
                "--nocapture",
                "--format",
                "terse",
            ])
            .env_clear()
            .env("AF_FIXTURE_GATEWAY_DB", database)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut gateway = Self { child, stdout };
        assert_eq!(gateway.response(), "ready");
        gateway
    }

    fn response(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "gateway fixture exited"
            );
            if let Some(response) = line.trim_end().strip_prefix("gateway-fixture:") {
                return response.to_owned();
            }
        }
    }

    fn deliver(&mut self, token: &str, authenticated: bool) -> Value {
        let request = json!({
            "token": token, "authenticated": authenticated,
            "body": {
                "author": APPROVER, "editors": [APPROVER], "title": "Gateway callback",
                "requirements_ref": "artifact:sha256:9f4673dd2a46453eaa1b52b53c2ac2b52c9e6b654488a99f2af33b124d1367d4@text/markdown:4200"
            }
        });
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
        serde_json::from_str(&self.response()).unwrap()
    }

    fn shutdown(&mut self) {
        drop(self.child.stdin.take());
        assert!(
            self.child.wait().unwrap().success(),
            "gateway fixture shutdown"
        );
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Wait {
    phase: String,
    token: String,
    deadline: Option<i64>,
    usage: (i64, i64, i64),
    launched: bool,
    result: bool,
    cleanup: bool,
    cleanup_checkpoints: i64,
    timeout_checkpoints: i64,
}

fn read_wait(db: &Connection, run: &str) -> Wait {
    db.query_row(
        "SELECT phase, host_wait_token, suspend_deadline_boot_ms,
            (SELECT count(*) FROM operation_attempts WHERE run_id = ?1),
            (SELECT sum(cost_microusd) FROM operation_attempts WHERE run_id = ?1),
            (SELECT sum(tokens) FROM operation_attempts WHERE run_id = ?1),
            (SELECT launched FROM operation_attempts WHERE run_id = ?1),
            result IS NOT NULL,
            (SELECT settled FROM obligations WHERE run_id = ?1 AND obligation_name = 'cleanup_wait'),
            (SELECT count(*) FROM checkpoints WHERE run_id = ?1 AND frame_key = 'fk1:cleanup_wait/done'),
            (SELECT count(*) FROM checkpoints WHERE run_id = ?1 AND frame_key LIKE '%/$hook/timeout_marker/fired')
         FROM suspend_waits WHERE run_id = ?1",
        [run], |row| Ok(Wait {
            phase: row.get(0)?, token: row.get(1)?, deadline: row.get(2)?,
            usage: (row.get(3)?, row.get(4)?, row.get(5)?),
            launched: row.get(6)?, result: row.get(7)?, cleanup: row.get(8)?,
            cleanup_checkpoints: row.get(9)?, timeout_checkpoints: row.get(10)?,
        }),
    ).unwrap()
}

fn callback_counts(database: &Path, token: &str) -> (i64, i64) {
    read_only(database)
        .query_row(
            "SELECT
            (SELECT count(*) FROM buffered_callbacks WHERE host_wait_token = ?1),
            (SELECT count(*) FROM redeliveries WHERE host_wait_token = ?1)",
            [token],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn boot_ms() -> i64 {
    use rustix::time::{ClockId, clock_gettime};
    let boot = clock_gettime(ClockId::Boottime);
    boot.tv_sec * 1000 + boot.tv_nsec / 1_000_000
}

fn stopped_connector(marker: &str) -> OwnedFd {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    let stopped = |status: &str| {
        status
            .lines()
            .any(|line| line.strip_prefix("Name:\t") == Some(marker))
            && status.lines().any(|line| line.starts_with("State:\tT "))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for entry in fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            let status = entry.path().join("status");
            if fs::read_to_string(&status).is_ok_and(|text| stopped(&text)) {
                let worker = pidfd_open(pid, PidfdFlags::empty()).unwrap();
                assert!(fs::read_to_string(status).is_ok_and(|text| stopped(&text)));
                return worker;
            }
        }
        assert!(
            Instant::now() < deadline,
            "connector did not stop before its pending reply"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn exercise(case: Case) {
    assert_eq!(
        std::env::var("AF_REQUIRE_OVERLAY_CONFINEMENT").as_deref(),
        Ok("1")
    );
    let executable = fixture_path("AF_SUSPEND_WAIT_INSTALLED_AF");
    let gateway_executable = fixture_path("AF_SUSPEND_WAIT_GATEWAY_TEST");
    let f = Fixture::new();
    let dir = f.dir.path().canonicalize().unwrap();
    let database = dir.join("gateway.sqlite");
    let early = case == Case::EarlyCallback;
    let mut nonce = [0; 7];
    getrandom::fill(&mut nonce).unwrap();
    let early_marker = format!("w{}", af_contracts::hex::encode(&nonce));
    configure(&f, case, &database, &early_marker);
    let cli = |args: &[&str], code: i32| {
        // Build a fresh namespace root so every component of the host admission,
        // connector and gateway paths belongs to the mapped root user.
        // The nested launcher writes its UID map through private procfs and needs
        // a writable /tmp. Mapping this namespace's UID 0 into the child user
        // namespace requires CAP_SETFCAP here. The connector still drops all caps.
        let mut command = Command::new("/usr/bin/bwrap");
        command.env_clear().args([
            "--unshare-user",
            "--unshare-pid",
            "--uid",
            "0",
            "--gid",
            "0",
            "--cap-add",
            "CAP_SETFCAP",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--dev-bind",
            "/dev/null",
            "/dev/null",
        ]);
        for path in ["/usr", "/bin", "/lib", "/lib64"] {
            if Path::new(path).is_dir() {
                command.args(["--ro-bind", path, path]);
            }
        }
        let output = command
            .arg("--ro-bind")
            .arg(dir.join("etc"))
            .args(["/etc", "--bind"])
            .arg(&dir)
            .arg(&dir)
            .arg("--ro-bind")
            .arg(&executable)
            .arg(&executable)
            .arg("--chdir")
            .arg(&dir)
            .arg("--")
            .arg(&executable)
            .args(Fixture::argv(args))
            .env("HOME", &dir)
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("AF_SELF_OFFLINE", "1")
            .env("AF_REQUIRE_OVERLAY_CONFINEMENT", "1")
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}: {stdout}\n{}",
            args[0],
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout)
            .unwrap_or_else(|error| panic!("{}: {error}: {stdout}", args[0]))
    };

    cli(&["pkg", "lock", "pipeline.afl"], 0);
    let pinned = cli(
        &[
            "pin",
            "pipeline.afl",
            "--env",
            "env.toml",
            "--trust",
            "trust.toml",
            "--policy",
            "policy.toml",
        ],
        0,
    );
    validate("pin-v1", &pinned["pin"]);
    let pin = pinned["pin_digest"].as_str().unwrap();
    let challenge = cli(
        &[
            "auth-challenge",
            pin,
            "--inputs",
            "inputs.json",
            "--on-behalf-of",
            STARTER,
        ],
        0,
    );
    let preimage = challenge["canonical_preimage_jcs"].as_str().unwrap();
    let document: Value = serde_json::from_str(preimage).unwrap();
    let run = document["run"]["run_id"].as_str().unwrap();
    let signature = sign(&f.starter, preimage.as_bytes());
    eprintln!(
        "{case:?}: installed CLI pinned the compiled workflow and issued a requester challenge"
    );
    assert!(
        can_confine(),
        "required nested Bubblewrap confinement is unavailable"
    );
    let mut gateway = Gateway::open(&gateway_executable, &database);
    let db_path = dir.join("state/afl/runs.sqlite");
    let start = Fixture::signed_args(pin, &challenge, &signature);
    let deliver = |gateway: &mut Gateway, db: &Connection, first: &Wait| {
        assert!(!first.cleanup && !first.result);
        assert_eq!(first.cleanup_checkpoints, 0);
        assert_eq!(callback_counts(&database, &first.token), (0, 0));
        assert_eq!(gateway.deliver(&first.token, false)[0], 401);
        assert_eq!(callback_counts(&database, &first.token), (0, 0));
        let ack = gateway.deliver(&first.token, true);
        assert_eq!(ack[0], 202);
        assert_eq!(callback_counts(&database, &first.token), (1, 1));
        assert_eq!(&read_wait(db, run), first);
        ack
    };
    let (started, db, first, mut delivery) = if early {
        std::thread::scope(|scope| {
            let start = scope.spawn(|| cli(&start, 0));
            let worker = stopped_connector(&early_marker);
            let db = read_only(&db_path);
            let first = read_wait(&db, run);
            assert_eq!(first.phase, "initiating");
            assert_eq!(first.deadline, None);
            assert!(first.launched);
            let ack = deliver(&mut gateway, &db, &first);
            eprintln!(
                "{case:?}: authenticated callback committed in initiating before the pending reply"
            );
            rustix::process::pidfd_send_signal(&worker, rustix::process::Signal::CONT).unwrap();
            (start.join().unwrap(), db, first, Some(ack))
        })
    } else {
        let started = cli(&start, 0);
        let db = read_only(&db_path);
        let first = read_wait(&db, run);
        assert_eq!(callback_counts(&database, &first.token), (0, 0));
        (started, db, first, None)
    };
    assert_eq!(first.usage, (1, 7, 3));
    assert!(first.launched);
    let resume = ["resume", run];
    let done = match case {
        Case::Completed => {
            assert_eq!(first.phase, "completed");
            assert_eq!(started["outputs"]["title"], "Read-only connector answered");
            started
        }
        Case::Pending | Case::EarlyCallback => {
            if !early {
                assert_eq!(started["status"], "suspended_call");
                assert_eq!(first.phase, "suspended");
                assert!(first.deadline.is_some());
                delivery = Some(deliver(&mut gateway, &db, &first));
            }
            let pid = gateway.child.id();
            gateway.shutdown();
            gateway = Gateway::open(&gateway_executable, &database);
            assert_ne!(gateway.child.id(), pid);
            assert_eq!(callback_counts(&database, &first.token), (1, 1));
            let done = if early { started } else { cli(&resume, 0) };
            assert_eq!(done["outputs"]["title"], "Gateway callback");
            done
        }
        Case::Timeout => {
            assert_eq!(started["status"], "suspended_call");
            assert_eq!(first.phase, "suspended");
            assert!(!first.cleanup);
            assert_eq!(first.timeout_checkpoints, 0);
            let remaining = first.deadline.unwrap() - boot_ms();
            assert!(remaining <= 5_000);
            std::thread::sleep(Duration::from_millis(remaining.max(0) as u64 + 1));
            let done = cli(&resume, 0);
            assert_eq!(done["reason"], "suspend_wait_timeout");
            done
        }
    };
    let timed_out = case == Case::Timeout;
    let settled = read_wait(&db, run);
    assert_eq!(
        settled.phase,
        if timed_out { "timed_out" } else { "completed" }
    );
    assert_eq!(settled.usage, first.usage);
    assert_eq!(settled.token, first.token);
    assert!(settled.launched && settled.cleanup);
    assert_eq!(settled.result, !timed_out);
    assert_eq!(settled.cleanup_checkpoints, 1);
    assert_eq!(settled.timeout_checkpoints, i64::from(timed_out));
    if early {
        // Only the pending handshake can set this deadline between initiation and completion.
        assert!(settled.deadline.is_some());
    }
    let expected_counts = if let Some(ack) = delivery {
        assert_eq!(gateway.deliver(&first.token, true), ack);
        (1, 1)
    } else {
        (0, 0)
    };
    assert_eq!(callback_counts(&database, &first.token), expected_counts);
    assert_eq!(cli(&resume, 0), done);
    assert_eq!(read_wait(&db, run), settled);
    assert_eq!(callback_counts(&database, &first.token), expected_counts);
    gateway.shutdown();
    eprintln!(
        "{case:?}: {} -> {}, usage 7 microusd and 3 tokens, cleanup once, callback and redelivery rows {expected_counts:?}",
        first.phase, settled.phase
    );
}
