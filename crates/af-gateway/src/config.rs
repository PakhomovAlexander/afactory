//! Configuration for the isolated `af-gateway` HTTP upload and webhook daemon.

use crate::error::{GatewayError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Default maximum host UTC clock uncertainty width (`max_clock_width_ms`): 5 seconds.
pub const DEFAULT_MAX_CLOCK_WIDTH_MS: u64 = 5_000;
/// Default signed ingress timestamp skew bound: 5 minutes.
pub const DEFAULT_MAX_SKEW_MS: u64 = 300_000;
/// Default Linux-safe clock slew bound in ppm (matches DESIGN.md `>= 100_500`).
pub const DEFAULT_MAX_SLEW_PPM: u64 = 100_500;
/// Default maximum HTTP header block size: 16 KiB.
pub const DEFAULT_MAX_HEADER_BYTES: usize = 16 * 1024;
/// Default maximum webhook payload size: 256 KiB.
pub const DEFAULT_MAX_WEBHOOK_BYTES: usize = 256 * 1024;
/// Default maximum upload payload size: 4 MiB.
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum concurrent connections handled by the async reactor.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
/// Default per-connection idle/read deadline in milliseconds.
pub const DEFAULT_CONNECTION_TIMEOUT_MS: u64 = 30_000;
/// Default early-callback buffer retention when a `host_wait_token` has not been registered yet.
pub const DEFAULT_EARLY_BUFFER_MS: u64 = 3_600_000;
/// Default total durable storage budget across callbacks, uploads, and redeliveries: 256 MiB.
pub const DEFAULT_MAX_TOTAL_STORED_BYTES: u64 = 256 * 1024 * 1024;
/// Default durable storage budget reserved for deliveries whose `host_wait_token` is unregistered: 64 MiB.
pub const DEFAULT_MAX_UNREGISTERED_STORED_BYTES: u64 = 64 * 1024 * 1024;

/// Validated runtime configuration for `af-gateway`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    /// Shared HMAC-SHA256 signing secret for external webhook/upload ingress authentication.
    pub signing_secret: String,
    /// Separate HMAC-SHA256 signing secret for runtime-facing horizon/callback/consume endpoints.
    pub runtime_secret: String,
    /// Maximum tolerated host UTC clock uncertainty width (`utc_hi_ms - utc_lo_ms`).
    #[serde(default = "default_max_clock_width_ms")]
    pub max_clock_width_ms: u64,
    /// Maximum tolerated signed ingress timestamp skew relative to the conservative UTC interval.
    #[serde(default = "default_max_skew_ms")]
    pub max_skew_ms: u64,
    /// Maximum local clock slew rate in parts per million for `err_local` retention margins.
    #[serde(default = "default_max_slew_ppm")]
    pub max_slew_ppm: u64,
    /// Maximum total HTTP request header block bytes.
    #[serde(default = "default_max_header_bytes")]
    pub max_header_bytes: usize,
    /// Maximum webhook body size in bytes.
    #[serde(default = "default_max_webhook_bytes")]
    pub max_webhook_bytes: usize,
    /// Maximum upload body size in bytes.
    #[serde(default = "default_max_upload_bytes")]
    pub max_upload_bytes: usize,
    /// Maximum concurrent TCP connections accepted by the async reactor.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Maximum time a connection may remain open waiting for headers/body/flush.
    #[serde(default = "default_connection_timeout_ms")]
    pub connection_timeout_ms: u64,
    /// Default retention window (ms) for early callbacks arriving before explicit token registration.
    #[serde(default = "default_early_buffer_ms")]
    pub default_early_buffer_ms: u64,
    /// Maximum total durable bytes stored across all admitted callbacks, uploads, and redelivery records.
    #[serde(default = "default_max_total_stored_bytes")]
    pub max_total_stored_bytes: u64,
    /// Maximum durable bytes stored for deliveries whose `host_wait_token` has not registered a horizon.
    #[serde(default = "default_max_unregistered_stored_bytes")]
    pub max_unregistered_stored_bytes: u64,
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("signing_secret", &"[redacted]")
            .field("runtime_secret", &"[redacted]")
            .field("max_clock_width_ms", &self.max_clock_width_ms)
            .field("max_skew_ms", &self.max_skew_ms)
            .field("max_slew_ppm", &self.max_slew_ppm)
            .field("max_header_bytes", &self.max_header_bytes)
            .field("max_webhook_bytes", &self.max_webhook_bytes)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("max_connections", &self.max_connections)
            .field("connection_timeout_ms", &self.connection_timeout_ms)
            .field("default_early_buffer_ms", &self.default_early_buffer_ms)
            .field("max_total_stored_bytes", &self.max_total_stored_bytes)
            .field(
                "max_unregistered_stored_bytes",
                &self.max_unregistered_stored_bytes,
            )
            .finish()
    }
}

impl GatewayConfig {
    /// Construct a configuration with distinct ingress and runtime signing secrets and safe defaults.
    pub fn new(signing_secret: impl Into<String>, runtime_secret: impl Into<String>) -> Self {
        Self::with_secrets(signing_secret, runtime_secret)
    }

