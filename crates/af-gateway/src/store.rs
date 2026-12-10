//! Durable SQLite store (`af-gateway/store@1`) for `H_redelivery` deduplication,
//! early-buffered webhook callbacks, and HTTP uploads.

use crate::auth::{IngressKind, MAX_CONTENT_TYPE_BYTES};
use crate::error::{GatewayError, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::path::Path;

/// On-disk schema identity for the `af-gateway` SQLite store.
pub const GATEWAY_STORE_SCHEMA: &str = "af-gateway/store@1";
/// Default page size for summary listing endpoints.
pub const DEFAULT_PAGE_LIMIT: usize = 100;
/// Maximum page size allowed for summary listing endpoints.
pub const MAX_PAGE_LIMIT: usize = 200;
/// Conservative per-row metadata byte overhead accounted against durable storage capacity.
pub const RECORD_OVERHEAD_BYTES: u64 = 256;

/// Durable byte-budget limits enforced atomically during ingress admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageCapacity {
    pub max_total_stored_bytes: u64,
    pub max_unregistered_stored_bytes: u64,
}

/// Current durable storage usage reported by `GatewayStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageUsage {
    pub total_stored_bytes: u64,
    pub unregistered_stored_bytes: u64,
}

/// Pagination cursor for bounded summary listing queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageCursor<'a> {
    /// Resume strictly after the durable monotonic sequence number.
    AfterSeq(u64),
    /// Resume strictly after the durable sequence number of the given callback/upload ID.
    AfterId(&'a str),
}

/// Paginated summary result returned by bounded listing queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryPage<T> {
    pub items: Vec<T>,
    pub has_more: bool,
    pub next_after_seq: Option<u64>,
    pub next_after_id: Option<String>,
}

/// Exact HTTP response bytes persisted for `H_redelivery` replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Outcome of an atomic ingress persistence attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngressOutcome {
    /// First-time delivery committed alongside its single side effect.
    Accepted(StoredResponse),
    /// Duplicate `H_redelivery` matched; original response replayed without side effects.
    Replayed(StoredResponse),
}

impl IngressOutcome {
    pub fn response(&self) -> &StoredResponse {
        match self {
            Self::Accepted(resp) | Self::Replayed(resp) => resp,
        }
    }

    pub fn is_replayed(&self) -> bool {
        matches!(self, Self::Replayed(_))
    }
}

/// Input parameters for committing an authenticated ingress delivery.
#[derive(Debug, Clone)]
pub struct IngressRecord<'a> {
    pub kind: IngressKind,
    pub host_wait_token: &'a str,
    pub h_redelivery: &'a str,
    pub delivery_id: Option<&'a str>,
    pub content_type: &'a str,
    pub payload: &'a [u8],
    pub payload_sha256: &'a str,
    pub signed_timestamp_ms: u64,
    pub received_utc_ms: u64,
    pub default_retention_until_utc_ms: u64,
}

/// Durable buffered webhook callback keyed exclusively by `host_wait_token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedCallback {
    pub seq: u64,
    pub callback_id: String,
    pub host_wait_token: String,
    pub h_redelivery: String,
    pub delivery_id: Option<String>,
    pub content_type: String,
    pub payload: Vec<u8>,
    pub payload_sha256: String,
    pub signed_timestamp_ms: u64,
    pub received_utc_ms: u64,
    pub retention_until_utc_ms: u64,
    pub consumed: bool,
}

/// Metadata-only summary of a buffered webhook callback (never loads `payload` BLOB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedCallbackSummary {
    pub seq: u64,
    pub callback_id: String,
    pub host_wait_token: String,
    pub h_redelivery: String,
    pub delivery_id: Option<String>,
    pub content_type: String,
    pub payload_sha256: String,
    pub size_bytes: usize,
    pub signed_timestamp_ms: u64,
    pub received_utc_ms: u64,
    pub retention_until_utc_ms: u64,
    pub consumed: bool,
}

/// Durable HTTP upload record keyed by `host_wait_token` and `H_redelivery`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUpload {
    pub seq: u64,
    pub upload_id: String,
    pub host_wait_token: String,
    pub h_redelivery: String,
    pub delivery_id: Option<String>,
    pub content_type: String,
    pub payload: Vec<u8>,
    pub payload_sha256: String,
    pub size_bytes: usize,
    pub signed_timestamp_ms: u64,
    pub received_utc_ms: u64,
    pub retention_until_utc_ms: u64,
    pub consumed: bool,
}

