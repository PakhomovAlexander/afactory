//! SQLite handoff between the AFL runtime and the independently running ingress daemon.
//! The daemon authenticates and commits ingress. The runtime registers retention and
//! reads callbacks without consuming them, so replay can recover across process exits.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

pub const GATEWAY_STORE_SCHEMA: &str = "af-gateway/store@1";
pub const RECORD_OVERHEAD_BYTES: u64 = 256;
const MAX_TOKEN_LEN: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid gateway configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid host_wait_token")]
    InvalidWaitToken,
    #[error("unrecognized or malformed af-gateway store")]
    UnrecognizedStore,
    #[error("payload size {actual_bytes} bytes exceeds limit of {limit_bytes} bytes")]
    PayloadTooLarge {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    #[error(
        "durable gateway storage capacity exhausted (total: {current_bytes} + {incoming_bytes} > {limit_bytes} bytes)"
    )]
    CapacityExhausted {
        current_bytes: u64,
        incoming_bytes: u64,
        limit_bytes: u64,
    },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

type Result<T> = std::result::Result<T, Error>;

/// Validate a `host_wait_token` against the strict ASCII identifier allowlist.
pub fn validate_wait_token(token: &str) -> Result<()> {
    if token.is_empty()
        || token.len() > MAX_TOKEN_LEN
        || token == "."
        || token == ".."
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::InvalidWaitToken);
    }
    Ok(())
}

/// Conservative local clock slew error `err_local(duration_ms)` from `LANGUAGE-SPEC.md`:
/// `ceil(duration_ms * rho_local / (1 - rho_local))`, where `rho_local = max_slew_ppm / 1_000_000`.
///
/// Fails closed if `max_slew_ppm >= 1_000_000` or if the result overflows `u64`.
pub fn err_local_ms(duration_ms: u64, max_slew_ppm: u64) -> Result<u64> {
    if max_slew_ppm >= 1_000_000 {
        return Err(Error::InvalidConfig(format!(
            "max_slew_ppm {max_slew_ppm} must be strictly less than 1_000_000"
        )));
    }
    if duration_ms == 0 || max_slew_ppm == 0 {
        return Ok(0);
    }
    let denom = 1_000_000u128 - u128::from(max_slew_ppm);
    let product = u128::from(duration_ms)
        .checked_mul(u128::from(max_slew_ppm))
        .ok_or_else(|| Error::InvalidConfig("err_local_ms numerator overflow".to_string()))?;
    let rounded = product
        .checked_add(denom - 1)
        .ok_or_else(|| Error::InvalidConfig("err_local_ms rounding overflow".to_string()))?;
    u64::try_from(rounded / denom)
        .map_err(|_| Error::InvalidConfig("err_local_ms overflows u64".to_string()))
}

/// Parameters for buffering early callbacks through the full `suspend_wait` reconciliation horizon
/// from `LANGUAGE-SPEC.md`:
/// `deadline_anchor_utc_hi_ms + (reconcile_timeout_ms + cancel_grace_ms + grace_g_ms) + err_local(...) + max_clock_width_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionHorizon {
    pub deadline_anchor_utc_hi_ms: u64,
    pub reconcile_timeout_ms: u64,
    pub cancel_grace_ms: u64,
    pub grace_g_ms: u64,
    pub max_slew_ppm: u64,
    pub max_clock_width_ms: u64,
}

impl RetentionHorizon {
    /// Compute the conservative UTC millisecond timestamp until which callbacks MUST be retained.
    pub fn retain_until_utc_ms(&self) -> Result<u64> {
        let tail_ms = self
            .reconcile_timeout_ms
            .checked_add(self.cancel_grace_ms)
            .and_then(|v| v.checked_add(self.grace_g_ms))
            .ok_or_else(|| Error::InvalidConfig("retention tail overflow".to_string()))?;
        let slew_margin_ms = err_local_ms(tail_ms, self.max_slew_ppm)?;
        self.deadline_anchor_utc_hi_ms
            .checked_add(tail_ms)
            .and_then(|v| v.checked_add(slew_margin_ms))
            .and_then(|v| v.checked_add(self.max_clock_width_ms))
            .ok_or_else(|| Error::InvalidConfig("retention horizon overflow".to_string()))
    }
}

/// Attach to a gateway-owned store without creating it or waiting on a busy writer.
pub fn attach(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let schema: String = conn.query_row(
        "SELECT value FROM gateway_meta WHERE key = 'schema'",
        [],
        |row| row.get(0),
    )?;
    if schema != GATEWAY_STORE_SCHEMA {
        return Err(Error::UnrecognizedStore);
    }
    Ok(conn)
}