    /// Construct a configuration with distinct ingress and runtime signing secrets and safe defaults.
    pub fn with_secrets(
        signing_secret: impl Into<String>,
        runtime_secret: impl Into<String>,
    ) -> Self {
        Self {
            signing_secret: signing_secret.into(),
            runtime_secret: runtime_secret.into(),
            max_clock_width_ms: DEFAULT_MAX_CLOCK_WIDTH_MS,
            max_skew_ms: DEFAULT_MAX_SKEW_MS,
            max_slew_ppm: DEFAULT_MAX_SLEW_PPM,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            max_webhook_bytes: DEFAULT_MAX_WEBHOOK_BYTES,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            connection_timeout_ms: DEFAULT_CONNECTION_TIMEOUT_MS,
            default_early_buffer_ms: DEFAULT_EARLY_BUFFER_MS,
            max_total_stored_bytes: DEFAULT_MAX_TOTAL_STORED_BYTES,
            max_unregistered_stored_bytes: DEFAULT_MAX_UNREGISTERED_STORED_BYTES,
        }
    }

    /// Enforce invariants so the gateway fails closed on unsafe limits.
    pub fn validate(&self) -> Result<()> {
        if self.signing_secret.len() < 16 {
            return Err(GatewayError::InvalidConfig(
                "signing_secret must be at least 16 bytes".to_string(),
            ));
        }
        if self.runtime_secret.len() < 16 {
            return Err(GatewayError::InvalidConfig(
                "runtime_secret must be at least 16 bytes".to_string(),
            ));
        }
        if self.runtime_secret == self.signing_secret
            || self.runtime_secret.contains(&self.signing_secret)
            || self.signing_secret.contains(&self.runtime_secret)
        {
            return Err(GatewayError::InvalidConfig(
                "runtime_secret must be independently supplied and distinct from signing_secret"
                    .to_string(),
            ));
        }
        if self.max_slew_ppm < DEFAULT_MAX_SLEW_PPM || self.max_slew_ppm >= 1_000_000 {
            return Err(GatewayError::InvalidConfig(format!(
                "max_slew_ppm must be within [{DEFAULT_MAX_SLEW_PPM}, 999_999]"
            )));
        }
        if self.max_skew_ms == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_skew_ms must be greater than 0".to_string(),
            ));
        }
        if self.max_clock_width_ms > self.max_skew_ms {
            return Err(GatewayError::InvalidConfig(
                "max_clock_width_ms must not exceed max_skew_ms so contiguous window W is non-empty"
                    .to_string(),
            ));
        }
        if self.max_header_bytes < 256 {
            return Err(GatewayError::InvalidConfig(
                "max_header_bytes must be at least 256 bytes".to_string(),
            ));
        }
        if self.max_webhook_bytes == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_webhook_bytes must be greater than 0".to_string(),
            ));
        }
        if self.max_upload_bytes == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_upload_bytes must be greater than 0".to_string(),
            ));
        }
        if self.max_connections == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_connections must be greater than 0".to_string(),
            ));
        }
        if self.connection_timeout_ms == 0 {
            return Err(GatewayError::InvalidConfig(
                "connection_timeout_ms must be greater than 0".to_string(),
            ));
        }
        if self.default_early_buffer_ms == 0 {
            return Err(GatewayError::InvalidConfig(
                "default_early_buffer_ms must be greater than 0".to_string(),
            ));
        }
        if self.max_total_stored_bytes == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_total_stored_bytes must be greater than 0".to_string(),
            ));
        }
        if self.max_unregistered_stored_bytes == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_unregistered_stored_bytes must be greater than 0".to_string(),
            ));
        }
        if self.max_unregistered_stored_bytes > self.max_total_stored_bytes {
            return Err(GatewayError::InvalidConfig(
                "max_unregistered_stored_bytes must not exceed max_total_stored_bytes".to_string(),
            ));
        }
        Ok(())
    }
}

fn default_max_clock_width_ms() -> u64 {
    DEFAULT_MAX_CLOCK_WIDTH_MS
}

fn default_max_skew_ms() -> u64 {
    DEFAULT_MAX_SKEW_MS
}

fn default_max_slew_ppm() -> u64 {
    DEFAULT_MAX_SLEW_PPM
}

fn default_max_header_bytes() -> usize {
    DEFAULT_MAX_HEADER_BYTES
}

fn default_max_webhook_bytes() -> usize {
    DEFAULT_MAX_WEBHOOK_BYTES
}

fn default_max_upload_bytes() -> usize {
    DEFAULT_MAX_UPLOAD_BYTES
}

fn default_max_connections() -> usize {
    DEFAULT_MAX_CONNECTIONS
}

fn default_connection_timeout_ms() -> u64 {
    DEFAULT_CONNECTION_TIMEOUT_MS
}

fn default_early_buffer_ms() -> u64 {
    DEFAULT_EARLY_BUFFER_MS
}

fn default_max_total_stored_bytes() -> u64 {
    DEFAULT_MAX_TOTAL_STORED_BYTES
}

fn default_max_unregistered_stored_bytes() -> u64 {
    DEFAULT_MAX_UNREGISTERED_STORED_BYTES
}
