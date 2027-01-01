//! The detached update check after an eligible command: scheduled with or without a terminal and
//! under `--json`, never changing what the command prints or returns, suppressed where the
//! environment or the policy says so, and scheduled once, by the af that dispatches, for a
//! command a project's pin runs; throttled by `check_every` even while the release source is
//! down or the state cannot be written, never waited for by a command while the versions lock is
//! held, and never undone by a terminal clearing the update notice; a check that another one
//! answered while it waited asks nothing, and a background install never holds the versions lock
//! across the release source nor overwrites a default the operator chose meanwhile, even one
//! rolled back to the version it read. An update notice is shown only while the default it
//! names stands: one a rollback made stale is cleared unshown, and so is one an update back to
//! the version it names superseded. A terminal command prints a notice once, to stderr and never
//! to stdout, which each terminal run here captures apart. A pinned
//! command shows the cached notice on a terminal before it dispatches, and the staging an
//! interrupted install leaves counts against the budget until the next install recovers it.
//! `af self uninstall` refuses while a background install runs, and neither a check that starts
//! after a purge nor a terminal command that finishes after it recreates anything. An update
//! notice whose clearing cannot be written stays unshown until it can. A pinned release never
//! runs while the pin that keeps it from removal cannot be recorded. Every release comes from a
//! directory source; nothing here reaches the network.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common;
use common::{Sandbox, Signer, TARGET, VERSION, af_binary, err, out, write};

/// A release newer than the binary under test, as releases advance.
fn newer_release() -> String {
    let current = semver::Version::parse(VERSION).unwrap();
    semver::Version::new(current.major, current.minor + 1, 0).to_string()
}

fn cache_file(sandbox: &Sandbox) -> PathBuf {
    sandbox.path("cache/af/self/latest.toml")
}

/// The first line of every cache this release writes and reads.
const CACHE_SCHEMA: &str = "schema = \"af/self-check@4\"\n";

/// The release the cached "updated the default" notice names, when the cache holds one.
fn auto_updated_to(cache: &str) -> Option<String> {
    let document: toml::Value = toml::from_str(cache).ok()?;
    document
        .get("auto_updated")?
        .get("to")?
        .as_str()
        .map(str::to_string)
}

fn config_file(sandbox: &Sandbox) -> PathBuf {
    sandbox.path("config/af/config.toml")
}

fn check_log(sandbox: &Sandbox) -> PathBuf {
    sandbox.path("checks.log")
}

/// How many detached checks the commands so far spawned, as the debug build logs each one when
/// it spawns it: "not scheduled" is known when the command returns, without waiting.
fn scheduled(sandbox: &Sandbox) -> usize {
    std::fs::read_to_string(check_log(sandbox))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// `binary` with `args`, headless: captured pipes, no terminal.
fn headless(sandbox: &Sandbox, binary: &Path, cwd: &Path, args: &[&str]) -> Output {
    sandbox
        .command(binary)
        .args(args)
        .current_dir(cwd)
        .env("AF_TEST_SELF_CHECK_LOG", check_log(sandbox))
        .output()
        .unwrap()
}

/// Wait, within a bound, for the detached check to leave a cache `done` accepts.
fn wait_for_cache(sandbox: &Sandbox, what: &str, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let text = std::fs::read_to_string(cache_file(sandbox)).unwrap_or_default();
        if done(&text) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "the detached check never recorded {what}: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait, within a bound, until no detached check holds the check lock: one that wrote its cache
/// is about to exit and release it.
fn wait_for_check_to_exit(sandbox: &Sandbox) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_file(sandbox).with_extension("lock"))
        .unwrap();
    while rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        assert!(
            Instant::now() < deadline,
            "the detached check never released its lock"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait, within a bound, for the detached check to record `latest` in the cache.
fn wait_for_latest(sandbox: &Sandbox, latest: &str) -> String {
    let expected = format!("latest = \"{latest}\"");
    wait_for_cache(sandbox, latest, |text| text.contains(&expected))
}

/// When the cache says the last check answered, 0 for none.
fn checked_at(cache: &str) -> u64 {
    epoch_field(cache, "checked_at_epoch")
}

/// When the cache says a check was last attempted, answered or not, 0 for none.
fn attempted_at(cache: &str) -> u64 {
    epoch_field(cache, "attempted_at_epoch")
}

fn epoch_field(cache: &str, field: &str) -> u64 {
    cache
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{field} = ")))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}

fn epoch_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A cache that checked just now and found `latest`, so no command is due to check again, beside
/// the check lock's file the command that scheduled that check created: a notice is read only
/// under that lock, which no notice creates.
fn fresh_cache(sandbox: &Sandbox, latest: &str) {
    let now = epoch_now();
    write(
        &cache_file(sandbox),
        &format!(
            "{CACHE_SCHEMA}checked_at_epoch = {now}\nlatest = \"{latest}\"\nchannel = \"stable\"\n"
        ),
    );
    write(&cache_file(sandbox).with_extension("lock"), "");
}

fn storage_document(output: &Output) -> serde_json::Value {
    assert!(output.status.success(), "{}", err(output));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {}", out(output)));
    assert_eq!(document["schema"], "af/storage@6");
    document
}

/// `args` run by the binary under test with stderr on a terminal, read until the command exits
/// and closes it, and stdout in a file of its own: what each stream carries is seen apart.
/// Returns the exit code, what the terminal showed and what stdout wrote.
fn on_terminal(sandbox: &Sandbox, args: &[&str]) -> (u32, String, String) {
    on_terminal_in(sandbox, &sandbox.path("home"), args)
}

/// [`on_terminal`] in the directory `cwd`.
fn on_terminal_in(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> (u32, String, String) {
    program_on_terminal(sandbox, cwd, af_binary(), args)
}

/// [`on_terminal`] for `program` with `args` in the directory `cwd`.
fn program_on_terminal<S: AsRef<OsStr>>(
    sandbox: &Sandbox,
    cwd: &Path,
    program: &Path,
    args: &[S],
) -> (u32, String, String) {
    let streams = tempfile::tempdir().unwrap();
    let stdout = streams.path().join("stdout");
    let (code, shown) = OnTerminal::start(sandbox, cwd, &stdout, program, args).finish();
    let written = std::fs::read(&stdout).unwrap_or_else(|error| {
        panic!(
            "{} was never written ({error}); the terminal showed: {shown}",
            stdout.display()
        )
    });
    (code, shown, String::from_utf8_lossy(&written).into_owned())
}

/// A command running with stderr on a terminal and stdout redirected away from it: what stderr
/// writes there is read as it comes, so the test may act while it runs.
struct OnTerminal {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    chunks: std::sync::mpsc::Receiver<Vec<u8>>,
    /// What the terminal showed so far, read by [`OnTerminal::wait_for`].
    shown: Vec<u8>,
    what: String,
}

impl OnTerminal {
    /// Start `program` with `args` in the directory `cwd`, in the sandbox, with stdin and stderr
    /// on a terminal and stdout redirected to `stdout`: the terminal shows stderr alone.
    fn start<S: AsRef<OsStr>>(
        sandbox: &Sandbox,
        cwd: &Path,
        stdout: &Path,
        program: &Path,
        args: &[S],
    ) -> Self {
        Self::start_with_input(sandbox, cwd, stdout, program, args, None)
    }

    /// Like [`Self::start`], optionally pre-queueing `stdin_bytes` into the PTY before `program`
    /// executes so tests can assert fail-closed commands never accept interactive `"yes\n"`.
    fn start_with_input<S: AsRef<OsStr>>(
        sandbox: &Sandbox,
        cwd: &Path,
        stdout: &Path,
        program: &Path,
        args: &[S],
        stdin_bytes: Option<&str>,
    ) -> Self {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        use std::io::{Read as _, Write as _};

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 50,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        if let Some(input) = stdin_bytes {
            let mut writer = pair.master.take_writer().unwrap();
            writer.write_all(input.as_bytes()).unwrap();
            writer.flush().unwrap();
        }
        // The shell redirects stdout and execs `program` in its place, which keeps its process id
        // and leaves stdin and stderr on the terminal.
        let mut command = CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg("out=\"$1\"; shift; exec \"$@\" >\"$out\"");
        command.arg("sh");
        command.arg(stdout);
        command.arg(program);
        command.args(args);
        command.cwd(cwd);
        let template = sandbox.command(af_binary());
        for (name, value) in template.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            }
        }
        command.env("AF_TEST_SELF_CHECK_LOG", check_log(sandbox));
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let master = pair.master;
        let mut reader = master.try_clone_reader().unwrap();
        let (sender, chunks) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            while let Ok(count) = reader.read(&mut chunk) {
                if count == 0 || sender.send(chunk[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let words: Vec<&OsStr> = args.iter().map(|arg| arg.as_ref()).collect();
        let what = format!("{} {words:?}", program.display());
        Self {
            child,
            master,
            chunks,
            shown: Vec::new(),
            what,
        }
    }

    /// Read until the terminal shows `needle`, within a bound. Returns all it showed so far.
    fn wait_for(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let text = String::from_utf8_lossy(&self.shown).into_owned();
            if text.contains(needle) {
                return text;
            }
            assert!(
                Instant::now() < deadline,
                "{} never showed {needle:?}: {text}",
                self.what
            );
            if let Ok(chunk) = self.chunks.recv_timeout(Duration::from_millis(50)) {
                self.shown.extend(chunk);
            }
        }
    }

    /// Type `line` and Return at the terminal, as a person answering a prompt.
    fn type_line(&mut self, line: &str) {
        use std::io::Write as _;
        let mut writer = self.master.take_writer().unwrap();
        writer.write_all(format!("{line}\r").as_bytes()).unwrap();
        writer.flush().unwrap();
    }

    /// Read until the command exits and closes the terminal, within a bound. Returns the exit
    /// code and what the terminal showed: stderr, never stdout.
    fn finish(mut self) -> (u32, String) {
        use std::sync::mpsc::RecvTimeoutError;

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut shown = std::mem::take(&mut self.shown);
        loop {
            match self.chunks.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => shown.extend(chunk),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        let _ = self.child.kill();
                        panic!(
                            "{} did not finish on a terminal: {}",
                            self.what,
                            String::from_utf8_lossy(&shown)
                        );
                    }
                }
            }
        }
        let status = self.child.wait().unwrap();
        drop(self.master);
        (
            status.exit_code(),
            String::from_utf8_lossy(&shown).into_owned(),
        )
    }
}

/// A FIFO made at `path` whose buffer is already full, held open here for reading and writing: a
/// command whose stdout is redirected into it opens it at once, and its first write waits until
/// the test reads. Returns the open FIFO, which reads without waiting, and how many filler bytes
/// come before what the command writes.
fn full_fifo(path: &Path) -> (std::fs::File, usize) {
    use std::io::Write as _;

    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo {path:?}");
    let mut fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let flags = rustix::fs::fcntl_getfl(&fifo).unwrap();
    rustix::fs::fcntl_setfl(&fifo, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
    let mut filled = 0;
    // Whole pages first, then single bytes until not one more fits.
    for size in [4096, 1] {
        let chunk = vec![b'.'; size];
        loop {
            match fifo.write(&chunk) {
                Ok(count) => filled += count,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling {path:?}: {error}"),
            }
        }
    }
    (fifo, filled)
}

/// Append to `into` everything `fifo` holds now, without waiting.
fn read_available(fifo: &mut std::fs::File, into: &mut Vec<u8>) {
    use std::io::Read as _;

    let mut chunk = [0_u8; 4096];
    loop {
        match fifo.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => into.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("reading the FIFO: {error}"),
        }
    }
}

/// `command`'s output, headless, failing rather than waiting more than a minute for it.
fn within_a_minute(mut command: std::process::Command, what: &str) -> Output {
    use std::process::Stdio;

    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (sender, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("{what}"))
        .unwrap()
}

#[test]
fn a_headless_json_command_schedules_the_check_and_prints_only_its_document() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    // A receipted install, so `always` could activate here and `notify` is seen not to.
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");

    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1, "a headless --json command checks");
    let cache = wait_for_latest(&sandbox, &newer);
    assert!(cache.contains("channel = \"stable\""), "{cache}");
    assert!(
        std::fs::read_to_string(sandbox.path("state/af/self.toml"))
            .unwrap()
            .contains("last_check"),
        "the check records when it ran"
    );
    assert!(sandbox.default_target().is_none(), "notify never activates");
    assert!(
        !sandbox.versions().join(&newer).exists(),
        "notify never installs"
    );

    // The cache now holds a newer release and is fresh: no second check, and neither a JSON
    // document nor a pipe carries the notice.
    let json = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&json);
    assert!(err(&json).is_empty(), "{}", err(&json));
    let piped = headless(&sandbox, &real, &home, &["storage"]);
    assert!(piped.status.success(), "{}", err(&piped));
    assert!(err(&piped).is_empty(), "{}", err(&piped));
    assert!(!out(&piped).contains("is available"), "{}", out(&piped));
    assert_eq!(scheduled(&sandbox), 1, "check_every throttles invocations");
}

