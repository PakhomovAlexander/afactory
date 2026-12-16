use std::io::{Read, Write};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

mod capture;
mod control;
mod drain;
pub mod host;
pub mod json_stream;
mod live;
mod observe;
pub mod reap;
mod reaper;
mod rusage;
pub mod sample;
mod spawn;

use capture::{Caps, captured_inner, run_supervised_inner};
pub use capture::{
    SupervisedCapture, run_supervised_captured, run_supervised_captured_bounded,
    run_supervised_captured_bounded_observed,
    run_supervised_captured_bounded_observed_at_admission,
    run_supervised_captured_bounded_settling_until, run_supervised_captured_bounded_until,
    run_supervised_captured_cancellable, run_supervised_captured_cancellable_with_policy,
    run_supervised_captured_observed, run_supervised_captured_streaming,
    run_supervised_captured_with_policy,
};
use drain::{collect_after_kill, collect_stderr, drain_async};
pub use live::{kill_live_process_groups, live_process_groups};
pub use observe::{ObservedChunk, ObservedOutput, ObservedStream, OutputObserver, observer};
pub use reaper::{TREE_VARIABLE, descendant_cleanup_fallback};
pub use rusage::Rusage;
pub use spawn::{SpawnAdmission, spawn, spawn_checked};

const STDIN_EXIT_GRACE: Duration = Duration::from_millis(500);
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// The most bytes of one drained stdout or stderr stream supervision keeps resident: 64 MiB.
/// Past it a drain keeps reading and discards, so the child never blocks on a full pipe, and
/// counts what it discarded ([`Truncation`]). Every `run_supervised_captured*` call caps both
/// streams here unless it names a smaller cap ([`run_supervised_captured_bounded`]); a check's
/// or a Worker's output is evidence, and a stream without end must not grow the kernel until it
/// is killed for memory. The buffered `run_supervised*` calls whose stdout is a trusted tool's
/// whole answer, parsed as one document (git plumbing), cap only stderr.
pub const MAX_CAPTURED_STREAM_BYTES: usize = 64 * 1024 * 1024;

/// The streams a supervised process wrote more to than their cap kept. Each `Some` is the
/// stream's total byte count, of which only the first `cap` bytes were kept.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Truncation {
    pub stdout: Option<u64>,
    pub stderr: Option<u64>,
    /// The cap that applied to the truncated stream.
    pub cap: usize,
}

impl Truncation {
    pub fn is_truncated(&self) -> bool {
        self.stdout.is_some() || self.stderr.is_some()
    }

    /// One clause per truncated stream, naming its total and the cap; `None` when nothing was
    /// truncated.
    pub fn reason(&self) -> Option<String> {
        let cap = size_text(self.cap);
        let streams: Vec<String> = [("stdout", self.stdout), ("stderr", self.stderr)]
            .into_iter()
            .filter_map(|(stream, total)| {
                total.map(|total| {
                    format!(
                        "{stream} was truncated at the {cap} output cap: it wrote {total} bytes, \
                         of which only the first {cap} were kept"
                    )
                })
            })
            .collect();
        (!streams.is_empty()).then(|| streams.join("; "))
    }
}

/// A cap as a person reads it: whole MiB or KiB when it is one, bytes otherwise.
fn size_text(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

/// The parent's `PATH` with every entry that is not an existing absolute directory removed,
/// each kept entry canonical: no empty entry and no relative one, so a child never resolves a
/// program against its working directory, which for a Worker or a check is the candidate tree.
/// Attempts, local checks and Provider probes all start from it.
pub fn sanitized_path() -> std::ffi::OsString {
    sanitize_path(std::env::var_os("PATH"))
}

fn sanitize_path(path: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let directories = path
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|path| path.is_absolute())
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .filter(|path| path.is_dir());
    std::env::join_paths(directories).unwrap_or_default()
}

