use afl_engine::{
    approval::{Admission, PreparedDecision, SignedDecision, TrustAnchor, VerifiedTrust},
    publication::{
        Approval, GitHub, Publication, RunReport, Subject, Target, UnsignedReport, Verification,
        VerifiedReport,
    },
    storage::{FrameKey, Store},
};
use clap::{Args, Subcommand};
use std::{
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
    /// Bind verification to the exact refs/heads/... identity reported by the host
    #[arg(long)]
    head_ref: Option<String>,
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
            Evidence::load(args)?.verify(args)?;
            Ok(b"Verified afl/run-report@1\n".to_vec())
        }
    }
}

struct Evidence {
    now_ms: i64,
    trust: VerifiedTrust,
    revoked: std::collections::BTreeSet<String>,
    subject: Subject,
}

impl Evidence {
    fn load(args: &Verify) -> Result<Self> {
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

    fn verify(&self, args: &Verify) -> Result<VerifiedReport> {
        let report = RunReport::from_body(&String::from_utf8(read(&args.body)?)?)?;
        let verified = report.verify(&Verification {
            git: &args.repo,
            source: &read(&args.source)?,
            ir: &read(&args.ir)?,
            pin_digest: &args.pin_digest,
            subject: &self.subject,
            trust: &self.trust,
            revoked: &self.revoked,
            publisher_key: String::from_utf8(read(&args.publisher_key)?)?.trim(),
            publisher_login: &args.publisher_login,
            now_ms: self.now_ms,
        })?;
        if let Some(head_ref) = &args.head_ref {
            verified.verify_head_ref(head_ref)?;
        }
        Ok(verified)
    }
}

pub(super) fn merge(args: &Merge) -> i32 {
    match execute_merge(args) {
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
            eprintln!("AFL GitHub merge refused: {}", crate::terminal_text(&cause));
            3
        }
    }
}

fn execute_merge(args: &Merge) -> Result<String> {
    let evidence = Evidence::load(&args.evidence)?;
    let report = evidence.verify(&args.evidence)?;
    let prepared: PreparedDecision = serde_json::from_slice(&read(&args.prepared)?)?;
    let signed: SignedDecision = serde_json::from_slice(&read(&args.signed)?)?;
    let mut store = Store::open(&args.store)?;
    let mut io = super::github::HostGitHub {
        login: &args.merge_login,
    };
    let mut remote = GitHub::new(&evidence.subject.repository, &mut io);
    let receipt = Publication {
        repo: &args.evidence.repo,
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
    )?;
    Ok(serde_json::to_string(&receipt)?)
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