#[test]
fn the_check_is_suppressed_offline_under_ci_disabled_never_and_for_exempt_commands() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    let home = sandbox.path("home");
    let storage = |env: &[(&str, &str)]| {
        let mut command = sandbox.command(af_binary());
        command
            .args(["storage", "--json"])
            .current_dir(&home)
            .env("AF_TEST_SELF_CHECK_LOG", check_log(&sandbox));
        for (name, value) in env {
            command.env(name, value);
        }
        let output = command.output().unwrap();
        storage_document(&output);
        assert!(err(&output).is_empty(), "{env:?}: {}", err(&output));
    };

    storage(&[("AF_SELF_OFFLINE", "1")]);
    storage(&[("CI", "true")]);
    write(&config_file(&sandbox), "[self]\nupdate_check = false\n");
    storage(&[]);
    write(&config_file(&sandbox), "[self]\nauto_update = \"never\"\n");
    storage(&[]);
    std::fs::remove_file(config_file(&sandbox)).unwrap();
    // `af self status` is no longer among them: it schedules a due check itself (finding S2,
    // `status_shows_a_failed_attempt_and_schedules_or_refreshes_the_check`).
    for args in [
        &["--version"][..],
        &["help", "self"],
        &["self", "update", "--help"],
        &["config", "paths"],
        &["completions", "bash"],
    ] {
        headless(&sandbox, af_binary(), &home, args);
    }
    assert_eq!(scheduled(&sandbox), 0, "nothing above may check");
    assert!(!cache_file(&sandbox).exists());

    // The same command with nothing suppressing it checks.
    storage(&[]);
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_latest(&sandbox, &newer);
}

#[test]
fn a_cached_notice_reaches_a_terminal_but_never_a_json_run() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    fresh_cache(&sandbox, &newer);
    let notice = format!("af {newer} is available (running {VERSION})");

    // The notice goes to stderr on the terminal, exactly once, and never into stdout.
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown.matches(notice.as_str()).count(), 1, "{shown}");
    assert!(stdout.contains("KIND"), "{stdout}");
    assert!(!stdout.contains("is available"), "{stdout}");

    let (code, shown, stdout) = on_terminal(&sandbox, &["storage", "--json"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("is available"), "{shown}");
    assert!(!stdout.contains("is available"), "{stdout}");
    let document: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {stdout}"));
    assert_eq!(document["schema"], "af/storage@6");

    assert_eq!(scheduled(&sandbox), 0, "a fresh cache is not refreshed");
}

#[test]
fn a_pinned_command_is_checked_once_by_the_af_that_dispatches_it() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.install_pins("\"always\"");
    sandbox.publish(&newer, false);
    let lock = Sandbox::lock("0.8.1", Some(&digest));
    let repo = sandbox.pinned_repo("repo", &lock);

    let dispatched = headless(&sandbox, af_binary(), &repo, &["storage", "--json"]);
    assert!(dispatched.status.success(), "{}", err(&dispatched));
    let text = out(&dispatched);
    assert!(text.contains("fake af 0.8.1 storage --json"), "{text}");
    assert!(text.contains(&format!("from={VERSION}")), "{text}");
    assert_eq!(scheduled(&sandbox), 1, "the dispatching af checks");
    wait_for_latest(&sandbox, &newer);
    assert_eq!(
        std::fs::read_to_string(repo.join(".af/af.lock")).unwrap(),
        lock,
        "the check never touches the pin"
    );
    assert!(sandbox.default_target().is_none());

    // Fresh now: the next dispatch runs without a check.
    let again = headless(&sandbox, af_binary(), &repo, &["storage", "--json"]);
    assert!(again.status.success(), "{}", err(&again));
    assert_eq!(scheduled(&sandbox), 1);

    // A due check is not scheduled twice: an af that was dispatched to leaves it to the af that
    // dispatched it.
    std::fs::remove_file(cache_file(&sandbox)).unwrap();
    let mut command = sandbox.command(af_binary());
    let output = command
        .args(["storage", "--json"])
        .current_dir(sandbox.path("home"))
        .env("AF_TEST_SELF_CHECK_LOG", check_log(&sandbox))
        .env("AF_DISPATCHED_FROM", &newer)
        .output()
        .unwrap();
    storage_document(&output);
    assert_eq!(scheduled(&sandbox), 1);
}

#[test]
fn a_pinned_release_never_runs_while_the_pin_that_keeps_it_cannot_be_recorded() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    sandbox.install_pins("\"always\"");
    let lock = Sandbox::lock("0.8.1", Some(&digest));
    let repo = sandbox.pinned_repo("repo", &lock);
    fresh_cache(&sandbox, VERSION);
    let state = sandbox.path("state/af/self.toml");
    let versions_lock = sandbox.versions().join(".lock");
    let dispatch = || headless(&sandbox, af_binary(), &repo, &["storage", "--json"]);

    // Installed on demand, pinned, and run.
    let first = dispatch();
    assert!(first.status.success(), "{}", err(&first));
    assert!(
        out(&first).contains("fake af 0.8.1 storage --json"),
        "{}",
        out(&first)
    );
    assert!(state.is_file());
    assert!(versions_lock.is_file());

    // With the versions writable but the state not (its path is a directory), and then with the
    // versions lock not to be taken (its path is a directory), the installed release is not run
    // unprotected: the command fails and says why.
    let refused = |what: &str| {
        let output = dispatch();
        assert_eq!(output.status.code(), Some(1), "{what}: {}", out(&output));
        assert!(
            err(&output).contains("the pin could not be recorded"),
            "{what}: {}",
            err(&output)
        );
        assert!(
            !out(&output).contains("fake af"),
            "{what}: {}",
            out(&output)
        );
        assert!(sandbox.versions().join("0.8.1/af").is_file(), "{what}");
    };
    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(&state).unwrap();
    refused("an unwritable state");
    std::fs::remove_dir(&state).unwrap();
    std::fs::remove_file(&versions_lock).unwrap();
    std::fs::create_dir(&versions_lock).unwrap();
    refused("a versions lock that cannot be taken");
    assert!(!state.exists(), "nothing was recorded without the lock");
    std::fs::remove_dir(&versions_lock).unwrap();

    // Both writable again: the pin is recorded, then the release runs. The lock is untouched.
    let again = dispatch();
    assert!(again.status.success(), "{}", err(&again));
    assert!(
        out(&again).contains("fake af 0.8.1 storage --json"),
        "{}",
        out(&again)
    );
    assert!(
        std::fs::read_to_string(&state)
            .unwrap()
            .contains("version = \"0.8.1\""),
        "the pin is recorded"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join(".af/af.lock")).unwrap(),
        lock
    );
    assert_eq!(scheduled(&sandbox), 0, "a fresh cache is not refreshed");
}

