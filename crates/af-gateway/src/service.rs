//! Core ingress service implementing bounded clock width validation, HMAC authentication,
//! durable `H_redelivery` deduplication, size limits, and `af-redact` audit scrubbing.

use crate::auth::{
    HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP_MS, IngressKind,
    canonicalize_content_type, compute_h_redelivery, sha256_hex, validate_delivery_id,
    validate_wait_token, verify_signature,
};
use crate::clock::{ClockSource, ContiguousWindow, RetentionHorizon};
use crate::config::GatewayConfig;
use crate::error::{GatewayError, Result};
use crate::http::{HttpRequest, HttpResponse};
use crate::redact::{redact_headers, redact_line, redact_token};
use crate::store::{
    BufferedCallback, BufferedCallbackSummary, DEFAULT_PAGE_LIMIT, GatewayStore, IngressRecord,
    MAX_PAGE_LIMIT, PageCursor, StorageCapacity, StorageUsage, StoreCounts, StoredResponse,
    StoredUpload, StoredUploadSummary, SummaryPage,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

const MAX_RETAINED_AUDIT_EVENTS: usize = 1024;

/// Redacted audit record emitted for every HTTP ingress decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEvent {
    pub method: String,
    pub path: String,
    pub host_wait_token: Option<String>,
    pub status: u16,
    pub replayed: bool,
    pub h_redelivery: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub detail: String,
}

#[derive(Debug, Serialize)]
struct HealthBody {
    schema: &'static str,
    status: &'static str,
    clock_width_ms: u64,
    max_clock_width_ms: u64,
}

#[derive(Debug, Serialize)]
struct IngressAckBody<'a> {
    schema: &'static str,
    kind: &'static str,
    host_wait_token: &'a str,
    h_redelivery: String,
    payload_sha256: String,
    size_bytes: usize,
    received_utc_ms: u64,
    retention_until_utc_ms: u64,
}

#[derive(Debug, Serialize)]
struct HorizonAckBody {
    schema: &'static str,
    host_wait_token: String,
    deadline_anchor_utc_hi_ms: u64,
    retention_until_utc_ms: u64,
}

#[derive(Debug, Serialize)]
struct CallbackConsumeBody {
    schema: &'static str,
    host_wait_token: String,
    callback_id: String,
    consumed: bool,
    newly_consumed: bool,
}

#[derive(Debug, Serialize)]
struct CallbacksListBody {
    schema: &'static str,
    host_wait_token: String,
    callbacks: Vec<CallbackSummary>,
    has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct CallbackSummary {
    seq: u64,
    callback_id: String,
    h_redelivery: String,
    delivery_id: Option<String>,
    content_type: String,
    payload_sha256: String,
    size_bytes: usize,
    signed_timestamp_ms: u64,
    received_utc_ms: u64,
    retention_until_utc_ms: u64,
    consumed: bool,
}

#[derive(Debug, Serialize)]
struct UploadConsumeBody {
    schema: &'static str,
    host_wait_token: String,
    upload_id: String,
    consumed: bool,
    newly_consumed: bool,
}

#[derive(Debug, Serialize)]
struct UploadsListBody {
    schema: &'static str,
    host_wait_token: String,
    uploads: Vec<UploadSummary>,
    has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct UploadSummary {
    seq: u64,
    upload_id: String,
    h_redelivery: String,
    delivery_id: Option<String>,
    content_type: String,
    payload_sha256: String,
    size_bytes: usize,
    signed_timestamp_ms: u64,
    received_utc_ms: u64,
    retention_until_utc_ms: u64,
    consumed: bool,
}

/// Thread-safe `af-gateway` ingress service shared across the async reactor and callers.
#[derive(Clone)]
pub struct GatewayService {
    config: Arc<GatewayConfig>,
    clock: Arc<dyn ClockSource>,
    store: Arc<Mutex<GatewayStore>>,
    audit_log: Arc<Mutex<VecDeque<AuditEvent>>>,
}

impl GatewayService {
    /// Construct a validated `GatewayService`.
    pub fn new(
        config: GatewayConfig,
        clock: Arc<dyn ClockSource>,
        store: GatewayStore,
    ) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config: Arc::new(config),
            clock,
            store: Arc::new(Mutex::new(store)),
            audit_log: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// Maximum allowed request body bytes for the given HTTP route.
    pub fn body_limit_for_route(&self, method: &str, path: &str) -> usize {
        if method == "POST" && path.starts_with("/v1/uploads/") {
            self.config.max_upload_bytes
        } else if method == "POST" && path.starts_with("/v1/webhooks/") {
            self.config.max_webhook_bytes
        } else {
            self.config.max_webhook_bytes.min(64 * 1024)
        }
    }

