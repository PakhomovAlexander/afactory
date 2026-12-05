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
    Preimage { payload: PathBuf },
    /// Embed a detached publisher signature in the PR body
    Attach {
        payload: PathBuf,
        signature: PathBuf,
    },
    /// Verify a PR body against local Git objects and an independent trust root
    Verify(Box<Verify>),
}

#[derive(Debug, Args)]
pub(crate) struct Verify {
    body: PathBuf,
    #[arg(long)]
    repo: PathBuf,
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    ir: PathBuf,
    #[arg(long)]
    pin_digest: String,
    #[arg(long)]
    repository: String,
    #[arg(long)]
    base_branch: String,
    #[arg(long)]
    base_sha: String,
    #[arg(long)]
    head_sha: String,
    /// Exact refs/heads/... identity reported by the hosting service
    #[arg(long)]
    head_ref: Option<String>,
    #[arg(long)]
    trust: PathBuf,
    #[arg(long)]
    trust_anchor: PathBuf,
    #[arg(long)]
    revoked: PathBuf,
    #[arg(long)]
    publisher_key: PathBuf,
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
    #[arg(long)]
    consumer_frame: String,
    #[arg(long)]
    pull_request: i64,
    #[arg(long)]
    prepared: PathBuf,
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
<<<<<<< fdf9517dc2ff84b3449e8090d4a239447d08a2a4
            },
        })
    }

    fn verify(&self, args: &Verify) -> Result<VerifiedReport> {
        Ok(
            RunReport::from_body(&String::from_utf8(read(&args.body)?)?)?.verify(
                &Verification {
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
                },
            )?,
        )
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
=======
            };
            let report = RunReport::from_body(&body)?.verify(&Verification {
                git: &args.repo,
                source: &read(&args.source)?,
                ir: &read(&args.ir)?,
                pin_digest: &args.pin_digest,
                subject: &expected,
                trust: &trust,
                revoked: &serde_json::from_slice(&read(&args.revoked)?)?,
                publisher_key: String::from_utf8(read(&args.publisher_key)?)?.trim(),
                publisher_login: &args.publisher_login,
                now_ms,
            })?;
            if let Some(head_ref) = &args.head_ref {
                report.verify_head_ref(head_ref)?;
            }
            Ok(b"Verified afl/run-report@1\n".to_vec())
>>>>>>> 7460c2f500f8d3de17dc8ca09cf7783db7d224f2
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
