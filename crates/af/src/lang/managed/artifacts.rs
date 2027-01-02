//! Runner records are immutable. Only an absent record can be pending.
use super::*;

#[derive(Debug)]
pub(in crate::lang) struct LiveArtifacts {
    pub(in crate::lang) bundle: Vec<u8>,
    pub(in crate::lang) result: Vec<u8>,
    pub(in crate::lang) proof: receipt::VerifiedExecution,
}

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

// The runner commits the exact serde_json tuple, including native field
// order. Do not accept equivalent JSON that a recovering runner would reject.
pub(super) fn parse_ready(bytes: &[u8]) -> Result<(String, String, Vec<receipt::Effect>)> {
    let ready: (String, String, Vec<receipt::Effect>) =
        serde_json::from_slice(bytes).map_err(|_| BAD_RECORD)?;
    if serde_json::to_vec(&ready).map_err(|_| BAD_RECORD)? != bytes {
        return Err(BAD_RECORD);
    }
    Ok(ready)
}

// Do not expose reducer diagnostics or output. The claim commits to the job,
// native run and authority generation. Each has only one terminal outcome.
fn failure_record(dir: &Path, owner: u32) -> Result<Option<Vec<u8>>> {
    optional_record(&dir.join("failed"), owner, 128)
}

fn failure_marker(claim_digest: &str, reason: Rejection) -> String {
    format!(
        "afl/execution-rejection@1\n{}\n{claim_digest}",
        reason.code()
    )
}

fn rejection(marker: &[u8], claim: &[u8]) -> Result<Rejection> {
    let claim_digest = digest(claim);
    [
        Rejection::Failed,
        Rejection::Uncertain,
        Rejection::Oversized,
        Rejection::Incomplete,
    ]
    .into_iter()
    .find(|reason| marker == failure_marker(&claim_digest, *reason).as_bytes())
    .ok_or(BAD_RECORD)
}

impl Access {
    /// The exact bytes signed and exported must also be the canonical bytes
    /// produced by the reducer. A matching digest alone cannot establish that.
    pub(in crate::lang) fn validate_result(bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_RESULT_BYTES {
            return Err("E_SIZE_LIMIT");
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| BAD_RECORD)?;
        if af_contracts::canonical_json::canonicalize(&value).map_err(|_| BAD_RECORD)? != bytes {
            return Err(BAD_RECORD);
        }
        Ok(())
    }