    /// Register a `host_wait_token` with its computed `LANGUAGE-SPEC.md` retention horizon.
    ///
    /// Rejects any request whose `max_clock_width_ms` or `max_slew_ppm` is below the gateway's
    /// configured conservative bounds.
    pub fn register_wait_token(
        &self,
        host_wait_token: &str,
        horizon: RetentionHorizon,
    ) -> Result<u64> {
        validate_wait_token(host_wait_token)?;
        if horizon.max_clock_width_ms < self.config.max_clock_width_ms {
            return Err(GatewayError::BadRequest(format!(
                "horizon max_clock_width_ms ({}) must be >= gateway max_clock_width_ms ({})",
                horizon.max_clock_width_ms, self.config.max_clock_width_ms
            )));
        }
        if horizon.max_slew_ppm < self.config.max_slew_ppm {
            return Err(GatewayError::BadRequest(format!(
                "horizon max_slew_ppm ({}) must be >= gateway max_slew_ppm ({})",
                horizon.max_slew_ppm, self.config.max_slew_ppm
            )));
        }
        let retain_until = horizon.retain_until_utc_ms()?;
        let mut store = self.store.lock().expect("gateway store mutex");
        store.register_wait_token(
            host_wait_token,
            horizon.deadline_anchor_utc_hi_ms,
            retain_until,
            self.config.max_total_stored_bytes,
        )?;
        Ok(retain_until)
    }

    /// List buffered webhook callbacks for `host_wait_token`.
    pub fn list_buffered_callbacks(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
    ) -> Result<Vec<BufferedCallback>> {
        validate_wait_token(host_wait_token)?;
        let store = self.store.lock().expect("gateway store mutex");
        store.list_buffered_callbacks(host_wait_token, include_consumed)
    }

    /// List paginated metadata-only webhook callback summaries for `host_wait_token`.
    pub fn list_callback_summaries(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
        limit: usize,
        cursor: Option<PageCursor<'_>>,
    ) -> Result<SummaryPage<BufferedCallbackSummary>> {
        validate_wait_token(host_wait_token)?;
        if let Some(PageCursor::AfterId(id)) = cursor {
            validate_delivery_id(id)?;
        }
        let store = self.store.lock().expect("gateway store mutex");
        store.list_callback_summaries(host_wait_token, include_consumed, limit, cursor)
    }

    /// Mark a buffered callback as consumed.
    pub fn mark_callback_consumed(&self, callback_id: &str) -> Result<bool> {
        let mut store = self.store.lock().expect("gateway store mutex");
        store.mark_callback_consumed(callback_id)
    }

    /// List durable HTTP uploads stored for `host_wait_token`.
    pub fn list_uploads(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
    ) -> Result<Vec<StoredUpload>> {
        validate_wait_token(host_wait_token)?;
        let store = self.store.lock().expect("gateway store mutex");
        store.list_uploads(host_wait_token, include_consumed)
    }