#[test]
fn an_unavailable_release_source_is_asked_once_per_check_every_and_keeps_the_last_result() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    // The release source is down, and the last good check, long ago, found `newer`.
    std::fs::remove_dir(sandbox.path("releases")).unwrap();
    write(
        &cache_file(&sandbox),
        &format!(
            "{CACHE_SCHEMA}checked_at_epoch = 1\nlatest = \"{newer}\"\nchannel = \"stable\"\n"
        ),
    );
    let home = sandbox.path("home");

    let first = headless(&sandbox, af_binary(), &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1, "a stale cache is due a check");
    let cache = wait_for_cache(&sandbox, "the failed attempt", |text| {
        attempted_at(text) > 1
    });
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert!(cache.contains("channel = \"stable\""), "{cache}");
    // The attempt and its reason are recorded; the last answer is still the one long ago.
    assert_eq!(checked_at(&cache), 1, "{cache}");
    assert!(cache.contains("last_error = "), "{cache}");
    assert!(
        !std::fs::read_to_string(sandbox.path("state/af/self.toml"))
            .unwrap_or_default()
            .contains("last_check"),
        "a failed query is not a completed check"
    );

    // Until `check_every` passes, the outage costs no further query.
    for _ in 0..2 {
        let again = headless(&sandbox, af_binary(), &home, &["storage", "--json"]);
        storage_document(&again);
        assert!(err(&again).is_empty(), "{}", err(&again));
    }
    assert_eq!(scheduled(&sandbox), 1, "a failed query is throttled too");
}

/// Make `version` the default as an activation leaves it: a receipted copy and the link into it.
fn default_to(sandbox: &Sandbox, version: &str) {
    let dir = sandbox.versions().join(version);
    write(&dir.join("af"), "#!/bin/sh\n");
    write(
        &dir.join("receipt.toml"),
        &format!(
            "version = \"{version}\"\ntarget = \"{TARGET}\"\nsource = \"test\"\nasset = \"{}\"\nsha256 = \"aa\"\nverified_by = \"test\"\ninstalled_at = \"2026-09-03T00:00:00Z\"\n",
            Sandbox::asset(version)
        ),
    );
    std::os::unix::fs::symlink(dir.join("af"), sandbox.path("bin/af")).unwrap();
}

/// The cache a background activation leaves once it made `to` the default over `from`: the
/// notice bound to the default as it is now, with no activation recorded in the state.
fn activated_cache(sandbox: &Sandbox, now: u64, from: &str, to: &str) -> String {
    use std::os::unix::fs::MetadataExt as _;

    let link = std::fs::symlink_metadata(sandbox.path("bin/af")).unwrap();
    format!(
        "{CACHE_SCHEMA}checked_at_epoch = {now}\nlatest = \"{to}\"\nchannel = \"stable\"\n\n\
         [auto_updated]\nfrom = \"{from}\"\nto = \"{to}\"\n\n\
         [auto_updated.default]\nversion = \"{to}\"\nactivations = 0\nlink = \"{}:{}:{}.{:09}\"\n",
        link.dev(),
        link.ino(),
        link.ctime(),
        link.ctime_nsec()
    )
}

#[test]
fn a_held_check_lock_leaves_the_update_notice_and_the_cache_for_a_later_command() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    let now = epoch_now();
    default_to(&sandbox, &newer);
    let cached = activated_cache(&sandbox, now, VERSION, &newer);
    write(&cache_file(&sandbox), &cached);
    let notice = format!("af self: updated the default from {VERSION} to {newer}");

    // A detached check holds the lock, as one about to write a newer cache would.
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_file(&sandbox).with_extension("lock"))
        .unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("updated the default"), "{shown}");
    assert!(stdout.contains("KIND"), "{stdout}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(cache_file(&sandbox)).unwrap(),
        cached,
        "the command waits for no lock and leaves the cache to the check"
    );

    // With the lock free, the notice is shown once, on stderr alone, and cleared, and the rest of
    // the cache stays.
    drop(lock);
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown.matches(notice.as_str()).count(), 1, "{shown}");
    assert!(stdout.contains("KIND"), "{stdout}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(!cache.contains("auto_updated"), "{cache}");
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert_eq!(checked_at(&cache), now, "{cache}");

    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("updated the default"), "{shown}");
    assert!(!stdout.contains("updated the default"), "{stdout}");

    // The availability notice waits for a held lock the same way: the check holding it may be
    // replacing the release the cache names.
    let available = format!("af {newer} is available (running {VERSION})");
    let latest_only = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(cache_file(&sandbox).with_extension("lock"))
        .unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("is available"), "{shown}");
    assert!(!stdout.contains("is available"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(cache_file(&sandbox)).unwrap(),
        latest_only
    );
    drop(lock);
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown.matches(available.as_str()).count(), 1, "{shown}");
    assert!(stdout.contains("KIND"), "{stdout}");
    assert!(!stdout.contains("is available"), "{stdout}");
    assert_eq!(scheduled(&sandbox), 0, "a fresh cache is not refreshed");
}

#[test]
fn a_delayed_check_leaves_when_an_earlier_one_has_answered() {
    let newer = newer_release();
    let current = semver::Version::parse(&newer).unwrap();
    let newest = semver::Version::new(current.major, current.minor + 1, 0).to_string();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    // The checks two commands spawned after reading the same stale cache, the second delayed
    // until the first has released the check lock.
    let refresh = || {
        sandbox
            .refresh_check(af_binary())
            .current_dir(sandbox.path("home"))
            .output()
            .unwrap()
    };

    let first = refresh();
    assert!(first.status.success(), "{}", err(&first));
    let answered = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(
        answered.contains(&format!("latest = \"{newer}\"")),
        "{answered}"
    );
    // A release published before the second check runs would show in the cache had it asked.
    sandbox.publish(&newest, false);
    let second = refresh();
    assert!(second.status.success(), "{}", err(&second));
    assert_eq!(
        std::fs::read_to_string(cache_file(&sandbox)).unwrap(),
        answered,
        "the second check asked the release source again"
    );

    // A failed query answers for `check_every` as well.
    write(
        &cache_file(&sandbox),
        &format!(
            "{CACHE_SCHEMA}checked_at_epoch = 1\nlatest = \"{newer}\"\nchannel = \"stable\"\n"
        ),
    );
    let releases = sandbox.path("releases");
    let away = sandbox.path("releases-away");
    std::fs::rename(&releases, &away).unwrap();
    let _ = refresh();
    let attempted = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(attempted_at(&attempted) > 1, "{attempted}");
    assert_eq!(checked_at(&attempted), 1, "{attempted}");
    assert!(
        attempted.contains(&format!("latest = \"{newer}\"")),
        "{attempted}"
    );
    std::fs::rename(&away, &releases).unwrap();
    let delayed = refresh();
    assert!(delayed.status.success(), "{}", err(&delayed));
    assert_eq!(
        std::fs::read_to_string(cache_file(&sandbox)).unwrap(),
        attempted,
        "the delayed check asked the release source after the failed attempt"
    );
}