    /// No second launch can claim this job. Once a shared probe succeeds on
    /// its immutable claim, the exclusive launch owner has exited for good.
    /// Shared probes never mistake another verifier for the original runner.
    pub(in crate::lang) fn launch_active(&self, run_id: &str) -> Result<bool> {
        self.require_runner()?;
        let dir = self.directory()?;
        check_directory(&dir, self.runner_uid)?;
        let path = dir.join("claim");
        let claim = record(&path, self.runner_uid, 8 * 1024 * 1024)?;
        self.claimed_run(&claim, Some(run_id))?;
        self.exchange()?;
        self.recheck()?;
        let file = open(&path)?;
        match fs2::FileExt::try_lock_shared(&file) {
            Ok(()) => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    pub(super) fn ensure_no_failure(&self) -> Result<()> {
        if present(&self.directory()?.join("failed"))? {
            return Err(BAD_RECORD);
        }
        Ok(())
    }

    pub(in crate::lang) fn record_failure(&self, run_id: &str, reason: Rejection) -> Result<()> {
        self.check_run(run_id)?;
        let dir = self.directory()?;
        if present(&dir.join("ready"))?
            || present(&dir.join("result"))?
            || present(&self.issued()?.join(&self.job.job_id))?
        {
            return Err(BAD_RECORD);
        }
        let claim = self.claim_bytes(run_id)?;
        let existing = match failure_record(&dir, self.runner_uid)? {
            Some(marker) => marker,
            None => {
                let marker = failure_marker(&digest(&claim), reason);
                self.recheck()?;
                if publish_once(&dir, "failed", marker.as_bytes())? {
                    return self.check_run(run_id);
                }
                // A concurrent recovery won the slot. Apply the same size
                // limit and binding checks as a live verifier to its marker.
                failure_record(&dir, self.runner_uid)?.ok_or(BAD_RECORD)?
            }
        };
        if rejection(&existing, &claim)? != reason {
            return Err(BAD_RECORD);
        }
        sync_directory(&dir)?;
        self.check_run(run_id)
    }

    pub(in crate::lang) fn read_artifacts(&self) -> Result<LiveArtifacts> {
        self.read_artifacts_for(None)
    }

    pub(in crate::lang) fn read_artifacts_for(
        &self,
        expected_run: Option<&str>,
    ) -> Result<LiveArtifacts> {
        self.read_with_sync(expected_run, sync_directory)
    }

    fn claimed_run(&self, claim: &[u8], expected_run: Option<&str>) -> Result<String> {
        let (_, run_id, _): (Job, String, Generation) =
            serde_json::from_slice(claim).map_err(|_| BAD_RECORD)?;
        if !run_id.strip_prefix("run-").is_some_and(identifier) {
            return Err(BAD_RECORD);
        }
        if claim != self.claim_bytes(&run_id)? {
            return Err("E_STALE_ADMISSION");
        }
        if expected_run.is_some_and(|id| id != run_id) {
            return Err(MISMATCH);
        }
        Ok(run_id)
    }

    /// Read in reverse publication order. A concurrent issuer can turn a
    /// pending observation into a later success, never a false corruption.
    pub(super) fn read_with_sync(
        &self,
        expected_run: Option<&str>,
        sync: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<LiveArtifacts> {
        let dir = self.directory()?;
        // A run-specific reader must establish its subject before opening
        // somebody else's proof or results. If the claim has yet to appear,
        // check again after the other records in reverse publication order.
        let read = |name: &str, limit| optional_record(&dir.join(name), self.runner_uid, limit);
        let read_claim = || -> Result<_> {
            let Some(claim) = read("claim", 8 * 1024 * 1024)? else {
                return Ok(None);
            };
            let run_id = self.claimed_run(&claim, expected_run)?;
            Ok(Some((claim, run_id)))
        };
        let mut claimed = None;
        if expected_run.is_some() && present(&dir)? {
            check_directory(&dir, self.runner_uid).map_err(|_| BAD_RECORD)?;
            claimed = read_claim()?;
        }
        let issued = self.issued()?;
        let proof = optional_record(
            &issued.join(&self.job.job_id),
            self.issuer_uid,
            MAX_BUNDLE_BYTES,
        );
        if !present(&dir)? {
            self.recheck()?;
            return Err(if proof?.is_some() {
                BAD_RECORD
            } else {
                PENDING
            });
        }
        check_directory(&dir, self.runner_uid).map_err(|_| BAD_RECORD)?;
        let failed = failure_record(&dir, self.runner_uid);
        let ready = read("ready", MAX_BUNDLE_BYTES);
        let result = read("result", MAX_RESULT_BYTES);
        if claimed.is_none() {
            claimed = read_claim()?;
        }
        let (proof, failed, ready, result) = (proof?, failed?, ready?, result?);
        let Some((claim, run_id)) = claimed else {
            if proof.is_some() || failed.is_some() || ready.is_some() || result.is_some() {
                return Err(BAD_RECORD);
            }
            self.recheck()?;
            return Err(PENDING);
        };
        if let Some(marker) = failed {
            if proof.is_some() || ready.is_some() || result.is_some() {
                return Err(BAD_RECORD);
            }
            let reason = rejection(&marker, &claim)?;
            sync_directory(&dir)?;
            self.recheck()?;
            return Err(reason.code());
        }
        if let Some(staged) = result.as_deref() {
            Self::validate_result(staged)?;
        }
        if let Some(ready) = ready.as_deref() {
            let (id, expected, effects) = parse_ready(ready)?;
            if id != run_id || expected != digest(result.as_deref().ok_or(BAD_RECORD)?) {
                return Err(BAD_RECORD);
            }
            if let Some(bundle) = proof {
                let result = result.ok_or(BAD_RECORD)?;
                // The issuer syncs the file before linking it into issued/.
                // Its directory sync may still be in flight, or interrupted.
                // Finish that same durability barrier before trusting the name.
                sync(&issued)?;
                let proof =
                    receipt::verify(&self.job, &bundle, &result, self.live_time()?, &self.key)
                        .map_err(|e| e.code())?;
                if proof.run_id() != run_id {
                    return Err(MISMATCH);
                }
                if proof.effects() != effects {
                    return Err(BAD_RECORD);
                }
                self.ensure_no_failure()?;
                self.check_claim(&run_id)?;
                return Ok(LiveArtifacts {
                    bundle,
                    result,
                    proof,
                });
            }
            // An immutable manifest refused by the issuer will never acquire
            // a proof. Apply its structural and envelope checks here too.
            receipt::check_issuable(
                &self.job,
                &run_id,
                effects,
                result.as_deref().ok_or(BAD_RECORD)?,
                &self.key,
            )
            .map_err(|_| BAD_RECORD)?;
        } else if proof.is_some() {
            return Err(BAD_RECORD);
        }
        if self.require_runner().is_ok() && !self.launch_active(&run_id)? {
            use crate::lang::lifecycle::{ManagedCompletion, stopped_completion};
            // Only the runner can compare unissued records with the private
            // Store. A concurrent sealer may still add the missing records.
            let completion = stopped_completion(self, &run_id).map_err(|_| UNAVAILABLE)?;
            if let Some(staged) = result {
                let ManagedCompletion::Ready(seal) = completion else {
                    return Err(BAD_RECORD);
                };
                if staged != seal.result || ready.is_some_and(|bytes| bytes != seal.ready) {
                    return Err(BAD_RECORD);
                }
            } else if matches!(completion, ManagedCompletion::Blocked) {
                self.recheck()?;
                return Err(MISSING);
            } else if let ManagedCompletion::Rejected(reason) = completion {
                self.recheck()?;
                return Err(reason.code());
            }
        }
        self.recheck()?;
        Err(PENDING)
    }
}

#[test]
fn rejection_markers_are_bounded_and_specific_to_the_claim() {
    let claim = b"only this run and grant";
    for reason in [
        Rejection::Failed,
        Rejection::Uncertain,
        Rejection::Oversized,
        Rejection::Incomplete,
    ] {
        let marker = failure_marker(&digest(claim), reason);
        assert!(marker.len() <= 128);
        assert_eq!(rejection(marker.as_bytes(), claim), Ok(reason));
        assert_eq!(
            rejection(marker.as_bytes(), b"another run"),
            Err(BAD_RECORD)
        );
        assert_eq!(
            rejection(format!("{marker}\n").as_bytes(), claim),
            Err(BAD_RECORD)
        );
    }
}
