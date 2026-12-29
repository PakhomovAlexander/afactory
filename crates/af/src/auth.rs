//! Human-friendly, fail-closed provider authorization for AFL workflows (`af auth`).
//!
//! Supports three explicit authorization modes:
//! 1. **Session Grants (default):** Time-bounded & token/cost-budgeted signed leases
//!    (e.g. `af auth grant --providers antigravity,codex-subscription --ttl 8h --tokens 2M --mode read-only`).
//! 2. **Approve-Once:** Single-run interactive approval (`af lang run --approve-once`), requiring
//!    an interactive terminal confirmation so non-interactive agents cannot silently self-approve.
//! 3. **Standing / YOLO Mode:** Persistent standing permission for dedicated VMs or developer
//!    machines (`af auth yolo --enable` or `af auth grant --standing --mode all`), revocable
//!    at any time via `af auth revoke --all` or `af auth yolo --disable`.

use std::{
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::{Args, Subcommand, ValueEnum};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const LEDGER_SCHEMA: &str = "af/auth-grants@1";
const KEY_FILE: &str = "signing.key";
const GRANTS_FILE: &str = "grants.json";
const LOCK_FILE: &str = ".grants.lock";
pub(crate) const DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS: u64 = 20_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum GrantMode {
    /// Only read-only zero-tool agent turns and pure/read-only connectors are permitted
    ReadOnly,
    /// All enrolled providers, implementers, and workflow operations are permitted
    All,
}

impl GrantMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrantKind {
    Session,
    ApproveOnce,
    Standing,
}

impl GrantKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::ApproveOnce => "approve_once",
            Self::Standing => "standing",
        }
    }
}