#[derive(Debug)]
pub enum SupervisedError {
    Cancelled,
    Spawn(std::io::Error),
    Wait(std::io::Error),
    /// The deadline ended the process. It was reaped: its id and resource use travel with
    /// the bytes it wrote.
    TimedOut {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        pid: Option<u32>,
        rusage: Option<Rusage>,
    },
    Stdin(std::io::Error),
    OutputRead {
        stream: &'static str,
        source: std::io::Error,
    },
    OutputHeld(&'static str),
}

impl std::fmt::Display for SupervisedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "process was cancelled"),
            Self::Spawn(error) => write!(f, "starting process: {error}"),
            Self::Wait(error) => write!(f, "waiting for process: {error}"),
            Self::TimedOut { .. } => write!(f, "process exceeded its deadline"),
            Self::Stdin(error) => write!(f, "delivering process input: {error}"),
            Self::OutputRead { stream, source } => {
                write!(f, "reading process {stream}: {source}")
            }
            Self::OutputHeld(stream) => {
                write!(f, "process {stream} pipe was still held after 5 seconds")
            }
        }
    }
}

impl std::error::Error for SupervisedError {}

pub struct SupervisedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// A descendant kept stderr open after the leader exited. Stdout remains complete evidence;
    /// callers may surface this flag as a diagnostic without discarding the answer.
    pub stderr_held: bool,
    /// The leader's process id.
    pub pid: Option<u32>,
    /// What the reaped leader used; `None` when the platform delivered nothing ([`Rusage`]).
    pub rusage: Option<Rusage>,
    /// The streams that wrote more than their cap kept.
    pub truncation: Truncation,
}

#[derive(Debug)]
pub enum SupervisedStreamError<E> {
    Process(SupervisedError),
    Input(E),
}

pub struct SupervisedDuplexOutput<I, R> {
    pub status: ExitStatus,
    pub input: Result<(), I>,
    pub output: R,
    pub stderr: Vec<u8>,
    pub stderr_held: bool,
    /// The leader's process id.
    pub pid: Option<u32>,
    /// What the reaped leader used; `None` when the platform delivered nothing ([`Rusage`]).
    pub rusage: Option<Rusage>,
    /// Whether stderr wrote more than [`MAX_CAPTURED_STREAM_BYTES`]; stdout is the caller's.
    pub truncation: Truncation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitPolicy {
    /// Preserve descendants after the leader exits; a held pipe becomes an observable failure.
    PreserveProcessGroup,
    /// End the entire process group when the leader exits, closing pipes held by background work.
    KillProcessGroup,
    /// [`ExitPolicy::KillProcessGroup`], and also end every descendant that left the group, a
    /// `setsid` child or a `set -m` job included, before the leader is reaped: for a run whose
    /// working tree is sealed afterwards (a shell Attempt, a local check). On Linux, while the
    /// supervisor is a child subreaper, an orphaned descendant becomes its child, is told from
    /// any other run's only by the [`TREE_VARIABLE`] value it inherited, and is killed and
    /// reaped: one that keeps that value is ended whatever its session or group, and one that
    /// clears or replaces it and leaves the group can outlive the run, as on other platforms. A
    /// run never ends a process another live run started. When the subreaper cannot be set, and
    /// on other platforms, this is the group kill alone, and a descendant in another session or
    /// group can outlive the run; on Linux [`descendant_cleanup_fallback`] says so. No security
    /// boundary: untrusted code runs in a container.
    KillDescendants,
}

impl ExitPolicy {
    fn kills_group(self) -> bool {
        matches!(self, Self::KillProcessGroup | Self::KillDescendants)
    }
}

/// Run one command in its own process group with an exact deadline and bounded pipe lifetimes.
pub fn run_supervised(
    command: &mut std::process::Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<SupervisedOutput, SupervisedError> {
    run_supervised_with_policy(command, input, timeout, ExitPolicy::PreserveProcessGroup)
}

pub fn run_supervised_with_policy(
    command: &mut std::process::Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
) -> Result<SupervisedOutput, SupervisedError> {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        None,
        None,
        Caps::PROTOCOL,
    )
    .into_result()
}

/// Run a bounded process while a caller streams its stdin without first materializing one large
/// input buffer. The writer may borrow caller state; process-group termination closes the pipe
/// before this function returns on any deadline or lifecycle failure.
pub fn run_supervised_streaming<E, F>(
    command: &mut std::process::Command,
    timeout: Duration,
    exit_policy: ExitPolicy,
    writer: F,
) -> Result<SupervisedOutput, SupervisedStreamError<E>>
where
    E: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), E> + Send,
{
    run_supervised_inner(command, Some(writer), timeout, exit_policy).into_result()
}