/// Metadata-only summary of a durable HTTP upload (never loads `payload` BLOB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUploadSummary {
    pub seq: u64,
    pub upload_id: String,
    pub host_wait_token: String,
    pub h_redelivery: String,
    pub delivery_id: Option<String>,
    pub content_type: String,
    pub payload_sha256: String,
    pub size_bytes: usize,
    pub signed_timestamp_ms: u64,
    pub received_utc_ms: u64,
    pub retention_until_utc_ms: u64,
    pub consumed: bool,
}

/// Row counts across side-effect tables for observability and testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreCounts {
    pub redeliveries: u64,
    pub callbacks: u64,
    pub uploads: u64,
}

/// Durable SQLite store for `af-gateway`.
pub struct GatewayStore {
    conn: Connection,
}

impl GatewayStore {
    /// Open or initialize a persistent SQLite WAL database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        let mut store = Self { conn };
        store.configure_and_init()?;
        Ok(store)
    }

    /// Open an isolated in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut store = Self { conn };
        store.configure_and_init()?;
        Ok(store)
    }

    fn configure_and_init(&mut self) -> Result<()> {
        self.conn.pragma_update(None, "journal_mode", "WAL")?;
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        self.conn.pragma_update(None, "busy_timeout", 5_000i64)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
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
                return Err(GatewayError::UnrecognizedStore);
            }
            let version: Option<String> = tx
                .query_row(
                    "SELECT value FROM gateway_meta WHERE key = 'schema'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if version.as_deref() != Some(GATEWAY_STORE_SCHEMA) {
                return Err(GatewayError::UnrecognizedStore);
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
        &mut self,
        host_wait_token: &str,
        deadline_anchor_utc_hi_ms: u64,
        retention_until_utc_ms: u64,
        max_total_stored_bytes: u64,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already_exists: bool = tx
            .query_row(
                "SELECT 1 FROM wait_tokens WHERE host_wait_token = ?1",
                params![host_wait_token],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !already_exists {
            let incoming_bytes =
                (host_wait_token.len() as u64).saturating_add(RECORD_OVERHEAD_BYTES);
            let usage = query_storage_usage(&tx)?;
            if usage.total_stored_bytes.saturating_add(incoming_bytes) > max_total_stored_bytes {
                return Err(GatewayError::CapacityExhausted {
                    scope: "total",
                    current_bytes: usage.total_stored_bytes,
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

    /// Atomically check `H_redelivery`, detect delivery-ID payload/content-type conflicts,
    /// enforce durable storage capacity bounds, and persist a single webhook callback or upload
    /// alongside its exact response bytes.
    pub fn commit_ingress<F>(
        &mut self,
        record: &IngressRecord<'_>,
        capacity: StorageCapacity,
        build_response: F,
    ) -> Result<IngressOutcome>
    where
        F: FnOnce(u64) -> StoredResponse,
    {
        if record.content_type.len() > MAX_CONTENT_TYPE_BYTES {
            return Err(GatewayError::BadRequest(format!(
                "Content-Type exceeds maximum length of {MAX_CONTENT_TYPE_BYTES} bytes"
            )));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Check durable H_redelivery ledger first for exact idempotent replay.
        //    Already-admitted deliveries MUST always replay even if storage capacity is full.
        let existing: Option<(i64, String, Vec<u8>)> = tx
            .query_row(
                "SELECT response_status, response_content_type, response_body
                 FROM redeliveries
                 WHERE h_redelivery = ?1",
                params![record.h_redelivery],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((status, content_type, body)) = existing {
            let min_retain_i64 = u64_to_i64(record.default_retention_until_utc_ms);
            tx.execute(
                "UPDATE redeliveries
                 SET expires_utc_ms = MAX(expires_utc_ms, ?2)
                 WHERE h_redelivery = ?1",
                params![record.h_redelivery, min_retain_i64],
            )?;
            match record.kind {
                IngressKind::Webhook => {
                    tx.execute(
                        "UPDATE buffered_callbacks
                         SET retention_until_utc_ms = MAX(retention_until_utc_ms, ?2)
                         WHERE h_redelivery = ?1",
                        params![record.h_redelivery, min_retain_i64],
                    )?;
                }
                IngressKind::Upload => {
                    tx.execute(
                        "UPDATE uploads
                         SET retention_until_utc_ms = MAX(retention_until_utc_ms, ?2)
                         WHERE h_redelivery = ?1",
                        params![record.h_redelivery, min_retain_i64],
                    )?;
                }
            }
            tx.commit()?;
            return Ok(IngressOutcome::Replayed(StoredResponse {
                status: u16::try_from(status).unwrap_or(500),
                content_type,
                body,
            }));
        }

        // 2. If caller supplied X-AF-Delivery-Id, fail closed if it was already used
        //    for a different payload digest or Content-Type under the same (kind, host_wait_token).
        let delivery_scope_key = record
            .delivery_id
            .map(|id| format!("{}:{}:{}", record.kind.as_str(), record.host_wait_token, id));
        if let Some(scope_key) = &delivery_scope_key {
            let conflicting: Option<(String, String)> = tx
                .query_row(
                    "SELECT body_sha256, request_content_type FROM redeliveries WHERE delivery_scope_key = ?1",
                    params![scope_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((prev_hash, prev_content_type)) = conflicting
                && (prev_hash != record.payload_sha256 || prev_content_type != record.content_type)
            {
                return Err(GatewayError::RedeliveryConflict);
            }
        }

        // 3. Determine effective retention horizon (registered wait token horizon or default).
        let registered_retention: Option<i64> = tx
            .query_row(
                "SELECT retention_until_utc_ms FROM wait_tokens WHERE host_wait_token = ?1",
                params![record.host_wait_token],
                |row| row.get(0),
            )
            .optional()?;
        let effective_retention_ms = registered_retention
            .map(i64_to_u64)
            .unwrap_or(record.default_retention_until_utc_ms)
            .max(record.default_retention_until_utc_ms);

        let response = build_response(effective_retention_ms);
        let side_effect_id = format!("{}-{}", record.kind.as_str(), &record.h_redelivery[..24]);

        // 4. Atomically enforce durable storage capacity BEFORE admitting any new delivery.
        //    Account for every variable-length persisted column across both the side-effect row
        //    and the redelivery ledger row, plus fixed per-row overhead.
        let side_effect_bytes = (side_effect_id.len() as u64)
            .saturating_add(record.host_wait_token.len() as u64)
            .saturating_add(record.h_redelivery.len() as u64)
            .saturating_add(record.delivery_id.map_or(0, str::len) as u64)
            .saturating_add(record.content_type.len() as u64)
            .saturating_add(record.payload.len() as u64)
            .saturating_add(record.payload_sha256.len() as u64)
            .saturating_add(RECORD_OVERHEAD_BYTES);
        let redelivery_bytes = (record.h_redelivery.len() as u64)
            .saturating_add(delivery_scope_key.as_deref().map_or(0, str::len) as u64)
            .saturating_add(record.kind.as_str().len() as u64)
            .saturating_add(record.host_wait_token.len() as u64)
            .saturating_add(record.payload_sha256.len() as u64)
            .saturating_add(record.content_type.len() as u64)
            .saturating_add(response.content_type.len() as u64)
            .saturating_add(response.body.len() as u64)
            .saturating_add(side_effect_id.len() as u64)
            .saturating_add(RECORD_OVERHEAD_BYTES);
        let incoming_bytes = side_effect_bytes.saturating_add(redelivery_bytes);
        let usage = query_storage_usage(&tx)?;
        if usage.total_stored_bytes.saturating_add(incoming_bytes) > capacity.max_total_stored_bytes
        {
            return Err(GatewayError::CapacityExhausted {
                scope: "total",
                current_bytes: usage.total_stored_bytes,
                incoming_bytes,
                limit_bytes: capacity.max_total_stored_bytes,
            });
        }
        if registered_retention.is_none()
            && usage
                .unregistered_stored_bytes
                .saturating_add(incoming_bytes)
                > capacity.max_unregistered_stored_bytes
        {
            return Err(GatewayError::CapacityExhausted {
                scope: "unregistered",
                current_bytes: usage.unregistered_stored_bytes,
                incoming_bytes,
                limit_bytes: capacity.max_unregistered_stored_bytes,
            });
        }

        let signed_ts_i64 = u64_to_i64(record.signed_timestamp_ms);
        let received_i64 = u64_to_i64(record.received_utc_ms);
        let retention_i64 = u64_to_i64(effective_retention_ms);

        match record.kind {
            IngressKind::Webhook => {
                tx.execute(
                    "INSERT INTO buffered_callbacks (
                        callback_id, host_wait_token, h_redelivery, delivery_id,
                        content_type, payload, payload_sha256,
                        signed_timestamp_ms, received_utc_ms, retention_until_utc_ms, consumed
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
                    params![
                        side_effect_id,
                        record.host_wait_token,
                        record.h_redelivery,
                        record.delivery_id,
                        record.content_type,
                        record.payload,
                        record.payload_sha256,
                        signed_ts_i64,
                        received_i64,
                        retention_i64,
                    ],
                )?;
            }
            IngressKind::Upload => {
                let size_i64 = i64::try_from(record.payload.len()).unwrap_or(i64::MAX);
                tx.execute(
                    "INSERT INTO uploads (
                        upload_id, host_wait_token, h_redelivery, delivery_id,
                        content_type, payload, payload_sha256, size_bytes,
                        signed_timestamp_ms, received_utc_ms, retention_until_utc_ms, consumed
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
                    params![
                        side_effect_id,
                        record.host_wait_token,
                        record.h_redelivery,
                        record.delivery_id,
                        record.content_type,
                        record.payload,
                        record.payload_sha256,
                        size_i64,
                        signed_ts_i64,
                        received_i64,
                        retention_i64,
                    ],
                )?;
            }
        }

        tx.execute(
            "INSERT INTO redeliveries (
                h_redelivery, delivery_scope_key, kind, host_wait_token, body_sha256,
                request_content_type, response_status, response_content_type, response_body,
                received_utc_ms, expires_utc_ms, side_effect_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                record.h_redelivery,
                delivery_scope_key,
                record.kind.as_str(),
                record.host_wait_token,
                record.payload_sha256,
                record.content_type,
                i64::from(response.status),
                response.content_type,
                response.body,
                received_i64,
                retention_i64,
                side_effect_id,
            ],
        )?;

        tx.commit()?;
        Ok(IngressOutcome::Accepted(response))
    }

    /// List paginated metadata-only summaries of buffered webhook callbacks for `host_wait_token`.
    ///
    /// Ordered strictly by durable monotonic `seq ASC` so concurrent deliveries committed after
    /// an earlier page can never fall behind a pagination cursor. Never loads the `payload` BLOB
    /// column; computes `size_bytes` via `LENGTH(payload)`.
    pub fn list_callback_summaries(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
        limit: usize,
        cursor: Option<PageCursor<'_>>,
    ) -> Result<SummaryPage<BufferedCallbackSummary>> {
        let effective_limit = limit.clamp(1, MAX_PAGE_LIMIT);
        let fetch_limit = i64::try_from(effective_limit.saturating_add(1)).unwrap_or(i64::MAX);
        let consumed_clause = if include_consumed {
            ""
        } else {
            " AND consumed = 0"
        };

        let after_seq: Option<i64> = match cursor {
            None => None,
            Some(PageCursor::AfterSeq(seq)) => Some(u64_to_i64(seq)),
            Some(PageCursor::AfterId(cursor_id)) => {
                let resolved: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT seq FROM buffered_callbacks
                         WHERE host_wait_token = ?1 AND callback_id = ?2",
                        params![host_wait_token, cursor_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(seq) = resolved else {
                    return Err(GatewayError::BadRequest(
                        "unknown or expired after_id cursor".to_string(),
                    ));
                };
                Some(seq)
            }
        };

        let mut items = Vec::new();
        if let Some(seq_cursor) = after_seq {
            let sql = format!(
                "SELECT seq, callback_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload_sha256, LENGTH(payload), signed_timestamp_ms, received_utc_ms,
                        retention_until_utc_ms, consumed
                 FROM buffered_callbacks
                 WHERE host_wait_token = ?1{consumed_clause}
                   AND seq > ?2
                 ORDER BY seq ASC
                 LIMIT ?3"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![host_wait_token, seq_cursor, fetch_limit],
                map_callback_summary_row,
            )?;
            for row in rows {
                items.push(row?);
            }
        } else {
            let sql = format!(
                "SELECT seq, callback_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload_sha256, LENGTH(payload), signed_timestamp_ms, received_utc_ms,
                        retention_until_utc_ms, consumed
                 FROM buffered_callbacks
                 WHERE host_wait_token = ?1{consumed_clause}
                 ORDER BY seq ASC
                 LIMIT ?2"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![host_wait_token, fetch_limit],
                map_callback_summary_row,
            )?;
            for row in rows {
                items.push(row?);
            }
        }

        let has_more = items.len() > effective_limit;
        if has_more {
            items.truncate(effective_limit);
        }
        let next_after_seq = if has_more {
            items.last().map(|cb| cb.seq)
        } else {
            None
        };
        let next_after_id = if has_more {
            items.last().map(|cb| cb.callback_id.clone())
        } else {
            None
        };
        Ok(SummaryPage {
            items,
            has_more,
            next_after_seq,
            next_after_id,
        })
    }

    /// List buffered webhook callbacks keyed exclusively by `host_wait_token`.
    pub fn list_buffered_callbacks(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
    ) -> Result<Vec<BufferedCallback>> {
        let sql = if include_consumed {
            "SELECT seq, callback_id, host_wait_token, h_redelivery, delivery_id, content_type,
                    payload, payload_sha256, signed_timestamp_ms, received_utc_ms,
                    retention_until_utc_ms, consumed
             FROM buffered_callbacks
             WHERE host_wait_token = ?1
             ORDER BY seq ASC"
        } else {
            "SELECT seq, callback_id, host_wait_token, h_redelivery, delivery_id, content_type,
                    payload, payload_sha256, signed_timestamp_ms, received_utc_ms,
                    retention_until_utc_ms, consumed
             FROM buffered_callbacks
             WHERE host_wait_token = ?1 AND consumed = 0
             ORDER BY seq ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![host_wait_token], |row| {
            Ok(BufferedCallback {
                seq: i64_to_u64(row.get(0)?),
                callback_id: row.get(1)?,
                host_wait_token: row.get(2)?,
                h_redelivery: row.get(3)?,
                delivery_id: row.get(4)?,
                content_type: row.get(5)?,
                payload: row.get(6)?,
                payload_sha256: row.get(7)?,
                signed_timestamp_ms: i64_to_u64(row.get(8)?),
                received_utc_ms: i64_to_u64(row.get(9)?),
                retention_until_utc_ms: i64_to_u64(row.get(10)?),
                consumed: row.get::<_, i64>(11)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch a single buffered callback scoped to `(host_wait_token, callback_id)`.
    pub fn get_buffered_callback(
        &self,
        host_wait_token: &str,
        callback_id: &str,
    ) -> Result<Option<BufferedCallback>> {
        self.conn
            .query_row(
                "SELECT seq, callback_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload, payload_sha256, signed_timestamp_ms, received_utc_ms,
                        retention_until_utc_ms, consumed
                 FROM buffered_callbacks
                 WHERE host_wait_token = ?1 AND callback_id = ?2",
                params![host_wait_token, callback_id],
                |row| {
                    Ok(BufferedCallback {
                        seq: i64_to_u64(row.get(0)?),
                        callback_id: row.get(1)?,
                        host_wait_token: row.get(2)?,
                        h_redelivery: row.get(3)?,
                        delivery_id: row.get(4)?,
                        content_type: row.get(5)?,
                        payload: row.get(6)?,
                        payload_sha256: row.get(7)?,
                        signed_timestamp_ms: i64_to_u64(row.get(8)?),
                        received_utc_ms: i64_to_u64(row.get(9)?),
                        retention_until_utc_ms: i64_to_u64(row.get(10)?),
                        consumed: row.get::<_, i64>(11)? != 0,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Mark a buffered callback as consumed by the AFL engine.
    pub fn mark_callback_consumed(&mut self, callback_id: &str) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE buffered_callbacks SET consumed = 1 WHERE callback_id = ?1 AND consumed = 0",
            params![callback_id],
        )?;
        Ok(updated > 0)
    }

    /// Mark a buffered callback as consumed, scoped strictly to `host_wait_token`.
    /// Returns `Ok(Some(newly_consumed))` if the callback exists for this token, or `Ok(None)` if not found.
    pub fn mark_token_callback_consumed(
        &mut self,
        host_wait_token: &str,
        callback_id: &str,
    ) -> Result<Option<bool>> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT consumed FROM buffered_callbacks WHERE host_wait_token = ?1 AND callback_id = ?2",
                params![host_wait_token, callback_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(consumed_flag) = existing else {
            return Ok(None);
        };
        if consumed_flag != 0 {
            return Ok(Some(false));
        }
        let updated = self.conn.execute(
            "UPDATE buffered_callbacks SET consumed = 1
             WHERE host_wait_token = ?1 AND callback_id = ?2 AND consumed = 0",
            params![host_wait_token, callback_id],
        )?;
        Ok(Some(updated > 0))
    }

    /// List paginated metadata-only summaries of durable HTTP uploads for `host_wait_token`.
    ///
    /// Ordered strictly by durable monotonic `seq ASC` so concurrent deliveries committed after
    /// an earlier page can never fall behind a pagination cursor. Never loads the `payload` BLOB
    /// column; computes `size_bytes` via `LENGTH(payload)`.
    pub fn list_upload_summaries(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
        limit: usize,
        cursor: Option<PageCursor<'_>>,
    ) -> Result<SummaryPage<StoredUploadSummary>> {
        let effective_limit = limit.clamp(1, MAX_PAGE_LIMIT);
        let fetch_limit = i64::try_from(effective_limit.saturating_add(1)).unwrap_or(i64::MAX);
        let consumed_clause = if include_consumed {
            ""
        } else {
            " AND consumed = 0"
        };

        let after_seq: Option<i64> = match cursor {
            None => None,
            Some(PageCursor::AfterSeq(seq)) => Some(u64_to_i64(seq)),
            Some(PageCursor::AfterId(cursor_id)) => {
                let resolved: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT seq FROM uploads
                         WHERE host_wait_token = ?1 AND upload_id = ?2",
                        params![host_wait_token, cursor_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(seq) = resolved else {
                    return Err(GatewayError::BadRequest(
                        "unknown or expired after_id cursor".to_string(),
                    ));
                };
                Some(seq)
            }
        };

        let mut items = Vec::new();
        if let Some(seq_cursor) = after_seq {
            let sql = format!(
                "SELECT seq, upload_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload_sha256, LENGTH(payload), signed_timestamp_ms, received_utc_ms,
                        retention_until_utc_ms, consumed
                 FROM uploads
                 WHERE host_wait_token = ?1{consumed_clause}
                   AND seq > ?2
                 ORDER BY seq ASC
                 LIMIT ?3"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![host_wait_token, seq_cursor, fetch_limit],
                map_upload_summary_row,
            )?;
            for row in rows {
                items.push(row?);
            }
        } else {
            let sql = format!(
                "SELECT seq, upload_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload_sha256, LENGTH(payload), signed_timestamp_ms, received_utc_ms,
                        retention_until_utc_ms, consumed
                 FROM uploads
                 WHERE host_wait_token = ?1{consumed_clause}
                 ORDER BY seq ASC
                 LIMIT ?2"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params![host_wait_token, fetch_limit],
                map_upload_summary_row,
            )?;
            for row in rows {
                items.push(row?);
            }
        }

        let has_more = items.len() > effective_limit;
        if has_more {
            items.truncate(effective_limit);
        }
        let next_after_seq = if has_more {
            items.last().map(|up| up.seq)
        } else {
            None
        };
        let next_after_id = if has_more {
            items.last().map(|up| up.upload_id.clone())
        } else {
            None
        };
        Ok(SummaryPage {
            items,
            has_more,
            next_after_seq,
            next_after_id,
        })
    }

    /// List durable HTTP uploads stored for a `host_wait_token`.
    pub fn list_uploads(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
    ) -> Result<Vec<StoredUpload>> {
        let sql = if include_consumed {
            "SELECT seq, upload_id, host_wait_token, h_redelivery, delivery_id, content_type,
                    payload, payload_sha256, size_bytes, signed_timestamp_ms,
                    received_utc_ms, retention_until_utc_ms, consumed
             FROM uploads
             WHERE host_wait_token = ?1
             ORDER BY seq ASC"
        } else {
            "SELECT seq, upload_id, host_wait_token, h_redelivery, delivery_id, content_type,
                    payload, payload_sha256, size_bytes, signed_timestamp_ms,
                    received_utc_ms, retention_until_utc_ms, consumed
             FROM uploads
             WHERE host_wait_token = ?1 AND consumed = 0
             ORDER BY seq ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![host_wait_token], |row| {
            Ok(StoredUpload {
                seq: i64_to_u64(row.get(0)?),
                upload_id: row.get(1)?,
                host_wait_token: row.get(2)?,
                h_redelivery: row.get(3)?,
                delivery_id: row.get(4)?,
                content_type: row.get(5)?,
                payload: row.get(6)?,
                payload_sha256: row.get(7)?,
                size_bytes: usize::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
                signed_timestamp_ms: i64_to_u64(row.get(9)?),
                received_utc_ms: i64_to_u64(row.get(10)?),
                retention_until_utc_ms: i64_to_u64(row.get(11)?),
                consumed: row.get::<_, i64>(12)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch a single durable upload scoped to `(host_wait_token, upload_id)`.
    pub fn get_upload(
        &self,
        host_wait_token: &str,
        upload_id: &str,
    ) -> Result<Option<StoredUpload>> {
        self.conn
            .query_row(
                "SELECT seq, upload_id, host_wait_token, h_redelivery, delivery_id, content_type,
                        payload, payload_sha256, size_bytes, signed_timestamp_ms,
                        received_utc_ms, retention_until_utc_ms, consumed
                 FROM uploads
                 WHERE host_wait_token = ?1 AND upload_id = ?2",
                params![host_wait_token, upload_id],
                |row| {
                    Ok(StoredUpload {
                        seq: i64_to_u64(row.get(0)?),
                        upload_id: row.get(1)?,
                        host_wait_token: row.get(2)?,
                        h_redelivery: row.get(3)?,
                        delivery_id: row.get(4)?,
                        content_type: row.get(5)?,
                        payload: row.get(6)?,
                        payload_sha256: row.get(7)?,
                        size_bytes: usize::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
                        signed_timestamp_ms: i64_to_u64(row.get(9)?),
                        received_utc_ms: i64_to_u64(row.get(10)?),
                        retention_until_utc_ms: i64_to_u64(row.get(11)?),
                        consumed: row.get::<_, i64>(12)? != 0,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Mark an upload as consumed by the AFL engine.
    pub fn mark_upload_consumed(&mut self, upload_id: &str) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE uploads SET consumed = 1 WHERE upload_id = ?1 AND consumed = 0",
            params![upload_id],
        )?;
        Ok(updated > 0)
    }

    /// Mark an upload as consumed, scoped strictly to `host_wait_token`.
    /// Returns `Ok(Some(newly_consumed))` if the upload exists for this token, or `Ok(None)` if not found.
    pub fn mark_token_upload_consumed(
        &mut self,
        host_wait_token: &str,
        upload_id: &str,
    ) -> Result<Option<bool>> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT consumed FROM uploads WHERE host_wait_token = ?1 AND upload_id = ?2",
                params![host_wait_token, upload_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(consumed_flag) = existing else {
            return Ok(None);
        };
        if consumed_flag != 0 {
            return Ok(Some(false));
        }
        let updated = self.conn.execute(
            "UPDATE uploads SET consumed = 1
             WHERE host_wait_token = ?1 AND upload_id = ?2 AND consumed = 0",
            params![host_wait_token, upload_id],
        )?;
        Ok(Some(updated > 0))
    }

    /// Prune records whose retention horizon has strictly elapsed (`< now_utc_lo_ms`).
    ///
    /// - Registered tokens (`wait_tokens`) are retained until both their registered `wait_tokens`
    ///   horizon and their delivery/signature retention horizon have elapsed.
    /// - Unregistered early deliveries (tokens absent from `wait_tokens`) are reclaimed together
    ///   with their `redeliveries` rows once both their configured early-buffer horizon
    ///   (`default_early_buffer_ms`) and their signature acceptance window have elapsed according
    ///   to `now_utc_lo_ms`.
    pub fn prune_expired(&mut self, now_utc_lo_ms: u64) -> Result<usize> {
        let cutoff = u64_to_i64(now_utc_lo_ms);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0usize;
        removed += tx.execute(
            "DELETE FROM buffered_callbacks
             WHERE retention_until_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM wait_tokens wt
                    WHERE wt.host_wait_token = buffered_callbacks.host_wait_token
                      AND wt.retention_until_utc_ms >= ?1
               )",
            params![cutoff],
        )?;
        removed += tx.execute(
            "DELETE FROM uploads
             WHERE retention_until_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM wait_tokens wt
                    WHERE wt.host_wait_token = uploads.host_wait_token
                      AND wt.retention_until_utc_ms >= ?1
               )",
            params![cutoff],
        )?;
        removed += tx.execute(
            "DELETE FROM redeliveries
             WHERE expires_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM wait_tokens wt
                    WHERE wt.host_wait_token = redeliveries.host_wait_token
                      AND wt.retention_until_utc_ms >= ?1
               )",
            params![cutoff],
        )?;
        removed += tx.execute(
            "DELETE FROM wait_tokens
             WHERE retention_until_utc_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM buffered_callbacks bc
                    WHERE bc.host_wait_token = wait_tokens.host_wait_token
               )
               AND NOT EXISTS (
                   SELECT 1 FROM uploads u
                    WHERE u.host_wait_token = wait_tokens.host_wait_token
               )
               AND NOT EXISTS (
                   SELECT 1 FROM redeliveries r
                    WHERE r.host_wait_token = wait_tokens.host_wait_token
               )",
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Return current row counts across the durable tables.
    pub fn counts(&self) -> Result<StoreCounts> {
        let redeliveries: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM redeliveries", [], |r| r.get(0))?;
        let callbacks: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM buffered_callbacks", [], |r| r.get(0))?;
        let uploads: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM uploads", [], |r| r.get(0))?;
        Ok(StoreCounts {
            redeliveries: i64_to_u64(redeliveries),
            callbacks: i64_to_u64(callbacks),
            uploads: i64_to_u64(uploads),
        })
    }

    /// Return current durable byte usage across all records and unregistered-token records.
    pub fn storage_usage(&self) -> Result<StorageUsage> {
        query_storage_usage(&self.conn)
    }
}

fn query_storage_usage(conn: &Connection) -> Result<StorageUsage> {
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

    let unreg_callbacks: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(callback_id AS BLOB))
            + LENGTH(CAST(host_wait_token AS BLOB))
            + LENGTH(CAST(h_redelivery AS BLOB))
            + COALESCE(LENGTH(CAST(delivery_id AS BLOB)), 0)
            + LENGTH(CAST(content_type AS BLOB))
            + LENGTH(payload)
            + LENGTH(CAST(payload_sha256 AS BLOB))
            + ?1
        ), 0) FROM buffered_callbacks
         WHERE host_wait_token NOT IN (SELECT host_wait_token FROM wait_tokens)",
        params![overhead],
        |r| r.get(0),
    )?;
    let unreg_uploads: i64 = conn.query_row(
        "SELECT COALESCE(SUM(
            LENGTH(CAST(upload_id AS BLOB))
            + LENGTH(CAST(host_wait_token AS BLOB))
            + LENGTH(CAST(h_redelivery AS BLOB))
            + COALESCE(LENGTH(CAST(delivery_id AS BLOB)), 0)
            + LENGTH(CAST(content_type AS BLOB))
            + LENGTH(payload)
            + LENGTH(CAST(payload_sha256 AS BLOB))
            + ?1
        ), 0) FROM uploads
         WHERE host_wait_token NOT IN (SELECT host_wait_token FROM wait_tokens)",
        params![overhead],
        |r| r.get(0),
    )?;
    let unreg_redeliveries: i64 = conn.query_row(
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
        ), 0) FROM redeliveries
         WHERE host_wait_token NOT IN (SELECT host_wait_token FROM wait_tokens)",
        params![overhead],
        |r| r.get(0),
    )?;

    let total_stored_bytes = i64_to_u64(total_callbacks)
        .saturating_add(i64_to_u64(total_uploads))
        .saturating_add(i64_to_u64(total_redeliveries))
        .saturating_add(i64_to_u64(total_wait_tokens));
    let unregistered_stored_bytes = i64_to_u64(unreg_callbacks)
        .saturating_add(i64_to_u64(unreg_uploads))
        .saturating_add(i64_to_u64(unreg_redeliveries));

    Ok(StorageUsage {
        total_stored_bytes,
        unregistered_stored_bytes,
    })
}

fn map_callback_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BufferedCallbackSummary> {
    Ok(BufferedCallbackSummary {
        seq: i64_to_u64(row.get(0)?),
        callback_id: row.get(1)?,
        host_wait_token: row.get(2)?,
        h_redelivery: row.get(3)?,
        delivery_id: row.get(4)?,
        content_type: row.get(5)?,
        payload_sha256: row.get(6)?,
        size_bytes: usize::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        signed_timestamp_ms: i64_to_u64(row.get(8)?),
        received_utc_ms: i64_to_u64(row.get(9)?),
        retention_until_utc_ms: i64_to_u64(row.get(10)?),
        consumed: row.get::<_, i64>(11)? != 0,
    })
}

fn map_upload_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredUploadSummary> {
    Ok(StoredUploadSummary {
        seq: i64_to_u64(row.get(0)?),
        upload_id: row.get(1)?,
        host_wait_token: row.get(2)?,
        h_redelivery: row.get(3)?,
        delivery_id: row.get(4)?,
        content_type: row.get(5)?,
        payload_sha256: row.get(6)?,
        size_bytes: usize::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        signed_timestamp_ms: i64_to_u64(row.get(8)?),
        received_utc_ms: i64_to_u64(row.get(9)?),
        retention_until_utc_ms: i64_to_u64(row.get(10)?),
        consumed: row.get::<_, i64>(11)? != 0,
    })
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