/// Immutable signed scope of an authorization grant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GrantScope {
    pub(crate) id: String,
    pub(crate) kind: GrantKind,
    pub(crate) mode: GrantMode,
    /// Provider names or backend kinds (`"*"` permits any enrolled provider).
    pub(crate) providers: Vec<String>,
    /// Optional repository allowlist (empty permits any repository).
    pub(crate) repositories: Vec<String>,
    pub(crate) issued_at_ms: i64,
    /// `None` for standing/YOLO grants.
    pub(crate) expires_at_ms: Option<i64>,
    /// `None` means unlimited token budget.
    pub(crate) token_budget: Option<u64>,
    /// Always `true` whenever `token_budget.is_some()`: every finite grant budget requires
    /// hard pre-inference token ceiling enforcement, refusing providers that cannot enforce
    /// pre-inference token limits. Only explicitly unlimited grants (`token_budget: None`)
    /// may authorize providers without hard pre-inference token caps.
    #[serde(default)]
    pub(crate) strict_token_ceiling: bool,
    /// `None` means unlimited USD cost (or subscription $0 providers).
    pub(crate) max_cost_microusd: Option<u64>,
    /// `Some(1)` for `--approve-once`, `None` for multi-run session/standing grants.
    pub(crate) max_runs: Option<u64>,
    pub(crate) note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReservationStatus {
    Active,
    UnknownUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunReservation {
    pub(crate) run_id: String,
    pub(crate) reserved_tokens: u64,
    pub(crate) reserved_cost_microusd: u64,
    pub(crate) created_at_ms: i64,
    pub(crate) status: ReservationStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BoundUserGrant {
    pub(crate) grant_id: String,
    pub(crate) run_id: String,
    pub(crate) reserved_tokens: u64,
    /// `None` means the bound grant has no USD cost cap (unlimited); `Some(n)` is the
    /// remaining reserved micro-USD cost cap (where `Some(0)` means zero cost allowance).
    #[serde(default)]
    pub(crate) reserved_cost_microusd: Option<u64>,
    #[serde(default)]
    pub(crate) strict_token_ceiling: bool,
    pub(crate) mode: GrantMode,
    pub(crate) providers: Vec<String>,
    pub(crate) repositories: Vec<String>,
    pub(crate) expires_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunUsageOutcome {
    Known {
        tokens: u64,
        cost_microusd: u64,
    },
    Unknown {
        retained_tokens: Option<u64>,
        retained_cost_microusd: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GrantRecord {
    pub(crate) scope: GrantScope,
    /// Base64url Ed25519 signature over canonical JSON of `scope`.
    pub(crate) signature: String,
    pub(crate) revoked: bool,
    pub(crate) revoked_at_ms: Option<i64>,
    pub(crate) tokens_used: u64,
    pub(crate) cost_microusd_used: u64,
    pub(crate) runs_used: u64,
    #[serde(default)]
    pub(crate) recent_run_ids: Vec<String>,
    #[serde(default)]
    pub(crate) reservations: Vec<RunReservation>,
    #[serde(default)]
    pub(crate) reconciled_run_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GrantLedger {
    schema: String,
    public_key: String,
    grants: Vec<GrantRecord>,
}

#[derive(Debug, Args)]
pub(crate) struct AuthNamespace {
    #[command(subcommand)]
    pub(crate) command: AuthSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuthSubcommand {
    /// Authorize providers for a time period and token budget (or standing mode)
    Grant(GrantArgs),
    /// Enable or disable standing auto-approve (YOLO) mode for dedicated VMs/dev hosts
    Yolo(YoloArgs),
    /// Show active provider authorizations, remaining TTL, and token budget
    Status(AuthStatusArgs),
    /// Revoke one authorization grant or all active grants immediately
    Revoke(RevokeArgs),
    /// Agent preflight: check if providers are authorized or print the exact grant command
    Request(RequestArgs),
}

#[derive(Debug, Args)]
pub(crate) struct GrantArgs {
    /// Comma-separated provider names or backends (e.g. `antigravity,codex-subscription` or `all`)
    #[arg(long, default_value = "all")]
    pub(crate) providers: String,
    /// Lease duration (e.g. `30m`, `1h`, `8h`, `24h`, `7d`) [ignored with --standing]
    #[arg(long, default_value = "1h")]
    pub(crate) ttl: String,
    /// Token budget (e.g. `500k`, `2M`, `10M`, `unlimited`). Finite budgets require hard
    /// pre-inference token ceiling enforcement; pass `--tokens unlimited` (or `af auth yolo
    /// --enable`) for providers that cannot enforce hard pre-inference token caps.
    #[arg(long, default_value = "2M")]
    pub(crate) tokens: String,
    /// Optional USD cost cap across runs (e.g. `5.0`)
    #[arg(long)]
    pub(crate) max_cost_usd: Option<f64>,
    /// Authorization mode (`read-only` or `all`)
    #[arg(long, value_enum, default_value_t = GrantMode::ReadOnly)]
    pub(crate) mode: GrantMode,
    /// Optional comma-separated repository allowlist (e.g. `owner/repo`)
    #[arg(long)]
    pub(crate) repos: Option<String>,
    /// Create a non-expiring standing grant (ideal for dedicated VMs)
    #[arg(long)]
    pub(crate) standing: bool,
    /// Optional human note describing why this grant was created
    #[arg(long)]
    pub(crate) note: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct YoloArgs {
    /// Enable standing auto-approve mode (default when neither --enable nor --disable is passed)
    #[arg(long, conflicts_with = "disable")]
    pub(crate) enable: bool,
    /// Disable standing auto-approve mode (revokes all standing grants)
    #[arg(long, conflicts_with = "enable")]
    pub(crate) disable: bool,
    /// Optional token budget cap even in standing mode (default: unlimited)
    #[arg(long)]
    pub(crate) tokens: Option<String>,
    /// Scope mode for standing authorization [default: all]
    #[arg(long, value_enum, default_value_t = GrantMode::All)]
    pub(crate) mode: GrantMode,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct AuthStatusArgs {
    /// Include expired and revoked historical grants
    #[arg(long)]
    pub(crate) all: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RevokeArgs {
    /// Grant ID to revoke (omit with --all to revoke every active grant)
    pub(crate) grant_id: Option<String>,
    /// Revoke all active grants (including standing/YOLO grants)
    #[arg(long)]
    pub(crate) all: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct RequestArgs {
    /// Comma-separated provider names or backends needed by the workflow
    #[arg(long, default_value = "all")]
    pub(crate) providers: String,
    /// Requested lease duration if a new grant is needed (e.g. `1h`, `8h`)
    #[arg(long, default_value = "1h")]
    pub(crate) ttl: String,
    /// Requested token budget if a new grant is needed (e.g. `500k`, `2M`)
    #[arg(long, default_value = "2M")]
    pub(crate) tokens: String,
    /// Required authorization mode (`read-only` or `all`)
    #[arg(long, value_enum, default_value_t = GrantMode::ReadOnly)]
    pub(crate) mode: GrantMode,
    /// Optional repository the workflow targets
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Emit machine-readable JSON
    #[arg(long)]
    pub(crate) json: bool,
}

pub(crate) fn run(args: &AuthNamespace) -> i32 {
    match &args.command {
        AuthSubcommand::Grant(g) => finish_cmd(cmd_grant(g)),
        AuthSubcommand::Yolo(y) => finish_cmd(cmd_yolo(y)),
        AuthSubcommand::Status(s) => finish_cmd(cmd_status(s)),
        AuthSubcommand::Revoke(r) => finish_cmd(cmd_revoke(r)),
        AuthSubcommand::Request(req) => match cmd_request(req) {
            Ok(true) => 0,
            Ok(false) => 3,
            Err(err) => {
                eprintln!("error: {err}");
                1
            }
        },
    }
}

fn finish_cmd(res: Result<(), String>) -> i32 {
    match res {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_NOW_MS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
    static TEST_AUTH_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_auth_dir<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<PathBuf>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_AUTH_DIR.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_AUTH_DIR.with(|cell| cell.borrow_mut().replace(dir.to_path_buf()));
    let _reset = Reset(prev);
    f()
}

#[cfg(test)]
pub(crate) fn test_issue_and_reserve_unlimited_grant(
    auth_root: &Path,
    grant_id: &str,
    run_id: &str,
    provider_backend: &str,
    repository: &str,
) {
    test_issue_and_reserve_unlimited_grant_with_expiry(
        auth_root,
        grant_id,
        run_id,
        provider_backend,
        repository,
        None,
    );
}

#[cfg(test)]
pub(crate) fn test_issue_and_reserve_unlimited_grant_with_expiry(
    auth_root: &Path,
    grant_id: &str,
    run_id: &str,
    provider_backend: &str,
    repository: &str,
    expires_at_ms: Option<i64>,
) {
    let key = load_or_create_signing_key(auth_root).unwrap();
    let pub_b64 = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
    let now = now_ms().unwrap();
    let scope = GrantScope {
        id: grant_id.to_owned(),
        kind: if expires_at_ms.is_some() {
            GrantKind::Session
        } else {
            GrantKind::Standing
        },
        mode: GrantMode::All,
        providers: vec![provider_backend.to_owned()],
        repositories: vec![repository.to_owned()],
        issued_at_ms: now,
        expires_at_ms,
        token_budget: None,
        strict_token_ceiling: false,
        max_cost_microusd: None,
        max_runs: None,
        note: None,
    };
    let rec = GrantRecord {
        signature: sign_scope(&key, &scope).unwrap(),
        scope,
        revoked: false,
        revoked_at_ms: None,
        tokens_used: 0,
        cost_microusd_used: 0,
        runs_used: 0,
        recent_run_ids: vec![run_id.to_owned()],
        reservations: vec![RunReservation {
            run_id: run_id.to_owned(),
            reserved_tokens: DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS,
            reserved_cost_microusd: 0,
            created_at_ms: now,
            status: ReservationStatus::Active,
        }],
        reconciled_run_ids: Vec::new(),
    };
    let ledger = GrantLedger {
        schema: LEDGER_SCHEMA.into(),
        public_key: pub_b64,
        grants: vec![rec],
    };
    save_ledger(auth_root, &ledger).unwrap();
}

#[cfg(test)]
pub(crate) fn test_lock_ledger(auth_root: &Path) -> nix::fcntl::Flock<fs::File> {
    lock_ledger(auth_root).unwrap()
}

#[cfg(test)]
pub(crate) fn with_test_now_ms<T>(fixed_now_ms: i64, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<i64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_NOW_MS.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_NOW_MS.with(|cell| cell.replace(Some(fixed_now_ms)));
    let _reset = Reset(prev);
    f()
}

pub(crate) fn now_ms() -> Result<i64, String> {
    #[cfg(test)]
    if let Some(fixed) = TEST_NOW_MS.with(std::cell::Cell::get) {
        return Ok(fixed);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis()
        .try_into()
        .map_err(|_| "system clock overflow".to_string())
}

fn auth_dir(create: bool) -> Result<PathBuf, String> {
    #[cfg(test)]
    let thread_override = TEST_AUTH_DIR.with(|cell| cell.borrow().clone());
    #[cfg(not(test))]
    let thread_override: Option<PathBuf> = None;
    let base = if let Some(override_dir) = thread_override {
        override_dir
    } else if let Some(override_dir) = std::env::var_os("AF_TEST_AUTH_DIR") {
        PathBuf::from(override_dir)
    } else {
        crate::xdg_state_root()?.join("af/auth")
    };
    if create && !base.exists() {
        if let Some(parent) = base.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&base) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("creating {}: {err}", base.display())),
        }
    }
    if base.exists() {
        let meta = fs::symlink_metadata(&base).map_err(|e| e.to_string())?;
        let euid = nix::unistd::geteuid().as_raw();
        if !meta.is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
            return Err(format!(
                "auth state directory `{}` must be owned by uid {} with mode 0700",
                base.display(),
                euid
            ));
        }
    }
    Ok(base)
}

fn load_or_create_signing_key(dir: &Path) -> Result<SigningKey, String> {
    let key_path = dir.join(KEY_FILE);
    if key_path.exists() {
        let meta = fs::symlink_metadata(&key_path).map_err(|e| e.to_string())?;
        let euid = nix::unistd::geteuid().as_raw();
        if !meta.is_file() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
            return Err(format!(
                "auth signing key `{}` must be a regular file owned by uid {} with mode 0600",
                key_path.display(),
                euid
            ));
        }
        let encoded = fs::read_to_string(&key_path).map_err(|e| e.to_string())?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|e| format!("corrupt auth signing key: {e}"))?;
        let seed: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "corrupt auth signing key length".to_string())?;
        return Ok(SigningKey::from_bytes(&seed));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("entropy error: {e}"))?;
    let key = SigningKey::from_bytes(&seed);
    let encoded = URL_SAFE_NO_PAD.encode(seed);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key_path)
        .map_err(|e| format!("creating {}: {e}", key_path.display()))?;
    file.write_all(encoded.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(key)
}

fn load_verifying_key(dir: &Path) -> Result<Option<VerifyingKey>, String> {
    let key_path = dir.join(KEY_FILE);
    if !key_path.exists() {
        return Ok(None);
    }
    Ok(Some(load_or_create_signing_key(dir)?.verifying_key()))
}

fn canonical_scope_bytes(scope: &GrantScope) -> Result<Vec<u8>, String> {
    let val = serde_json::to_value(scope).map_err(|e| e.to_string())?;
    let canonical = af_contracts::canonical_json::canonicalize(&val)
        .map_err(|e| format!("canonicalizing grant scope: {e}"))?;
    Ok(canonical)
}

fn sign_scope(key: &SigningKey, scope: &GrantScope) -> Result<String, String> {
    let bytes = canonical_scope_bytes(scope)?;
    let sig = key.sign(&bytes);
    Ok(URL_SAFE_NO_PAD.encode(sig.to_bytes()))
}

fn verify_record(verifying_key: &VerifyingKey, record: &GrantRecord) -> bool {
    let Ok(bytes) = canonical_scope_bytes(&record.scope) else {
        return false;
    };
    let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(&record.signature) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
        return false;
    };
    let signature = Signature::from_bytes(&sig_arr);
    verifying_key.verify(&bytes, &signature).is_ok()
}

fn load_ledger(dir: &Path) -> Result<Option<(GrantLedger, VerifyingKey)>, String> {
    let path = dir.join(GRANTS_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let Some(vk) = load_verifying_key(dir)? else {
        return Err("auth grants exist without a signing key".into());
    };
    let raw = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let ledger: GrantLedger =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt auth grants ledger: {e}"))?;
    if ledger.schema != LEDGER_SCHEMA {
        return Err(format!(
            "unsupported auth ledger schema `{}`",
            ledger.schema
        ));
    }
    let expected_pub = URL_SAFE_NO_PAD.encode(vk.as_bytes());
    if ledger.public_key != expected_pub {
        return Err("auth ledger public key does not match local signing key".into());
    }
    Ok(Some((ledger, vk)))
}

fn lock_ledger(dir: &Path) -> Result<nix::fcntl::Flock<fs::File>, String> {
    let lock_path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("opening auth ledger lock `{}`: {e}", lock_path.display()))?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive)
        .map_err(|(_, errno)| format!("locking auth ledger `{}`: {errno}", lock_path.display()))
}

fn committed_tokens(record: &GrantRecord) -> u64 {
    let reserved: u64 = record
        .reservations
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.reserved_tokens));
    record.tokens_used.saturating_add(reserved)
}

fn committed_cost(record: &GrantRecord) -> u64 {
    let reserved: u64 = record
        .reservations
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.reserved_cost_microusd));
    record.cost_microusd_used.saturating_add(reserved)
}