/// Run a bounded process with caller-defined streaming on both stdin and stdout. The callbacks
/// execute on the shared process boundary's scoped threads, so a protocol parser can keep one
/// object resident at a time while deadline and process-group policy remain centralized here.
pub fn run_supervised_duplex<I, R, F, G>(
    command: &mut std::process::Command,
    timeout: Duration,
    exit_policy: ExitPolicy,
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), I> + Send,
    G: FnOnce(&mut dyn Read) -> R + Send,
{
    run_supervised_duplex_inner(
        command,
        Instant::now() + timeout,
        exit_policy,
        &[],
        writer,
        reader,
    )
}

/// Cancelled work terminates the same owned process group as deadline expiration. Existing
/// callers retain the non-polling wait; only cancellable calls observe this flag every 20 ms.
pub fn run_supervised_duplex_cancellable<I, R, F, G>(
    command: &mut std::process::Command,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: &std::sync::atomic::AtomicBool,
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), I> + Send,
    G: FnOnce(&mut dyn Read) -> R + Send,
{
    run_supervised_duplex_inner(
        command,
        Instant::now() + timeout,
        exit_policy,
        &[cancellation],
        writer,
        reader,
    )
}

/// A duplex protocol may stop itself on malformed or excessive output while also observing
/// the caller's cancellation. Every signal terminates the same owned process group.
pub fn run_supervised_duplex_signals<I, R, F, G>(
    command: &mut std::process::Command,
    timeout: Duration,
    exit_policy: ExitPolicy,
    signals: &[&std::sync::atomic::AtomicBool],
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), I> + Send,
    G: FnOnce(&mut dyn Read) -> R + Send,
{
    run_supervised_duplex_inner(
        command,
        Instant::now() + timeout,
        exit_policy,
        signals,
        writer,
        reader,
    )
}

/// Duplex transport under an absolute deadline, including process launch time.
pub fn run_supervised_duplex_cancellable_until<I, R, F, G>(
    command: &mut std::process::Command,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: &std::sync::atomic::AtomicBool,
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), I> + Send,
    G: FnOnce(&mut dyn Read) -> R + Send,
{
    run_supervised_duplex_inner(
        command,
        deadline,
        exit_policy,
        &[cancellation],
        writer,
        reader,
    )
}

fn run_supervised_duplex_inner<I, R, F, G>(
    command: &mut std::process::Command,
    deadline: Instant,
    exit_policy: ExitPolicy,
    signals: &[&std::sync::atomic::AtomicBool],
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), I> + Send,
    G: FnOnce(&mut dyn Read) -> R + Send,
{
    let mut child = spawn_duplex(command, deadline, signals, Stdio::piped(), Stdio::piped())?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let mut stdout = child.stdout.take().expect("stdout was piped");
    supervise_duplex_child(
        child,
        deadline,
        exit_policy,
        signals,
        move || writer(&mut stdin),
        move || reader(&mut stdout),
    )
}

/// Supervise framed RPC on a private inherited Unix socket at descriptor zero. The child
/// has no ambient input and its stdout is discarded.
#[cfg(unix)]
pub fn run_supervised_socket<I, R, F, G>(
    command: &mut std::process::Command,
    deadline: Instant,
    exit_policy: ExitPolicy,
    signals: &[&std::sync::atomic::AtomicBool],
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut std::os::unix::net::UnixStream) -> Result<(), I> + Send,
    G: FnOnce(&mut std::os::unix::net::UnixStream) -> R + Send,
{
    run_supervised_socket_with_stdout(
        command,
        deadline,
        exit_policy,
        signals,
        Stdio::null(),
        writer,
        |socket, _| reader(socket),
    )
}