/// Wait, within a bound, for `path` to exist.
fn wait_for_path(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{what} never reached {path:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_pinned_command_never_waits_for_a_background_install() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let stall = sandbox.path("stall");
    sandbox.publish_stalled(&newer, &stall);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");
    let home = sandbox.path("home");

    // A headless command's check finds `newer` and installs it: fetched and verified, the
    // install stalls in the release's version proof, before it publishes.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_path(&stall.join("reached"), "the background install");

    // Meanwhile a project pinned to the installed release, with its bytes, runs to the end: it
    // records its pin under the versions lock, which the stalled install does not hold.
    let digest = common::sha256_hex(&std::fs::read(af_binary()).unwrap());
    let lock = Sandbox::lock(VERSION, Some(&digest));
    let repo = sandbox.pinned_repo("repo", &lock);
    let pinned = headless(&sandbox, &real, &repo, &["storage", "--json"]);
    storage_document(&pinned);
    assert!(err(&pinned).is_empty(), "{}", err(&pinned));
    // Only the test opens the stall, and it has not expired: the install is still stalled.
    assert!(!stall.join("open").exists());
    assert!(
        !stall.join("expired").exists(),
        "the pinned command waited for the stalled install"
    );
    assert!(
        sandbox.default_target().is_none(),
        "nothing is published yet"
    );
    assert!(
        std::fs::read_to_string(sandbox.path("state/af/self.toml"))
            .unwrap()
            .contains(".af/af.lock"),
        "the pin is recorded"
    );

    // Released, the install publishes the verified release and activates it.
    write(&stall.join("open"), "");
    wait_for_cache(&sandbox, "the activation", |text| {
        auto_updated_to(text).as_deref() == Some(newer.as_str())
    });
    assert!(!stall.join("expired").exists());
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    let receipt =
        std::fs::read_to_string(sandbox.versions().join(&newer).join("receipt.toml")).unwrap();
    assert!(receipt.contains("verified_by = \"minisign\""), "{receipt}");
    let leftovers: Vec<_> = std::fs::read_dir(sandbox.versions())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.') && name != ".lock")
        .collect();
    assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
    assert_eq!(
        std::fs::read_to_string(repo.join(".af/af.lock")).unwrap(),
        lock,
        "the check never touches the pin"
    );
}

#[test]
fn a_background_activation_keeps_a_default_the_operator_chose_meanwhile() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let stall = sandbox.path("stall");
    sandbox.publish_stalled(&newer, &stall);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");
    let home = sandbox.path("home");

    // A headless command's check finds `newer`; its install stalls before it publishes, having
    // read the default it would replace: none.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_path(&stall.join("reached"), "the background install");

    // Meanwhile the operator chooses a release explicitly.
    let update = sandbox
        .command(&real)
        .args(["self", "update", "--version", "0.8.1"])
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(update.status.success(), "{}", err(&update));
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));

    // Released, the check installs `newer` but leaves the operator's default, and announces
    // nothing it did not do.
    write(&stall.join("open"), "");
    let cache = wait_for_latest(&sandbox, &newer);
    assert!(!stall.join("expired").exists());
    assert!(!cache.contains("auto_updated"), "{cache}");
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));
    assert!(sandbox.versions().join(&newer).join("af").is_file());
    let state = std::fs::read_to_string(sandbox.path("state/af/self.toml")).unwrap();
    assert!(
        !state.contains(&format!("version = \"{newer}\"")),
        "no activation of {newer} is recorded: {state}"
    );
}

#[test]
fn a_background_activation_keeps_a_default_the_operator_rolled_back_to_meanwhile() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let stall = sandbox.path("stall");
    sandbox.publish_stalled(&newer, &stall);
    sandbox.sign(&newer, &signer, None);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let operator = |args: &[&str]| {
        let output = sandbox
            .command(&real)
            .args(args)
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", err(&output));
    };
    // The release under test is the default the check will read.
    operator(&["self", "install", VERSION]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");

    // A headless command's check finds `newer`; its install stalls before it publishes, having
    // read the default it would replace.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_path(&stall.join("reached"), "the background install");

    // Meanwhile the operator updates to 0.8.1, then rolls back: the default is the one the check
    // read again, by the operator's choice.
    operator(&["self", "update", "--version", "0.8.1"]);
    assert_eq!(sandbox.default_target().as_deref(), Some("0.8.1"));
    operator(&["self", "rollback"]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Released, the check installs `newer` but keeps the rolled-back default, and announces
    // nothing it did not do.
    write(&stall.join("open"), "");
    let cache = wait_for_latest(&sandbox, &newer);
    assert!(!stall.join("expired").exists());
    assert!(!cache.contains("auto_updated"), "{cache}");
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(sandbox.versions().join(&newer).join("af").is_file());
    let state = std::fs::read_to_string(sandbox.path("state/af/self.toml")).unwrap();
    assert!(
        !state.contains(&format!("version = \"{newer}\"")),
        "no activation of {newer} is recorded: {state}"
    );
}

#[test]
fn an_update_notice_the_operator_rolled_back_is_never_shown() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let operator = |args: &[&str]| {
        let output = sandbox
            .command(&real)
            .args(args)
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", err(&output));
    };
    operator(&["self", "install", VERSION]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");

    // A headless command's check installs `newer`, makes it the default and caches the notice.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_cache(&sandbox, "the activation", |text| {
        auto_updated_to(text).as_deref() == Some(newer.as_str())
    });
    wait_for_check_to_exit(&sandbox);
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    // The operator rolls back before the next command on a terminal: the cached notice would
    // name a default that no longer is, so it is cleared unshown and the rest of the cache stays.
    operator(&["self", "rollback"]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("updated the default"), "{shown}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(!cache.contains("auto_updated"), "{cache}");
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert_eq!(scheduled(&sandbox), 1, "a fresh cache is not refreshed");
}

#[test]
fn a_pinned_command_on_a_terminal_shows_the_cached_notice_before_it_dispatches() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    // On a terminal the default would ask first; this test is about the notice.
    sandbox.install_pins("\"always\"");
    let lock = Sandbox::lock("0.8.1", Some(&digest));
    let repo = sandbox.pinned_repo("repo", &lock);
    fresh_cache(&sandbox, &newer);
    let notice = format!("af {newer} is available (running {VERSION})");

    // The notice reaches stderr on the terminal once; the pinned release's output, stdout alone.
    let (code, shown, stdout) = on_terminal_in(&sandbox, &repo, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(stdout.contains("fake af 0.8.1 storage"), "{stdout}");
    assert!(!stdout.contains("is available"), "{stdout}");
    assert_eq!(shown.matches(notice.as_str()).count(), 1, "{shown}");
    assert!(!shown.contains("fake af"), "{shown}");

    // Never into a JSON run or a pipe, dispatched or not.
    let (code, shown, stdout) = on_terminal_in(&sandbox, &repo, &["storage", "--json"]);
    assert_eq!(code, 0, "{shown}");
    assert!(stdout.contains("fake af 0.8.1 storage --json"), "{stdout}");
    assert!(!stdout.contains("is available"), "{stdout}");
    assert!(!shown.contains("is available"), "{shown}");
    let piped = headless(&sandbox, af_binary(), &repo, &["storage"]);
    assert!(piped.status.success(), "{}", err(&piped));
    assert!(!err(&piped).contains("is available"), "{}", err(&piped));
    assert!(!out(&piped).contains("is available"), "{}", out(&piped));
    assert_eq!(scheduled(&sandbox), 0, "a fresh cache is not refreshed");
    assert_eq!(
        std::fs::read_to_string(repo.join(".af/af.lock")).unwrap(),
        lock
    );
}

#[test]
fn an_interrupted_installs_staging_counts_until_the_next_install_recovers_it() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    // No check runs here: the cache is fresh.
    fresh_cache(&sandbox, VERSION);
    let home = sandbox.path("home");
    let versions = sandbox.versions();
    let staging = |pid: u32| {
        let dir = versions.join(format!(".0.8.1.{pid}"));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir.join("af"), &"x".repeat(64 * 1024));
        dir
    };
    let sleeper = || {
        std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap()
    };
    // An installer interrupted after it began staging: killed, so its process is gone.
    let mut killed = sleeper();
    let abandoned = staging(killed.id());
    killed.kill().unwrap();
    killed.wait().unwrap();
    // `install.sh` staging now: it takes no lock, but its process runs.
    let mut running = sleeper();
    let live = staging(running.id());

    let storage = headless(&sandbox, af_binary(), &home, &["storage", "--json"]);
    let document = storage_document(&storage);
    let entry = |dir: &Path| {
        let name = dir.file_name().unwrap().to_str().unwrap().to_string();
        document["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|found| {
                found["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with(&name))
            })
            .unwrap_or_else(|| panic!("{name} is not counted: {document}"))
            .clone()
    };
    let (abandoned_entry, live_entry) = (entry(&abandoned), entry(&live));
    assert_eq!(abandoned_entry["kind"], "version");
    assert!(abandoned_entry["bytes"].as_u64().unwrap() > 0);
    assert!(abandoned_entry.get("in_use").is_none(), "{abandoned_entry}");
    assert_eq!(live_entry["in_use"], "staged by a running installer");

    // The next install recovers what the killed one left, and only that.
    let install = headless(&sandbox, af_binary(), &home, &["self", "install", "0.8.1"]);
    assert!(install.status.success(), "{}", err(&install));
    assert!(sandbox.versions().join("0.8.1/af").is_file());
    assert!(!abandoned.exists(), "the abandoned staging is recovered");
    assert!(
        live.join("af").is_file(),
        "a live installer's staging is kept"
    );
    running.kill().unwrap();
    running.wait().unwrap();
}

#[test]
fn an_update_notice_an_update_back_to_its_version_superseded_is_never_shown() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");
    std::fs::create_dir_all(&home).unwrap();
    let operator = |args: &[&str]| {
        let output = sandbox
            .command(&real)
            .args(args)
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", err(&output));
    };
    operator(&["self", "install", VERSION]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");

    // A headless command's check updates the default to `newer` and caches the notice.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_cache(&sandbox, "the activation", |text| {
        auto_updated_to(text).as_deref() == Some(newer.as_str())
    });
    wait_for_check_to_exit(&sandbox);
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    // Before the next command on a terminal, the operator rolls back, then updates to `newer`
    // again: the default is the version the notice names, but by the operator's later choice,
    // not by the activation the notice announces. It is cleared unshown.
    operator(&["self", "rollback"]);
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    operator(&["self", "update", "--version", newer.as_str()]);
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("updated the default"), "{shown}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert_eq!(auto_updated_to(&cache), None, "{cache}");
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert_eq!(scheduled(&sandbox), 1, "a fresh cache is not refreshed");
}

