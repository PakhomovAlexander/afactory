use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use af_process::{ExitPolicy, run_supervised_duplex_signals};
use serde_json::Value;

use crate::protocol::{MAX_FRAME_BYTES, read_frame};

/// One bounded exchange with an offline extension worker over anonymous pipes.
pub struct ConfinedWorkerBatch(Command);

impl ConfinedWorkerBatch {
    /// Select confinement for an absolute worker path and append native worker arguments.
    pub fn new(
        worker: &Path,
        arguments: impl IntoIterator<Item = OsString>,
    ) -> Result<Self, crate::Error> {
        let mut command = crate::confinement::command(worker)?;
        command.args(arguments);
        Ok(Self(command))
    }

    /// Read one request batch through EOF and return the validated response frames.
    pub fn exchange(self, input: &mut dyn Read) -> Result<Vec<u8>, Box<dyn Error>> {
        self.exchange_with_prefix(&[], input)
    }

    /// Send up to two separately bounded host-only context frames before the request batch.
    pub fn exchange_with_prefix(
        mut self,
        prefix: &[u8],
        input: &mut dyn Read,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        if prefix.len() > 2 * (MAX_FRAME_BYTES + 4) {
            return Err("worker context prefix too large".into());
        }
        let mut request = Vec::new();
        input
            .take((MAX_FRAME_BYTES + 1) as u64)
            .read_to_end(&mut request)?;
        if request.len() > MAX_FRAME_BYTES {
            return Err("request batch too large".into());
        }

        let output = run_supervised_duplex_signals(
            &mut self.0,
            Duration::from_secs(20),
            ExitPolicy::KillProcessGroup,
            &[],
            |stdin| {
                stdin.write_all(prefix)?;
                stdin.write_all(&request)
            },
            |stdout| {
                let mut bytes = Vec::new();
                stdout
                    .take((MAX_FRAME_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                Ok::<_, io::Error>(bytes)
            },
        )
        .map_err(|error| format!("worker supervision failed: {error:?}"))?;
        if !output.status.success() {
            return Err(format!(
                "confined worker exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        output.input?;
        let response = output.output?;
        if response.len() > MAX_FRAME_BYTES {
            return Err("response batch too large".into());
        }
        let mut frames = response.as_slice();
        while !frames.is_empty() {
            let _: Value = read_frame(&mut frames)?;
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_relative_worker_paths() {
        assert!(matches!(
            ConfinedWorkerBatch::new(Path::new("issue-sync-ref"), []),
            Err(crate::Error::InvalidDeclaration)
        ));
    }

    // These fixtures exercise the actual exchange and supervisor independently of OS confinement.
    #[cfg(unix)]
    fn shell(script: &str) -> ConfinedWorkerBatch {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        ConfinedWorkerBatch(command)
    }

    #[cfg(unix)]
    #[test]
    fn returns_all_frames_unchanged_after_supervised_duplex_exchange() {
        let mut frames = Vec::new();
        crate::protocol::write_frame(&mut frames, &"a".repeat(128 * 1024)).unwrap();
        crate::protocol::write_frame(&mut frames, &42).unwrap();
        assert_eq!(
            shell("/bin/cat").exchange(&mut frames.as_slice()).unwrap(),
            frames
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_request_and_response_batches() {
        let oversized = vec![0; MAX_FRAME_BYTES + 1];
        let error = shell("exit 7")
            .exchange(&mut oversized.as_slice())
            .unwrap_err();
        assert_eq!(error.to_string(), "request batch too large");

        let error = shell(&format!(
            "/usr/bin/head -c {} /dev/zero",
            MAX_FRAME_BYTES + 1
        ))
        .exchange(&mut io::empty())
        .unwrap_err();
        assert_eq!(error.to_string(), "response batch too large");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_truncated_or_invalid_response_frames() {
        for script in [r"printf '\000\000\000\0020'", r"printf '\000\000\000\001{'"] {
            let error = shell(script).exchange(&mut io::empty()).unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&crate::Error::Frame));
        }
    }

    #[cfg(unix)]
    #[test]
    fn propagates_unsuccessful_exit_status_and_stderr() {
        let error = shell("echo refused >&2; exit 7")
            .exchange(&mut io::empty())
            .unwrap_err()
            .to_string();
        assert!(error.contains("confined worker exited with exit status: 7"));
        assert!(error.contains("refused"));
    }
}