/// Supervise private RPC with stdout reserved for a trusted launcher's separate channel.
#[cfg(unix)]
pub fn run_supervised_socket_with_stdout<I, R, F, G>(
    command: &mut std::process::Command,
    deadline: Instant,
    exit_policy: ExitPolicy,
    signals: &[&std::sync::atomic::AtomicBool],
    stdout: Stdio,
    writer: F,
    reader: G,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError>
where
    I: Send,
    R: Send,
    F: FnOnce(&mut std::os::unix::net::UnixStream) -> Result<(), I> + Send,
    G: FnOnce(&mut std::os::unix::net::UnixStream, u32) -> R + Send,
{
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let (mut input, mut output, agent) = {
        let _creation = spawn::creation();
        let (host, agent) = UnixStream::pair().map_err(SupervisedError::Spawn)?;
        let output = host.try_clone().map_err(SupervisedError::Spawn)?;
        (host, output, agent)
    };
    let child = spawn_duplex(
        command,
        deadline,
        signals,
        Stdio::from(OwnedFd::from(agent)),
        stdout,
    );
    // Command keeps the original Stdio after spawning. Release the child's endpoint here,
    // or the parent's read won't see EOF when the child exits.
    command.stdin(Stdio::null()).stdout(Stdio::null());
    let child = child?;
    let pid = child.id();
    supervise_duplex_child(
        child,
        deadline,
        exit_policy,
        signals,
        move || {
            let result = writer(&mut input);
            let _ = input.shutdown(std::net::Shutdown::Write);
            result
        },
        move || reader(&mut output, pid),
    )
}

fn spawn_duplex(
    command: &mut std::process::Command,
    deadline: Instant,
    signals: &[&std::sync::atomic::AtomicBool],
    stdin: Stdio,
    stdout: Stdio,
) -> Result<std::process::Child, SupervisedError> {
    if signals
        .iter()
        .any(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    {
        return Err(SupervisedError::Cancelled);
    }
    command.stdin(stdin);
    command.stdout(stdout);
    command.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    spawn::spawn_until(command, deadline, signals, None)
}

fn supervise_duplex_child<I: Send, R: Send>(
    mut child: std::process::Child,
    deadline: Instant,
    exit_policy: ExitPolicy,
    signals: &[&std::sync::atomic::AtomicBool],
    writer: impl FnOnce() -> Result<(), I> + Send,
    reader: impl FnOnce() -> R + Send,
) -> Result<SupervisedDuplexOutput<I, R>, SupervisedError> {
    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let leader = Leader::new(child);
    std::thread::scope(|scope| {
        let (input_send, input_receive) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(writer));
            let _ = input_send.send(result);
        });

        let (output_send, output_receive) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(reader));
            let _ = output_send.send(result);
        });

        let stderr = drain_async(stderr_pipe, MAX_CAPTURED_STREAM_BYTES);
        let outcome = (|| {
            wait_exact_signals(deadline, signals, &leader, exit_policy.kills_group())?;

            let input = match input_receive.recv_timeout(stdin_writer_wait(deadline)) {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => {
                    return Err(SupervisedError::Stdin(std::io::Error::other(
                        "input writer panicked",
                    )));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    leader.kill_group();
                    return Err(SupervisedError::TimedOut {
                        stdout: Vec::new(),
                        stderr: collect_after_kill(stderr),
                        pid: None,
                        rusage: None,
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SupervisedError::Stdin(std::io::Error::other(
                        "input writer stopped without a result",
                    )));
                }
            };
            let output = match output_receive.recv_timeout(OUTPUT_DRAIN_GRACE) {
                Ok(Ok(output)) => output,
                Ok(Err(_)) => {
                    return Err(SupervisedError::OutputRead {
                        stream: "stdout",
                        source: std::io::Error::other("output reader panicked"),
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    leader.kill_group();
                    return Err(SupervisedError::OutputHeld("stdout"));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SupervisedError::OutputRead {
                        stream: "stdout",
                        source: std::io::Error::other("output reader stopped without a result"),
                    });
                }
            };
            let (stderr, total, stderr_held) = collect_stderr(stderr, &leader)?;
            Ok((input, output, stderr, total, stderr_held))
        })();
        // Reaping is the final operation: every kill above ran while the pid was reserved.
        let (status, rusage) = leader.reap();
        let pid = Some(leader.pid());
        let (input, output, stderr, total, stderr_held) = outcome.map_err(|error| match error {
            SupervisedError::TimedOut { stdout, stderr, .. } => SupervisedError::TimedOut {
                stdout,
                stderr,
                pid,
                rusage,
            },
            error => error,
        })?;
        Ok(SupervisedDuplexOutput {
            status: status.map_err(SupervisedError::Wait)?,
            input,
            output,
            stderr,
            stderr_held,
            pid,
            rusage,
            truncation: Caps::PROTOCOL.truncation(0, total),
        })
    })
}