#[test]
fn an_uninstall_refuses_while_a_background_install_runs_and_a_later_check_recreates_nothing() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let stall = sandbox.path("stall");
    sandbox.publish_stalled(&newer, &stall);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    write(&config_file(&sandbox), "[self]\nauto_update = \"always\"\n");
    let home = sandbox.path("home");
    let uninstall = |args: &[&str]| {
        sandbox
            .command(&real)
            .args(["self", "uninstall"])
            .args(args)
            .current_dir(&home)
            .output()
            .unwrap()
    };

    // A headless command's check finds `newer`, fetches and verifies it, and stalls before it
    // publishes.
    let first = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&first);
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_path(&stall.join("reached"), "the background install");

    // Uninstall, with and without --purge, refuses at once rather than wait for the release
    // source, and removes nothing.
    for purge in [false, true] {
        let args: &[&str] = if purge { &["--purge"] } else { &[] };
        let refused = uninstall(args);
        assert!(!refused.status.success(), "{args:?}: {}", out(&refused));
        assert!(
            err(&refused).contains("a background update check is running now"),
            "{args:?}: {}",
            err(&refused)
        );
        assert!(real.is_file(), "{args:?}");
        assert!(config_file(&sandbox).is_file(), "{args:?}");
        assert!(sandbox.path("state/af/self.toml").is_file(), "{args:?}");
    }
    assert!(!stall.join("expired").exists());

    // Released, the check publishes and activates `newer`, and leaves.
    write(&stall.join("open"), "");
    wait_for_cache(&sandbox, "the activation", |text| {
        auto_updated_to(text).as_deref() == Some(newer.as_str())
    });
    wait_for_check_to_exit(&sandbox);
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    // Now the uninstall and its purge go through.
    let purged = uninstall(&["--purge"]);
    assert!(purged.status.success(), "{}", err(&purged));
    for gone in ["bin/af", "data/af", "state/af", "cache/af", "config/af"] {
        assert!(
            std::fs::symlink_metadata(sandbox.path(gone)).is_err(),
            "{gone} is left"
        );
    }

    // A check scheduled before the uninstall that starts only now finds no check lock to take,
    // and recreates nothing.
    let late = sandbox
        .command(af_binary())
        .args(["self", "refresh-check"])
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(late.status.success(), "{}", err(&late));
    for gone in ["data/af", "state/af", "cache/af"] {
        assert!(
            std::fs::symlink_metadata(sandbox.path(gone)).is_err(),
            "the late check recreated {gone}"
        );
    }
}

#[test]
fn a_check_whose_state_cannot_be_written_is_still_throttled_by_check_every() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    let home = sandbox.path("home");
    // The cache can be written, but the state cannot be replaced: its path is a directory.
    let state = sandbox.path("state/af/self.toml");
    std::fs::create_dir_all(&state).unwrap();

    let first = headless(&sandbox, af_binary(), &home, &["storage", "--json"]);
    storage_document(&first);
    assert!(err(&first).is_empty(), "{}", err(&first));
    assert_eq!(scheduled(&sandbox), 1, "a missing cache is due a check");
    // The query answered and the state's write failed: the attempt and its answer are cached.
    let cache = wait_for_latest(&sandbox, &newer);
    assert!(checked_at(&cache) > 0, "{cache}");
    assert!(!cache.contains("auto_updated"), "{cache}");
    wait_for_check_to_exit(&sandbox);
    assert!(state.is_dir(), "the state was replaced");

    // Until `check_every` passes, no further command asks the release source.
    for _ in 0..2 {
        let again = headless(&sandbox, af_binary(), &home, &["storage", "--json"]);
        storage_document(&again);
        assert!(err(&again).is_empty(), "{}", err(&again));
    }
    assert_eq!(
        scheduled(&sandbox),
        1,
        "a check whose state could not be written is throttled too"
    );
}

#[test]
fn a_command_never_waits_for_the_versions_lock_to_schedule_its_check() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");
    // `af self prune` holds the versions lock for as long as its removals take.
    let prune = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sandbox.versions().join(".lock"))
        .unwrap();
    rustix::fs::flock(&prune, rustix::fs::FlockOperation::LockExclusive).unwrap();

    // A due headless --json command prints its document and finishes without waiting: it leaves
    // the check to a later command.
    let mut command = sandbox.command(&real);
    command
        .args(["storage", "--json"])
        .current_dir(&home)
        .env("AF_TEST_SELF_CHECK_LOG", check_log(&sandbox));
    let held = within_a_minute(command, "the command waited for the versions lock");
    storage_document(&held);
    assert!(err(&held).is_empty(), "{}", err(&held));
    assert_eq!(scheduled(&sandbox), 0, "no check while the lock is held");
    assert!(!cache_file(&sandbox).with_extension("lock").exists());

    // Released, the next command schedules the check, which records what it found.
    drop(prune);
    let next = headless(&sandbox, &real, &home, &["storage", "--json"]);
    storage_document(&next);
    assert!(err(&next).is_empty(), "{}", err(&next));
    assert_eq!(scheduled(&sandbox), 1);
    wait_for_latest(&sandbox, &newer);
}

#[test]
fn a_terminal_command_that_finishes_after_a_purge_shows_and_recreates_nothing() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    sandbox.publish(&newer, false);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");
    // A stale cache naming a newer release, beside its check lock's file: a command finishing
    // now would show the notice and schedule a check.
    write(
        &cache_file(&sandbox),
        &format!(
            "{CACHE_SCHEMA}checked_at_epoch = 1\nlatest = \"{newer}\"\nchannel = \"stable\"\n"
        ),
    );
    write(&cache_file(&sandbox).with_extension("lock"), "");
    let fifo_path = sandbox.path("stdout.fifo");
    let (mut fifo, filled) = full_fifo(&fifo_path);

    // An eligible command starts with stderr on a terminal and the full FIFO as its stdout: it
    // cannot write its result, nor reach the notice and the check after it, until the test reads.
    let mut terminal = OnTerminal::start(&sandbox, &home, &fifo_path, &real, &["storage"]);

    // Meanwhile the operator uninstalls with --purge, and it goes through.
    let purged = sandbox
        .command(&real)
        .args(["self", "uninstall", "--purge"])
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(purged.status.success(), "{}", err(&purged));
    let managed = ["bin/af", "data/af", "state/af", "cache/af", "config/af"];
    for gone in managed {
        assert!(
            std::fs::symlink_metadata(sandbox.path(gone)).is_err(),
            "{gone} is left"
        );
    }

    // Read now, the command writes its result and finishes, after the purge.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut stdout = Vec::new();
    loop {
        let exited = terminal.child.try_wait().unwrap().is_some();
        read_available(&mut fifo, &mut stdout);
        if exited {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the command never finished writing its result"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (code, shown) = terminal.finish();
    assert_eq!(code, 0, "{shown}");
    assert!(stdout.len() > filled, "the command wrote no result");
    let result = String::from_utf8_lossy(&stdout[filled..]);
    assert!(result.contains("KIND"), "{result}");
    assert!(!result.contains("is available"), "{result}");
    assert!(!shown.contains("is available"), "{shown}");
    assert_eq!(
        scheduled(&sandbox),
        0,
        "a purged installation is never checked"
    );
    for gone in managed {
        assert!(
            std::fs::symlink_metadata(sandbox.path(gone)).is_err(),
            "the command recreated {gone}"
        );
    }
}

#[test]
fn an_update_notice_whose_clearing_fails_stays_unshown_on_a_terminal_until_it_can_be_cleared() {
    let newer = newer_release();
    let sandbox = Sandbox::new();
    let now = epoch_now();
    default_to(&sandbox, &newer);
    let cached = activated_cache(&sandbox, now, VERSION, &newer);
    write(&cache_file(&sandbox), &cached);
    write(&cache_file(&sandbox).with_extension("lock"), "");
    let notice = format!("af self: updated the default from {VERSION} to {newer}");
    let home = sandbox.path("home");
    // The cache stays readable, but a command cannot replace it: the shell makes a directory of
    // the temporary that the af it execs, with its process id, writes the replacement to.
    let stem = cache_file(&sandbox).with_extension("");
    let unreplaceable = || {
        program_on_terminal(
            &sandbox,
            &home,
            Path::new("/bin/sh"),
            &[
                OsStr::new("-c"),
                OsStr::new("mkdir \"$1.tmp.$$\" && shift && exec \"$@\""),
                OsStr::new("sh"),
                stem.as_os_str(),
                af_binary().as_os_str(),
                OsStr::new("storage"),
            ],
        )
    };
    // Silent on both streams while the notice cannot be cleared.
    for _ in 0..2 {
        let (code, shown, stdout) = unreplaceable();
        assert_eq!(code, 0, "{shown}");
        assert!(!shown.contains("updated the default"), "{shown}");
        assert!(stdout.contains("KIND"), "{stdout}");
        assert!(!stdout.contains("updated the default"), "{stdout}");
        assert_eq!(
            std::fs::read_to_string(cache_file(&sandbox)).unwrap(),
            cached,
            "the notice is kept for a later command"
        );
    }

    // Replaceable again: the next command on a terminal shows the notice exactly once, on stderr
    // and never in stdout, and clears it, and the rest of the cache stays.
    for entry in std::fs::read_dir(cache_file(&sandbox).parent().unwrap()).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("latest.tmp.")
        {
            std::fs::remove_dir(entry.path()).unwrap();
        }
    }
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown.matches(notice.as_str()).count(), 1, "{shown}");
    assert!(stdout.contains("KIND"), "{stdout}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert_eq!(auto_updated_to(&cache), None, "{cache}");
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert_eq!(checked_at(&cache), now, "{cache}");
    let (code, shown, stdout) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{shown}");
    assert!(!shown.contains("updated the default"), "{shown}");
    assert!(!stdout.contains("updated the default"), "{stdout}");
    assert_eq!(scheduled(&sandbox), 0, "a fresh cache is not refreshed");
}

