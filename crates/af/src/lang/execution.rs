//! Read-only checks of AFL execution receipts. The job and verifier key always
//! come from the host, including when the caller supplies both evidence files.

use super::{lifecycle::digest, managed, scaffold};
use afl_engine::execution_receipt::{self, Job, MAX_BUNDLE_BYTES, MAX_RESULT_BYTES};
use afl_ir::package::{self, LockMode};
use clap::Subcommand;
use nix::fcntl::OFlag;
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Check the assigned run and exact result against a managed job
    Verify {
        /// Expected job from the recipient's own trusted request
        #[arg(long)]
        job: String,
        /// Check an exported proof together with --result
        #[arg(long)]
        bundle: Option<PathBuf>,
        /// Exact result bytes delivered with --bundle
        #[arg(long)]
        result: Option<PathBuf>,
        /// Also compare the local AFL source, lock and imported packages
        #[arg(long)]
        source: Option<PathBuf>,
        /// Audit supplied files at a managed historical checkpoint (exit 4 on match)
        #[arg(long)]
        offline: bool,
        /// Print a single afl/execution-verification@1 document
        #[arg(long)]
        json: bool,
    },
    /// Copy the existing signed evidence for a managed job to a new private file
    Export {
        /// Expected job from the recipient's own trusted request
        #[arg(long)]
        job: String,
        /// New proof file. Deliver the result separately.
        #[arg(long)]
        out: PathBuf,
        /// Print the export status as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    Rejected(&'static str),
    Usage(&'static str),
    Blocked(&'static str),
}

use Failure::{Blocked, Rejected, Usage};

impl Failure {
    fn details(&self) -> (i32, &'static str, &'static str) {
        match self {
            Rejected(code) => (1, "rejected", code),
            Usage(code) => (2, "usage_error", code),
            Blocked(code) => (3, "blocked", code),
        }
    }
}

fn read_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits())
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit || bytes.len() as u64 != metadata.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

// Check permission before writing any evidence and again before publication.
// Stage privately and never replace an existing destination.
fn export_file<G>(
    path: &Path,
    bundle: &[u8],
    mut recheck: impl FnMut() -> Result<G, &'static str>,
) -> Result<(), Failure> {
    recheck().map_err(Blocked)?;
    let failed = |_| Blocked("E_EXPORT_FAILED");
    let mut file = tempfile::NamedTempFile::new_in(scaffold::directory(path)).map_err(failed)?;
    file.write_all(bundle).map_err(failed)?;
    file.as_file().sync_all().map_err(failed)?;
    let _release = recheck().map_err(Blocked)?;
    file.persist_noclobber(path).map_err(|e| failed(e.error))?;
    Ok(())
}

fn check_source(path: &Path, source: &str, closure: &str) -> Result<(), Failure> {
    let mismatch = Rejected("E_SOURCE_MISMATCH");
    if path.extension().is_none_or(|ext| ext != "afl") {
        return Err(mismatch);
    }
    let loaded = package::load(path, LockMode::Pinned(closure))
        .map_err(|_| Rejected("E_SOURCE_MISMATCH"))?;
    if loaded.source_digest() != source {
        return Err(mismatch);
    }
    Ok(())
}

type Artifacts = (Vec<u8>, Vec<u8>);

struct Resolved {
    access: managed::Access,
    pair: Artifacts,
    live: Option<execution_receipt::VerifiedExecution>,
}

pub(super) fn rejected_evidence(code: &str) -> bool {
    matches!(
        code,
        "E_EXECUTION_FAILED"
            | "E_INVALID_EXECUTION_PROOF"
            | "E_SIZE_LIMIT"
            | "E_UNCERTAIN_DISPATCH"
            | "E_INCOMPLETE_EXECUTION"
            | "E_SUBJECT_MISMATCH"
            | "E_NOT_LIVE"
            | "E_INVALID_TIME"
    )
}

fn evidence_error(code: &'static str) -> Failure {
    if rejected_evidence(code) {
        Rejected(code)
    } else {
        Blocked(code)
    }
}

fn delivered(bundle: &Path, result: &Path) -> Result<Artifacts, Failure> {
    let proof =
        read_file(bundle, MAX_BUNDLE_BYTES).map_err(|_| Rejected("E_EXECUTION_PROOF_REQUIRED"))?;
    if proof.is_empty() {
        return Err(Rejected("E_EXECUTION_PROOF_REQUIRED"));
    }
    let bytes = read_file(result, MAX_RESULT_BYTES).map_err(|_| Rejected("E_RESULT_REQUIRED"))?;
    Ok((proof, bytes))
}

fn resolve(cmd: &Command) -> Result<Resolved, Failure> {
    let (job, files, offline) = match cmd {
        Command::Verify {
            job,
            bundle,
            result,
            offline,
            ..
        } => {
            let files = match (bundle, result) {
                (None, None) if !offline => None,
                (Some(bundle), Some(result)) => Some((bundle, result)),
                _ => return Err(Usage("E_BUNDLE_AND_RESULT_REQUIRED")),
            };
            (job, files, *offline)
        }
        Command::Export { job, .. } => (job, None, false),
    };
    // Check entitlement before reading any untrusted content. A refused job
    // takes precedence over an answer submitted for that job.
    let access = if offline {
        managed::historical(job)
    } else {
        managed::resolve(job)
    }
    .map_err(Blocked)?;
    #[cfg(test)]
    if std::env::var_os("AF_TEST_WAIT_AFTER_EXECUTION_RESOLVE").is_some() {
        // Synchronize with an actual issuer without changing either clock.
        eprintln!("{}", access.now_ms);
        io::stdin().read_exact(&mut [0]).unwrap();
    }
    if offline {
        let (bundle, result) = files.ok_or(Usage("E_BUNDLE_AND_RESULT_REQUIRED"))?;
        let pair = delivered(bundle, result)?;
        managed::Access::validate_result(&pair.1).map_err(Rejected)?;
        return Ok(Resolved {
            access,
            pair,
            live: None,
        });
    }
    let committed = access.read_artifacts().map_err(evidence_error)?;
    let pair = (committed.bundle, committed.result);
    // A second, differently signed completion cannot stand in for the one
    // whose directory entry and exact observations the reader checked.
    if let Some((bundle, result)) = files
        && delivered(bundle, result)? != pair
    {
        return Err(Rejected("E_SUBJECT_MISMATCH"));
    }
    Ok(Resolved {
        access,
        pair,
        live: Some(committed.proof),
    })
}

fn unverified(exit: i32, verdict: &str, code: &str) -> (i32, Value) {
    (
        exit,
        json!({
            "schema": "afl/execution-verification@1",
            "verdict": verdict, "code": code, "publish": false,
            "job_id": null, "run_id": null, "entrypoint": null,
            "source_manifest_sha256": null, "source_sha256": null,
            "inputs_sha256": null, "result_sha256": null,
            "execution_verified": false, "requirements_met": null,
            "mode": null, "status": null, "decision": null,
            "issued_at_ms": null, "as_of": null, "required_effects": null,
        }),
    )
}

fn sha256(digest: &str) -> &str {
    digest
        .strip_prefix("sha256:")
        .expect("verified SHA-256 commitment")
}

fn outcome(
    requirements_met: bool,
    as_of: Option<i64>,
) -> (i32, &'static str, Option<&'static str>) {
    if !requirements_met {
        (1, "rejected", Some("E_REQUIRED_WORK_MISSING"))
    } else if as_of.is_some() {
        (4, "historical", None)
    } else {
        (0, "verified", None)
    }
}

fn checked(
    job: &Job,
    proof: &execution_receipt::VerifiedExecution,
    result: &[u8],
    as_of: Option<i64>,
) -> (i32, Value) {
    let (exit, verdict, code) = outcome(proof.requirements_met(), as_of);
    // A generic receipt proves the captured program and required operations.
    // Do not treat arbitrary fields in the workflow's result as trusted claims.
    (
        exit,
        json!({
            "schema": "afl/execution-verification@1",
            "verdict": verdict, "code": code, "publish": false,
            "job_id": job.job_id, "run_id": proof.run_id(), "entrypoint": job.entrypoint,
            "source_manifest_sha256": sha256(&job.closure_digest),
            "source_sha256": sha256(&job.source_digest),
            "inputs_sha256": sha256(&job.inputs_digest),
            "result_sha256": sha256(&digest(result)),
            "execution_verified": true, "requirements_met": proof.requirements_met(),
            "mode": "live", "status": "succeeded", "decision": null,
            "issued_at_ms": proof.issued_at_ms(), "as_of": as_of,
            "required_effects": job.required_effects.len(),
        }),
    )
}

fn verification_time(
    cmd: &Command,
    checkpoint: i64,
    live: impl FnOnce() -> Result<i64, &'static str>,
) -> Result<i64, Failure> {
    match cmd {
        Command::Verify { offline: true, .. } => Ok(checkpoint),
        _ => live().map_err(Blocked),
    }
}

fn execute(cmd: &Command) -> Result<(i32, String), Failure> {
    let Resolved {
        access,
        pair: (bundle, result),
        live,
    } = resolve(cmd)?;
    if let Command::Verify {
        source: Some(path), ..
    } = cmd
    {
        check_source(path, &access.job.source_digest, &access.job.closure_digest)?;
    }
    // Recheck after the caller's optional evidence and source reads. Live
    // artifacts already carry a verified receipt bound to the manifest.
    let now_ms = verification_time(cmd, access.now_ms, || access.live_time())?;
    let proof = match live {
        Some(proof) if proof.issued_at_ms() > now_ms => return Err(Rejected("E_INVALID_TIME")),
        Some(proof) => proof,
        None => execution_receipt::verify(&access.job, &bundle, &result, now_ms, &access.key)
            .map_err(|e| Rejected(e.code()))?,
    };
    match cmd {
        Command::Verify { offline, json, .. } => {
            let (exit, document) = checked(
                &access.job,
                &proof,
                &result,
                offline.then_some(access.now_ms),
            );
            let reply = render(&document, *json);
            if !offline {
                access.result_release(proof.run_id()).map_err(Blocked)?;
            }
            Ok((exit, reply))
        }
        Command::Export { out, json, .. } => {
            let reply = render(
                &json!({
                    "schema": "afl/execution-export@1", "verdict": "exported",
                    "code": null, "publish": false, "job_id": access.job.job_id,
                    "run_id": proof.run_id(), "bundle_sha256": sha256(&digest(&bundle)),
                }),
                *json,
            );
            export_file(out, &bundle, || access.result_release(proof.run_id()))?;
            Ok((0, reply))
        }
    }
}

pub(super) fn run(cmd: &Command) -> i32 {
    let (exit, reply) = execute(cmd).unwrap_or_else(|failure| {
        let (exit, verdict, code) = failure.details();
        let (exit, document) = match cmd {
            Command::Verify { .. } => unverified(exit, verdict, code),
            Command::Export { .. } => (
                exit,
                json!({
                    "schema": "afl/execution-export@1", "verdict": verdict, "code": code,
                    "publish": false, "job_id": null, "run_id": null, "bundle_sha256": null,
                }),
            ),
        };
        let (Command::Verify { json, .. } | Command::Export { json, .. }) = cmd;
        (exit, render(&document, *json))
    });
    println!("{reply}");
    exit
}

fn render(reply: &Value, json: bool) -> String {
    if json {
        return reply.to_string();
    }
    let mut lines = Vec::new();
    let verdict = reply["verdict"].as_str().expect("verdict");
    if let Some(code) = reply["code"].as_str() {
        lines.push(format!("{verdict} ({code})"));
    } else {
        lines.push(verdict.to_owned());
    }
    if let Some(run) = reply["run_id"].as_str() {
        lines.push(format!("Run {run}"));
    }
    if let Some(checkpoint) = reply["as_of"].as_i64() {
        lines.push(format!(
            "Historical checkpoint {checkpoint} UTC milliseconds. Ineligible for live use."
        ));
    }
    if let Some(count) = reply["required_effects"].as_u64() {
        lines.push(format!(
            "Checked program and {count} required operations. No publication authority."
        ));
        for key in ["source_manifest_sha256", "inputs_sha256", "result_sha256"] {
            lines.push(format!(
                "{key}  {}",
                reply[key].as_str().expect("verified digest")
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    use tempfile::tempdir;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn live_checks_and_exports_use_a_fresh_time_but_offline_keeps_its_checkpoint() {
        for args in [
            vec!["verify", "--job", "job"],
            vec!["export", "--job", "job", "--out", "out"],
        ] {
            let cmd = Cli::parse_from(std::iter::once("execution").chain(args)).command;
            assert_eq!(verification_time(&cmd, 100, || Ok(102)), Ok(102));
            assert_eq!(
                verification_time(&cmd, 100, || Err("E_ADMISSION_EXPIRED")),
                Err(Blocked("E_ADMISSION_EXPIRED"))
            );
        }
        let cmd = Cli::parse_from(["execution", "verify", "--job", "job", "--offline"]).command;
        assert_eq!(
            verification_time(&cmd, 100, || panic!("live access")),
            Ok(100)
        );
    }

    #[test]
    fn pending_evidence_and_terminal_rejections_have_distinct_exit_statuses() {
        for code in [
            "E_EXECUTION_FAILED",
            "E_INVALID_EXECUTION_PROOF",
            "E_SIZE_LIMIT",
            "E_INCOMPLETE_EXECUTION",
            "E_UNCERTAIN_DISPATCH",
            "E_SUBJECT_MISMATCH",
            "E_NOT_LIVE",
            "E_INVALID_TIME",
        ] {
            assert_eq!(evidence_error(code).details(), (1, "rejected", code));
        }
        for code in [
            "E_OWNER_DENIED",
            "E_PROOF_PENDING",
            "E_STALE_ADMISSION",
            "E_EXECUTION_AUTHORITY_UNAVAILABLE",
        ] {
            assert_eq!(evidence_error(code).details(), (3, "blocked", code));
        }
    }

    #[test]
    fn verification_requires_recipient_job_and_refuses_caller_keys() {
        for args in [
            vec!["verify", "--bundle", "proof", "--result", "answer"],
            vec!["verify", "--job", "job", "--key", "untrusted"],
            vec!["verify", "--job", "job", "--expected", "untrusted"],
            vec![
                "export",
                "--job",
                "job",
                "--out",
                "out",
                "--bundle",
                "untrusted",
            ],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("execution").chain(args)).is_err());
        }
    }

    #[test]
    fn incomplete_evidence_is_a_usage_error_before_job_resolution() {
        for args in [
            vec!["--offline"],
            vec!["--bundle", "proof"],
            vec!["--result", "answer"],
            vec!["--offline", "--result", "answer"],
        ] {
            let cli = Cli::try_parse_from(
                ["execution", "verify", "--job", "job", "--json"]
                    .into_iter()
                    .chain(args),
            )
            .unwrap();
            assert_eq!(
                execute(&cli.command).unwrap_err().details(),
                (2, "usage_error", "E_BUNDLE_AND_RESULT_REQUIRED")
            );
        }
    }

    #[test]
    fn only_live_and_complete_can_pass_the_gate() {
        assert_eq!(outcome(true, None), (0, "verified", None));
        assert_eq!(outcome(true, Some(123)), (4, "historical", None));
        for checkpoint in [None, Some(123)] {
            assert_eq!(
                outcome(false, checkpoint),
                (1, "rejected", Some("E_REQUIRED_WORK_MISSING"))
            );
        }
        let (exit, verdict, code) = Blocked("E_OWNER_DENIED").details();
        let (exit, doc) = unverified(exit, verdict, code);
        assert_eq!(exit, 3);
        assert_eq!(doc["verdict"], "blocked");
        assert_eq!(doc["code"], "E_OWNER_DENIED");
        assert_eq!(doc["execution_verified"], false);
        assert_eq!(doc["publish"], false);
        assert!(doc["requirements_met"].is_null());
        assert!(doc["run_id"].is_null());
    }

    #[test]
    fn delivered_files_must_be_bounded_regular_files() {
        let dir = tempdir().unwrap();
        let proof = dir.path().join("proof");
        let result = dir.path().join("result");
        fs::write(&result, b"answer\n").unwrap();
        for empty in [false, true] {
            if empty {
                fs::write(&proof, b"").unwrap();
            }
            assert_eq!(
                delivered(&proof, &result),
                Err(Rejected("E_EXECUTION_PROOF_REQUIRED"))
            );
        }
        fs::write(&proof, b"proof").unwrap();
        assert!(read_file(&proof, 4).is_err());
        assert!(read_file(dir.path(), 5).is_err());
        let link = dir.path().join("link");
        symlink(&result, &link).unwrap();
        assert_eq!(delivered(&proof, &link), Err(Rejected("E_RESULT_REQUIRED")));
        assert_eq!(
            delivered(&proof, &result).unwrap(),
            (b"proof".to_vec(), b"answer\n".to_vec())
        );
    }

    #[test]
    fn private_export_rechecks_permission_and_never_replaces_a_file() {
        let dir = tempdir().unwrap();
        let proof = dir.path().join("proof");
        let mut permission = [Ok(()), Err("E_OWNER_DENIED")].into_iter();
        assert_eq!(
            export_file(&proof, b"first", || permission.next().unwrap()),
            Err(Blocked("E_OWNER_DENIED"))
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        export_file(&proof, b"first", || Ok(())).unwrap();
        assert_eq!(
            fs::metadata(&proof).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(export_file(&proof, b"second", || Ok(())).is_err());
        let link = dir.path().join("link");
        symlink(&proof, &link).unwrap();
        assert!(export_file(&link, b"second", || Ok(())).is_err());
        assert_eq!(fs::read(&proof).unwrap(), b"first");
    }

    #[test]
    fn local_source_check_requires_original_closure_and_matching_lock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("review.afl");
        scaffold::init(&path, "@af/review/quick_pr_check").unwrap();
        let loaded = package::load(&path, LockMode::Require).unwrap();
        let source = loaded.source_digest();
        let closure = loaded.closure_digest();
        check_source(&path, &source, closure).unwrap();
        assert!(check_source(&path, &digest(b"other"), closure).is_err());
        assert!(check_source(&path, &source, &digest(b"other")).is_err());
        fs::write(&path, format!("{}\n", loaded.source())).unwrap();
        assert!(check_source(&path, &source, closure).is_err());
        fs::write(&path, loaded.source()).unwrap();
        fs::write(dir.path().join("afl.lock"), b"{}").unwrap();
        assert!(check_source(&path, &source, closure).is_err());
    }
}