fn stdin_writer_wait(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(STDIN_EXIT_GRACE)
}

/// Wait for the leader to exit, killing its process group on the way out when asked.
///
/// The group is killed *between* the leader's exit and its reaping. A reaped pid is free for
/// reuse, and a process group id is only reserved while the group has a member, so a
/// `killpg` issued after `wait` can land on an unrelated process that was just spawned into
/// its own group under the recycled id — on a loaded machine running thousands of short git
/// commands, that was a `git rev-parse` dying with `SIGKILL` and an empty stderr. `waitid`
/// with `WNOWAIT` observes the exit while the leader is still a zombie, so its pid and group
/// id remain reserved while the group's other members are killed.
/// Wait for the leader to exit, killing its process group on the way out when asked. Returns
/// once the exit has been observed; the leader is reaped by the caller, last. On a deadline or
/// a cancellation the group is killed while the leader is alive and its id reserved.
fn wait_exact_cancellable(
    deadline: Instant,
    cancellation: Option<&std::sync::atomic::AtomicBool>,
    leader: &std::sync::Arc<Leader>,
    kill_group_on_exit: bool,
) -> Result<(), SupervisedError> {
    wait_exact_signals(
        deadline,
        cancellation.as_slice(),
        leader,
        kill_group_on_exit,
    )
}

fn wait_exact_signals(
    deadline: Instant,
    signals: &[&std::sync::atomic::AtomicBool],
    leader: &std::sync::Arc<Leader>,
    kill_group_on_exit: bool,
) -> Result<(), SupervisedError> {
    let (send, receive) = std::sync::mpsc::channel();
    let waiter = std::sync::Arc::clone(leader);
    std::thread::spawn(move || {
        waiter.observe_exit();
        if kill_group_on_exit {
            waiter.kill_group();
        }
        let _ = send.send(());
    });
    loop {
        let cancelled = signals
            .iter()
            .any(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        if cancelled {
            leader.kill_group();
            let _ = receive.recv_timeout(OUTPUT_DRAIN_GRACE);
            return Err(SupervisedError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let delay = if !signals.is_empty() {
            remaining.min(Duration::from_millis(20))
        } else {
            remaining
        };
        match receive.recv_timeout(delay) {
            Ok(()) => return Ok(()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    leader.kill_group();
                    let _ = receive.recv_timeout(OUTPUT_DRAIN_GRACE);
                    return Err(SupervisedError::TimedOut {
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        pid: None,
                        rusage: None,
                    });
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                leader.kill_group();
                return Err(SupervisedError::Wait(std::io::Error::other(
                    "process waiter stopped without a result",
                )));
            }
        }
    }
}

/// A non-blocking view of whether a child has exited, taken without reaping it.
///
/// For a caller that polls a child while draining its pipes and wants to end the child's
/// process group when the leader exits: `try_wait` reaps, and a group kill after the reap can
/// land on a stranger that recycled the pid, so the kill has to come first. Create the watch
/// right after spawning, then poll [`try_reap_killing_group`] instead of `try_wait`.
pub struct ExitWatch {
    pid: u32,
    seen: bool,
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    queue: Option<nix::sys::event::Kqueue>,
}

impl ExitWatch {
    pub fn new(pid: u32) -> Self {
        Self {
            pid,
            seen: false,
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "dragonfly"
            ))]
            queue: register_exit(pid),
        }
    }

    /// `Some(true)` once the child has exited (it stays unreaped until the caller reaps it),
    /// `Some(false)` while it runs, `None` when the platform cannot say without reaping.
    pub fn exited(&mut self) -> Option<bool> {
        if self.seen {
            return Some(true);
        }
        let exited = exited_without_reaping(self)?;
        if exited {
            self.seen = true;
        }
        Some(exited)
    }
}