#[test]
fn under_ask_a_terminal_is_asked_before_a_pin_is_installed_and_declining_runs_this_af() {
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    let digest = sandbox.publish("0.8.1", false);
    sandbox.sign("0.8.1", &signer, None);
    let repo = sandbox.pinned_repo("repo", &Sandbox::lock("0.8.1", Some(&digest)));
    let lock = std::fs::canonicalize(&repo).unwrap().join(".af/af.lock");
    fresh_cache(&sandbox, VERSION);
    let streams = tempfile::tempdir().unwrap();
    let stdout = streams.path().join("stdout");
    let ask = |answer: &str| {
        let mut terminal =
            OnTerminal::start(&sandbox, &repo, &stdout, common::af_binary(), &["storage"]);
        let prompt = terminal.wait_for("[y/N]");
        terminal.type_line(answer);
        let (code, shown) = terminal.finish();
        let written = String::from_utf8_lossy(&std::fs::read(&stdout).unwrap()).into_owned();
        (prompt, code, shown, written)
    };

    // The prompt names the version, the lock, and that the release is older than this af.
    let (prompt, code, shown, written) = ask("n");
    assert!(
        prompt.contains(&format!(
            "{} pins af 0.8.1, which is not installed",
            lock.display()
        )),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("OLDER than the running af {VERSION}")),
        "{prompt}"
    );
    // Declined: nothing installed, and this af runs the command after naming the step.
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown.contains("not confirmed at the prompt") && shown.contains("af self install 0.8.1"),
        "{shown}"
    );
    assert!(written.contains("KIND"), "{written}");
    assert!(!written.contains("fake af"), "{written}");
    assert!(!sandbox.versions().join("0.8.1").exists());

    // Confirmed: installed against the lock and the signature, then run.
    let (_, code, shown, written) = ask("y");
    assert_eq!(code, 0, "{shown}");
    assert!(
        written.contains("fake af 0.8.1 storage"),
        "{written}\n{shown}"
    );
    let receipt = std::fs::read_to_string(sandbox.versions().join("0.8.1/receipt.toml")).unwrap();
    assert!(
        receipt.contains("verified_by = \"lock+signature\""),
        "{receipt}"
    );
}

// ------------------------------------------------------------------------------------------
// A release check that cannot stall, records its failures and tells a pre-release user of the
// next pre-release (findings S1, S2, E7, I1).

/// The binary under test against GitHub as a fake `curl` answers for it, from the release
/// directory, with `path` as the whole `PATH`: no `gh` unless a test puts one there.
fn over_curl(sandbox: &Sandbox, path: &OsStr, args: &[&str]) -> std::process::Command {
    let mut command = sandbox.command(af_binary());
    command
        .args(args)
        .current_dir(sandbox.path("home"))
        .env_remove("AF_RELEASE_SOURCE")
        .env("PATH", path)
        .env("FAKE_RELEASES", sandbox.path("releases"))
        .env("FAKE_REPO", "owner/repo")
        .env("FAKE_CURL_LOG", sandbox.path("curl.log"));
    write(&config_file(sandbox), "[self]\nsource = \"owner/repo\"\n");
    command
}

/// A tool directory holding `curl` as `script` and the tools a fake needs.
fn curl_tools(sandbox: &Sandbox, script: &str) -> PathBuf {
    let tools = common::tool_dir(
        &sandbox.path("fakes"),
        &["sh", "sleep", "cp", "basename", "cat", "tar", "gzip"],
    );
    common::executable(&tools.join("curl"), script);
    tools
}

/// A `curl` that logs its arguments and then never answers.
const STALLED_CURL: &str = "#!/bin/sh\necho \"$*\" >> \"$FAKE_CURL_LOG\"\nsleep 600\n";

/// Finding S1: every `curl` of the check is bounded (5 s to connect, 30 s to list), and af ends
/// one that outlives its limit: a fake endpoint that never answers costs the deadline, not the
/// command, and the failure says so.
#[test]
fn a_release_endpoint_that_never_answers_is_bounded() {
    let sandbox = Sandbox::new();
    let tools = curl_tools(&sandbox, STALLED_CURL);
    let started = Instant::now();
    let output = over_curl(&sandbox, tools.as_os_str(), &["self", "update", "--check"])
        .env("AF_TEST_SELF_NETWORK_DEADLINE_MS", "1500")
        .output()
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(1), "{}", err(&output));
    assert!(
        err(&output).contains("curl did not answer within 2 s and was stopped")
            && err(&output).contains("check the network and retry"),
        "{}",
        err(&output)
    );
    let calls = std::fs::read_to_string(sandbox.path("curl.log")).unwrap();
    assert!(
        calls.contains("--connect-timeout 5 --max-time 30 --retry 3 --retry-max-time 30"),
        "{calls}"
    );

    // The detached check records the failed attempt and its reason, and a status shows it.
    write(
        &cache_file(&sandbox),
        &format!("{CACHE_SCHEMA}checked_at_epoch = 1\n"),
    );
    let mut check = over_curl(&sandbox, tools.as_os_str(), &["self", "refresh-check"]);
    let lock = cache_file(&sandbox).with_extension("lock");
    write(&lock, "");
    let checked = check
        .env("AF_TEST_SELF_NETWORK_DEADLINE_MS", "1500")
        .output()
        .unwrap();
    assert!(!checked.status.success(), "{}", out(&checked));
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(attempted_at(&cache) > 1, "{cache}");
    assert_eq!(checked_at(&cache), 1, "{cache}");
    assert!(cache.contains("did not answer within 2 s"), "{cache}");
}

/// Finding S2: a check that holds `latest.lock` for over an hour is reported with the command
/// that clears it, by status and by `af self update --check`, and it is no check: the cache does
/// not move.
#[test]
fn a_release_check_stalled_for_over_an_hour_is_reported_and_is_no_check() {
    let sandbox = Sandbox::new();
    let newer = newer_release();
    sandbox.publish(&newer, false);
    write(
        &cache_file(&sandbox),
        &format!("{CACHE_SCHEMA}checked_at_epoch = 1\n"),
    );
    let lock_path = cache_file(&sandbox).with_extension("lock");
    let since = epoch_now() - 2 * 3600;
    write(
        &lock_path,
        &format!("started_at_epoch = {since}\npid = 1\n"),
    );
    let lock = std::fs::File::open(&lock_path).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let home = sandbox.path("home");

    let status = headless(&sandbox, af_binary(), &home, &["self", "status"]);
    assert!(status.status.success(), "{}", err(&status));
    // af resolves the roots it keeps state under once, so the fix names the canonical path
    // (macOS `/var` is `/private/var`).
    let expected = format!(
        "check:      a release check has been running since {}; fix: rm {}",
        iso(since),
        std::fs::canonicalize(&lock_path).unwrap().display()
    );
    assert!(out(&status).contains(&expected), "{}", out(&status));
    let json = headless(&sandbox, af_binary(), &home, &["self", "status", "--json"]);
    let document: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &document);
    assert_eq!(document["check_stalled_since"], iso(since));
    // The lock and the command that clears it are fields, the same as the text's fix.
    let canonical = std::fs::canonicalize(&lock_path).unwrap();
    assert_eq!(document["check_lock"], canonical.display().to_string());
    assert_eq!(
        document["next_action"],
        format!("rm {}", canonical.display())
    );

    let check = headless(&sandbox, af_binary(), &home, &["self", "update", "--check"]);
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert!(
        err(&check).contains("a release check has been running since"),
        "{}",
        err(&check)
    );
    // Neither the status's scheduled check nor the inline one counted as a check.
    std::thread::sleep(Duration::from_millis(300));
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert_eq!(checked_at(&cache), 1, "{cache}");
    assert_eq!(attempted_at(&cache), 0, "{cache}");
    drop(lock);
}

/// The UTC time a status prints for `secs`.
fn iso(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Finding S2: a failing release source leaves its attempt and reason in the cache, status
/// prints them beside the last good check, status schedules the detached check itself when one
/// is due, and `--refresh` runs it inline.
#[test]
fn status_shows_a_failed_attempt_and_schedules_or_refreshes_the_check() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    // The source is down, and the last good check, long ago, found nothing newer.
    std::fs::remove_dir(sandbox.path("releases")).unwrap();
    write(
        &cache_file(&sandbox),
        &format!("{CACHE_SCHEMA}checked_at_epoch = 1\nchannel = \"stable\"\n"),
    );
    write(&cache_file(&sandbox).with_extension("lock"), "");

    let refreshed = headless(
        &sandbox,
        af_binary(),
        &home,
        &["self", "status", "--refresh"],
    );
    assert!(refreshed.status.success(), "{}", err(&refreshed));
    assert!(
        err(&refreshed).contains("af self: the release check failed: reading "),
        "{}",
        err(&refreshed)
    );
    let line = out(&refreshed)
        .lines()
        .find(|line| line.starts_with("last check: "))
        .unwrap()
        .to_string();
    assert!(
        line.starts_with("last check: 1970-01-01T00:00:01Z · last attempt ")
            && line.contains(" failed: reading "),
        "{line}"
    );
    assert_eq!(scheduled(&sandbox), 0, "the refresh ran inline");
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(
        attempted_at(&cache) > 1 && cache.contains("last_error"),
        "{cache}"
    );

    // Once `check_every` has passed, status schedules the detached check itself.
    write(
        &cache_file(&sandbox),
        &format!("{CACHE_SCHEMA}checked_at_epoch = 1\nattempted_at_epoch = 2\n"),
    );
    let status = headless(&sandbox, af_binary(), &home, &["self", "status", "--json"]);
    assert!(status.status.success(), "{}", err(&status));
    let document: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &document);
    assert_eq!(document["schema"], "af/self-status@3");
    assert_eq!(scheduled(&sandbox), 1, "a due check is scheduled by status");
    // Offline, neither.
    let offline = sandbox
        .command(af_binary())
        .args(["self", "status", "--refresh"])
        .current_dir(&home)
        .env("AF_SELF_OFFLINE", "1")
        .env("AF_TEST_SELF_CHECK_LOG", check_log(&sandbox))
        .output()
        .unwrap();
    assert!(offline.status.success(), "{}", err(&offline));
    assert!(err(&offline).contains("offline"), "{}", err(&offline));
    assert_eq!(scheduled(&sandbox), 1);
}