fn committed_runs(record: &GrantRecord) -> u64 {
    record
        .runs_used
        .saturating_add(record.reservations.len() as u64)
}

fn save_ledger(dir: &Path, ledger: &GrantLedger) -> Result<(), String> {
    let path = dir.join(GRANTS_FILE);
    let tmp = dir.join(format!(".{GRANTS_FILE}.tmp.{}", std::process::id()));
    let body = serde_json::to_string_pretty(ledger).map_err(|e| e.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    file.write_all(body.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    if let Ok(dir_file) = fs::File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

pub(crate) fn parse_duration_ms(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let (num_str, mult_ms): (&str, i64) = if let Some(n) = trimmed.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = trimmed.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = trimmed.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = trimmed.strip_suffix('h') {
        (n, 3_600_000)
    } else if let Some(n) = trimmed.strip_suffix('d') {
        (n, 86_400_000)
    } else {
        return Err(format!(
            "invalid duration `{raw}`; use a suffix like `30m`, `1h`, `8h`, or `7d`"
        ));
    };
    let n: i64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration number in `{raw}`"))?;
    if n <= 0 {
        return Err(format!("duration `{raw}` must be positive"));
    }
    n.checked_mul(mult_ms)
        .ok_or_else(|| format!("duration `{raw}` overflows"))
}

pub(crate) fn parse_token_budget(raw: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed == "unlimited" || trimmed == "none" || trimmed == "inf" {
        return Ok(None);
    }
    let (num_str, mult): (&str, u64) = if let Some(n) = trimmed.strip_suffix('m') {
        (n, 1_000_000)
    } else if let Some(n) = trimmed.strip_suffix('k') {
        (n, 1_000)
    } else {
        (trimmed.as_str(), 1)
    };
    if let Ok(int_val) = num_str.parse::<u64>() {
        if int_val == 0 {
            return Err("token budget must be positive (or `unlimited`)".into());
        }
        return int_val
            .checked_mul(mult)
            .map(Some)
            .ok_or_else(|| format!("token budget `{raw}` overflows"));
    }
    let float_val: f64 = num_str
        .parse()
        .map_err(|_| format!("invalid token budget `{raw}`; e.g. `500k`, `2M`, `unlimited`"))?;
    if !float_val.is_finite() || float_val <= 0.0 {
        return Err("token budget must be positive".into());
    }
    Ok(Some((float_val * mult as f64).round() as u64))
}

fn parse_csv_list(raw: &str) -> Vec<String> {
    let items: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.eq_ignore_ascii_case("all") || s == "*" {
                "*".to_string()
            } else if s.eq_ignore_ascii_case("agy") {
                "antigravity".to_string()
            } else if s.eq_ignore_ascii_case("codex") {
                "codex-subscription".to_string()
            } else {
                s.to_string()
            }
        })
        .collect();
    if items.is_empty() || items.iter().any(|p| p == "*") {
        vec!["*".into()]
    } else {
        items
    }
}

fn new_grant_id(prefix: &str) -> Result<String, String> {
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).map_err(|e| e.to_string())?;
    Ok(format!("{prefix}-{}", af_contracts::hex::encode(&rnd)))
}

fn issue_grant(scope: GrantScope) -> Result<GrantRecord, String> {
    let dir = auth_dir(true)?;
    let _lock = lock_ledger(&dir)?;
    let key = load_or_create_signing_key(&dir)?;
    let pub_b64 = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
    let signature = sign_scope(&key, &scope)?;
    let record = GrantRecord {
        scope,
        signature,
        revoked: false,
        revoked_at_ms: None,
        tokens_used: 0,
        cost_microusd_used: 0,
        runs_used: 0,
        recent_run_ids: Vec::new(),
        reservations: Vec::new(),
        reconciled_run_ids: Vec::new(),
    };
    let mut ledger = match load_ledger(&dir)? {
        Some((ledger, _)) => ledger,
        None => GrantLedger {
            schema: LEDGER_SCHEMA.into(),
            public_key: pub_b64,
            grants: Vec::new(),
        },
    };
    ledger.grants.push(record.clone());
    save_ledger(&dir, &ledger)?;
    Ok(record)
}

