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
    /// Conservative symmetric half-width uncertainty (ms) for the system clock.
    #[arg(long, default_value_t = 0)]
    clock_half_uncertainty_ms: u64,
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
    let clock = Arc::new(SystemClock::new(cli.clock_half_uncertainty_ms));
    let service = GatewayService::new(config, clock, store).map_err(|e| e.to_string())?;
    let server = GatewayServer::bind(cli.bind, service).map_err(|e| e.to_string())?;
    eprintln!("af-gateway listening on {}", server.local_addr());

    let shutdown = Arc::new(AtomicBool::new(false));
    server.run_until(shutdown).map_err(|e| e.to_string())
}