/// Finding E7: a pre-release user hears of the next pre-release whatever the channel, and the
/// newest stable release, older than the one running, is never printed as simply `latest`.
#[test]
fn a_pre_release_user_hears_of_the_next_pre_release() {
    let running = semver::Version::parse(VERSION).unwrap();
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    let stable = format!("{}.{}.0", running.major, running.minor.saturating_sub(1));
    std::fs::create_dir_all(sandbox.release_dir(&stable)).unwrap();
    if running.pre.is_empty() {
        // A stable af below the newest stable one sees `latest stable` qualified when above it.
        let status = sandbox.refresh_check(af_binary()).output().unwrap();
        assert!(status.status.success(), "{}", err(&status));
        let shown = headless(&sandbox, af_binary(), &home, &["self", "status"]);
        assert!(
            out(&shown).contains(&format!("latest stable {stable}")),
            "{}",
            out(&shown)
        );
        return;
    }
    let next = format!(
        "{}.{}.{}-rc.999",
        running.major, running.minor, running.patch
    );
    std::fs::create_dir_all(sandbox.release_dir(&next)).unwrap();
    let checked = sandbox.refresh_check(af_binary()).output().unwrap();
    assert!(checked.status.success(), "{}", err(&checked));
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(cache.contains(&format!("latest = \"{stable}\"")), "{cache}");
    assert!(
        cache.contains(&format!("latest_prerelease = \"{next}\"")),
        "{cache}"
    );
    let shown = headless(&sandbox, af_binary(), &home, &["self", "status"]);
    assert!(
        out(&shown).contains(&format!(
            "latest stable {stable} · latest pre-release {next} (you run {VERSION}: af self \
             update --rc)"
        )),
        "{}",
        out(&shown)
    );
    assert!(
        !out(&shown).contains(&format!("· latest {stable}")),
        "{}",
        out(&shown)
    );
    let check = headless(&sandbox, af_binary(), &home, &["self", "update", "--check"]);
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    assert_eq!(
        out(&check).trim(),
        format!("af {next} is available (running {VERSION}) — af self update --rc")
    );
    // On a terminal, the notice names the same command.
    let (code, stderr, _) = on_terminal(&sandbox, &["storage"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains(&format!(
            "af {next} is available (running {VERSION}) — af self update --rc"
        )),
        "{stderr}"
    );
}

/// C3 item 5: an explicit `af self update --check` that fails is recorded as the last attempt
/// with its cause, as a detached check's is, so status shows it.
#[test]
fn a_failed_explicit_check_is_recorded_as_the_last_attempt() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    std::fs::remove_dir(sandbox.path("releases")).unwrap();
    let check = headless(&sandbox, af_binary(), &home, &["self", "update", "--check"]);
    assert_eq!(check.status.code(), Some(1), "{}", err(&check));
    let status = headless(&sandbox, af_binary(), &home, &["self", "status", "--json"]);
    assert!(status.status.success(), "{}", err(&status));
    let document: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    crate::schemas::valid(&crate::schemas::validator("self-status-v3.json"), &document);
    assert!(document["last_attempt"].is_string(), "{document}");
    let cause = document["last_error"].as_str().unwrap_or_default();
    assert!(cause.starts_with("reading "), "{document}");
    assert!(document["last_check"].is_null(), "{document}");
    let shown = headless(&sandbox, af_binary(), &home, &["self", "status"]);
    let line = out(&shown)
        .lines()
        .find(|line| line.starts_with("last check: "))
        .unwrap_or_default()
        .to_string();
    assert!(
        line.starts_with("last check: never · last attempt ")
            && line.contains(&format!(" failed: {cause}")),
        "{line}"
    );
}

/// C3 item 4: on the stable channel, an explicit `--check --rc` records the pre-release it found
/// as `latest_prerelease` only: `latest` stays the stable channel's newest, the cache names the
/// stable channel, and status still names the install command.
#[test]
fn an_explicit_rc_check_on_the_stable_channel_keeps_the_stable_latest() {
    let running = semver::Version::parse(VERSION).unwrap();
    let sandbox = Sandbox::new();
    let home = sandbox.path("home");
    write(&config_file(&sandbox), "[self]\nchannel = \"stable\"\n");
    let stable = format!("{}.{}.0", running.major, running.minor.saturating_sub(1));
    let next = format!("{}.{}.0-rc.999", running.major, running.minor + 1);
    for version in [&stable, &next] {
        std::fs::create_dir_all(sandbox.release_dir(version)).unwrap();
    }
    let check = headless(
        &sandbox,
        af_binary(),
        &home,
        &["self", "update", "--check", "--rc"],
    );
    assert_eq!(check.status.code(), Some(10), "{}", err(&check));
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(cache.contains(&format!("latest = \"{stable}\"")), "{cache}");
    assert!(
        cache.contains(&format!("latest_prerelease = \"{next}\"")),
        "{cache}"
    );
    assert!(cache.contains("channel = \"stable\""), "{cache}");
    let shown = headless(&sandbox, af_binary(), &home, &["self", "status"]);
    assert!(
        out(&shown).contains(&format!(
            "latest pre-release {next} (you run {VERSION}: af self update --rc)"
        )),
        "{}",
        out(&shown)
    );
    assert!(
        !out(&shown).contains(&format!("latest pre-release {next} ·")),
        "{}",
        out(&shown)
    );
    let status = headless(&sandbox, af_binary(), &home, &["self", "status", "--json"]);
    let document: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(document["latest"], stable.as_str(), "{document}");
    assert_eq!(document["next_action"], "af self update --rc", "{document}");
}

/// Finding S2: `af self update --check` honours AF_SELF_OFFLINE: it asks nothing, says so and
/// succeeds.
#[test]
fn an_offline_update_check_asks_nothing_and_succeeds() {
    let sandbox = Sandbox::new();
    let tools = curl_tools(&sandbox, STALLED_CURL);
    let output = over_curl(&sandbox, tools.as_os_str(), &["self", "update", "--check"])
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", err(&output));
    assert!(
        out(&output).starts_with("offline: check skipped"),
        "{}",
        out(&output)
    );
    assert!(!sandbox.path("curl.log").exists(), "curl was asked");
}

/// Finding I1: the anonymous route guards itself. With an empty HOME and no `gh` on PATH,
/// `af self update --check` against a fake release index exits 0 or 10, never 1; when the
/// anonymous route is refused, the real reason (the HTTP status) comes before any `gh auth
/// login` hint.
#[test]
fn the_anonymous_route_needs_no_gh_and_says_its_real_reason() {
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.release_dir(&newer_release())).unwrap();
    let tools = curl_tools(&sandbox, common::FAKE_CURL);
    assert!(!tools.join("gh").exists(), "no gh on PATH");
    assert!(
        std::fs::read_dir(sandbox.path("home"))
            .unwrap()
            .next()
            .is_none(),
        "an empty HOME"
    );
    let check = over_curl(&sandbox, tools.as_os_str(), &["self", "update", "--check"])
        .output()
        .unwrap();
    assert!(
        matches!(check.status.code(), Some(0 | 10)),
        "{:?}: {}",
        check.status,
        err(&check)
    );
    assert!(
        std::fs::read_to_string(sandbox.path("curl.log"))
            .unwrap()
            .contains("https://api.github.com/repos/owner/repo/releases?per_page=100"),
        "the anonymous route was asked"
    );

    let refused = over_curl(&sandbox, tools.as_os_str(), &["self", "update", "--check"])
        .env("FAKE_CURL_STATUS", "404")
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{}", out(&refused));
    let stderr = err(&refused);
    let status = stderr.find("HTTP 404").expect(&stderr);
    let hint = stderr.find("gh auth login").expect(&stderr);
    assert!(status < hint, "{stderr}");
    assert!(stderr.contains("GitHub CLI is not installed"), "{stderr}");
}

