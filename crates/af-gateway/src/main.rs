//! Standalone `af-gateway` isolated async HTTP upload & webhook ingress daemon.

use af_gateway::clock::SystemClock;
use af_gateway::config::{
    DEFAULT_MAX_CLOCK_WIDTH_MS, DEFAULT_MAX_SKEW_MS, DEFAULT_MAX_UPLOAD_BYTES,
    DEFAULT_MAX_WEBHOOK_BYTES, GatewayConfig,
};
use af_gateway::redact::redact_line;
use af_gateway::server::GatewayServer;
use af_gateway::service::GatewayService;
use af_gateway::store::GatewayStore;
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Parser)]
#[command(
    name = "af-gateway",
    about = "Isolated async HTTP upload and webhook ingress daemon for AFL"
)]
struct Cli {
    /// Listen address for the HTTP/1.1 ingress daemon.
    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    /// Path to the durable SQLite WAL store (`af-gateway/store@1`).
    #[arg(long)]
    db: PathBuf,
    /// Environment variable containing the HMAC-SHA256 ingress signing secret.
    #[arg(long, default_value = "AF_GATEWAY_SIGNING_SECRET")]
    signing_secret_env: String,
    /// Maximum tolerated host UTC clock uncertainty width in milliseconds.
    #[arg(long, default_value_t = DEFAULT_MAX_CLOCK_WIDTH_MS)]
    max_clock_width_ms: u64,
    /// Maximum tolerated signed ingress timestamp skew in milliseconds.
    #[arg(long, default_value_t = DEFAULT_MAX_SKEW_MS)]
    max_skew_ms: u64,
    /// Optional path to a host-maintained JSON clock sync status file; when omitted, live host
    /// NTP synchronization (`chronyc`/`timedatectl`) is queried and fails closed if unavailable.
    #[arg(long)]
    clock_sync_file: Option<PathBuf>,
    /// Maximum age (ms) tolerated for `--clock-sync-file` observations before failing closed.
    #[arg(long, default_value_t = 30_000)]
    clock_sync_max_age_ms: u64,
    /// Maximum webhook request body size in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_WEBHOOK_BYTES)]
    max_webhook_bytes: usize,
    /// Maximum upload request body size in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_UPLOAD_BYTES)]
    max_upload_bytes: usize,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("af-gateway error: {}", redact_line(&err));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run(cli: Cli) -> Result<(), String> {
    let signing_secret = std::env::var(&cli.signing_secret_env)
        .map_err(|_| format!("environment variable {} is not set", cli.signing_secret_env))?;
    let mut config = GatewayConfig::new(signing_secret);
    config.max_clock_width_ms = cli.max_clock_width_ms;
    config.max_skew_ms = cli.max_skew_ms;
    config.max_webhook_bytes = cli.max_webhook_bytes;
    config.max_upload_bytes = cli.max_upload_bytes;
    config.validate().map_err(|e| e.to_string())?;

    let store = GatewayStore::open(&cli.db).map_err(|e| e.to_string())?;
    let clock = match cli.clock_sync_file {
        Some(path) => Arc::new(SystemClock::from_sync_file(path, cli.clock_sync_max_age_ms)),
        None => Arc::new(SystemClock::host_ntp()),
    };
    let service = GatewayService::new(config, clock, store).map_err(|e| e.to_string())?;
    let server = GatewayServer::bind(cli.bind, service).map_err(|e| e.to_string())?;
    eprintln!("af-gateway listening on {}", server.local_addr());

    let shutdown = Arc::new(AtomicBool::new(false));
    server.run_until(shutdown).map_err(|e| e.to_string())
}