fn is_record_active(record: &GrantRecord, vk: &VerifyingKey, now: i64) -> bool {
    if record.revoked || !verify_record(vk, record) {
        return false;
    }
    if let Some(exp) = record.scope.expires_at_ms
        && now >= exp
    {
        return false;
    }
    if let Some(max_runs) = record.scope.max_runs
        && committed_runs(record) >= max_runs
    {
        return false;
    }
    if let Some(budget) = record.scope.token_budget
        && committed_tokens(record) >= budget
    {
        return false;
    }
    if let Some(cost_cap) = record.scope.max_cost_microusd
        && committed_cost(record) > cost_cap
    {
        return false;
    }
    true
}

fn grant_covers(
    record: &GrantRecord,
    providers: &[String],
    repo: Option<&str>,
    required_mode: GrantMode,
) -> bool {
    if matches!(required_mode, GrantMode::All) && !matches!(record.scope.mode, GrantMode::All) {
        return false;
    }
    let prov_ok = record.scope.providers.iter().any(|p| p == "*")
        || providers.iter().all(|needed| {
            needed == "*"
                || record
                    .scope
                    .providers
                    .iter()
                    .any(|allowed| allowed == needed)
        });
    if !prov_ok {
        return false;
    }
    if let Some(repo) = repo
        && !record.scope.repositories.is_empty()
        && !record
            .scope
            .repositories
            .iter()
            .any(|r| r == "*" || r == repo)
    {
        return false;
    }
    true
}

fn format_remaining(ms: i64) -> String {
    if ms <= 0 {
        return "expired".into();
    }
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn cmd_grant(args: &GrantArgs) -> Result<(), String> {
    let now = now_ms()?;
    let expires_at_ms = if args.standing {
        None
    } else {
        let ttl_ms = parse_duration_ms(&args.ttl)?;
        Some(now.checked_add(ttl_ms).ok_or("TTL overflow")?)
    };
    let token_budget = parse_token_budget(&args.tokens)?;
    let max_cost_microusd = match args.max_cost_usd {
        Some(usd) if usd.is_finite() && usd >= 0.0 => Some((usd * 1_000_000.0).round() as u64),
        Some(_) => return Err("--max-cost-usd must be a non-negative finite number".into()),
        None => None,
    };
    let providers = parse_csv_list(&args.providers);
    let repositories = args
        .repos
        .as_deref()
        .map(|r| {
            r.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let kind = if args.standing {
        GrantKind::Standing
    } else {
        GrantKind::Session
    };
    let scope = GrantScope {
        id: new_grant_id(if args.standing { "standing" } else { "grant" })?,
        kind,
        mode: args.mode,
        providers,
        repositories,
        issued_at_ms: now,
        expires_at_ms,
        token_budget,
        strict_token_ceiling: token_budget.is_some(),
        max_cost_microusd,
        max_runs: None,
        note: args.note.clone(),
    };
    let record = issue_grant(scope)?;
    emit_grant(&record, now, args.json)
}

fn cmd_yolo(args: &YoloArgs) -> Result<(), String> {
    let now = now_ms()?;
    if args.disable {
        let dir = auth_dir(false)?;
        if !dir.exists() {
            if args.json {
                println!(
                    "{}",
                    json!({"schema": "af/auth-yolo@1", "enabled": false, "revoked": 0})
                );
            } else {
                println!("Standing (YOLO) mode is already disabled.");
            }
            return Ok(());
        }
        let _lock = lock_ledger(&dir)?;
        let Some((mut ledger, _)) = load_ledger(&dir)? else {
            if args.json {
                println!(
                    "{}",
                    json!({"schema": "af/auth-yolo@1", "enabled": false, "revoked": 0})
                );
            } else {
                println!("Standing (YOLO) mode is already disabled.");
            }
            return Ok(());
        };
        let mut count = 0usize;
        for g in &mut ledger.grants {
            if g.scope.kind == GrantKind::Standing && !g.revoked {
                g.revoked = true;
                g.revoked_at_ms = Some(now);
                count += 1;
            }
        }
        save_ledger(&dir, &ledger)?;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema": "af/auth-yolo@1",
                    "enabled": false,
                    "revoked": count,
                }))
                .map_err(|e| e.to_string())?
            );
        } else {
            println!("Disabled standing (YOLO) mode (revoked {count} standing grant(s)).");
        }
        return Ok(());
    }

    let token_budget = match &args.tokens {
        Some(raw) => parse_token_budget(raw)?,
        None => None,
    };
    let scope = GrantScope {
        id: new_grant_id("yolo")?,
        kind: GrantKind::Standing,
        mode: args.mode,
        providers: vec!["*".into()],
        repositories: Vec::new(),
        issued_at_ms: now,
        expires_at_ms: None,
        token_budget,
        strict_token_ceiling: token_budget.is_some(),
        max_cost_microusd: None,
        max_runs: None,
        note: Some("Standing YOLO auto-approve mode".into()),
    };
    let record = issue_grant(scope)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/auth-yolo@1",
                "enabled": true,
                "grant": grant_view(&record, now, true),
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "Standing (YOLO) mode ENABLED: {} (mode={}, providers=all, budget={})",
            record.scope.id,
            record.scope.mode.as_str(),
            record
                .scope
                .token_budget
                .map(format_tokens)
                .unwrap_or_else(|| "unlimited".into())
        );
        println!("  Disable anytime with: af auth yolo --disable");
    }
    Ok(())
}

fn grant_view(record: &GrantRecord, now: i64, active: bool) -> Value {
    let remaining_ms = record
        .scope
        .expires_at_ms
        .map(|exp| exp.saturating_sub(now).max(0));
    let reserved_tokens: u64 = record
        .reservations
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.reserved_tokens));
    let remaining_tokens = record
        .scope
        .token_budget
        .map(|cap| cap.saturating_sub(committed_tokens(record)));
    json!({
        "id": record.scope.id,
        "kind": record.scope.kind.as_str(),
        "mode": record.scope.mode.as_str(),
        "active": active,
        "revoked": record.revoked,
        "providers": record.scope.providers,
        "repositories": record.scope.repositories,
        "issued_at_ms": record.scope.issued_at_ms,
        "expires_at_ms": record.scope.expires_at_ms,
        "remaining_ms": remaining_ms,
        "token_budget": record.scope.token_budget,
        "budget_enforcement": if record.scope.token_budget.is_some() {
            "strict"
        } else {
            "unlimited"
        },
        "tokens_used": record.tokens_used,
        "reserved_tokens": reserved_tokens,
        "active_reservations": record.reservations.len(),
        "remaining_tokens": remaining_tokens,
        "max_cost_microusd": record.scope.max_cost_microusd,
        "cost_microusd_used": record.cost_microusd_used,
        "runs_used": record.runs_used,
        "max_runs": record.scope.max_runs,
        "note": record.scope.note,
    })
}

