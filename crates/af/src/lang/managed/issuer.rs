//! One request per socket-activated issuer. The listener and its permissions
//! belong to the service manager. Neither a key nor data to sign crosses the
//! socket. The only request is a wake-up for a specific active job.
use super::*;
use ed25519_dalek::SigningKey;
use std::{
    os::{
        fd::AsFd,
        unix::{fs::FileTypeExt, net::UnixStream},
    },
    time::Duration,
};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

pub(super) const PREFLIGHT: u8 = 1;
pub(super) const SEAL: u8 = 2;

#[cfg(target_os = "linux")]
fn peer_uid(socket: &UnixStream) -> Result<u32> {
    rustix::net::sockopt::socket_peercred(socket)
        .map(|credentials| credentials.uid.as_raw())
        .map_err(|_| DENIED)
}

#[cfg(target_os = "macos")]
fn peer_uid(socket: &UnixStream) -> Result<u32> {
    nix::unistd::getpeereid(socket)
        .map(|(uid, _)| uid.as_raw())
        .map_err(|_| DENIED)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_: &UnixStream) -> Result<u32> {
    Err(UNAVAILABLE)
}

// A root service manager can own the listening socket and hand off the
// accepted descriptor. Only the assigned runner may use it to wake the issuer.
fn connect_listener(path: &Path, issuer: u32) -> Result<UnixStream> {
    let meta = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    if !meta.file_type().is_socket()
        || (meta.uid() != 0 && meta.uid() != issuer)
        || meta.mode() & 0o007 != 0
    {
        return Err(UNAVAILABLE);
    }
    let socket = UnixStream::connect(path).map_err(|_| UNAVAILABLE)?;
    let peer = peer_uid(&socket)?;
    if peer != 0 && peer != issuer {
        return Err(DENIED);
    }
    Ok(socket)
}

fn timeout(socket: &UnixStream) -> Result<()> {
    let bound = Some(Duration::from_secs(5));
    socket.set_read_timeout(bound).map_err(|_| UNAVAILABLE)?;
    socket.set_write_timeout(bound).map_err(|_| UNAVAILABLE)
}

impl Access {
    fn authenticate(&self, peer: u32, local: u32) -> Result<()> {
        if peer != self.runner_uid || local != self.issuer_uid {
            return Err(DENIED);
        }
        Ok(())
    }

    fn wake(&self, op: u8) -> Result<Vec<u8>> {
        let mut request = vec![op];
        request.extend_from_slice(canonical_digest(&self.job)?.as_bytes());
        Ok(request)
    }

    fn connect(&self) -> Result<UnixStream> {
        #[cfg(test)]
        if std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some() {
            let (runner, issuer) = tests::connected_pair(self.issuer_uid)?;
            std::thread::spawn(move || {
                let _ = serve(issuer, clock);
            });
            return Ok(runner);
        }
        connect_listener(&self.root.join("issuer.sock"), self.issuer_uid)
    }

    pub(super) fn contact_issuer(&self, op: u8) -> Result<()> {
        self.require_runner()?;
        let mut socket = self.connect()?;
        timeout(&socket)?;
        socket.write_all(&self.wake(op)?).map_err(|_| UNAVAILABLE)?;
        let mut ack = [0u8];
        socket.read_exact(&mut ack).map_err(|_| UNAVAILABLE)?;
        if ack != [op] {
            return Err(UNAVAILABLE);
        }
        self.recheck()
    }

    fn issuer_key(&self) -> Result<SigningKey> {
        if self.issuer_uid != nix::unistd::geteuid().as_raw() {
            return Err(DENIED);
        }
        let mut file = open(&self.root.join("execution.key"))?;
        let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
        if meta.uid() != self.issuer_uid
            || meta.mode() & 0o7777 != 0o400
            || meta.len() != 32
            || meta.nlink() != 1
        {
            return Err(UNAVAILABLE);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        file.read_exact(&mut *seed).map_err(|_| UNAVAILABLE)?;
        let key = SigningKey::from_bytes(&seed);
        if key.verifying_key() != self.key {
            return Err(UNAVAILABLE);
        }
        Ok(key)
    }

    fn issue_committed(
        &self,
        key: &SigningKey,
        issue_time: impl FnOnce() -> Result<i64>,
    ) -> Result<()> {
        self.ensure_no_failure()?;
        let dir = self.directory()?;
        check_directory(&dir, self.runner_uid)?;
        let ready = dir.join("ready");
        let bytes = record(&ready, self.runner_uid, MAX_BUNDLE_BYTES)?;
        let (run_id, expected, effects): (String, String, Vec<receipt::Effect>) =
            serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        self.check_claim(&run_id)?;
        let result = record(&dir.join("result"), self.runner_uid, MAX_RESULT_BYTES)?;
        if expected != digest(&result) {
            return Err(MISMATCH);
        }
        let issued = self.issued()?;
        let path = issued.join(&self.job.job_id);
        let check_manifest = || {
            if record(&ready, self.runner_uid, MAX_BUNDLE_BYTES)? != bytes {
                return Err(BAD_RECORD);
            }
            Ok(())
        };
        if !path.try_exists().map_err(|_| UNAVAILABLE)? {
            let bundle = receipt::issue(&self.job, &run_id, effects, &result, issue_time()?, key)
                .map_err(|e| e.code())?;
            check_manifest()?;
            self.check_claim(&run_id)?;
            self.ensure_no_failure()?;
            if publish_once(&issued, &self.job.job_id, &bundle)? {
                check_manifest()?;
                self.ensure_no_failure()?;
                return self.check_claim(&run_id);
            }
        }
        // Concurrent issuers can sign at different times. Use the live
        // reader's durability, run and effect checks for the actual winner.
        let winner = self.read_artifacts_for(Some(&run_id))?;
        if winner.result != result {
            return Err(BAD_RECORD);
        }
        check_manifest()?;
        self.ensure_no_failure()?;
        self.check_claim(&run_id)
    }
}

fn serve(mut socket: UnixStream, issue_time: impl FnOnce() -> Result<i64>) -> Result<()> {
    timeout(&socket)?;
    let access = active()?;
    access.authenticate(peer_uid(&socket)?, nix::unistd::geteuid().as_raw())?;
    let mut request = [0u8; 1 + 7 + 64]; // operation and sha256:<hex>
    socket.read_exact(&mut request).map_err(|_| UNAVAILABLE)?;
    let op = request[0];
    if !matches!(op, PREFLIGHT | SEAL) || request.as_slice() != access.wake(op)? {
        return Err(INVALID);
    }
    access.issued()?;
    access.directory()?;
    let key = access.issuer_key()?;
    if op == SEAL {
        access.issue_committed(&key, issue_time)?;
    }
    access.recheck()?;
    socket.write_all(&[op]).map_err(|_| UNAVAILABLE)
}

pub(crate) fn issuer_main() -> i32 {
    let Ok(fd) = std::io::stdin().as_fd().try_clone_to_owned() else {
        return 1;
    };
    i32::from(serve(UnixStream::from(fd), clock).is_err())
}
