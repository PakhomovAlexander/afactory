use super::lifecycle::{digest, io_unavailable};
use afl_engine::{
    approval::{Admission, PreparedDecision, SignedDecision, TrustAnchor, VerifiedTrust},
    publication::{
        Approval, Error as PublicationError, GitHub, LiveAdmission, Pin, Publication,
        PublicationTiming, Publisher, RunReport, Subject, Target, UnsignedReport, Verification,
        VerifiedReport,
    },
    storage::{FrameKey, Store},
};
use clap::{Args, Subcommand};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Print the exact canonical bytes for an external publisher signer
    Preimage {
        /// Unsigned AFL run report payload
        payload: PathBuf,
    },
    /// Embed a detached publisher signature in the PR body
    Attach {
        /// Unsigned AFL run report payload
        payload: PathBuf,
        /// Detached publisher signature file
        signature: PathBuf,
    },
    /// Verify a PR body against local Git objects and an independent trust root
    #[command(
        override_usage = "af lang run-report verify [OPTIONS] --repo <REPO> --source <SOURCE> --ir <IR>\n       --pin-digest <PIN_DIGEST> --repository <REPOSITORY> --base-branch <BASE_BRANCH>\n       --base-sha <BASE_SHA> --head-sha <HEAD_SHA> --trust <TRUST> --trust-anchor <TRUST_ANCHOR>\n       --revoked <REVOKED> --publisher-key <PUBLISHER_KEY> --publisher-login <PUBLISHER_LOGIN>\n       <BODY>"
    )]
    Verify(Box<Verify>),
}

#[derive(Debug, Args)]
pub(crate) struct Verify {
    /// File containing the pull request body and signed report
    body: PathBuf,
    #[command(flatten)]
    inputs: Inputs,
    /// Bind verification to the exact refs/heads/... identity reported by the host
    #[arg(long)]
    head_ref: Option<String>,
}

#[derive(Debug, Args)]
struct Inputs {
    /// Local Git repository containing the base and head objects
    #[arg(long)]
    repo: PathBuf,
    /// Exact AFL source file bound to the report
    #[arg(long)]
    source: PathBuf,
    /// Exact identity IR file bound to the report
    #[arg(long)]
    ir: PathBuf,
    /// Expected workflow Pin digest from the verifier
    #[arg(long)]
    pin_digest: String,
    /// Repository in owner/name form
    #[arg(long)]
    repository: String,
    /// Expected pull request base branch
    #[arg(long)]
    base_branch: String,
    /// Expected base commit SHA
    #[arg(long)]
    base_sha: String,
    /// Expected head commit SHA
    #[arg(long)]
    head_sha: String,
    /// Signed AFL trust document
    #[arg(long)]
    trust: PathBuf,
    /// Independent trust anchor JSON file
    #[arg(long)]
    trust_anchor: PathBuf,
    /// JSON list of currently revoked principals
    #[arg(long)]
    revoked: PathBuf,
    /// Expected publisher public key file
    #[arg(long)]
    publisher_key: PathBuf,
    /// Expected publisher account login
    #[arg(long)]
    publisher_login: String,
}

#[derive(Debug, Args)]
pub(crate) struct Merge {
    #[command(flatten)]
    evidence: Verify,
    /// Host-private Store containing the settled open and the prepared merge
    #[arg(long)]
    store: PathBuf,
    /// Exact frame key for the approved merge
    #[arg(long)]
    consumer_frame: String,
    /// Pull request number to merge
    #[arg(long)]
    pull_request: i64,
    /// Prepared merge decision JSON file
    #[arg(long)]
    prepared: PathBuf,
    /// Detached signed merge decision JSON file
    #[arg(long)]
    signed: PathBuf,
    /// Dedicated non-bypass login admitted for this repository on the host
    #[arg(long)]
    merge_login: String,
}