/// `try_wait` that ends the child's process group *before* reaping the child, so the kill can
/// never reach a recycled pid. When the platform cannot observe an exit without reaping, this
/// reaps like `try_wait` and kills nothing: a surviving grandchild is the lesser harm.
pub fn try_reap_killing_group(
    child: &mut std::process::Child,
    watch: &mut ExitWatch,
) -> std::io::Result<Option<ExitStatus>> {
    // Every reap of this crate is measured under the one lock, so another supervisor's
    // resource use is never attributed to this child or this child's to another.
    match watch.exited() {
        Some(true) => {
            kill_process_group(watch.pid);
            rusage::measured(|| child.wait().map(Some), Option::is_some).0
        }
        Some(false) => Ok(None),
        None => rusage::measured(|| child.try_wait(), Option::is_some).0,
    }
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
fn exited_without_reaping(watch: &ExitWatch) -> Option<bool> {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    let id = nix::unistd::Pid::from_raw(watch.pid as i32);
    loop {
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        match waitid(Id::Pid(id), flags) {
            Ok(WaitStatus::StillAlive) => return Some(false),
            Ok(_) => return Some(true),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return None,
        }
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn register_exit(pid: u32) -> Option<nix::sys::event::Kqueue> {
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
    let queue = Kqueue::new().ok()?;
    let exit = KEvent::new(
        pid as usize,
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
        FilterFlag::NOTE_EXIT,
        0,
        0,
    );
    let zero = nix::sys::time::TimeSpec::new(0, 0);
    queue.kevent(&[exit], &mut [], Some(*zero.as_ref())).ok()?;
    Some(queue)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn exited_without_reaping(watch: &ExitWatch) -> Option<bool> {
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent};
    let queue = watch.queue.as_ref()?;
    let mut events = [KEvent::new(
        0,
        EventFilter::EVFILT_PROC,
        EvFlags::empty(),
        FilterFlag::empty(),
        0,
        0,
    )];
    let zero = nix::sys::time::TimeSpec::new(0, 0);
    loop {
        match queue.kevent(&[], &mut events, Some(*zero.as_ref())) {
            Ok(count) => return Some(count > 0),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return None,
        }
    }
}

#[cfg(not(any(
    all(target_os = "linux", not(target_env = "uclibc")),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
fn exited_without_reaping(_watch: &ExitWatch) -> Option<bool> {
    None
}

/// The supervised leader, owned until it is reaped.
///
/// Every process-group kill goes through here, and reaping is the final operation of every
/// supervision path. A reaped pid is free for reuse and a process-group id is reserved only
/// while the group has a member, so a `killpg` issued after the reap could land on a stranger
/// spawned into its own group under the recycled id. While the leader is unreaped — running,
/// or a zombie whose exit was observed without reaping — its pid and group id stay reserved and
/// every kill is exact. Once [`Leader::reap`] has run, [`Leader::kill_group`] is a no-op; the
/// reap holds the lock, so a kill cannot slip in between the check and the signal.
pub(crate) struct Leader {
    pid: u32,
    state: std::sync::Mutex<LeaderState>,
    /// Listed while unreaped, so a host stopping at once can kill the group (ADR-0129).
    live: std::sync::Mutex<live::Registration>,
}

enum LeaderState {
    /// Not yet reaped: running, or exited and observed without reaping.
    Unreaped(std::process::Child),
    /// Reaped; the pid may already belong to someone else.
    Reaped(std::io::Result<ExitStatus>, Option<Rusage>),
    /// Taken by [`Leader::reap`].
    Gone,
}

impl Leader {
    pub(crate) fn new(child: std::process::Child) -> std::sync::Arc<Self> {
        let pid = child.id();
        std::sync::Arc::new(Self {
            pid,
            state: std::sync::Mutex::new(LeaderState::Unreaped(child)),
            live: std::sync::Mutex::new(live::Registration::new(pid)),
        })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LeaderState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live(&self) -> std::sync::MutexGuard<'_, live::Registration> {
        self.live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Kill the leader's process group unless the leader has already been reaped.
    #[cfg(not(windows))]
    pub(crate) fn kill_group(&self) {
        let state = self.lock();
        if matches!(*state, LeaderState::Unreaped(_)) {
            kill_process_group(self.pid);
        }
    }

    #[cfg(windows)]
    pub(crate) fn kill_group(&self) {
        // The native extension launcher passes its lifetime handle to the resource
        // owner. Terminating the launcher signals the owner to close its JobObject
        // and clean up after the confined child exits.
        if let LeaderState::Unreaped(child) = &mut *self.lock() {
            let _ = child.kill();
        }
    }

    /// Block until the leader has exited. Where the platform can observe an exit without
    /// reaping, the leader stays a zombie and its pid reserved until [`Leader::reap`]; where it
    /// cannot, this polls and reaps under the lock, so no later kill can target the pid.
    fn observe_exit(&self) {
        if wait_without_reaping(self.pid) {
            return;
        }
        let mut delay = Duration::from_millis(1);
        loop {
            {
                let mut state = self.lock();
                let LeaderState::Unreaped(child) = &mut *state else {
                    return;
                };
                // `try_wait` may reap: unlist first and list again while the child still runs.
                self.live().release();
                match rusage::measured(|| child.try_wait(), Option::is_some) {
                    (Ok(Some(status)), rusage) => {
                        *state = LeaderState::Reaped(Ok(status), rusage);
                        return;
                    }
                    (Ok(None), _) => *self.live() = live::Registration::new(self.pid),
                    (Err(error), _) => {
                        *state = LeaderState::Reaped(Err(error), None);
                        return;
                    }
                }
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(20));
        }
    }

    /// Reap the leader and return its exit status with what it used ([`Rusage`]); after this
    /// no group kill is ever issued for its pid. Blocks until the leader has exited, which every
    /// caller has already ensured by observing the exit or killing the group.
    pub(crate) fn reap(&self) -> (std::io::Result<ExitStatus>, Option<Rusage>) {
        let mut state = self.lock();
        // Unlisted before the reap that frees the id, never after it.
        self.live().release();
        match std::mem::replace(&mut *state, LeaderState::Gone) {
            // Non-blocking reaps under the process-wide measurement lock: a leader that has not
            // yet exited (a killed one still dying) never holds that lock while it waits, so
            // it cannot stall another supervisor's reap.
            LeaderState::Unreaped(mut child) => {
                let mut delay = Duration::from_millis(1);
                loop {
                    match rusage::measured(|| child.try_wait(), Option::is_some) {
                        (Ok(Some(status)), rusage) => break (Ok(status), rusage),
                        (Ok(None), _) => {
                            std::thread::sleep(delay);
                            delay = (delay * 2).min(Duration::from_millis(20));
                        }
                        (Err(error), _) => break (Err(error), None),
                    }
                }
            }
            LeaderState::Reaped(status, rusage) => (status, rusage),
            LeaderState::Gone => (
                Err(std::io::Error::other("process was already reaped")),
                None,
            ),
        }
    }
}

/// Block until the child has exited without reaping it, so its pid stays reserved. `false`
/// when the platform could not answer; the caller then reaps without touching the group,
/// which can leave a grandchild behind but can never kill a stranger.
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
fn wait_without_reaping(pid: u32) -> bool {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};
    let id = nix::unistd::Pid::from_raw(pid as i32);
    loop {
        match waitid(Id::Pid(id), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Ok(_) => return true,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn wait_without_reaping(pid: u32) -> bool {
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
    let Ok(queue) = Kqueue::new() else {
        return false;
    };
    let exit = KEvent::new(
        pid as usize,
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
        FilterFlag::NOTE_EXIT,
        0,
        0,
    );
    let mut events = [exit];
    loop {
        match queue.kevent(&[exit], &mut events, None) {
            Ok(count) => return count > 0,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
}

#[cfg(not(any(
    all(target_os = "linux", not(target_env = "uclibc")),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
fn wait_without_reaping(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The total wall a test gives a fixture process whose subject is not the deadline
    /// (ADR-0114). Under a loaded gate a shell took seconds to start, so a 1 s wall raced
    /// scheduling; two minutes only bounds a hung fixture, and a passing test never waits for it.
    /// A test whose subject is the deadline keeps its own short wall. The drain tests whose
    /// subject is a read failure or cancellation use it as their readiness and grace windows too.
    pub(crate) const LOAD_SAFE_WALL: Duration = Duration::from_secs(120);

    #[test]
    fn a_sanitized_path_keeps_only_existing_absolute_directories_canonically() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let file = root.join(format!("af-path-file-{}", std::process::id()));
        std::fs::write(&file, b"").unwrap();
        let raw = std::env::join_paths([
            std::path::PathBuf::new(),
            ".".into(),
            "relative/bin".into(),
            root.join("."),
            "/nonexistent/af-path".into(),
            file.clone(),
            "/".into(),
        ])
        .unwrap();
        let kept = sanitize_path(Some(raw));
        std::fs::remove_file(&file).unwrap();
        let kept: Vec<_> = std::env::split_paths(&kept).collect();
        assert_eq!(kept, [root, std::path::PathBuf::from("/")]);
        assert!(sanitize_path(None).is_empty());
    }

    #[test]
    fn a_truncation_names_each_stream_its_total_and_the_cap() {
        let none = Truncation::default();
        assert!(!none.is_truncated());
        assert_eq!(none.reason(), None);
        let stdout = Truncation {
            stdout: Some(209_715_200),
            stderr: None,
            cap: MAX_CAPTURED_STREAM_BYTES,
        };
        assert!(stdout.is_truncated());
        assert_eq!(
            stdout.reason().unwrap(),
            "stdout was truncated at the 64 MiB output cap: it wrote 209715200 bytes, of which \
             only the first 64 MiB were kept"
        );
        let both = Truncation {
            stdout: Some(5000),
            stderr: Some(4097),
            cap: 4096,
        };
        assert_eq!(
            both.reason().unwrap(),
            "stdout was truncated at the 4 KiB output cap: it wrote 5000 bytes, of which only \
             the first 4 KiB were kept; stderr was truncated at the 4 KiB output cap: it wrote \
             4097 bytes, of which only the first 4 KiB were kept"
        );
        assert_eq!(size_text(1000), "1000 bytes");
    }

    #[test]
    fn an_expired_child_deadline_still_gets_stdin_writer_grace() {
        let expired = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        assert_eq!(stdin_writer_wait(expired), STDIN_EXIT_GRACE);
    }

    #[test]
    fn a_descendant_holding_only_stderr_does_not_destroy_complete_stdout() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "sleep 30 >&2 & printf complete"]);

        let started = Instant::now();
        let output = run_supervised(&mut command, None, LOAD_SAFE_WALL).unwrap();

        assert_eq!(output.stdout, b"complete");
        assert!(output.stderr_held);
        assert!(started.elapsed() < Duration::from_secs(8));
    }
}
