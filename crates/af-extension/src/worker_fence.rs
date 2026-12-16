//! Durable termination evidence for the PID namespace of a Linux pool connector.

use rustix::fs::{OFlags, fcntl_setfl};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, PipeReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{Command, Stdio},
};

const SCHEMA: &str = "afl/connector-namespace@1";
const EVIDENCE_LIMIT: u64 = 1024;

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SandboxInfo {
    child_pid: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Namespace {
    schema: String,
    boot_id: String,
    proc_pid_namespace: String,
    pid: u32,
    start_ticks: u64,
}

pub(crate) struct NamespaceLaunch<'a> {
    info: PipeReader,
    marker: &'a Path,
}

impl<'a> NamespaceLaunch<'a> {
    pub(crate) fn prepare(command: &mut Command, marker: &'a Path) -> io::Result<(Self, Stdio)> {
        let (info, writer) = io::pipe()?;
        fcntl_setfl(&info, OFlags::NONBLOCK)?;
        let mut launcher = crate::confinement::worker_launcher(command)?;
        launcher.env_clear().current_dir("/");
        *command = launcher;
        Ok((Self { info, marker }, Stdio::from(writer)))
    }

    pub(crate) fn record(
        self,
        launcher: u32,
        check_active: impl Fn() -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        let mut pipe = self.info.take(EVIDENCE_LIMIT + 1);
        let mut bytes = Vec::new();
        let info: SandboxInfo = loop {
            let pending = match pipe.read_to_end(&mut bytes) {
                Ok(_) => false,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => true,
                Err(_) => return Err(crate::Error::ConfinementUnavailable),
            };
            if bytes.len() as u64 > EVIDENCE_LIMIT {
                return Err(crate::Error::ConfinementUnavailable);
            }
            match serde_json::from_slice(&bytes) {
                Ok(info) => break info,
                Err(error) if error.is_eof() && pending => {
                    check_active()?;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(_) => return Err(crate::Error::ConfinementUnavailable),
            }
        };
        record(info, launcher, self.marker).map_err(|_| crate::Error::ConfinementUnavailable)
    }
}

fn record(info: SandboxInfo, launcher: u32, marker: &Path) -> io::Result<()> {
    let status = fs::read_to_string(format!("/proc/{}/status", info.child_pid))?;
    let init = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    if !init.is_some_and(|ids| {
        let mut ids = ids.split_whitespace();
        ids.next() == Some(info.child_pid.to_string().as_str()) && ids.last() == Some("1")
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "connector is not in a child PID namespace",
        ));
    }
    let (state, parent, start_ticks) = process(info.child_pid)?;
    if state == "Z" || parent != launcher {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "namespace init is not a live child of the trusted launcher",
        ));
    }
    let evidence = Namespace {
        schema: SCHEMA.into(),
        boot_id: boot_id()?,
        proc_pid_namespace: proc_pid_namespace()?,
        pid: info.child_pid,
        start_ticks,
    };
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(marker)?;
    serde_json::to_writer(&file, &evidence)?;
    file.sync_all()
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim_end()
        .to_owned())
}

fn proc_pid_namespace() -> io::Result<String> {
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "proc PID view differs from worker",
        ));
    }
    let namespace = fs::read_link("/proc/self/ns/pid")?;
    namespace
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid proc PID namespace"))
}

fn process(pid: u32) -> io::Result<(String, u32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid process stat");
    let (_, fields) = stat.rsplit_once(") ").ok_or_else(invalid)?;
    let mut fields = fields.split_whitespace();
    let state = fields.next().ok_or_else(invalid)?.to_owned();
    let parent = fields
        .next()
        .and_then(|pid| pid.parse().ok())
        .ok_or_else(invalid)?;
    let start_ticks = fields
        .nth(17)
        .and_then(|ticks| ticks.parse().ok())
        .ok_or_else(invalid)?;
    Ok((state, parent, start_ticks))
}

/// An empty or partial marker carries no proof. A namespace init can become a zombie only
/// after the kernel has terminated the other processes in its PID namespace.
pub fn worker_namespace_terminated(marker: &Path) -> bool {
    let verify = || -> io::Result<bool> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(marker)?;
        if !file.metadata()?.is_file() {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        file.take(EVIDENCE_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > EVIDENCE_LIMIT {
            return Ok(false);
        }
        let evidence: Namespace = serde_json::from_slice(&bytes)?;
        if evidence.schema != SCHEMA || evidence.pid <= 1 || evidence.start_ticks == 0 {
            return Ok(false);
        }
        if evidence.boot_id != boot_id()? || evidence.proc_pid_namespace != proc_pid_namespace()? {
            return Ok(false);
        }
        match process(evidence.pid) {
            Ok((state, _, started)) => Ok(started != evidence.start_ticks || state == "Z"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A hidden proc entry is also ENOENT. Confirm the PID is absent through the kernel.
                let pid = i32::try_from(evidence.pid)
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                    .ok_or(error)?;
                Ok(rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH))
            }
            Err(error) => Err(error),
        }
    };
    verify().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_marker_requires_verified_termination_and_schema_parity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.active");
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let mut child = child;
        let pid = child.id();
        let (_, _, start_ticks) = process(pid).unwrap();
        let mut marker = Namespace {
            schema: SCHEMA.into(),
            boot_id: boot_id().unwrap(),
            proc_pid_namespace: proc_pid_namespace().unwrap(),
            pid,
            start_ticks,
        };
        fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
        let schema = crate::tests::pool_worker_evidence_schema();
        assert!(schema.is_valid(&serde_json::to_value(&marker).unwrap()));
        assert!(!worker_namespace_terminated(&path));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(worker_namespace_terminated(&path));
        marker.proc_pid_namespace = "different-view".into();
        fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
        assert!(!worker_namespace_terminated(&path));
        fs::write(&path, b"").unwrap();
        assert!(!worker_namespace_terminated(&path));
    }
}