fn emit_grant(record: &GrantRecord, now: i64, as_json: bool) -> Result<(), String> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/auth-grant@1",
                "grant": grant_view(record, now, true),
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        let ttl_str = record
            .scope
            .expires_at_ms
            .map(|exp| format_remaining(exp - now))
            .unwrap_or_else(|| "standing (no expiry)".into());
        let budget_str = record
            .scope
            .token_budget
            .map(format_tokens)
            .unwrap_or_else(|| "unlimited".into());
        let enforcement_str = if record.scope.token_budget.is_some() {
            "strict"
        } else {
            "unlimited"
        };
        println!(
            "Authorized {} [{}]  mode={}  providers={}  ttl={}  tokens={} ({})",
            record.scope.id,
            record.scope.kind.as_str(),
            record.scope.mode.as_str(),
            record.scope.providers.join(","),
            ttl_str,
            budget_str,
            enforcement_str,
        );
        println!("  Revoke anytime with: af auth revoke {}", record.scope.id);
    }
    Ok(())
}

pub(crate) fn status_json() -> Result<Value, String> {
    let now = now_ms()?;
    let dir = auth_dir(false)?;
    let Some((ledger, vk)) = load_ledger(&dir)? else {
        return Ok(json!({
            "schema": "af/auth-status@1",
            "standing_enabled": false,
            "active_count": 0,
            "grants": [],
        }));
    };
    let mut active_count = 0usize;
    let mut standing_enabled = false;
    let mut views = Vec::new();
    for g in &ledger.grants {
        let active = is_record_active(g, &vk, now);
        if active {
            active_count += 1;
            if g.scope.kind == GrantKind::Standing {
                standing_enabled = true;
            }
        }
        views.push(grant_view(g, now, active));
    }
    Ok(json!({
        "schema": "af/auth-status@1",
        "standing_enabled": standing_enabled,
        "active_count": active_count,
        "grants": views,
    }))
}

fn cmd_status(args: &AuthStatusArgs) -> Result<(), String> {
    let now = now_ms()?;
    let dir = auth_dir(false)?;
    let Some((ledger, vk)) = load_ledger(&dir)? else {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema": "af/auth-status@1",
                    "standing_enabled": false,
                    "active_count": 0,
                    "grants": [],
                }))
                .map_err(|e| e.to_string())?
            );
        } else {
            println!("No active AFL provider authorizations.");
            println!(
                "  Grant a session lease:  af auth grant --providers all --ttl 1h --tokens 2M --mode read-only"
            );
            println!("  Or enable VM YOLO mode: af auth yolo --enable");
        }
        return Ok(());
    };
    let mut views = Vec::new();
    let mut active_count = 0usize;
    let mut standing_enabled = false;
    for g in &ledger.grants {
        let active = is_record_active(g, &vk, now);
        if active {
            active_count += 1;
            if g.scope.kind == GrantKind::Standing {
                standing_enabled = true;
            }
        }
        if args.all || active {
            views.push((g, active));
        }
    }
    if args.json {
        let json_views: Vec<Value> = views
            .iter()
            .map(|(g, active)| grant_view(g, now, *active))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/auth-status@1",
                "standing_enabled": standing_enabled,
                "active_count": active_count,
                "grants": json_views,
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "AFL Authorizations: {} active (standing/YOLO: {})",
            active_count,
            if standing_enabled { "ON" } else { "off" }
        );
        if views.is_empty() {
            println!("  (none active)");
            println!(
                "  Grant a session lease:  af auth grant --providers all --ttl 1h --tokens 2M --mode read-only"
            );
        }
        for (g, active) in views {
            let state = if active {
                "ACTIVE"
            } else if g.revoked {
                "REVOKED"
            } else {
                "EXPIRED/EXHAUSTED"
            };
            let ttl = g
                .scope
                .expires_at_ms
                .map(|exp| format_remaining(exp - now))
                .unwrap_or_else(|| "standing".into());
            let budget = match g.scope.token_budget {
                Some(cap) => format!(
                    "{} / {} remaining",
                    format_tokens(cap.saturating_sub(g.tokens_used)),
                    format_tokens(cap)
                ),
                None => format!("unlimited ({} used)", format_tokens(g.tokens_used)),
            };
            println!(
                "  {}  [{}] ({}/{})  providers={}  ttl={}  tokens={}  runs={}",
                g.scope.id,
                state,
                g.scope.kind.as_str(),
                g.scope.mode.as_str(),
                g.scope.providers.join(","),
                ttl,
                budget,
                g.runs_used,
            );
        }
    }
    Ok(())
}

fn cmd_revoke(args: &RevokeArgs) -> Result<(), String> {
    if !args.all && args.grant_id.is_none() {
        return Err("specify a GRANT_ID or pass `--all`".into());
    }
    let now = now_ms()?;
    let dir = auth_dir(false)?;
    if !dir.exists() {
        if args.json {
            println!("{}", json!({"schema": "af/auth-revoke@1", "revoked": []}));
        } else {
            println!("No grants to revoke.");
        }
        return Ok(());
    }
    let _lock = lock_ledger(&dir)?;
    let Some((mut ledger, _)) = load_ledger(&dir)? else {
        if args.json {
            println!("{}", json!({"schema": "af/auth-revoke@1", "revoked": []}));
        } else {
            println!("No grants to revoke.");
        }
        return Ok(());
    };
    let mut revoked_ids = Vec::new();
    for g in &mut ledger.grants {
        let matches = args.all || args.grant_id.as_deref() == Some(g.scope.id.as_str());
        if matches && !g.revoked {
            g.revoked = true;
            g.revoked_at_ms = Some(now);
            revoked_ids.push(g.scope.id.clone());
        }
    }
    save_ledger(&dir, &ledger)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/auth-revoke@1",
                "revoked": revoked_ids,
            }))
            .map_err(|e| e.to_string())?
        );
    } else if revoked_ids.is_empty() {
        println!("No matching active grants found.");
    } else {
        println!(
            "Revoked {} grant(s): {}",
            revoked_ids.len(),
            revoked_ids.join(", ")
        );
    }
    Ok(())
}

fn cmd_request(args: &RequestArgs) -> Result<bool, String> {
    let providers = parse_csv_list(&args.providers);
    let now = now_ms()?;
    if let Some(grant) = find_active_grant(&providers, args.repo.as_deref(), args.mode, None)? {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema": "af/auth-request@1",
                    "authorized": true,
                    "grant": grant_view(&grant, now, true),
                }))
                .map_err(|e| e.to_string())?
            );
        } else {
            let ttl = grant
                .scope
                .expires_at_ms
                .map(|exp| format_remaining(exp - now))
                .unwrap_or_else(|| "standing".into());
            let rem = grant
                .scope
                .token_budget
                .map(|cap| format_tokens(cap.saturating_sub(grant.tokens_used)))
                .unwrap_or_else(|| "unlimited".into());
            println!(
                "Authorized by active grant {} ({}/{}, ttl={}, remaining_tokens={}). Ready to launch.",
                grant.scope.id,
                grant.scope.kind.as_str(),
                grant.scope.mode.as_str(),
                ttl,
                rem
            );
        }
        return Ok(true);
    }
    let repo_flag = args
        .repo
        .as_deref()
        .map(|r| format!(" --repos {r}"))
        .unwrap_or_default();
    let suggested = format!(
        "af auth grant --providers {} --ttl {} --tokens {} --mode {}{repo_flag}",
        args.providers,
        args.ttl,
        args.tokens,
        args.mode.as_str()
    );
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": "af/auth-request@1",
                "authorized": false,
                "suggested_command": suggested,
                "yolo_command": "af auth yolo --enable",
            }))
            .map_err(|e| e.to_string())?
        );
    } else {
        println!("No active authorization covers this workflow.");
        println!("Ask the user to authorize once:");
        println!("  {suggested}");
        println!("Or enable standing auto-approve on a dedicated VM:");
        println!("  af auth yolo --enable");
    }
    Ok(false)
}

