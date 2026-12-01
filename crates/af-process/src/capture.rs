use crate::SpawnAdmission;
use crate::control::{ReceiveError, cancelled, receive};
use crate::drain::{Drain, Drained, collect_after_kill_until, collect_cancellable, drain_observed};
use crate::observe::{ObservedStream, OutputObserver, Tap};
use crate::{
    ExitPolicy, Leader, MAX_CAPTURED_STREAM_BYTES, Rusage, SupervisedError, SupervisedOutput,
    SupervisedStreamError, Truncation, stdin_writer_wait, wait_exact_cancellable,
};
use std::io::Write;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Process outcome and bytes are independent: failed transport cannot erase reported usage.
/// The process id and resource use survive every outcome a process was started for — a timed
/// out, killed or cancelled one included.
pub struct SupervisedCapture {
    pub status: Result<ExitStatus, SupervisedError>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stderr_held: bool,
    /// The leader's process id; `None` when nothing was started.
    pub pid: Option<u32>,
    /// What the reaped leader used; `None` when nothing was started or the platform delivered
    /// nothing ([`Rusage`]).
    pub rusage: Option<Rusage>,
    /// The streams that wrote more than their cap, with what each wrote in total. A truncated
    /// stream is a prefix: the caller decides what that means, and must not read it as whole.
    pub truncation: Truncation,
}

impl SupervisedCapture {
    pub fn into_result(self) -> Result<SupervisedOutput, SupervisedError> {
        match self.status {
            Ok(status) => Ok(SupervisedOutput {
                status,
                stdout: self.stdout,
                stderr: self.stderr,
                stderr_held: self.stderr_held,
                pid: self.pid,
                rusage: self.rusage,
                truncation: self.truncation,
            }),
            Err(SupervisedError::TimedOut { .. }) => Err(SupervisedError::TimedOut {
                stdout: self.stdout,
                stderr: self.stderr,
                pid: self.pid,
                rusage: self.rusage,
            }),
            Err(error) => Err(error),
        }
    }
}

/// How many bytes of each stream a run keeps resident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caps {
    pub stdout: usize,
    pub stderr: usize,
}

impl Caps {
    /// Both streams at one cap: a captured run's output is evidence, never protocol data.
    pub(crate) fn both(cap: usize) -> Self {
        Self {
            stdout: cap,
            stderr: cap,
        }
    }

    /// A buffered run whose stdout is a trusted tool's whole answer (git plumbing, a version
    /// probe), parsed as one document: stdout is kept whole and only stderr is capped.
    ///
    /// Deliberately uncapped. [`MAX_CAPTURED_STREAM_BYTES`] bounds reviewer, Worker and check
    /// output, which a hostile repository or model can make endless; git plumbing output
    /// (`ls-files`, `ls-tree`) grows with the repository's own tree, and truncating it would
    /// break large repositories rather than bound an adversary.
    pub(crate) const PROTOCOL: Self = Self {
        stdout: usize::MAX,
        stderr: MAX_CAPTURED_STREAM_BYTES,
    };

    pub(crate) fn truncation(self, stdout_total: u64, stderr_total: u64) -> Truncation {
        let over = |total: u64, cap: usize| (total > cap as u64).then_some(total);
        let stdout = over(stdout_total, self.stdout);
        let stderr = over(stderr_total, self.stderr);
        Truncation {
            stdout,
            stderr,
            cap: if stdout.is_some() {
                self.stdout
            } else {
                self.stderr
            },
        }
    }
}

pub fn run_supervised_captured(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> SupervisedCapture {
    run_supervised_captured_with_policy(command, input, timeout, ExitPolicy::PreserveProcessGroup)
}

pub fn run_supervised_captured_with_policy(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
) -> SupervisedCapture {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        None,
        None,
        Caps::both(MAX_CAPTURED_STREAM_BYTES),
    )
}

/// Cancellation closes and reaps the same owned group as a deadline, retaining both streams.
pub fn run_supervised_captured_cancellable(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    cancellation: &AtomicBool,
) -> SupervisedCapture {
    run_supervised_captured_cancellable_with_policy(
        command,
        input,
        timeout,
        ExitPolicy::PreserveProcessGroup,
        cancellation,
    )
}