    /// List paginated metadata-only HTTP upload summaries for `host_wait_token`.
    pub fn list_upload_summaries(
        &self,
        host_wait_token: &str,
        include_consumed: bool,
        limit: usize,
        cursor: Option<PageCursor<'_>>,
    ) -> Result<SummaryPage<StoredUploadSummary>> {
        validate_wait_token(host_wait_token)?;
        if let Some(PageCursor::AfterId(id)) = cursor {
            validate_delivery_id(id)?;
        }
        let store = self.store.lock().expect("gateway store mutex");
        store.list_upload_summaries(host_wait_token, include_consumed, limit, cursor)
    }

    /// Mark a stored upload as consumed.
    pub fn mark_upload_consumed(&self, upload_id: &str) -> Result<bool> {
        let mut store = self.store.lock().expect("gateway store mutex");
        store.mark_upload_consumed(upload_id)
    }

    /// Prune expired callbacks, uploads, and `H_redelivery` entries using conservative `utc_lo_ms`
    /// after verifying that the host clock is synchronized and within `max_clock_width_ms`.
    pub fn prune_expired(&self) -> Result<usize> {
        let interval = self.clock.utc_interval()?;
        let _ = ContiguousWindow::from_interval(
            interval,
            self.config.max_clock_width_ms,
            self.config.max_skew_ms,
        )?;
        let mut store = self.store.lock().expect("gateway store mutex");
        store.prune_expired(interval.lo_ms)
    }

    /// Return durable store side-effect counts.
    pub fn store_counts(&self) -> Result<StoreCounts> {
        let store = self.store.lock().expect("gateway store mutex");
        store.counts()
    }

    /// Return current durable byte usage across all records and unregistered-token records.
    pub fn storage_usage(&self) -> Result<StorageUsage> {
        let store = self.store.lock().expect("gateway store mutex");
        store.storage_usage()
    }

    /// Return a snapshot of recent redacted audit events.
    pub fn audit_events(&self) -> Vec<AuditEvent> {
        self.audit_log
            .lock()
            .expect("audit log mutex")
            .iter()
            .cloned()
            .collect()
    }

    /// Record an audit event for a transport-level rejection (e.g. `413` or `431`).
    pub fn record_transport_error(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        err: &GatewayError,
    ) {
        let (status, _) = err.http_status();
        self.push_audit(AuditEvent {
            method: redact_line(method),
            path: redact_line(path),
            host_wait_token: None,
            status,
            replayed: false,
            h_redelivery: None,
            headers: redact_headers(headers),
            detail: redact_line(&err.to_string()),
        });
    }

    /// Dispatch a parsed HTTP/1.1 request and produce a redacted HTTP response.
    pub fn handle_request(&self, req: &HttpRequest) -> HttpResponse {
        match self.dispatch(req) {
            Ok((response, audit)) => {
                self.push_audit(audit);
                response
            }
            Err(err) => {
                let response = HttpResponse::from_error(&err);
                self.push_audit(AuditEvent {
                    method: redact_line(&req.method),
                    path: redact_line(&req.path),
                    host_wait_token: extract_route_token(&req.path).map(redact_token),
                    status: response.status,
                    replayed: false,
                    h_redelivery: None,
                    headers: redact_headers(&req.headers),
                    detail: redact_line(&err.to_string()),
                });
                response
            }
        }
    }