/// Initialize an empty daemon-owned database or check the existing schema.
pub fn initialize(conn: &mut Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "busy_timeout", 5_000i64)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing_tables: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?;

    if existing_tables == 0 {
        tx.execute_batch(SCHEMA_SQL)?;
        tx.execute(
            "INSERT INTO gateway_meta (key, value) VALUES ('schema', ?1)",
            params![GATEWAY_STORE_SCHEMA],
        )?;
    } else {
        let meta_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'gateway_meta'",
            [],
            |row| row.get(0),
        )?;
        if meta_exists != 1 {
            return Err(Error::UnrecognizedStore);
        }
        let version: Option<String> = tx
            .query_row(
                "SELECT value FROM gateway_meta WHERE key = 'schema'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if version.as_deref() != Some(GATEWAY_STORE_SCHEMA) {
            return Err(Error::UnrecognizedStore);
        }
    }
    tx.commit()?;
    Ok(())
}

/// Register or extend a `host_wait_token` retention horizon (and extend any early callbacks
/// that already arrived for that token).
///
/// Inserting a new `wait_tokens` row atomically enforces
/// `total_stored_bytes + new_row_bytes <= max_total_stored_bytes`. Updating or extending an
/// already-existing `wait_tokens` row is always permitted even when storage is at capacity.
pub fn register_wait_token(
    conn: &mut Connection,
    host_wait_token: &str,
    deadline_anchor_utc_hi_ms: u64,
    retention_until_utc_ms: u64,
    max_total_stored_bytes: u64,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let already_exists: bool = tx
        .query_row(
            "SELECT 1 FROM wait_tokens WHERE host_wait_token = ?1",
            params![host_wait_token],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !already_exists {
        let incoming_bytes = (host_wait_token.len() as u64).saturating_add(RECORD_OVERHEAD_BYTES);
        let current_bytes = total_stored_bytes(&tx)?;
        if current_bytes.saturating_add(incoming_bytes) > max_total_stored_bytes {
            return Err(Error::CapacityExhausted {
                current_bytes,
                incoming_bytes,
                limit_bytes: max_total_stored_bytes,
            });
        }
    }
    let anchor_i64 = u64_to_i64(deadline_anchor_utc_hi_ms);
    let retain_i64 = u64_to_i64(retention_until_utc_ms);
    tx.execute(
        "INSERT INTO wait_tokens (host_wait_token, deadline_anchor_utc_hi_ms, retention_until_utc_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(host_wait_token) DO UPDATE SET
             deadline_anchor_utc_hi_ms = MAX(wait_tokens.deadline_anchor_utc_hi_ms, excluded.deadline_anchor_utc_hi_ms),
             retention_until_utc_ms = MAX(wait_tokens.retention_until_utc_ms, excluded.retention_until_utc_ms)",
        params![host_wait_token, anchor_i64, retain_i64],
    )?;
    tx.execute(
        "UPDATE buffered_callbacks
         SET retention_until_utc_ms = MAX(retention_until_utc_ms, ?2)
         WHERE host_wait_token = ?1",
        params![host_wait_token, retain_i64],
    )?;
    tx.execute(
        "UPDATE uploads
         SET retention_until_utc_ms = MAX(retention_until_utc_ms, ?2)
         WHERE host_wait_token = ?1",
        params![host_wait_token, retain_i64],
    )?;
    tx.execute(
        "UPDATE redeliveries
         SET expires_utc_ms = MAX(expires_utc_ms, ?2)
         WHERE host_wait_token = ?1",
        params![host_wait_token, retain_i64],
    )?;
    tx.commit()?;
    Ok(())
}

/// Read the earliest timely callback for this token without consuming it.
/// An oversized callback is detected without loading its body.
pub fn wait_callback(
    conn: &Connection,
    token: &str,
    deadline_utc_ms: i64,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    validate_wait_token(token)?;
    let row: Option<(Option<Vec<u8>>, i64)> = conn
        .query_row(
            "SELECT CASE WHEN length(payload) <= ?3 THEN payload END, length(payload)
         FROM buffered_callbacks
         WHERE host_wait_token = ?1 AND received_utc_ms <= ?2
         ORDER BY seq LIMIT 1",
            params![
                token,
                deadline_utc_ms,
                i64::try_from(max_bytes).unwrap_or(i64::MAX)
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match row {
        Some((None, actual_bytes)) => Err(Error::PayloadTooLarge {
            actual_bytes: usize::try_from(actual_bytes).unwrap_or(usize::MAX),
            limit_bytes: max_bytes,
        }),
        Some((Some(payload), _)) => Ok(Some(payload)),
        None => Ok(None),
    }
}

/// Account for all rows in the shared store against the daemon and runtime byte cap.
pub fn total_stored_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let overhead = u64_to_i64(RECORD_OVERHEAD_BYTES);
    let total_callbacks: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(callback_id AS BLOB))
            + LENGTH(CAST(host_wait_token AS BLOB))
            + LENGTH(CAST(h_redelivery AS BLOB))
            + COALESCE(LENGTH(CAST(delivery_id AS BLOB)), 0)
            + LENGTH(CAST(content_type AS BLOB))
            + LENGTH(payload)
            + LENGTH(CAST(payload_sha256 AS BLOB))
            + ?1
        ), 0) FROM buffered_callbacks",
        params![overhead],
        |r| r.get(0),
    )?;
    let total_uploads: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(upload_id AS BLOB))
            + LENGTH(CAST(host_wait_token AS BLOB))
            + LENGTH(CAST(h_redelivery AS BLOB))
            + COALESCE(LENGTH(CAST(delivery_id AS BLOB)), 0)
            + LENGTH(CAST(content_type AS BLOB))
            + LENGTH(payload)
            + LENGTH(CAST(payload_sha256 AS BLOB))
            + ?1
        ), 0) FROM uploads",
        params![overhead],
        |r| r.get(0),
    )?;
    let total_redeliveries: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(h_redelivery AS BLOB))
            + COALESCE(LENGTH(CAST(delivery_scope_key AS BLOB)), 0)
            + LENGTH(CAST(kind AS BLOB))
            + LENGTH(CAST(host_wait_token AS BLOB))
            + LENGTH(CAST(body_sha256 AS BLOB))
            + LENGTH(CAST(request_content_type AS BLOB))
            + LENGTH(CAST(response_content_type AS BLOB))
            + LENGTH(response_body)
            + LENGTH(CAST(side_effect_id AS BLOB))
            + ?1
        ), 0) FROM redeliveries",
        params![overhead],
        |r| r.get(0),
    )?;

    let total_wait_tokens: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(host_wait_token AS BLOB))
            + ?1
        ), 0) FROM wait_tokens",
        params![overhead],
        |r| r.get(0),
    )?;

    let total_stored_bytes = i64_to_u64(total_callbacks)
        .saturating_add(i64_to_u64(total_uploads))
        .saturating_add(i64_to_u64(total_redeliveries))
        .saturating_add(i64_to_u64(total_wait_tokens));

    Ok(total_stored_bytes)
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE gateway_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE wait_tokens (
    host_wait_token TEXT PRIMARY KEY NOT NULL,
    deadline_anchor_utc_hi_ms INTEGER NOT NULL,
    retention_until_utc_ms INTEGER NOT NULL
);

