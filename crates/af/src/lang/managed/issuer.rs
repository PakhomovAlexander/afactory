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

pub(super) const PREFLIGHT: u8 = 1;
pub(super) const SEAL: u8 = 2;

fn timeout(socket: &UnixStream) -> Result<()> {
    let bound = Some(Duration::from_secs(5));
    socket.set_read_timeout(bound).map_err(|_| UNAVAILABLE)?;
    socket.set_write_timeout(bound).map_err(|_| UNAVAILABLE)
}

impl Access {
    fn wake(&self, op: u8) -> Result<Vec<u8>> {
        let mut request = vec![op];
        request.extend_from_slice(canonical_digest(&self.job)?.as_bytes());
        Ok(request)
    }

    fn connect(&self) -> Result<UnixStream> {
        #[cfg(test)]
        if std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some() {
            // Both ends stay inside the synthetic CLI test process. Production
            // requires two distinct service users and an installed listener.
            let (runner, issuer) = UnixStream::pair().map_err(|_| UNAVAILABLE)?;
            std::thread::spawn(move || {
                let _ = serve(issuer);
            });
            return Ok(runner);
        }
        let path = self.root.join("issuer.sock");
        let meta = fs::symlink_metadata(&path).map_err(|_| UNAVAILABLE)?;
        if !meta.file_type().is_socket()
            || (meta.uid() != 0 && meta.uid() != self.issuer_uid)
            || meta.mode() & 0o007 != 0
        {
            return Err(UNAVAILABLE);
        }
        UnixStream::connect(path).map_err(|_| UNAVAILABLE)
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
            || meta.mode() & 0o377 != 0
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

    fn issue_committed(&self, key: &SigningKey) -> Result<()> {
        let dir = self.directory()?;
        check_directory(&dir, self.runner_uid)?;
        let bytes = record(&dir.join("ready"), self.runner_uid, MAX_BUNDLE_BYTES)?;
        let (run_id, expected, effects): (String, String, Vec<receipt::Effect>) =
            serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        self.check_claim(&run_id)?;
        let result = record(&dir.join("result"), self.runner_uid, MAX_RESULT_BYTES)?;
        if expected != digest(&result) {
            return Err(MISMATCH);
        }
        let issued = self.issued()?;
        let path = issued.join(&self.job.job_id);
        if path.try_exists().map_err(|_| UNAVAILABLE)? {
            let bundle = record(&path, self.issuer_uid, MAX_BUNDLE_BYTES)?;
            let proof = receipt::verify(&self.job, &bundle, &result, clock()?, &self.key)
                .map_err(|e| e.code())?;
            if proof.run_id() != run_id {
                return Err(MISMATCH);
            }
            return self.recheck();
        }
        let bundle = receipt::issue(&self.job, &run_id, effects, &result, clock()?, key)
            .map_err(|e| e.code())?;
        self.check_claim(&run_id)?;
        publish(&issued, &self.job.job_id, &bundle)
    }
}

fn serve(mut socket: UnixStream) -> Result<()> {
    timeout(&socket)?;
    let access = active()?;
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
        access.issue_committed(&key)?;
    }
    access.recheck()?;
    socket.write_all(&[op]).map_err(|_| UNAVAILABLE)
}

pub(crate) fn issuer_main() -> i32 {
    let Ok(fd) = std::io::stdin().as_fd().try_clone_to_owned() else {
        return 1;
    };
    i32::from(serve(UnixStream::from(fd)).is_err())
}
