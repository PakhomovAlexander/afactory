//! Error types and HTTP status mapping for `af-gateway`.

use crate::redact::redact_line;
use serde::Serialize;
use std::io;

pub type Result<T> = std::result::Result<T, GatewayError>;

/// Errors produced by `af-gateway` configuration, clock, auth, storage, or HTTP handling.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("invalid gateway configuration: {0}")]
    InvalidConfig(String),
    #[error("malformed HTTP request: {0}")]
    BadRequest(String),
    #[error("invalid host_wait_token")]
    InvalidWaitToken,
    #[error("unknown or expired host_wait_token")]
    UnknownWaitToken,
    #[error("invalid delivery identifier")]
    InvalidDeliveryId,
    #[error("missing or invalid ingress signature")]
    Unauthorized(String),
    #[error(
        "host clock uncertainty width {width_ms} ms exceeds max_clock_width_ms {max_clock_width_ms} ms"
    )]
    ClockWidthExceeded {
        width_ms: u64,
        max_clock_width_ms: u64,
    },
    #[error("host clock is unsynchronized or uncertainty bound is unavailable: {0}")]
    ClockUnsynchronized(String),
    #[error(
        "signed ingress timestamp {timestamp_ms} ms falls outside contiguous window [{window_lo_ms}, {window_hi_ms}]"
    )]
    TimestampOutOfWindow {
        timestamp_ms: u64,
        window_lo_ms: u64,
        window_hi_ms: u64,
    },
    #[error("request headers exceed limit of {limit_bytes} bytes")]
    HeadersTooLarge { limit_bytes: usize },
    #[error("payload size {actual_bytes} bytes exceeds limit of {limit_bytes} bytes")]
    PayloadTooLarge {
        limit_bytes: usize,
        actual_bytes: usize,
    },
    #[error("duplicate delivery identifier with conflicting payload digest or content-type")]
    RedeliveryConflict,
    #[error(
        "durable gateway storage capacity exhausted ({scope}: {current_bytes} + {incoming_bytes} > {limit_bytes} bytes)"
    )]
    CapacityExhausted {
        scope: &'static str,
        current_bytes: u64,
        incoming_bytes: u64,
        limit_bytes: u64,
    },
    #[error("resource not found")]
    NotFound,
    #[error("method not allowed")]
    MethodNotAllowed,
    #[error("unrecognized or malformed af-gateway store")]
    UnrecognizedStore,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl From<af_contracts::afl_callback::Error> for GatewayError {
    fn from(error: af_contracts::afl_callback::Error) -> Self {
        use af_contracts::afl_callback::Error;
        match error {
            Error::InvalidConfig(message) => Self::InvalidConfig(message),
            Error::InvalidWaitToken => Self::InvalidWaitToken,
            Error::UnrecognizedStore => Self::UnrecognizedStore,
            Error::PayloadTooLarge {
                actual_bytes,
                limit_bytes,
            } => Self::PayloadTooLarge {
                actual_bytes,
                limit_bytes,
            },
            Error::CapacityExhausted {
                current_bytes,
                incoming_bytes,
                limit_bytes,
            } => Self::CapacityExhausted {
                scope: "total",
                current_bytes,
                incoming_bytes,
                limit_bytes,
            },
            Error::Sqlite(source) => Self::Sqlite(source),
        }
    }
}

/// Wire JSON error payload returned by the HTTP daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorBody {
    pub schema: &'static str,
    pub code: &'static str,
    pub message: String,
}

impl GatewayError {
    /// HTTP status code and reason phrase for this error.
    pub fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::BadRequest(_) | Self::InvalidWaitToken | Self::InvalidDeliveryId => {
                (400, "Bad Request")
            }
            Self::Unauthorized(_) | Self::TimestampOutOfWindow { .. } => (401, "Unauthorized"),
            Self::NotFound | Self::UnknownWaitToken => (404, "Not Found"),
            Self::MethodNotAllowed => (405, "Method Not Allowed"),
            Self::RedeliveryConflict => (409, "Conflict"),
            Self::PayloadTooLarge { .. } => (413, "Payload Too Large"),
            Self::HeadersTooLarge { .. } => (431, "Request Header Fields Too Large"),
            Self::ClockWidthExceeded { .. } | Self::ClockUnsynchronized(_) => {
                (503, "Service Unavailable")
            }
            Self::CapacityExhausted { .. } => (507, "Insufficient Storage"),
            Self::InvalidConfig(_) | Self::UnrecognizedStore | Self::Io(_) | Self::Sqlite(_) => {
                (500, "Internal Server Error")
            }
        }
    }

    /// Stable machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "invalid_config",
            Self::BadRequest(_) => "bad_request",
            Self::InvalidWaitToken => "invalid_wait_token",
            Self::UnknownWaitToken => "unknown_wait_token",
            Self::InvalidDeliveryId => "invalid_delivery_id",
            Self::Unauthorized(_) => "unauthorized",
            Self::ClockWidthExceeded { .. } => "clock_width_exceeded",
            Self::ClockUnsynchronized(_) => "clock_unsynchronized",
            Self::TimestampOutOfWindow { .. } => "timestamp_out_of_window",
            Self::HeadersTooLarge { .. } => "headers_too_large",
            Self::PayloadTooLarge { .. } => "payload_too_large",
            Self::RedeliveryConflict => "redelivery_conflict",
            Self::CapacityExhausted { .. } => "capacity_exhausted",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::UnrecognizedStore => "unrecognized_store",
            Self::Io(_) | Self::Sqlite(_) => "internal_error",
        }
    }

    /// Redacted error response body safe to return to HTTP clients or emit in diagnostics.
    pub fn to_redacted_body(&self) -> ErrorBody {
        let raw_message = match self {
            Self::Io(_) | Self::Sqlite(_) => "internal gateway error".to_string(),
            other => other.to_string(),
        };
        ErrorBody {
            schema: "af-gateway/error@1",
            code: self.code(),
            message: redact_line(&raw_message),
        }
    }
}