CREATE TABLE redeliveries (
    h_redelivery TEXT PRIMARY KEY NOT NULL,
    delivery_scope_key TEXT UNIQUE,
    kind TEXT NOT NULL,
    host_wait_token TEXT NOT NULL,
    body_sha256 TEXT NOT NULL,
    request_content_type TEXT NOT NULL,
    response_status INTEGER NOT NULL,
    response_content_type TEXT NOT NULL,
    response_body BLOB NOT NULL,
    received_utc_ms INTEGER NOT NULL,
    expires_utc_ms INTEGER NOT NULL,
    side_effect_id TEXT NOT NULL
);

CREATE INDEX idx_redeliveries_token ON redeliveries (host_wait_token);
CREATE INDEX idx_redeliveries_expires ON redeliveries (expires_utc_ms);

CREATE TABLE buffered_callbacks (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    callback_id TEXT NOT NULL UNIQUE,
    host_wait_token TEXT NOT NULL,
    h_redelivery TEXT NOT NULL UNIQUE,
    delivery_id TEXT,
    content_type TEXT NOT NULL,
    payload BLOB NOT NULL,
    payload_sha256 TEXT NOT NULL,
    signed_timestamp_ms INTEGER NOT NULL,
    received_utc_ms INTEGER NOT NULL,
    retention_until_utc_ms INTEGER NOT NULL,
    consumed INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_callbacks_token ON buffered_callbacks (host_wait_token, consumed, seq);
CREATE INDEX idx_callbacks_retention ON buffered_callbacks (retention_until_utc_ms);

CREATE TABLE uploads (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    upload_id TEXT NOT NULL UNIQUE,
    host_wait_token TEXT NOT NULL,
    h_redelivery TEXT NOT NULL UNIQUE,
    delivery_id TEXT,
    content_type TEXT NOT NULL,
    payload BLOB NOT NULL,
    payload_sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    signed_timestamp_ms INTEGER NOT NULL,
    received_utc_ms INTEGER NOT NULL,
    retention_until_utc_ms INTEGER NOT NULL,
    consumed INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_uploads_token ON uploads (host_wait_token, consumed, seq);
CREATE INDEX idx_uploads_retention ON uploads (retention_until_utc_ms);
"#;
