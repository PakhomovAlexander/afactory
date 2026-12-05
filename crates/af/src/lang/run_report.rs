use afl_engine::{
    approval::{TrustAnchor, VerifiedTrust},
    publication::{RunReport, Subject, UnsignedReport, Verification},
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
            let now_ms = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
            let anchor: TrustAnchor = serde_json::from_slice(&read(&args.trust_anchor)?)?;
            let trust =
                VerifiedTrust::verify(&String::from_utf8(read(&args.trust)?)?, &anchor, now_ms)?;
            let body = String::from_utf8(read(&args.body)?)?;
            let expected = Subject {
                repository: args.repository.clone(),
                base_branch: args.base_branch.clone(),
                base_sha: args.base_sha.clone(),
                head_sha: args.head_sha.clone(),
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
        }
    }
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