/// GA 21: `af self update`, `af self channel`, and `af self rollback` always fail closed on
/// unfinished work or unproven Store ownership — even on an interactive terminal supplying
/// `"yes\n"` — leaving binaries and Stores untouched, while safe alongside `af self install`
/// preserves the old default and Stores and clean completion enables upgrade & rollback.
#[test]
fn interactive_update_cancellation_mutates_nothing_and_confirmed_upgrade_rolls_back_cleanly() {
    let newer = newer_release();
    let keys = tempfile::tempdir().unwrap();
    let signer = Signer::new(keys.path());
    let sandbox = Sandbox::new().with_key(&signer);
    sandbox.publish(&newer, false);
    sandbox.sign(&newer, &signer, None);
    let real = sandbox.adopt_real_binary();
    let home = sandbox.path("home");

    // Set VERSION as the initial managed default.
    let activate = headless(
        &sandbox,
        &real,
        &home,
        &["self", "update", "--version", VERSION],
    );
    assert!(activate.status.success(), "{}", err(&activate));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));

    // Create a real unfinished Task under VERSION using an isolated fixture repo & Store.
    let fixture_root = sandbox.path("task-fixture");
    std::fs::create_dir_all(&fixture_root).unwrap();
    let (repo, task_state) = crate::task_gc::fixture(&fixture_root);
    let opened = sandbox
        .command(&real)
        .current_dir(&repo)
        .args(["task", "start", "--file", "gc-older.json", "--state"])
        .arg(&task_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(opened.status.success(), "{}", err(&opened));
    let opened_doc: serde_json::Value = serde_json::from_slice(&opened.stdout).unwrap();
    let plan_id = opened_doc["plan_id"].as_str().unwrap().to_string();

    // Also place an unfinished AFL run in the sandbox's AFL Store.
    let afl_dir = sandbox.path("state/afl");
    std::fs::create_dir_all(&afl_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&afl_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let afl_db = afl_dir.join("runs.sqlite");
    {
        let mut store = afl_engine::storage::Store::create(&afl_db).unwrap();
        store
            .record_run(
                "interactive-afl-1",
                &afl_engine::storage::RunHeader {
                    pin_digest: "sha256:fixture".into(),
                    bytes: b"{}".to_vec(),
                },
            )
            .unwrap();
    }
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-wal"));
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-shm"));

    let task_db = task_state.join("events.sqlite");
    let task_before = common::sha256_hex(&std::fs::read(&task_db).unwrap());
    let afl_before = common::sha256_hex(&std::fs::read(&afl_db).unwrap());
    let self_state_before = std::fs::read(sandbox.path("state/af/self.toml")).unwrap();

    // Step 1: Background `auto_update = "always"` caches `latest` but MUST NOT silently switch
    // the default while unfinished work exists.
    write(
        &config_file(&sandbox),
        "[self]\nauto_update = \"always\"\ncheck_every = \"1s\"\n",
    );
    let bg = sandbox.refresh_check(&real).output().unwrap();
    assert!(bg.status.success(), "{}", err(&bg));
    let cache = std::fs::read_to_string(cache_file(&sandbox)).unwrap();
    assert!(cache.contains(&format!("latest = \"{newer}\"")), "{cache}");
    assert!(
        !cache.contains("[auto_updated]"),
        "background auto_update must not activate over unfinished work: {cache}"
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(!sandbox.versions().join(&newer).exists());
    // Restore default notify policy so only explicit update runs below.
    write(&config_file(&sandbox), "[self]\nauto_update = \"notify\"\n");
    let self_state_after_bg = std::fs::read(sandbox.path("state/af/self.toml")).unwrap();

    // Step 2: Interactive PTY `af self update` MUST ALWAYS fail closed — even when interactive
    // stdin supplies `"yes\n"` or `"y\n"` (and `"n\n"` / `""`) — with ZERO prompt and ZERO mutation!
    let streams = tempfile::tempdir().unwrap();
    let stdout = streams.path().join("stdout");
    for input in ["yes\n", "y\n", "n\n", "\n"] {
        let _ = std::fs::remove_file(&stdout);
        let (code, shown) = OnTerminal::start_with_input(
            &sandbox,
            &home,
            &stdout,
            &real,
            &["self", "update"],
            Some(input),
        )
        .finish();
        let written = String::from_utf8_lossy(&std::fs::read(&stdout).unwrap()).into_owned();
        assert_eq!(code, 1, "input {input:?}: {shown}");
        assert!(
            !shown.contains("[y/N]"),
            "blocked transition must never prompt for interactive bypass: {shown}"
        );
        assert!(
            shown.contains("refusing update")
                && shown.contains("gc-older")
                && shown.contains("interactive-afl-1")
                && shown.contains("Safe choices:")
                && shown.contains(&format!("af self install {newer}"))
                && shown.contains("No implicit Store migration")
                && shown.contains("nothing was changed"),
            "input {input:?}: {shown}"
        );
        assert!(written.is_empty(), "{written}");
        assert!(!sandbox.versions().join(&newer).exists());
        assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
        assert_eq!(
            std::fs::read(sandbox.path("state/af/self.toml")).unwrap(),
            self_state_after_bg
        );
        assert_eq!(
            common::sha256_hex(&std::fs::read(&task_db).unwrap()),
            task_before
        );
        assert_eq!(
            common::sha256_hex(&std::fs::read(&afl_db).unwrap()),
            afl_before
        );
    }
    assert!(
        !self_state_before.is_empty(),
        "initial activation history existed"
    );

    // Step 3: Safe Choice #2 (`af self install <newer>`) installs and verifies `<newer>`
    // alongside `VERSION` while keeping `VERSION` as default and all Stores untouched.
    let alongside = headless(&sandbox, &real, &home, &["self", "install", &newer]);
    assert!(alongside.status.success(), "{}", err(&alongside));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(sandbox.versions().join(&newer).join("af").is_file());
    assert!(sandbox.versions().join(VERSION).join("af").is_file());
    let receipt =
        std::fs::read_to_string(sandbox.versions().join(&newer).join("receipt.toml")).unwrap();
    assert!(receipt.contains("verified_by = \"minisign\""), "{receipt}");
    assert_eq!(
        common::sha256_hex(&std::fs::read(&task_db).unwrap()),
        task_before
    );
    assert_eq!(
        common::sha256_hex(&std::fs::read(&afl_db).unwrap()),
        afl_before
    );

    // Step 4: Finish `gc-older` cleanly on `VERSION` and clear the AFL fixture; now `af self update`
    // succeeds cleanly (zero blocking work) and switches default to `<newer>`.
    let finished = sandbox
        .command(&real)
        .current_dir(&repo)
        .args([
            "task",
            "run",
            "gc-older",
            "--confirm-plan",
            &plan_id,
            "--state",
        ])
        .arg(&task_state)
        .arg("--json")
        .env("AF_SELF_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(finished.status.success(), "{}", err(&finished));
    let finished_doc: serde_json::Value = serde_json::from_slice(&finished.stdout).unwrap();
    assert_eq!(finished_doc["result"]["acceptance"], "satisfied");

    std::fs::remove_dir_all(&afl_dir).unwrap();
    let clean_update = headless(&sandbox, &real, &home, &["self", "update"]);
    assert!(clean_update.status.success(), "{}", err(&clean_update));
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    // Step 5: Re-introduce an unproven-writer AFL run (`afl/store@38`); BOTH headless AND
    // interactive PTY `af self rollback` supplying `"yes\n"` MUST refuse fail-closed with ZERO
    // mutation!
    std::fs::create_dir_all(&afl_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&afl_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    {
        let mut store = afl_engine::storage::Store::create(&afl_db).unwrap();
        store
            .record_run(
                "interactive-afl-2",
                &afl_engine::storage::RunHeader {
                    pin_digest: "sha256:fixture".into(),
                    bytes: b"{}".to_vec(),
                },
            )
            .unwrap();
    }
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-wal"));
    let _ = std::fs::remove_file(afl_dir.join("runs.sqlite-shm"));
    let afl2_before = common::sha256_hex(&std::fs::read(&afl_db).unwrap());

    let refused_rollback = sandbox
        .command(&real)
        .args(["self", "rollback"])
        .current_dir(&home)
        .env("AF_TEST_RUNNING_VERSION", &newer)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        refused_rollback.status.code(),
        Some(1),
        "{}",
        out(&refused_rollback)
    );
    assert!(
        err(&refused_rollback).contains("refusing rollback")
            && err(&refused_rollback).contains("interactive-afl-2")
            && err(&refused_rollback).contains("nothing was changed"),
        "{}",
        err(&refused_rollback)
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));

    let rollback_stdout = streams.path().join("rollback-stdout");
    let (rb_code, rb_shown) = OnTerminal::start_with_input(
        &sandbox,
        &home,
        &rollback_stdout,
        &real,
        &["self", "rollback"],
        Some("yes\n"),
    )
    .finish();
    assert_eq!(rb_code, 1, "{rb_shown}");
    assert!(
        !rb_shown.contains("[y/N]")
            && rb_shown.contains("refusing rollback")
            && rb_shown.contains("interactive-afl-2")
            && rb_shown.contains("nothing was changed"),
        "{rb_shown}"
    );
    assert_eq!(sandbox.default_target().as_deref(), Some(newer.as_str()));
    assert_eq!(
        common::sha256_hex(&std::fs::read(&afl_db).unwrap()),
        afl2_before
    );

    // Step 6: Once the unproven AFL Store is cleared, clean `af self rollback` restores `VERSION`!
    std::fs::remove_dir_all(&afl_dir).unwrap();
    let ok_rollback = headless(&sandbox, &real, &home, &["self", "rollback"]);
    assert!(ok_rollback.status.success(), "{}", err(&ok_rollback));
    assert_eq!(sandbox.default_target().as_deref(), Some(VERSION));
    assert!(
        out(&ok_rollback).contains(&format!("af {VERSION} is the default again")),
        "{}",
        out(&ok_rollback)
    );
}