/// Find the best active, cryptographically verified grant covering `(providers, repo, mode)`.
pub(crate) fn find_active_grant(
    providers: &[String],
    repo: Option<&str>,
    required_mode: GrantMode,
    explicit_grant_id: Option<&str>,
) -> Result<Option<GrantRecord>, String> {
    let now = now_ms()?;
    let dir = auth_dir(false)?;
    let Some((ledger, vk)) = load_ledger(&dir)? else {
        return Ok(None);
    };
    // Prefer explicit grant_id if specified, then session grants, then approve-once, then standing.
    let mut candidates: Vec<&GrantRecord> = ledger
        .grants
        .iter()
        .filter(|g| {
            explicit_grant_id.is_none_or(|id| g.scope.id == id)
                && is_record_active(g, &vk, now)
                && grant_covers(g, providers, repo, required_mode)
        })
        .collect();
    candidates.sort_by_key(|g| match g.scope.kind {
        GrantKind::ApproveOnce => 0u8,
        GrantKind::Session => 1u8,
        GrantKind::Standing => 2u8,
    });
    Ok(candidates.into_iter().next().cloned())
}

/// Issue a single-use `--approve-once` grant after interactive user confirmation.
pub(crate) fn approve_once_interactive(
    workflow: &str,
    providers: &[String],
    repo: Option<&str>,
    mode: GrantMode,
    token_budget: Option<u64>,
    non_interactive_yes: bool,
) -> Result<GrantRecord, String> {
    if !non_interactive_yes {
        if !io::stdin().is_terminal() {
            return Err(
                "`--approve-once` requires an interactive terminal (or create a session grant first with `af auth grant` / `af auth yolo --enable`)"
                    .into(),
            );
        }
        eprint!(
            "Approve single run of `{workflow}` (mode={}, providers={}, tokens={})? [y/N] ",
            mode.as_str(),
            providers.join(","),
            token_budget
                .map(format_tokens)
                .unwrap_or_else(|| "unlimited".into()),
        );
        let _ = io::stderr().flush();
        let mut answer = String::new();
        io::stdin()
            .read_line(&mut answer)
            .map_err(|e| format!("reading approval response: {e}"))?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if trimmed != "y" && trimmed != "yes" {
            return Err("run authorization declined by operator".into());
        }
    }
    let now = now_ms()?;
    let scope = GrantScope {
        id: new_grant_id("once")?,
        kind: GrantKind::ApproveOnce,
        mode,
        providers: providers.to_vec(),
        repositories: repo.map(|r| vec![r.to_owned()]).unwrap_or_default(),
        issued_at_ms: now,
        expires_at_ms: Some(now + 3_600_000),
        token_budget,
        strict_token_ceiling: token_budget.is_some(),
        max_cost_microusd: None,
        max_runs: Some(1),
        note: Some(format!("approve-once for workflow `{workflow}`")),
    };
    issue_grant(scope)
}

fn bound_user_grant_from_record(
    grant: &GrantRecord,
    run_id: &str,
    reserved_tokens: u64,
    reserved_cost_microusd: Option<u64>,
) -> BoundUserGrant {
    BoundUserGrant {
        grant_id: grant.scope.id.clone(),
        run_id: run_id.to_owned(),
        reserved_tokens,
        reserved_cost_microusd,
        strict_token_ceiling: grant.scope.token_budget.is_some(),
        mode: grant.scope.mode,
        providers: grant.scope.providers.clone(),
        repositories: grant.scope.repositories.clone(),
        expires_at_ms: grant.scope.expires_at_ms,
    }
}

/// Atomically claim a run slot and reserve its bounded allowance against the best active
/// covering grant before any workflow dispatch occurs.
pub(crate) fn reserve_grant_for_run(
    run_id: &str,
    providers: &[String],
    repo: Option<&str>,
    required_mode: GrantMode,
    explicit_grant_id: Option<&str>,
    requested_ceiling_tokens: u64,
) -> Result<Option<BoundUserGrant>, String> {
    let now = now_ms()?;
    let dir = auth_dir(false)?;
    if !dir.exists() {
        return Ok(None);
    }
    let _lock = lock_ledger(&dir)?;
    let Some((mut ledger, vk)) = load_ledger(&dir)? else {
        return Ok(None);
    };
    let mut candidate_indices: Vec<(u8, usize)> = ledger
        .grants
        .iter()
        .enumerate()
        .filter(|(_, g)| {
            explicit_grant_id.is_none_or(|id| g.scope.id == id)
                && is_record_active(g, &vk, now)
                && grant_covers(g, providers, repo, required_mode)
        })
        .map(|(idx, g)| {
            let prio = match g.scope.kind {
                GrantKind::ApproveOnce => 0u8,
                GrantKind::Session => 1u8,
                GrantKind::Standing => 2u8,
            };
            (prio, idx)
        })
        .collect();
    candidate_indices.sort_by_key(|(prio, idx)| (*prio, *idx));
    let Some((_, idx)) = candidate_indices.into_iter().next() else {
        return Ok(None);
    };
    let grant = &mut ledger.grants[idx];
    let reserved_tokens = match grant.scope.token_budget {
        Some(cap) => {
            let remaining = cap.saturating_sub(committed_tokens(grant));
            if remaining == 0 {
                return Ok(None);
            }
            remaining.min(requested_ceiling_tokens)
        }
        None => requested_ceiling_tokens,
    };
    let reserved_cost_microusd = grant
        .scope
        .max_cost_microusd
        .map(|cap| cap.saturating_sub(committed_cost(grant)));
    grant.reservations.push(RunReservation {
        run_id: run_id.to_owned(),
        reserved_tokens,
        reserved_cost_microusd: reserved_cost_microusd.unwrap_or(0),
        created_at_ms: now,
        status: ReservationStatus::Active,
    });
    let bound =
        bound_user_grant_from_record(grant, run_id, reserved_tokens, reserved_cost_microusd);
    save_ledger(&dir, &ledger)?;
    Ok(Some(bound))
}

