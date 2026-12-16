//! Bounded anonymous pipes to a launcher that owns its worker lifetime.
use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub struct LauncherOutput {
    pub status: ExitStatus,
    pub input: io::Result<()>,
    pub stdout: io::Result<Vec<u8>>,
    pub stderr: Vec<u8>,
}

/// Run a launcher with one deadline for exit and all three pipes. The caller
/// selects a launcher whose separate resource owner terminates workers when
/// the launcher exits. The stdout limit is a read limit. Stderr keeps only
/// its bounded prefix and drains the remainder until closure.
pub fn run_launcher_pipes(
    command: &mut Command,
    input: Vec<u8>,
    timeout: Duration,
    stdout_limit: u64,
    stderr_limit: u64,
) -> io::Result<LauncherOutput> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = (|| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let writer = thread::Builder::new().spawn(move || stdin.write_all(&input))?;
        let reader = thread::Builder::new().spawn(move || {
            let mut bytes = Vec::new();
            stdout.take(stdout_limit).read_to_end(&mut bytes)?;
            Ok(bytes)
        })?;
        let diagnostics = thread::Builder::new().spawn(move || {
            let mut bytes = Vec::new();
            let mut pipe = stderr.take(stderr_limit);
            pipe.read_to_end(&mut bytes)?;
            // Keep draining so a full diagnostic pipe cannot stall the exchange.
            io::copy(&mut pipe.into_inner(), &mut io::sink())?;
            Ok::<_, io::Error>(bytes)
        })?;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "confined worker timed out",
                ));
            }
            if let Some(status) = child.try_wait()?
                && writer.is_finished()
                && reader.is_finished()
                && diagnostics.is_finished()
            {
                return Ok(LauncherOutput {
                    status,
                    input: join(writer)?,
                    stdout: join(reader)?,
                    stderr: join(diagnostics)??,
                });
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    })();

    if result.is_err() {
        // The resource owner observes launcher exit even if a pipe is blocked.
        // It closes the worker JobObject and removes its scoped resources.
        // Pipe threads own their handles and finish on closure. Do not join them
        // past the exchange deadline while the resource owner is unwinding.
        let _ = child.kill();
        child.wait()?;
    }
    result
}

fn join<T>(thread: JoinHandle<T>) -> io::Result<T> {
    thread
        .join()
        .map_err(|_| io::Error::other("worker pipe thread panicked"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn native_exchange_drains_both_outputs_while_writing_input() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "/usr/bin/head -c 131072 /dev/zero >&2; exec /bin/cat"]);
        let input = vec![42; 128 * 1024];

        let output = run_launcher_pipes(
            &mut command,
            input.clone(),
            Duration::from_secs(10),
            256 * 1024,
            64 * 1024,
        )
        .unwrap();
        assert!(output.status.success());
        output.input.unwrap();
        assert_eq!(output.stdout.unwrap(), input);
        assert_eq!(output.stderr.len(), 64 * 1024);
    }

    #[test]
    fn native_exchange_times_out_with_a_blocked_writer() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");

        let start = Instant::now();
        let error = run_launcher_pipes(
            &mut command,
            vec![0; 128 * 1024],
            Duration::from_millis(100),
            1024,
            1024,
        )
        .err()
        .expect("blocked worker must fail");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