    fn dispatch(&self, req: &HttpRequest) -> Result<(HttpResponse, AuditEvent)> {
        if req.path == "/healthz" {
            if req.method != "GET" {
                return Err(GatewayError::MethodNotAllowed);
            }
            return self.handle_healthz(req);
        }

        if let Some(token) = req.path.strip_prefix("/v1/webhooks/") {
            if req.method != "POST" {
                return Err(GatewayError::MethodNotAllowed);
            }
            return self.handle_ingress(IngressKind::Webhook, token, req);
        }

        if let Some(token) = req.path.strip_prefix("/v1/uploads/") {
            if req.method != "POST" {
                return Err(GatewayError::MethodNotAllowed);
            }
            return self.handle_ingress(IngressKind::Upload, token, req);
        }

        if let Some(rest) = req.path.strip_prefix("/v1/tokens/") {
            if let Some(token) = rest.strip_suffix("/horizon") {
                if req.method != "POST" {
                    return Err(GatewayError::MethodNotAllowed);
                }
                return self.handle_register_horizon(token, req);
            }
            if let Some(token) = rest.strip_suffix("/callbacks") {
                if req.method != "GET" {
                    return Err(GatewayError::MethodNotAllowed);
                }
                return self.handle_list_callbacks(token, req);
            }
            if let Some((token, tail)) = rest.split_once("/callbacks/") {
                if let Some(callback_id) = tail.strip_suffix("/consume") {
                    if req.method != "POST" {
                        return Err(GatewayError::MethodNotAllowed);
                    }
                    return self.handle_consume_callback(token, callback_id, req);
                }
                if !tail.is_empty() && !tail.contains('/') {
                    if req.method != "GET" {
                        return Err(GatewayError::MethodNotAllowed);
                    }
                    return self.handle_get_callback_payload(token, tail, req);
                }
            }
            if let Some(token) = rest.strip_suffix("/uploads") {
                if req.method != "GET" {
                    return Err(GatewayError::MethodNotAllowed);
                }
                return self.handle_list_uploads(token, req);
            }
            if let Some((token, tail)) = rest.split_once("/uploads/") {
                if let Some(upload_id) = tail.strip_suffix("/consume") {
                    if req.method != "POST" {
                        return Err(GatewayError::MethodNotAllowed);
                    }
                    return self.handle_consume_upload(token, upload_id, req);
                }
                if !tail.is_empty() && !tail.contains('/') {
                    if req.method != "GET" {
                        return Err(GatewayError::MethodNotAllowed);
                    }
                    return self.handle_get_upload_payload(token, tail, req);
                }
            }
        }

        Err(GatewayError::NotFound)
    }