/// Atomically rebind an active reservation's run ID (e.g. after `BoundExecution::bind`
/// derives the final `run-exec-<digest>` identifier).
pub(crate) fn rebind_reservation_run_id(
    grant_id: &str,
    old_run_id: &str,
    new_run_id: &str,
) -> Result<(), String> {
    if old_run_id == new_run_id {
        return Ok(());
    }
    let dir = auth_dir(false)?;
    let _lock = lock_ledger(&dir)?;
    let Some((mut ledger, _)) = load_ledger(&dir)? else {
        return Err(format!(
            "auth ledger missing while rebinding grant `{grant_id}`"
        ));
    };
    let grant = ledger
        .grants
        .iter_mut()
        .find(|g| g.scope.id == grant_id)
        .ok_or_else(|| format!("auth grant `{grant_id}` not found while rebinding"))?;
    let reservation = grant
        .reservations
        .iter_mut()
        .find(|r| r.run_id == old_run_id)
        .ok_or_else(|| {
            format!("active reservation for run `{old_run_id}` not found on grant `{grant_id}`")
        })?;
    reservation.run_id = new_run_id.to_owned();
    save_ledger(&dir, &ledger)
}

/// Release a reservation only when setup fails before any run admission or dispatch.
pub(crate) fn release_unlaunched_reservation(grant_id: &str, run_id: &str) -> Result<(), String> {
    let dir = auth_dir(false)?;
    if !dir.exists() {
        return Ok(());
    }
    let _lock = lock_ledger(&dir)?;
    let Some((mut ledger, _)) = load_ledger(&dir)? else {
        return Ok(());
    };
    if let Some(grant) = ledger.grants.iter_mut().find(|g| g.scope.id == grant_id) {
        let before = grant.reservations.len();
        grant
            .reservations
            .retain(|r| !(r.run_id == run_id && r.status == ReservationStatus::Active));
        if grant.reservations.len() != before {
            save_ledger(&dir, &ledger)?;
        }
    }
    Ok(())
}

/// Durably and idempotently reconcile observed or unknown usage for a reserved run.
pub(crate) fn reconcile_run_usage(
    grant_id: &str,
    run_id: &str,
    outcome: RunUsageOutcome,
) -> Result<(), String> {
    let dir = auth_dir(false)?;
    let _lock = lock_ledger(&dir)?;
    let Some((mut ledger, _)) = load_ledger(&dir)? else {
        return Err(format!(
            "auth ledger missing while reconciling grant `{grant_id}` for run `{run_id}`"
        ));
    };
    let grant = ledger
        .grants
        .iter_mut()
        .find(|g| g.scope.id == grant_id)
        .ok_or_else(|| format!("auth grant `{grant_id}` not found while reconciling `{run_id}`"))?;
    if grant.reconciled_run_ids.iter().any(|id| id == run_id) {
        return Ok(());
    }
    match outcome {
        RunUsageOutcome::Known {
            tokens,
            cost_microusd,
        } => {
            let pos = grant.reservations.iter().position(|r| r.run_id == run_id);
            if let Some(idx) = pos {
                grant.reservations.remove(idx);
            }
            grant.tokens_used = grant.tokens_used.saturating_add(tokens);
            grant.cost_microusd_used = grant.cost_microusd_used.saturating_add(cost_microusd);
            grant.runs_used = grant.runs_used.saturating_add(1);
            grant.reconciled_run_ids.push(run_id.to_owned());
            grant.recent_run_ids.push(run_id.to_owned());
            if grant.recent_run_ids.len() > 20 {
                let drain = grant.recent_run_ids.len() - 20;
                grant.recent_run_ids.drain(0..drain);
            }
        }
        RunUsageOutcome::Unknown {
            retained_tokens,
            retained_cost_microusd,
        } => {
            if let Some(res) = grant.reservations.iter_mut().find(|r| r.run_id == run_id) {
                res.status = ReservationStatus::UnknownUsage;
                if let Some(t) = retained_tokens {
                    res.reserved_tokens = res.reserved_tokens.max(t);
                }
                if let Some(c) = retained_cost_microusd {
                    res.reserved_cost_microusd = res.reserved_cost_microusd.max(c);
                }
            } else {
                grant.reservations.push(RunReservation {
                    run_id: run_id.to_owned(),
                    reserved_tokens: retained_tokens
                        .unwrap_or(DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS),
                    reserved_cost_microusd: retained_cost_microusd.unwrap_or(0),
                    created_at_ms: now_ms()?,
                    status: ReservationStatus::UnknownUsage,
                });
            }
        }
    }
    save_ledger(&dir, &ledger)
}