pub fn run_supervised_captured_cancellable_with_policy(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: &AtomicBool,
) -> SupervisedCapture {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        Some(cancellation),
        None,
        Caps::both(MAX_CAPTURED_STREAM_BYTES),
    )
}

/// [`run_supervised_captured_with_policy`], cancellable when `cancellation` is given, whose
/// drains also offer every chunk they read to `observer` (design §7.3). The offer never
/// blocks and a full queue drops the chunk, so the capture — its bytes, status, deadline, held
/// output, resource use and truncation — is the one the same command gives without an observer;
/// the observer sees every byte, the cap bounds only what is kept.
pub fn run_supervised_captured_observed(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: &OutputObserver,
) -> SupervisedCapture {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        cancellation,
        Some(observer),
        Caps::both(MAX_CAPTURED_STREAM_BYTES),
    )
}

/// A captured run with a caller's own cap on each stream instead of
/// [`MAX_CAPTURED_STREAM_BYTES`], for a caller that needs less (or a test that proves the cap
/// without writing 64 MiB). Cancellation is optional, as everywhere else.
pub fn run_supervised_captured_bounded(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    cap: usize,
) -> SupervisedCapture {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        cancellation,
        None,
        Caps::both(cap),
    )
}

/// Bounded capture under the caller's original absolute execution deadline.
/// Spawn admission and retries check expiry/cancellation; launch time consumes the allowance.
pub fn run_supervised_captured_bounded_until(
    command: &mut Command,
    input: Option<Vec<u8>>,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    cap: usize,
) -> SupervisedCapture {
    captured_until(
        command,
        input,
        deadline,
        exit_policy,
        cancellation,
        None,
        Caps::both(cap),
    )
}

/// Capture a client admitted under execution authority, but allowed to settle under a
/// separate absolute deadline and cancellation signal after it starts. Admission is checked
/// after the platform creation lock and before every spawn attempt, including busy retries.
#[allow(clippy::too_many_arguments)]
pub fn run_supervised_captured_bounded_settling_until(
    command: &mut Command,
    input: Option<Vec<u8>>,
    admission: SpawnAdmission<'_>,
    settlement_deadline: Instant,
    exit_policy: ExitPolicy,
    settlement_cancellation: Option<&AtomicBool>,
    cap: usize,
) -> SupervisedCapture {
    captured_until_with_admission(
        command,
        input,
        settlement_deadline,
        exit_policy,
        settlement_cancellation,
        None,
        Caps::both(cap),
        admission,
    )
}

/// [`run_supervised_captured_bounded`] whose drains also offer every chunk they read to
/// `observer` when one is given ([`run_supervised_captured_observed`]): the one call a Worker's
/// harness makes, capped as evidence and observed by Telemetry at once.
pub fn run_supervised_captured_bounded_observed(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    cap: usize,
) -> SupervisedCapture {
    captured_inner(
        command,
        input,
        timeout,
        exit_policy,
        cancellation,
        observer,
        Caps::both(cap),
    )
}

/// An observed capture with a caller-supplied check at the OS spawn boundary.
pub fn run_supervised_captured_bounded_observed_at_admission(
    command: &mut Command,
    input: Option<Vec<u8>>,
    admission: SpawnAdmission<'_>,
    exit_policy: ExitPolicy,
    observer: Option<&OutputObserver>,
    cap: usize,
) -> SupervisedCapture {
    captured_until_with_admission(
        command,
        input,
        admission.deadline,
        exit_policy,
        admission.cancellation,
        observer,
        Caps::both(cap),
        admission,
    )
}

/// A captured run whose stdin the caller streams, so a large input is never one buffer: the
/// writer runs on the supervision's scoped thread and may borrow caller state. A writer that
/// meets a closed pipe stops quietly, as a buffered input does; the exit status then speaks.
pub fn run_supervised_captured_streaming<F>(
    command: &mut Command,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    writer: F,
) -> SupervisedCapture
where
    F: FnOnce(&mut dyn Write) -> std::io::Result<()> + Send,
{
    let writer = move |stdin: &mut dyn Write| match writer(stdin) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    };
    let capture = run_supervised_controlled(
        command,
        Some(writer),
        Instant::now() + timeout,
        exit_policy,
        cancellation,
        None,
        Caps::both(MAX_CAPTURED_STREAM_BYTES),
    );
    capture.into_capture()
}