    fn handle_healthz(&self, req: &HttpRequest) -> Result<(HttpResponse, AuditEvent)> {
        let interval = self.clock.utc_interval()?;
        let window = ContiguousWindow::from_interval(
            interval,
            self.config.max_clock_width_ms,
            self.config.max_skew_ms,
        )?;
        let body = serde_json::to_vec(&HealthBody {
            schema: "af-gateway/health@1",
            status: "ok",
            clock_width_ms: window.clock_width_ms,
            max_clock_width_ms: self.config.max_clock_width_ms,
        })
        .expect("HealthBody serialization is infallible");
        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: req.path.clone(),
            host_wait_token: None,
            status: 200,
            replayed: false,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "healthz ok".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_ingress(
        &self,
        kind: IngressKind,
        host_wait_token: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        let limit_bytes = match kind {
            IngressKind::Webhook => self.config.max_webhook_bytes,
            IngressKind::Upload => self.config.max_upload_bytes,
        };
        if req.body.len() > limit_bytes {
            return Err(GatewayError::PayloadTooLarge {
                limit_bytes,
                actual_bytes: req.body.len(),
            });
        }

        validate_wait_token(host_wait_token)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }

        let (interval, timestamp_ms, body_sha256, content_type) =
            self.authenticate_signed_request(req, delivery_id, &self.config.signing_secret)?;

        let h_redelivery = compute_h_redelivery(
            kind,
            host_wait_token,
            delivery_id,
            &content_type,
            &body_sha256,
        );
        let early_buffer_until_utc_ms = interval
            .hi_ms
            .saturating_add(self.config.default_early_buffer_ms)
            .saturating_add(self.config.max_clock_width_ms);
        // Retain redelivery evidence and its associated side effect at least through the latest
        // wall-clock instant at which this signed timestamp could still be accepted within W
        // (`signed_timestamp + max_skew_ms + max_clock_width_ms`).
        let signature_valid_until_utc_ms = timestamp_ms
            .saturating_add(self.config.max_skew_ms)
            .saturating_add(self.config.max_clock_width_ms);
        let default_retention_until_utc_ms =
            early_buffer_until_utc_ms.max(signature_valid_until_utc_ms);

        let record = IngressRecord {
            kind,
            host_wait_token,
            h_redelivery: &h_redelivery,
            delivery_id,
            content_type: &content_type,
            payload: &req.body,
            payload_sha256: &body_sha256,
            signed_timestamp_ms: timestamp_ms,
            received_utc_ms: interval.hi_ms,
            default_retention_until_utc_ms,
        };

        let (status, reason) = match kind {
            IngressKind::Webhook => (202, "Accepted"),
            IngressKind::Upload => (201, "Created"),
        };

        let capacity = StorageCapacity {
            max_total_stored_bytes: self.config.max_total_stored_bytes,
            max_unregistered_stored_bytes: self.config.max_unregistered_stored_bytes,
        };
        let outcome = {
            let mut store = self.store.lock().expect("gateway store mutex");
            store.commit_ingress(&record, capacity, |effective_retention_ms| {
                let ack = IngressAckBody {
                    schema: "af-gateway/ingress-ack@1",
                    kind: kind.as_str(),
                    host_wait_token,
                    h_redelivery: format!("sha256:{h_redelivery}"),
                    payload_sha256: format!("sha256:{body_sha256}"),
                    size_bytes: req.body.len(),
                    received_utc_ms: interval.hi_ms,
                    retention_until_utc_ms: effective_retention_ms,
                };
                let body =
                    serde_json::to_vec(&ack).expect("IngressAckBody serialization is infallible");
                StoredResponse {
                    status,
                    content_type: "application/json; charset=utf-8".to_string(),
                    body,
                }
            })?
        };

        let replayed = outcome.is_replayed();
        let stored = outcome.response();
        let resp = HttpResponse {
            status: stored.status,
            reason: status_reason(stored.status, reason),
            content_type: stored.content_type.clone(),
            body: stored.body.clone(),
        };
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: resp.status,
            replayed,
            h_redelivery: Some(format!("sha256:{h_redelivery}")),
            headers: redact_headers(&req.headers),
            detail: if replayed {
                format!("{} replayed via H_redelivery", kind.as_str())
            } else {
                format!("{} accepted", kind.as_str())
            },
        };
        Ok((resp, audit))
    }