/// Live-verify that the exact bound grant is still valid (unrevoked, unexpired, signature
/// intact, covering the requested provider/repo/mode, and holding an active reservation for
/// `run_id`). Called before every new dispatch and on `af lang resume`.
pub(crate) fn verify_bound_grant_active(
    grant_id: &str,
    run_id: &str,
    providers: &[String],
    repo: Option<&str>,
    required_mode: GrantMode,
) -> Result<(), String> {
    let dir = auth_dir(false)?;
    let _lock = lock_ledger(&dir)?;
    let Some((ledger, vk)) = load_ledger(&dir)? else {
        return Err(format!(
            "auth ledger unavailable while verifying bound grant `{grant_id}`"
        ));
    };
    let record = ledger
        .grants
        .iter()
        .find(|g| g.scope.id == grant_id)
        .ok_or_else(|| format!("bound auth grant `{grant_id}` no longer exists"))?;
    if !verify_record(&vk, record) {
        return Err(format!(
            "bound auth grant `{grant_id}` failed signature verification"
        ));
    }
    if record.revoked {
        return Err(format!("bound auth grant `{grant_id}` has been revoked"));
    }
    // Sample the clock under the ledger lock after loading and verifying the record so a
    // grant that expires while this check waited on the lock cannot be authorized.
    let now = now_ms()?;
    if let Some(exp) = record.scope.expires_at_ms
        && now >= exp
    {
        return Err(format!("bound auth grant `{grant_id}` has expired"));
    }
    if !grant_covers(record, providers, repo, required_mode) {
        return Err(format!(
            "bound auth grant `{grant_id}` does not cover this dispatch (mode={}, providers={})",
            required_mode.as_str(),
            providers.join(",")
        ));
    }
    if !record
        .reservations
        .iter()
        .any(|r| r.run_id == run_id && r.status == ReservationStatus::Active)
    {
        return Err(format!(
            "bound auth grant `{grant_id}` has no active reservation for run `{run_id}`"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_and_token_budgets() {
        assert_eq!(parse_duration_ms("30m").unwrap(), 1_800_000);
        assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
        assert_eq!(parse_duration_ms("8h").unwrap(), 28_800_000);
        assert_eq!(parse_duration_ms("2d").unwrap(), 172_800_000);
        assert!(parse_duration_ms("0h").is_err());
        assert!(parse_duration_ms("abc").is_err());

        assert_eq!(parse_token_budget("500k").unwrap(), Some(500_000));
        assert_eq!(parse_token_budget("2M").unwrap(), Some(2_000_000));
        assert_eq!(parse_token_budget("1.5m").unwrap(), Some(1_500_000));
        assert_eq!(parse_token_budget("unlimited").unwrap(), None);
        assert!(parse_token_budget("0").is_err());
    }

    #[test]
    fn reservation_prevents_concurrent_reuse_and_retains_unknown_usage() {
        let dir = tempfile::tempdir().unwrap();
        let auth_root = dir.path().join("auth");
        fs::create_dir(&auth_root).unwrap();
        fs::set_permissions(
            &auth_root,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();

        let key = load_or_create_signing_key(&auth_root).unwrap();
        let pub_b64 = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
        let now = 1_700_000_000_000i64;

        let once_scope = GrantScope {
            id: "once-1".into(),
            kind: GrantKind::ApproveOnce,
            mode: GrantMode::ReadOnly,
            providers: vec!["antigravity".into()],
            repositories: vec!["acme/repo".into()],
            issued_at_ms: now,
            expires_at_ms: Some(now + 60_000),
            token_budget: Some(1_000),
            strict_token_ceiling: true,
            max_cost_microusd: None,
            max_runs: Some(1),
            note: None,
        };
        let ledger = GrantLedger {
            schema: LEDGER_SCHEMA.into(),
            public_key: pub_b64,
            grants: vec![GrantRecord {
                signature: sign_scope(&key, &once_scope).unwrap(),
                scope: once_scope,
                revoked: false,
                revoked_at_ms: None,
                tokens_used: 0,
                cost_microusd_used: 0,
                runs_used: 0,
                recent_run_ids: Vec::new(),
                reservations: Vec::new(),
                reconciled_run_ids: Vec::new(),
            }],
        };
        save_ledger(&auth_root, &ledger).unwrap();

        let (mut loaded, vk) = load_ledger(&auth_root).unwrap().unwrap();
        assert!(is_record_active(&loaded.grants[0], &vk, now));
        loaded.grants[0].reservations.push(RunReservation {
            run_id: "run-1".into(),
            reserved_tokens: 1_000,
            reserved_cost_microusd: 0,
            created_at_ms: now,
            status: ReservationStatus::Active,
        });
        assert!(!is_record_active(&loaded.grants[0], &vk, now));
        loaded.grants[0].reservations[0].status = ReservationStatus::UnknownUsage;
        assert_eq!(committed_tokens(&loaded.grants[0]), 1_000);
        assert!(!is_record_active(&loaded.grants[0], &vk, now));
    }

    #[test]
    fn test_clock_injection_is_scoped_and_does_not_leak() {
        let real_before = now_ms().unwrap();
        assert!(real_before > 1_700_000_000_000);
        let injected = with_test_now_ms(123_456_789, || now_ms().unwrap());
        assert_eq!(injected, 123_456_789);
        let real_after = now_ms().unwrap();
        assert!(real_after >= real_before);
    }

    #[test]
    fn finite_grants_always_require_strict_token_ceiling_while_unlimited_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let auth_root = dir.path().join("auth");
        fs::create_dir(&auth_root).unwrap();
        fs::set_permissions(
            &auth_root,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();

        let key = load_or_create_signing_key(&auth_root).unwrap();
        let pub_b64 = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
        let now = 1_700_000_000_000i64;

        // Even if a persisted legacy finite grant had strict_token_ceiling = false,
        // finite token budgets always enforce strict_token_ceiling = true.
        let finite_scope = GrantScope {
            id: "grant-finite".into(),
            kind: GrantKind::Session,
            mode: GrantMode::ReadOnly,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            issued_at_ms: now,
            expires_at_ms: Some(now + 60_000),
            token_budget: Some(500_000),
            strict_token_ceiling: false,
            max_cost_microusd: None,
            max_runs: None,
            note: None,
        };
        let unlimited_scope = GrantScope {
            id: "grant-unlimited".into(),
            kind: GrantKind::Standing,
            mode: GrantMode::All,
            providers: vec!["*".into()],
            repositories: Vec::new(),
            issued_at_ms: now,
            expires_at_ms: None,
            token_budget: None,
            strict_token_ceiling: false,
            max_cost_microusd: None,
            max_runs: None,
            note: None,
        };
        let finite_rec = GrantRecord {
            signature: sign_scope(&key, &finite_scope).unwrap(),
            scope: finite_scope,
            revoked: false,
            revoked_at_ms: None,
            tokens_used: 0,
            cost_microusd_used: 0,
            runs_used: 0,
            recent_run_ids: Vec::new(),
            reservations: Vec::new(),
            reconciled_run_ids: Vec::new(),
        };
        let unlimited_rec = GrantRecord {
            signature: sign_scope(&key, &unlimited_scope).unwrap(),
            scope: unlimited_scope,
            revoked: false,
            revoked_at_ms: None,
            tokens_used: 0,
            cost_microusd_used: 0,
            runs_used: 0,
            recent_run_ids: Vec::new(),
            reservations: Vec::new(),
            reconciled_run_ids: Vec::new(),
        };
        assert_eq!(
            grant_view(&finite_rec, now, true)["budget_enforcement"],
            "strict"
        );
        assert_eq!(
            grant_view(&unlimited_rec, now, true)["budget_enforcement"],
            "unlimited"
        );

        let ledger = GrantLedger {
            schema: LEDGER_SCHEMA.into(),
            public_key: pub_b64,
            grants: vec![finite_rec, unlimited_rec],
        };
        save_ledger(&auth_root, &ledger).unwrap();

        let (loaded, _vk) = load_ledger(&auth_root).unwrap().unwrap();
        let bound_finite =
            bound_user_grant_from_record(&loaded.grants[0], "run-finite", 500_000, None);
        assert!(
            bound_finite.strict_token_ceiling,
            "finite token grant must always bind with strict_token_ceiling = true"
        );
        let bound_unlimited = bound_user_grant_from_record(
            &loaded.grants[1],
            "run-unlimited",
            DEFAULT_UNLIMITED_GRANT_CEILING_TOKENS,
            None,
        );
        assert!(
            !bound_unlimited.strict_token_ceiling,
            "explicitly unlimited grant should not set strict_token_ceiling"
        );
    }

    #[test]
    fn verify_bound_grant_active_rejects_expiry_while_waiting_for_ledger_lock() {
        let dir = tempfile::tempdir().unwrap();
        let auth_root = dir.path().join("auth");
        fs::create_dir(&auth_root).unwrap();
        fs::set_permissions(
            &auth_root,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();

        let expires_at_ms = now_ms().unwrap() + 120;
        test_issue_and_reserve_unlimited_grant_with_expiry(
            &auth_root,
            "grant-expiring-lock",
            "run-expiring-lock",
            "codex_subscription",
            "local/dev",
            Some(expires_at_ms),
        );

        let held_lock = lock_ledger(&auth_root).unwrap();
        let auth_for_worker = auth_root.clone();
        let worker = std::thread::spawn(move || {
            with_test_auth_dir(&auth_for_worker, || {
                verify_bound_grant_active(
                    "grant-expiring-lock",
                    "run-expiring-lock",
                    &["codex_subscription".to_owned()],
                    Some("local/dev"),
                    GrantMode::ReadOnly,
                )
            })
        });

        // Hold the ledger lock past expiry so the worker enters verify_bound_grant_active
        // while the grant is still valid and acquires the lock after expiry.
        while now_ms().unwrap() < expires_at_ms + 40 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(held_lock);

        let err = worker.join().unwrap().unwrap_err();
        assert!(
            err.contains("has expired"),
            "expected expired grant refusal after waiting on lock, got: {err}"
        );
    }
}