#[derive(Debug, Args)]
pub(crate) struct OpenPr {
    #[command(flatten)]
    inputs: Inputs,
    /// Pin JSON with exact source, IR, environment, lock and trust identities
    #[arg(long)]
    pin: PathBuf,
    /// Unencrypted Minisign key held by the dedicated publication account
    #[arg(long)]
    publisher_secret: PathBuf,
    /// Host-private Store containing the verified gate and prepared decision
    #[arg(long)]
    store: PathBuf,
    /// Exact consumer frame of the approved opening
    #[arg(long)]
    consumer_frame: String,
    /// Gate evidence checkpoint in the approved run
    #[arg(long)]
    gate_frame: String,
    /// Verified issue number
    #[arg(long)]
    issue: i64,
    /// Prepared opening decision JSON file
    #[arg(long)]
    prepared: PathBuf,
    /// Detached signed opening decision JSON file
    #[arg(long)]
    signed: PathBuf,
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn run(command: &Command) -> i32 {
    let output =
        execute(command).and_then(|bytes| Ok(std::io::stdout().lock().write_all(&bytes)?));
    match output {
        Ok(()) => 0,
        Err(_) => {
            // Inputs can contain arbitrary untrusted report text and signatures.
            eprintln!("AFL run report refused");
            3
        }
    }
}

fn execute(command: &Command) -> Result<Vec<u8>> {
    match command {
        Command::Preimage { payload } => {
            let payload: UnsignedReport = serde_json::from_slice(&read(payload)?)?;
            Ok(payload.signing_bytes()?)
        }
        Command::Attach { payload, signature } => {
            let payload: UnsignedReport = serde_json::from_slice(&read(payload)?)?;
            let signature = String::from_utf8(read(signature)?)?;
            Ok(payload
                .attach(signature.trim().to_owned())?
                .body()?
                .into_bytes())
        }
        Command::Verify(args) => {
            let evidence = Evidence::load(&args.inputs)?;
            evidence.verify(args, &evidence.revoked)?;
            Ok(b"Verified afl/run-report@1\n".to_vec())
        }
    }
}

struct Evidence {
    now_ms: i64,
    trust: VerifiedTrust,
    revoked: BTreeSet<String>,
    subject: Subject,
}

impl Evidence {
    fn load(args: &Inputs) -> Result<Self> {
        let now_ms = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        let anchor: TrustAnchor = serde_json::from_slice(&read(&args.trust_anchor)?)?;
        let trust =
            VerifiedTrust::verify(&String::from_utf8(read(&args.trust)?)?, &anchor, now_ms)?;
        Ok(Self {
            now_ms,
            trust,
            revoked: serde_json::from_slice(&read(&args.revoked)?)?,
            subject: Subject {
                repository: args.repository.clone(),
                base_branch: args.base_branch.clone(),
                base_sha: args.base_sha.clone(),
                head_sha: args.head_sha.clone(),
            },
        })
    }

    fn publication_sample(
        &self,
        inputs: &Inputs,
    ) -> std::result::Result<LiveAdmission<'_>, PublicationError> {
        let invalid = |_| PublicationError::Invalid("live publication revocations");
        let bytes = read(&inputs.revoked)
            .map_err(|_| PublicationError::Invalid("live publication revocations"))?;
        let mut revoked: BTreeSet<String> = serde_json::from_slice(&bytes).map_err(invalid)?;
        revoked.extend(self.revoked.iter().cloned());
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| PublicationError::Deadline)?;
        let observed_utc_ms =
            i64::try_from(elapsed.as_millis()).map_err(|_| PublicationError::Deadline)?;
        if observed_utc_ms < self.now_ms {
            return Err(PublicationError::Deadline);
        }
        Ok(LiveAdmission {
            trust: &self.trust,
            revoked,
            now_ms: observed_utc_ms,
            observed_utc_ms,
        })
    }

    fn verify(&self, args: &Verify, revoked: &BTreeSet<String>) -> Result<VerifiedReport> {
        let report = RunReport::from_body(&String::from_utf8(read(&args.body)?)?)?;
        let inputs = &args.inputs;
        let verified = report.verify(&Verification {
            git: &inputs.repo,
            source: &read(&inputs.source)?,
            ir: &read(&inputs.ir)?,
            pin_digest: &inputs.pin_digest,
            subject: &self.subject,
            trust: &self.trust,
            revoked,
            publisher_key: String::from_utf8(read(&inputs.publisher_key)?)?.trim(),
            publisher_login: &inputs.publisher_login,
            now_ms: self.now_ms,
        })?;
        if let Some(head_ref) = &args.head_ref {
            verified.verify_head_ref(head_ref)?;
        }
        Ok(verified)
    }
}

pub(super) fn merge(args: &Merge) -> i32 {
    publication_result("merge", execute_merge(args))
}

pub(super) fn open_pr(args: &OpenPr) -> i32 {
    publication_result("open", execute_open(args))
}

fn publication_result(operation: &str, result: Result<String>) -> i32 {
    match result {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            // Do not expose untrusted input or transport output.
            let cause = error
                .downcast_ref::<afl_engine::publication::Error>()
                .map_or(
                    "invalid host publication inputs".into(),
                    ToString::to_string,
                );
            eprintln!(
                "AFL GitHub {operation} refused: {}",
                crate::terminal_text(&cause)
            );
            3
        }
    }
}

fn execute_merge(args: &Merge) -> Result<String> {
    let evidence = Evidence::load(&args.evidence.inputs)?;
    let sample = || evidence.publication_sample(&args.evidence.inputs);
    let timing = PublicationTiming::new(&sample, None);
    timing.sample()?;
    // The sink applies live revocations to new merges. Reconciliation checks
    // the exact durable request and its historical opening report.
    let report = evidence.verify(&args.evidence, &BTreeSet::new())?;
    let prepared: PreparedDecision = serde_json::from_slice(&read(&args.prepared)?)?;
    let signed: SignedDecision = serde_json::from_slice(&read(&args.signed)?)?;
    let mut store = Store::open(&args.store)?;
    let mut io = super::github::HostGitHub {
        login: &args.merge_login,
        push_repo: None,
        scope: None,
    };
    let mut remote = GitHub::new(&evidence.subject.repository, &mut io);
    let receipt = Publication {
        repo: &args.evidence.inputs.repo,
        subject: &evidence.subject,
        frame: &FrameKey::new(&args.consumer_frame)?,
        target: Target::Merge {
            number: args.pull_request,
            report: &report,
        },
    }
    .publish(
        &mut store,
        Approval {
            key: &prepared.key()?,
            choice: "merge",
            signed: &signed,
        },
        &Admission {
            trust: &evidence.trust,
            revoked: &evidence.revoked,
            now_ms: evidence.now_ms,
        },
        None,
        &mut remote,
        &timing,
    )?;
    Ok(serde_json::to_string(&receipt)?)
}