    fn handle_list_callbacks(
        &self,
        host_wait_token: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;
        let (limit, cursor) = parse_pagination_query(req.query.as_deref())?;

        let page = {
            let store = self.store.lock().expect("gateway store mutex");
            store.list_callback_summaries(
                host_wait_token,
                false,
                limit,
                cursor.as_ref().map(OwnedPageCursor::as_cursor),
            )?
        };
        let summaries = page
            .items
            .into_iter()
            .map(|cb| CallbackSummary {
                seq: cb.seq,
                callback_id: cb.callback_id,
                h_redelivery: format!("sha256:{}", cb.h_redelivery),
                delivery_id: cb.delivery_id,
                content_type: cb.content_type,
                payload_sha256: format!("sha256:{}", cb.payload_sha256),
                size_bytes: cb.size_bytes,
                signed_timestamp_ms: cb.signed_timestamp_ms,
                received_utc_ms: cb.received_utc_ms,
                retention_until_utc_ms: cb.retention_until_utc_ms,
                consumed: cb.consumed,
            })
            .collect();
        let body = serde_json::to_vec(&CallbacksListBody {
            schema: "af-gateway/callbacks@1",
            host_wait_token: host_wait_token.to_string(),
            callbacks: summaries,
            has_more: page.has_more,
            next_after_seq: page.next_after_seq,
            next_after_id: page.next_after_id,
        })
        .expect("CallbacksListBody serialization is infallible");

        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: false,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "listed buffered callbacks".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_register_horizon(
        &self,
        host_wait_token: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;

        let horizon: RetentionHorizon = serde_json::from_slice(&req.body).map_err(|err| {
            GatewayError::BadRequest(format!("invalid retention horizon JSON: {err}"))
        })?;
        let retention_until_utc_ms = self.register_wait_token(host_wait_token, horizon)?;

        let body = serde_json::to_vec(&HorizonAckBody {
            schema: "af-gateway/horizon@1",
            host_wait_token: host_wait_token.to_string(),
            deadline_anchor_utc_hi_ms: horizon.deadline_anchor_utc_hi_ms,
            retention_until_utc_ms,
        })
        .expect("HorizonAckBody serialization is infallible");

        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: false,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "registered wait token retention horizon".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_get_callback_payload(
        &self,
        host_wait_token: &str,
        callback_id: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        validate_delivery_id(callback_id)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;

        let callback = {
            let store = self.store.lock().expect("gateway store mutex");
            store.get_buffered_callback(host_wait_token, callback_id)?
        };
        let Some(cb) = callback else {
            return Err(GatewayError::NotFound);
        };

        let resp = HttpResponse {
            status: 200,
            reason: "OK",
            content_type: cb.content_type,
            body: cb.payload,
        };
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: false,
            h_redelivery: Some(format!("sha256:{}", cb.h_redelivery)),
            headers: redact_headers(&req.headers),
            detail: "delivered buffered callback payload".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_consume_callback(
        &self,
        host_wait_token: &str,
        callback_id: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        validate_delivery_id(callback_id)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;

        let consumed_state = {
            let mut store = self.store.lock().expect("gateway store mutex");
            store.mark_token_callback_consumed(host_wait_token, callback_id)?
        };
        let Some(newly_consumed) = consumed_state else {
            return Err(GatewayError::NotFound);
        };

        let body = serde_json::to_vec(&CallbackConsumeBody {
            schema: "af-gateway/callback-consume@1",
            host_wait_token: host_wait_token.to_string(),
            callback_id: callback_id.to_string(),
            consumed: true,
            newly_consumed,
        })
        .expect("CallbackConsumeBody serialization is infallible");

        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: !newly_consumed,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "marked buffered callback consumed".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_list_uploads(
        &self,
        host_wait_token: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;
        let (limit, cursor) = parse_pagination_query(req.query.as_deref())?;

        let page = {
            let store = self.store.lock().expect("gateway store mutex");
            store.list_upload_summaries(
                host_wait_token,
                false,
                limit,
                cursor.as_ref().map(OwnedPageCursor::as_cursor),
            )?
        };
        let summaries = page
            .items
            .into_iter()
            .map(|up| UploadSummary {
                seq: up.seq,
                upload_id: up.upload_id,
                h_redelivery: format!("sha256:{}", up.h_redelivery),
                delivery_id: up.delivery_id,
                content_type: up.content_type,
                payload_sha256: format!("sha256:{}", up.payload_sha256),
                size_bytes: up.size_bytes,
                signed_timestamp_ms: up.signed_timestamp_ms,
                received_utc_ms: up.received_utc_ms,
                retention_until_utc_ms: up.retention_until_utc_ms,
                consumed: up.consumed,
            })
            .collect();
        let body = serde_json::to_vec(&UploadsListBody {
            schema: "af-gateway/uploads@1",
            host_wait_token: host_wait_token.to_string(),
            uploads: summaries,
            has_more: page.has_more,
            next_after_seq: page.next_after_seq,
            next_after_id: page.next_after_id,
        })
        .expect("UploadsListBody serialization is infallible");

        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: false,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "listed durable uploads".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_get_upload_payload(
        &self,
        host_wait_token: &str,
        upload_id: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        validate_delivery_id(upload_id)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;

        let upload = {
            let store = self.store.lock().expect("gateway store mutex");
            store.get_upload(host_wait_token, upload_id)?
        };
        let Some(up) = upload else {
            return Err(GatewayError::NotFound);
        };

        let resp = HttpResponse {
            status: 200,
            reason: "OK",
            content_type: up.content_type,
            body: up.payload,
        };
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: false,
            h_redelivery: Some(format!("sha256:{}", up.h_redelivery)),
            headers: redact_headers(&req.headers),
            detail: "delivered durable upload payload".to_string(),
        };
        Ok((resp, audit))
    }

    fn handle_consume_upload(
        &self,
        host_wait_token: &str,
        upload_id: &str,
        req: &HttpRequest,
    ) -> Result<(HttpResponse, AuditEvent)> {
        validate_wait_token(host_wait_token)?;
        validate_delivery_id(upload_id)?;
        let delivery_id = req.header(HEADER_DELIVERY_ID);
        if let Some(id) = delivery_id {
            validate_delivery_id(id)?;
        }
        let _ = self.authenticate_signed_request(req, delivery_id, &self.config.runtime_secret)?;

        let consumed_state = {
            let mut store = self.store.lock().expect("gateway store mutex");
            store.mark_token_upload_consumed(host_wait_token, upload_id)?
        };
        let Some(newly_consumed) = consumed_state else {
            return Err(GatewayError::NotFound);
        };

        let body = serde_json::to_vec(&UploadConsumeBody {
            schema: "af-gateway/upload-consume@1",
            host_wait_token: host_wait_token.to_string(),
            upload_id: upload_id.to_string(),
            consumed: true,
            newly_consumed,
        })
        .expect("UploadConsumeBody serialization is infallible");

        let resp = HttpResponse::json(200, "OK", body);
        let audit = AuditEvent {
            method: req.method.clone(),
            path: redact_line(&req.path),
            host_wait_token: Some(redact_token(host_wait_token)),
            status: 200,
            replayed: !newly_consumed,
            h_redelivery: None,
            headers: redact_headers(&req.headers),
            detail: "marked durable upload consumed".to_string(),
        };
        Ok((resp, audit))
    }

    fn authenticate_signed_request(
        &self,
        req: &HttpRequest,
        delivery_id: Option<&str>,
        secret: &str,
    ) -> Result<(crate::clock::UtcInterval, u64, String, String)> {
        let interval = self.clock.utc_interval()?;
        let window = ContiguousWindow::from_interval(
            interval,
            self.config.max_clock_width_ms,
            self.config.max_skew_ms,
        )?;

        let raw_ts = req.header(HEADER_TIMESTAMP_MS).ok_or_else(|| {
            GatewayError::Unauthorized(format!("missing {HEADER_TIMESTAMP_MS} header"))
        })?;
        let timestamp_ms = raw_ts.parse::<u64>().map_err(|_| {
            GatewayError::Unauthorized(format!("invalid {HEADER_TIMESTAMP_MS} header"))
        })?;
        window.validate_timestamp(timestamp_ms)?;

        let content_type = extract_canonical_content_type(req)?;

        let signature = req.header(HEADER_SIGNATURE).ok_or_else(|| {
            GatewayError::Unauthorized(format!("missing {HEADER_SIGNATURE} header"))
        })?;
        let body_sha256 = sha256_hex(&req.body);
        let request_target = req.request_target();
        verify_signature(
            secret,
            &req.method,
            &request_target,
            timestamp_ms,
            delivery_id,
            Some(&content_type),
            &body_sha256,
            signature,
        )?;

        Ok((interval, timestamp_ms, body_sha256, content_type))
    }

    fn push_audit(&self, event: AuditEvent) {
        let mut log = self.audit_log.lock().expect("audit log mutex");
        if log.len() >= MAX_RETAINED_AUDIT_EVENTS {
            log.pop_front();
        }
        log.push_back(event);
    }
}

fn extract_route_token(path: &str) -> Option<&str> {
    if let Some(tok) = path.strip_prefix("/v1/webhooks/") {
        return Some(tok);
    }
    if let Some(tok) = path.strip_prefix("/v1/uploads/") {
        return Some(tok);
    }
    if let Some(rest) = path.strip_prefix("/v1/tokens/")
        && let Some((tok, _)) = rest.split_once('/')
        && !tok.is_empty()
    {
        return Some(tok);
    }
    None
}

fn extract_canonical_content_type(req: &HttpRequest) -> Result<String> {
    let mut canonical: Option<String> = None;
    for raw in req.headers_named("content-type") {
        let next = canonicalize_content_type(Some(raw))?;
        if let Some(prev) = &canonical
            && prev != &next
        {
            return Err(GatewayError::BadRequest(
                "conflicting Content-Type headers".to_string(),
            ));
        }
        canonical = Some(next);
    }
    match canonical {
        Some(ct) => Ok(ct),
        None => canonicalize_content_type(None),
    }
}

enum OwnedPageCursor {
    AfterSeq(u64),
    AfterId(String),
}

impl OwnedPageCursor {
    fn as_cursor(&self) -> PageCursor<'_> {
        match self {
            Self::AfterSeq(seq) => PageCursor::AfterSeq(*seq),
            Self::AfterId(id) => PageCursor::AfterId(id.as_str()),
        }
    }
}

fn parse_pagination_query(query: Option<&str>) -> Result<(usize, Option<OwnedPageCursor>)> {
    let mut limit: Option<usize> = None;
    let mut after_seq: Option<u64> = None;
    let mut after_id: Option<String> = None;
    let Some(raw) = query else {
        return Ok((DEFAULT_PAGE_LIMIT, None));
    };
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = pair.split_once('=') else {
            return Err(GatewayError::BadRequest(format!(
                "malformed query parameter: {pair}"
            )));
        };
        match key {
            "limit" => {
                if limit.is_some() {
                    return Err(GatewayError::BadRequest(
                        "duplicate limit query parameter".to_string(),
                    ));
                }
                let parsed = value.parse::<usize>().map_err(|_| {
                    GatewayError::BadRequest("invalid limit query parameter".to_string())
                })?;
                if parsed == 0 {
                    return Err(GatewayError::BadRequest(
                        "limit query parameter must be at least 1".to_string(),
                    ));
                }
                limit = Some(parsed.min(MAX_PAGE_LIMIT));
            }
            "after_seq" => {
                if after_seq.is_some() {
                    return Err(GatewayError::BadRequest(
                        "duplicate after_seq query parameter".to_string(),
                    ));
                }
                let parsed = value.parse::<u64>().map_err(|_| {
                    GatewayError::BadRequest("invalid after_seq query parameter".to_string())
                })?;
                after_seq = Some(parsed);
            }
            "after_id" => {
                if after_id.is_some() {
                    return Err(GatewayError::BadRequest(
                        "duplicate after_id query parameter".to_string(),
                    ));
                }
                validate_delivery_id(value)?;
                after_id = Some(value.to_string());
            }
            other => {
                return Err(GatewayError::BadRequest(format!(
                    "unsupported query parameter: {other}"
                )));
            }
        }
    }
    let cursor = match (after_seq, after_id) {
        (Some(_), Some(_)) => {
            return Err(GatewayError::BadRequest(
                "after_seq and after_id query parameters are mutually exclusive".to_string(),
            ));
        }
        (Some(seq), None) => Some(OwnedPageCursor::AfterSeq(seq)),
        (None, Some(id)) => Some(OwnedPageCursor::AfterId(id)),
        (None, None) => None,
    };
    Ok((limit.unwrap_or(DEFAULT_PAGE_LIMIT), cursor))
}

fn status_reason(status: u16, default_reason: &'static str) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => default_reason,
    }
}