pub(crate) fn captured_inner(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    caps: Caps,
) -> SupervisedCapture {
    captured_until(
        command,
        input,
        Instant::now() + timeout,
        exit_policy,
        cancellation,
        observer,
        caps,
    )
}

#[allow(clippy::too_many_arguments)]
fn captured_until(
    command: &mut Command,
    input: Option<Vec<u8>>,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    caps: Caps,
) -> SupervisedCapture {
    captured_until_with_admission(
        command,
        input,
        deadline,
        exit_policy,
        cancellation,
        observer,
        caps,
        SpawnAdmission {
            deadline,
            cancellation,
            check: None,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn captured_until_with_admission(
    command: &mut Command,
    input: Option<Vec<u8>>,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    caps: Caps,
    admission: SpawnAdmission<'_>,
) -> SupervisedCapture {
    let writer = input.map(|input| {
        move |stdin: &mut dyn Write| match stdin.write_all(&input) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(error),
        }
    });
    run_supervised_controlled_with_admission(
        command,
        writer,
        deadline,
        exit_policy,
        cancellation,
        observer,
        caps,
        admission,
    )
    .into_capture()
}

pub(crate) struct StreamCapture<E> {
    status: Result<ExitStatus, SupervisedStreamError<E>>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stderr_held: bool,
    pid: Option<u32>,
    rusage: Option<Rusage>,
    truncation: Truncation,
}

impl StreamCapture<std::io::Error> {
    fn into_capture(self) -> SupervisedCapture {
        SupervisedCapture {
            status: self.status.map_err(|error| match error {
                SupervisedStreamError::Process(error) => error,
                SupervisedStreamError::Input(error) => SupervisedError::Stdin(error),
            }),
            stdout: self.stdout,
            stderr: self.stderr,
            stderr_held: self.stderr_held,
            pid: self.pid,
            rusage: self.rusage,
            truncation: self.truncation,
        }
    }
}

impl<E> StreamCapture<E> {
    fn empty(error: SupervisedError) -> Self {
        Self {
            status: Err(SupervisedStreamError::Process(error)),
            stdout: vec![],
            stderr: vec![],
            stderr_held: false,
            pid: None,
            rusage: None,
            truncation: Truncation::default(),
        }
    }

    pub(crate) fn into_result(self) -> Result<SupervisedOutput, SupervisedStreamError<E>> {
        match self.status {
            Ok(status) => Ok(SupervisedOutput {
                status,
                stdout: self.stdout,
                stderr: self.stderr,
                stderr_held: self.stderr_held,
                pid: self.pid,
                rusage: self.rusage,
                truncation: self.truncation,
            }),
            Err(SupervisedStreamError::Process(SupervisedError::TimedOut { .. })) => {
                Err(SupervisedStreamError::Process(SupervisedError::TimedOut {
                    stdout: self.stdout,
                    stderr: self.stderr,
                    pid: self.pid,
                    rusage: self.rusage,
                }))
            }
            Err(error) => Err(error),
        }
    }
}

fn failed<E>(
    error: SupervisedStreamError<E>,
    stdout: Drain,
    stderr: Drain,
    leader: &Leader,
    caps: Caps,
) -> StreamCapture<E> {
    // Close the entire owned group before waiting for either drain or the scoped writer, then
    // reap the leader last, once nothing will signal its pid again.
    let deadline = Instant::now() + crate::OUTPUT_DRAIN_GRACE;
    leader.kill_group();
    let stdout = collect_after_kill_until(stdout, deadline);
    let stderr = collect_after_kill_until(stderr, deadline);
    let (_, rusage) = leader.reap();
    StreamCapture {
        status: Err(error),
        truncation: caps.truncation(stdout.total, stderr.total),
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        stderr_held: false,
        pid: Some(leader.pid()),
        rusage,
    }
}

fn completed<E>(
    status: ExitStatus,
    stdout: Drained,
    stderr: Drained,
    pid: u32,
    rusage: Option<Rusage>,
    caps: Caps,
) -> StreamCapture<E> {
    let stderr_held = matches!(stderr.status, Ok(true));
    let truncation = caps.truncation(stdout.total, stderr.total);
    let status = stdout
        .status
        .and(stderr.status)
        .map(|_| status)
        .map_err(SupervisedStreamError::Process);
    StreamCapture {
        status,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
        stderr_held,
        pid: Some(pid),
        rusage,
        truncation,
    }
}

pub(crate) fn run_supervised_inner<E, F>(
    command: &mut Command,
    writer: Option<F>,
    timeout: Duration,
    exit_policy: ExitPolicy,
) -> StreamCapture<E>
where
    E: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), E> + Send,
{
    run_supervised_controlled(
        command,
        writer,
        Instant::now() + timeout,
        exit_policy,
        None,
        None,
        Caps::PROTOCOL,
    )
}

fn run_supervised_controlled<E, F>(
    command: &mut Command,
    writer: Option<F>,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    caps: Caps,
) -> StreamCapture<E>
where
    E: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), E> + Send,
{
    run_supervised_controlled_with_admission(
        command,
        writer,
        deadline,
        exit_policy,
        cancellation,
        observer,
        caps,
        SpawnAdmission {
            deadline,
            cancellation,
            check: None,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn run_supervised_controlled_with_admission<E, F>(
    command: &mut Command,
    writer: Option<F>,
    deadline: Instant,
    exit_policy: ExitPolicy,
    cancellation: Option<&AtomicBool>,
    observer: Option<&OutputObserver>,
    caps: Caps,
    admission: SpawnAdmission<'_>,
) -> StreamCapture<E>
where
    E: Send,
    F: FnOnce(&mut dyn Write) -> Result<(), E> + Send,
{
    if cancelled(cancellation) {
        return StreamCapture::empty(SupervisedError::Cancelled);
    }
    // Marks every process of the run's tree, so that its descendants are told from any other
    // run's however they leave its process group.
    let tree =
        (exit_policy == ExitPolicy::KillDescendants).then(|| crate::reaper::Tree::new(command));
    command.stdin(if writer.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let no_cancellation = AtomicBool::new(false);
    let mut child = match crate::spawn::spawn_until(
        command,
        admission.deadline,
        &[
            admission.cancellation.unwrap_or(&no_cancellation),
            cancellation.unwrap_or(&no_cancellation),
        ],
        admission.check,
    ) {
        Ok(child) => child,
        Err(error) => return StreamCapture::empty(error),
    };
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take().expect("stdout was piped");
    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let leader = Leader::new(child);
    std::thread::scope(|scope| {
        let stdin_result = writer.map(|writer| {
            let mut stdin = stdin_pipe.expect("stdin was piped");
            let (send, receive) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| writer(&mut stdin)));
                let _ = send.send(result);
            });
            receive
        });
        let tap = |stream| {
            observer.map(|observer| Tap {
                observer: observer.clone(),
                process: leader.pid(),
                stream,
            })
        };
        let stdout = drain_observed(stdout_pipe, caps.stdout, tap(ObservedStream::Stdout));
        let stderr = drain_observed(stderr_pipe, caps.stderr, tap(ObservedStream::Stderr));
        let waited =
            wait_exact_cancellable(deadline, cancellation, &leader, exit_policy.kills_group());
        if let Some(tree) = &tree {
            // Before draining: an escaped descendant may hold a pipe, and must not outlive the
            // run that started it. The leader is still unreaped, so its group id is exact.
            tree.end_escaped(leader.pid());
        }
        if let Err(error) = waited {
            return failed(
                SupervisedStreamError::Process(error),
                stdout,
                stderr,
                &leader,
                caps,
            );
        }
        if let Some(receiver) = stdin_result {
            let error = match receive(&receiver, stdin_writer_wait(deadline), cancellation) {
                Ok(Ok(Ok(()))) => None,
                Ok(Ok(Err(error))) => Some(SupervisedStreamError::Input(error)),
                Ok(Err(_)) => Some(SupervisedStreamError::Process(SupervisedError::Stdin(
                    std::io::Error::other("input writer panicked"),
                ))),
                Err(ReceiveError::Cancelled) => {
                    Some(SupervisedStreamError::Process(SupervisedError::Cancelled))
                }
                Err(ReceiveError::Timeout) => {
                    Some(SupervisedStreamError::Process(SupervisedError::TimedOut {
                        stdout: vec![],
                        stderr: vec![],
                        pid: None,
                        rusage: None,
                    }))
                }
                Err(ReceiveError::Disconnected) => {
                    Some(SupervisedStreamError::Process(SupervisedError::Stdin(
                        std::io::Error::other("input writer stopped without a result"),
                    )))
                }
            };
            if let Some(error) = error {
                return failed(error, stdout, stderr, &leader, caps);
            }
        }
        let mut cleanup = None;
        let stdout = collect_cancellable(stdout, "stdout", &leader, &mut cleanup, cancellation);
        if stdout.status.is_err() {
            cleanup.get_or_insert_with(|| Instant::now() + crate::OUTPUT_DRAIN_GRACE);
            leader.kill_group();
        }
        let stderr = collect_cancellable(stderr, "stderr", &leader, &mut cleanup, cancellation);
        if stderr.status.is_err() {
            leader.kill_group();
        }
        let cancelled_now = cancelled(cancellation);
        if cancelled_now {
            leader.kill_group();
        }
        // Reaping is the final operation: every kill above ran while the pid was reserved.
        let mut capture = match leader.reap() {
            (Ok(status), rusage) => completed(status, stdout, stderr, leader.pid(), rusage, caps),
            (Err(error), rusage) => StreamCapture {
                status: Err(SupervisedStreamError::Process(SupervisedError::Wait(error))),
                truncation: caps.truncation(stdout.total, stderr.total),
                stdout: stdout.bytes,
                stderr: stderr.bytes,
                stderr_held: false,
                pid: Some(leader.pid()),
                rusage,
            },
        };
        if capture.status.is_ok() && cancelled_now {
            capture.status = Err(SupervisedStreamError::Process(SupervisedError::Cancelled));
        }
        capture
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settling_capture_refuses_delayed_admission_under_original_authority() {
        for cancel in [false, true] {
            let flag = std::sync::Arc::new(AtomicBool::new(false));
            let deadline = Instant::now() + Duration::from_millis(100);
            let hook_flag = flag.clone();
            crate::spawn::ADMISSION_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    if cancel {
                        hook_flag.store(true, std::sync::atomic::Ordering::Release);
                    } else {
                        let (_send, receive) = std::sync::mpsc::channel::<()>();
                        assert!(matches!(
                            receive
                                .recv_timeout(deadline.saturating_duration_since(Instant::now())),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        ));
                    }
                }));
            });
            let capture = run_supervised_captured_bounded_settling_until(
                Command::new("/bin/sh").args(["-c", "printf create-client-started"]),
                None,
                SpawnAdmission {
                    deadline,
                    cancellation: Some(&flag),
                    check: None,
                },
                deadline + Duration::from_secs(10),
                ExitPolicy::KillDescendants,
                Some(&AtomicBool::new(false)),
                4096,
            );
            crate::spawn::ADMISSION_HOOK.with(|hook| *hook.borrow_mut() = None);
            assert!(if cancel {
                matches!(capture.status, Err(SupervisedError::Cancelled))
            } else {
                matches!(capture.status, Err(SupervisedError::TimedOut { .. }))
            });
            assert!(capture.pid.is_none());
            assert!(capture.rusage.is_none());
            assert!(capture.stdout.is_empty() && capture.stderr.is_empty());
        }
    }

    #[test]
    fn expired_and_zero_allowances_refuse_spawn_without_pid_or_usage() {
        for absolute in [false, true] {
            let mut command = Command::new("/path/that/must/never/be/spawned");
            let capture = if absolute {
                run_supervised_captured_bounded_until(
                    &mut command,
                    None,
                    Instant::now(),
                    ExitPolicy::KillDescendants,
                    None,
                    32,
                )
            } else {
                run_supervised_captured_bounded(
                    &mut command,
                    None,
                    Duration::ZERO,
                    ExitPolicy::KillDescendants,
                    None,
                    32,
                )
            };
            assert!(matches!(
                capture.status,
                Err(SupervisedError::TimedOut { .. })
            ));
            assert!(capture.pid.is_none());
            assert!(capture.rusage.is_none());
        }
    }

    #[test]
    fn expired_duplex_admission_runs_neither_process_nor_protocol_callbacks() {
        let result = crate::run_supervised_duplex_cancellable_until(
            &mut Command::new("/path/that/must/never/be/spawned"),
            Instant::now(),
            ExitPolicy::KillDescendants,
            &AtomicBool::new(false),
            |_| -> Result<(), ()> { panic!("writer must not run") },
            |_| -> usize { panic!("reader must not run") },
        );
        assert!(matches!(
            result,
            Err(SupervisedError::TimedOut {
                pid: None,
                rusage: None,
                ..
            })
        ));
    }

    #[test]
    fn duplex_spawn_refusal_runs_neither_protocol_callback() {
        let result = crate::run_supervised_duplex_checked(
            &mut Command::new("/bin/true"),
            crate::SpawnAdmission {
                deadline: Instant::now() + Duration::from_secs(10),
                cancellation: None,
                check: Some(&|| Err(std::io::Error::other("changed source path"))),
            },
            ExitPolicy::KillDescendants,
            |_| -> Result<(), ()> { panic!("writer must not run") },
            |_| -> usize { panic!("reader must not run") },
        );
        assert!(matches!(
            result,
            Err(SupervisedError::Spawn(error)) if error.to_string() == "changed source path"
        ));
    }

    fn status() -> ExitStatus {
        crate::reap::status(std::process::Command::new("/bin/sh").args(["-c", "exit 0"])).unwrap()
    }

    #[test]
    fn stderr_read_failure_preserves_completed_stdout_and_both_prefixes() {
        let capture: StreamCapture<()> = completed(
            status(),
            Drained {
                bytes: b"reported usage".to_vec(),
                total: 14,
                status: Ok(false),
            },
            Drained {
                bytes: b"diagnostic prefix".to_vec(),
                total: 17,
                status: Err(SupervisedError::OutputRead {
                    stream: "stderr",
                    source: std::io::Error::other("read failed"),
                }),
            },
            1,
            None,
            Caps::both(MAX_CAPTURED_STREAM_BYTES),
        );
        assert!(matches!(
            capture.status,
            Err(SupervisedStreamError::Process(
                SupervisedError::OutputRead {
                    stream: "stderr",
                    ..
                }
            ))
        ));
        assert_eq!(capture.stdout, b"reported usage");
        assert_eq!(capture.stderr, b"diagnostic prefix");
    }

    #[test]
    fn stream_input_failure_keeps_both_outputs_and_its_error_type() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf output; printf diagnostic >&2"]);
        let capture = run_supervised_inner(
            &mut command,
            Some(|_: &mut dyn Write| Err("original typed input failure")),
            crate::tests::LOAD_SAFE_WALL,
            ExitPolicy::PreserveProcessGroup,
        );
        assert_eq!(capture.stdout, b"output");
        assert_eq!(capture.stderr, b"diagnostic");
        assert!(matches!(
            capture.into_result(),
            Err(SupervisedStreamError::Input("original typed input failure"))
        ));
    }

    #[test]
    fn held_stdout_capture_and_compatibility_wrapper_keep_the_same_failure() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf output; printf diagnostic >&2; sleep 30 &"]);
        let started = Instant::now();
        let capture = run_supervised_captured(&mut command, None, crate::tests::LOAD_SAFE_WALL);
        assert_eq!(capture.stdout, b"output");
        assert_eq!(capture.stderr, b"diagnostic");
        assert!(matches!(
            capture.status,
            Err(SupervisedError::OutputHeld("stdout"))
        ));
        assert!(matches!(
            capture.into_result(),
            Err(SupervisedError::OutputHeld("stdout"))
        ));
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn spawn_failure_does_not_invent_output() {
        let capture = run_supervised_captured(
            &mut Command::new("/nonexistent/af-process-fixture"),
            None,
            Duration::from_millis(1),
        );
        assert!(matches!(capture.status, Err(SupervisedError::Spawn(_))));
        assert!(capture.stdout.is_empty() && capture.stderr.is_empty());
    }
}