fn execute_open(args: &OpenPr) -> Result<String> {
    use afl_engine::publication::Error;

    let inputs = &args.inputs;
    let evidence = Evidence::load(inputs)?;
    let sample = || evidence.publication_sample(inputs);
    let timing = PublicationTiming::new(&sample, None);
    timing.sample()?;
    let pin: Pin = serde_json::from_slice(&read(&args.pin)?)?;
    if pin.digest()? != inputs.pin_digest
        || pin.source_digest != digest(&read(&inputs.source)?)
        || pin.ir_digest != digest(&read(&inputs.ir)?)
    {
        return Err(Error::Report.into());
    }
    let key = String::from_utf8(read(&inputs.publisher_key)?)?;
    let prepared: PreparedDecision = serde_json::from_slice(&read(&args.prepared)?)?;
    let signed: SignedDecision = serde_json::from_slice(&read(&args.signed)?)?;
    let publisher_principal = evidence.trust.resolve_github(&inputs.publisher_login)?;
    if signed
        .signatures
        .iter()
        .any(|proof| proof.signer == publisher_principal)
    {
        return Err(Error::Invalid("GitHub publisher also signed the approval").into());
    }
    let sign = |bytes: &[u8]| sign_report(&args.publisher_secret, bytes);
    let mut store = Store::open(&args.store)?;
    let mut io = super::github::HostGitHub {
        login: &inputs.publisher_login,
        push_repo: Some(&inputs.repo),
        scope: None,
    };
    let mut remote = GitHub::new(&evidence.subject.repository, &mut io);
    let receipt = Publication {
        repo: &inputs.repo,
        subject: &evidence.subject,
        frame: &FrameKey::new(&args.consumer_frame)?,
        target: Target::Open {
            issue: args.issue,
            gate_frame: &FrameKey::new(&args.gate_frame)?,
            local_tree_ref: None,
        },
    }
    .publish(
        &mut store,
        Approval {
            key: &prepared.key()?,
            choice: "open_pr",
            signed: &signed,
        },
        &Admission {
            trust: &evidence.trust,
            revoked: &evidence.revoked,
            now_ms: evidence.now_ms,
        },
        Some(&Publisher {
            pin: &pin,
            login: &inputs.publisher_login,
            public_key: key.trim(),
            sign: &sign,
        }),
        &mut remote,
        &timing,
    )?;
    Ok(serde_json::to_string(&receipt)?)
}

pub(super) fn check_report_key(
    path: &Path,
    public_key: &str,
) -> std::result::Result<(), afl_engine::publication::Error> {
    use afl_engine::publication::Error;

    let key =
        minisign::PublicKey::from_secret_key(&report_secret(path)?).map_err(|_| Error::Report)?;
    if public_key.strip_prefix("minisign:") != Some(key.to_base64().as_str()) {
        return Err(Error::Report);
    }
    Ok(())
}

pub(super) fn sign_report(
    path: &Path,
    bytes: &[u8],
) -> std::result::Result<String, afl_engine::publication::Error> {
    use afl_engine::publication::Error;

    Ok(
        minisign::sign(None, &report_secret(path)?, bytes, None, None)
            .map_err(|_| Error::Report)?
            .into_string(),
    )
}

fn report_secret(
    path: &Path,
) -> std::result::Result<minisign::SecretKey, afl_engine::publication::Error> {
    use afl_engine::publication::Error;

    let bytes = read(path).map_err(|error| {
        if let Some(error) = error.downcast_ref::<std::io::Error>()
            && io_unavailable(error)
        {
            Error::Host(Box::new(afl_engine::reducer::Error::HostUnavailable(
                error.to_string(),
            )))
        } else {
            Error::Report
        }
    })?;
    let encoded = String::from_utf8(bytes).map_err(|_| Error::Report)?;
    let boxed = minisign::SecretKeyBox::from_string(&encoded).map_err(|_| Error::Report)?;
    minisign::SecretKey::from_unencrypted_box(boxed).map_err(|_| Error::Report)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("publication evidence exceeds input limit".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_key_read_failure_is_resumable_and_malformed_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.key");
        assert!(matches!(
            report_secret(&path),
            Err(PublicationError::Host(error))
                if matches!(*error, afl_engine::reducer::Error::HostUnavailable(_))
        ));

        std::fs::write(&path, b"invalid key").unwrap();
        assert!(matches!(
            report_secret(&path),
            Err(PublicationError::Report)
        ));
    }
}
