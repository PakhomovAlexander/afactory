//! Runner records are immutable. Only an absent record can be pending.
use super::*;

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNAVAILABLE),
    }
}

pub(super) fn optional_record(path: &Path, owner: u32, limit: usize) -> Result<Option<Vec<u8>>> {
    if !present(path)? {
        return Ok(None);
    }
    match record(path, owner, limit) {
        Ok(bytes) if !bytes.is_empty() => Ok(Some(bytes)),
        Err("E_SIZE_LIMIT") => Err("E_SIZE_LIMIT"),
        _ => Err(BAD_RECORD),
    }
}

// Do not expose reducer diagnostics or output. The claim commits to the job,
// native run and authority generation. Each has only one terminal outcome.
fn failure_marker(claim: &[u8]) -> String {
    format!("afl/execution-failed@1\n{}", digest(claim))
}

impl Access {
    pub(super) fn ensure_no_failure(&self) -> Result<()> {
        if present(&self.directory()?.join("failed"))? {
            return Err(BAD_RECORD);
        }
        Ok(())
    }

    pub(in crate::lang) fn record_failure(&self, run_id: &str) -> Result<()> {
        self.check_run(run_id)?;
        let dir = self.directory()?;
        if present(&dir.join("ready"))?
            || present(&dir.join("result"))?
            || present(&self.issued()?.join(&self.job.job_id))?
        {
            return Err(BAD_RECORD);
        }
        let marker = failure_marker(&self.claim_bytes(run_id)?);
        self.recheck()?;
        publish(&dir, "failed", marker.as_bytes())?;
        self.check_run(run_id)
    }

    /// Read in reverse publication order. A concurrent issuer can turn a
    /// pending observation into a later success, never a false corruption.
    pub(in crate::lang) fn read_artifacts(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let dir = self.directory()?;
        let proof = optional_record(
            &self.issued()?.join(&self.job.job_id),
            self.issuer_uid,
            MAX_BUNDLE_BYTES,
        )?;
        if !present(&dir)? {
            self.recheck()?;
            return Err(if proof.is_some() { BAD_RECORD } else { PENDING });
        }
        check_directory(&dir, self.runner_uid).map_err(|_| BAD_RECORD)?;
        let read = |name: &str, limit| optional_record(&dir.join(name), self.runner_uid, limit);
        let failed = read("failed", 128)?;
        let ready = read("ready", MAX_BUNDLE_BYTES)?;
        let result = read("result", MAX_RESULT_BYTES)?;
        let Some(claim) = read("claim", 8 * 1024 * 1024)? else {
            if proof.is_some() || failed.is_some() || ready.is_some() || result.is_some() {
                return Err(BAD_RECORD);
            }
            self.recheck()?;
            return Err(PENDING);
        };
        let (_, run_id, _): (Job, String, (u64, u64, i64, i64)) =
            serde_json::from_slice(&claim).map_err(|_| BAD_RECORD)?;
        if !run_id.strip_prefix("run-").is_some_and(identifier) {
            return Err(BAD_RECORD);
        }
        if claim != self.claim_bytes(&run_id)? {
            return Err("E_STALE_ADMISSION");
        }
        if let Some(marker) = failed {
            if marker != failure_marker(&claim).as_bytes()
                || proof.is_some()
                || ready.is_some()
                || result.is_some()
            {
                return Err(BAD_RECORD);
            }
            self.recheck()?;
            return Err(FAILED);
        }
        if let Some(ready) = ready {
            let (id, expected, _): (String, String, Vec<receipt::Effect>) =
                serde_json::from_slice(&ready).map_err(|_| BAD_RECORD)?;
            if id != run_id || expected != digest(result.as_deref().ok_or(BAD_RECORD)?) {
                return Err(BAD_RECORD);
            }
        } else if proof.is_some() {
            return Err(BAD_RECORD);
        }
        if let Some(proof) = proof {
            return Ok((proof, result.ok_or(BAD_RECORD)?));
        }
        if let Some(staged) = result {
            serde_json::from_slice::<serde::de::IgnoredAny>(&staged).map_err(|_| BAD_RECORD)?;
        } else if self.require_runner().is_ok()
            && crate::lang::lifecycle::managed_terminal_failed(
                self.state_dir()?,
                &run_id,
                &self.job.pin_digest,
            )
            .map_err(|_| UNAVAILABLE)?
        {
            // The runner can see a committed failure even if it crashed before
            // sharing the marker. Only recovery may publish it for other UIDs.
            self.recheck()?;
            return Err(FAILED);
        }
        self.recheck()?;
        Err(PENDING)
    }
}
