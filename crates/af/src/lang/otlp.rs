//! Synchronous OTLP Span Links exporter for AFL runs.
//!
//! Lives strictly inside `crates/af` (the composition boundary) so `crates/afl-*` and
//! `crates/af-connector` retain zero direct or transitive dependency on `af-telemetry`.
//!
//! Correlates AFL runs, steps, barriers, decisions, and recursive subruns using deterministic
//! W3C TraceContext trace/span IDs derived via `af_telemetry::trace`.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use afl_engine::storage::{
    BarrierRecord, CheckpointRecord, DecisionDisposition, DecisionRecord, RunSnapshot, SubrunNode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCOPE_NAME: &str = "af.lang.otlp";
const SCOPE_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_HTTP_TIMEOUT_MS: u64 = 2_000;

/// Kind discriminator for deterministic AFL span ID derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanKindTag {
    Run,
    Step,
    Barrier,
    Decision,
    Subrun,
}

impl SpanKindTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Step => "step",
            Self::Barrier => "barrier",
            Self::Decision => "decision",
            Self::Subrun => "subrun",
        }
    }
}

/// Deterministic 32-hex-char W3C `traceId` derived from `(store_id, run_id)` via `af-telemetry`.
pub(crate) fn run_trace_id(store_id: &str, run_id: &str) -> String {
    af_telemetry::trace::trace_id(store_id, run_id)
}

/// Deterministic 16-hex-char W3C `spanId` derived from `(store_id, run_id, kind, key)`.
pub(crate) fn entity_span_id(store_id: &str, run_id: &str, kind: SpanKindTag, key: &str) -> String {
    let preimage = format!(
        "afl/otlp-span@1:{store_id}:{run_id}:{}:{key}",
        kind.as_str()
    );
    let digest = Sha256::digest(preimage.as_bytes());
    af_telemetry::trace::hex(&digest[..8])
}

/// OTLP key-value attribute in OTLP/HTTP JSON encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OtlpAttribute {
    pub(crate) key: String,
    pub(crate) value: OtlpAnyValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OtlpAnyValue {
    StringValue(String),
    IntValue(String),
}

impl OtlpAttribute {
    fn str(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::StringValue(value.into()),
        }
    }

    fn int(key: impl Into<String>, value: i64) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::IntValue(value.to_string()),
        }
    }
}

/// OTLP Span Link correlating two spans (possibly across traces, e.g. parent run <-> subrun).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpSpanLink {
    pub(crate) trace_id: String,
    pub(crate) span_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attributes: Vec<OtlpAttribute>,
}

/// OTLP Span in OTLP/HTTP JSON v1 format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpSpan {
    pub(crate) trace_id: String,
    pub(crate) span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_span_id: Option<String>,
    pub(crate) name: String,
    pub(crate) kind: u8,
    pub(crate) start_time_unix_nano: String,
    pub(crate) end_time_unix_nano: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attributes: Vec<OtlpAttribute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) links: Vec<OtlpSpanLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpScope {
    pub(crate) name: String,
    pub(crate) version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpScopeSpans {
    pub(crate) scope: OtlpScope,
    pub(crate) spans: Vec<OtlpSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpResource {
    pub(crate) attributes: Vec<OtlpAttribute>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OtlpResourceSpans {
    pub(crate) resource: OtlpResource,
    pub(crate) scope_spans: Vec<OtlpScopeSpans>,
}

/// Top-level OTLP/HTTP JSON `ExportTraceServiceRequest` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExportTraceServiceRequest {
    pub(crate) resource_spans: Vec<OtlpResourceSpans>,
}

impl ExportTraceServiceRequest {
    pub(crate) fn spans(&self) -> &[OtlpSpan] {
        self.resource_spans
            .first()
            .and_then(|rs| rs.scope_spans.first())
            .map(|ss| ss.spans.as_slice())
            .unwrap_or(&[])
    }
}

/// Builds a deterministic OTLP trace export payload with Span Links correlating the run, its
/// steps/checkpoints, barriers, decisions, and recursive subruns.
pub(crate) fn build_otlp_payload(
    store_id: &str,
    snapshot: &RunSnapshot,
) -> ExportTraceServiceRequest {
    let run_trace = run_trace_id(store_id, &snapshot.run_id);
    let run_span = entity_span_id(
        store_id,
        &snapshot.run_id,
        SpanKindTag::Run,
        &snapshot.run_id,
    );

    let mut spans = Vec::new();
    let mut run_links = Vec::new();

    // Link root run span to direct child subruns.
    for child in &snapshot.subruns {
        let child_trace = run_trace_id(store_id, &child.run_id);
        let child_span =
            entity_span_id(store_id, &child.run_id, SpanKindTag::Subrun, &child.run_id);
        run_links.push(OtlpSpanLink {
            trace_id: child_trace,
            span_id: child_span,
            attributes: vec![
                OtlpAttribute::str("afl.link.relation", "parent_to_subrun"),
                OtlpAttribute::str("afl.subrun.id", &child.run_id),
                OtlpAttribute::int("afl.subrun.depth", i64::from(child.depth)),
            ],
        });
    }

    spans.push(OtlpSpan {
        trace_id: run_trace.clone(),
        span_id: run_span.clone(),
        parent_span_id: None,
        name: "afl.run".to_string(),
        kind: 1, // SPAN_KIND_INTERNAL
        start_time_unix_nano: "0".to_string(),
        end_time_unix_nano: "0".to_string(),
        attributes: vec![
            OtlpAttribute::str("af.store_id", store_id),
            OtlpAttribute::str("afl.run.id", &snapshot.run_id),
            OtlpAttribute::str("afl.pin.digest", &snapshot.pin_digest),
            OtlpAttribute::int("afl.checkpoints.count", snapshot.checkpoints.len() as i64),
            OtlpAttribute::int("afl.decisions.count", snapshot.decisions.len() as i64),
            OtlpAttribute::int("afl.barriers.count", snapshot.barriers.len() as i64),
            OtlpAttribute::int("afl.subruns.count", snapshot.subruns.len() as i64),
        ],
        links: run_links,
    });

    for cp in &snapshot.checkpoints {
        spans.push(build_step_span(
            store_id,
            &snapshot.run_id,
            &run_trace,
            &run_span,
            cp,
        ));
    }

    for barrier in &snapshot.barriers {
        spans.push(build_barrier_span(
            store_id,
            &snapshot.run_id,
            &run_trace,
            &run_span,
            barrier,
        ));
    }

    for decision in &snapshot.decisions {
        spans.push(build_decision_span(
            store_id,
            &snapshot.run_id,
            &run_trace,
            &run_span,
            decision,
        ));
    }

    for child in &snapshot.subruns {
        append_subrun_spans(
            store_id,
            &snapshot.run_id,
            &run_trace,
            &run_span,
            child,
            &mut spans,
        );
    }

    ExportTraceServiceRequest {
        resource_spans: vec![OtlpResourceSpans {
            resource: OtlpResource {
                attributes: vec![
                    OtlpAttribute::str("service.name", "af"),
                    OtlpAttribute::str("af.store_id", store_id),
                ],
            },
            scope_spans: vec![OtlpScopeSpans {
                scope: OtlpScope {
                    name: SCOPE_NAME.to_string(),
                    version: SCOPE_VERSION.to_string(),
                },
                spans,
            }],
        }],
    }
}

fn build_step_span(
    store_id: &str,
    run_id: &str,
    run_trace: &str,
    run_span: &str,
    cp: &CheckpointRecord,
) -> OtlpSpan {
    let frame = cp.frame.as_str();
    let span_id = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);
    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.step".to_string(),
        kind: 1,
        start_time_unix_nano: "0".to_string(),
        end_time_unix_nano: "0".to_string(),
        attributes: vec![
            OtlpAttribute::str("afl.run.id", run_id),
            OtlpAttribute::str("afl.frame_key", frame),
            OtlpAttribute::int("afl.checkpoint.bytes", cp.bytes.len() as i64),
        ],
        links: vec![OtlpSpanLink {
            trace_id: run_trace.to_string(),
            span_id: run_span.to_string(),
            attributes: vec![OtlpAttribute::str("afl.link.relation", "step_to_run")],
        }],
    }
}

fn build_barrier_span(
    store_id: &str,
    run_id: &str,
    run_trace: &str,
    run_span: &str,
    barrier: &BarrierRecord,
) -> OtlpSpan {
    let key = format!(
        "{}:{}:{}",
        barrier.name,
        barrier.epoch,
        barrier.frame.as_deref().unwrap_or("")
    );
    let span_id = entity_span_id(store_id, run_id, SpanKindTag::Barrier, &key);
    let mut links = vec![OtlpSpanLink {
        trace_id: run_trace.to_string(),
        span_id: run_span.to_string(),
        attributes: vec![OtlpAttribute::str("afl.link.relation", "barrier_to_run")],
    }];
    if let Some(frame) = &barrier.frame {
        let step_span = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);
        links.push(OtlpSpanLink {
            trace_id: run_trace.to_string(),
            span_id: step_span,
            attributes: vec![
                OtlpAttribute::str("afl.link.relation", "barrier_to_step"),
                OtlpAttribute::str("afl.frame_key", frame),
            ],
        });
    }
    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.barrier".to_string(),
        kind: 1,
        start_time_unix_nano: "0".to_string(),
        end_time_unix_nano: "0".to_string(),
        attributes: vec![
            OtlpAttribute::str("afl.run.id", run_id),
            OtlpAttribute::str("afl.barrier.name", &barrier.name),
            OtlpAttribute::int("afl.barrier.epoch", barrier.epoch),
        ],
        links,
    }
}

fn build_decision_span(
    store_id: &str,
    run_id: &str,
    run_trace: &str,
    run_span: &str,
    decision: &DecisionRecord,
) -> OtlpSpan {
    let frame = decision.frame.as_str();
    let key = format!("{frame}:{}:{}", decision.step_id, decision.nonce);
    let span_id = entity_span_id(store_id, run_id, SpanKindTag::Decision, &key);
    let step_span = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);

    let (status_label, receipt_id) = match &decision.status {
        DecisionDisposition::Pending => ("pending", None),
        DecisionDisposition::Revoked => ("revoked", None),
        DecisionDisposition::Denied => ("denied", None),
        DecisionDisposition::Consumed { receipt_id, .. } => ("consumed", Some(receipt_id.as_str())),
    };

    let mut attributes = vec![
        OtlpAttribute::str("afl.run.id", run_id),
        OtlpAttribute::str("afl.frame_key", frame),
        OtlpAttribute::str("afl.decision.step_id", &decision.step_id),
        OtlpAttribute::str("afl.decision.status", status_label),
        OtlpAttribute::str("afl.decision.op_id", &decision.op_id),
    ];
    if let Some(receipt) = receipt_id {
        attributes.push(OtlpAttribute::str("afl.decision.receipt_id", receipt));
    }

    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.decision".to_string(),
        kind: 1,
        start_time_unix_nano: "0".to_string(),
        end_time_unix_nano: "0".to_string(),
        attributes,
        links: vec![
            OtlpSpanLink {
                trace_id: run_trace.to_string(),
                span_id: run_span.to_string(),
                attributes: vec![OtlpAttribute::str("afl.link.relation", "decision_to_run")],
            },
            OtlpSpanLink {
                trace_id: run_trace.to_string(),
                span_id: step_span,
                attributes: vec![
                    OtlpAttribute::str("afl.link.relation", "decision_to_step"),
                    OtlpAttribute::str("afl.frame_key", frame),
                ],
            },
        ],
    }
}

fn append_subrun_spans(
    store_id: &str,
    parent_run_id: &str,
    parent_trace: &str,
    parent_run_span: &str,
    node: &SubrunNode,
    out: &mut Vec<OtlpSpan>,
) {
    let child_trace = run_trace_id(store_id, &node.run_id);
    let child_span = entity_span_id(store_id, &node.run_id, SpanKindTag::Subrun, &node.run_id);

    let parent_anchor_span = node
        .parent_frame
        .as_deref()
        .map(|frame| entity_span_id(store_id, parent_run_id, SpanKindTag::Step, frame))
        .unwrap_or_else(|| parent_run_span.to_string());

    let mut links = vec![OtlpSpanLink {
        trace_id: parent_trace.to_string(),
        span_id: parent_anchor_span,
        attributes: vec![
            OtlpAttribute::str("afl.link.relation", "subrun_to_parent"),
            OtlpAttribute::str("afl.parent_run.id", parent_run_id),
        ],
    }];

    for grandchild in &node.children {
        let grand_trace = run_trace_id(store_id, &grandchild.run_id);
        let grand_span = entity_span_id(
            store_id,
            &grandchild.run_id,
            SpanKindTag::Subrun,
            &grandchild.run_id,
        );
        links.push(OtlpSpanLink {
            trace_id: grand_trace,
            span_id: grand_span,
            attributes: vec![
                OtlpAttribute::str("afl.link.relation", "parent_to_subrun"),
                OtlpAttribute::str("afl.subrun.id", &grandchild.run_id),
                OtlpAttribute::int("afl.subrun.depth", i64::from(grandchild.depth)),
            ],
        });
    }

    let mut attributes = vec![
        OtlpAttribute::str("afl.run.id", &node.run_id),
        OtlpAttribute::str("afl.parent_run.id", parent_run_id),
        OtlpAttribute::int("afl.subrun.depth", i64::from(node.depth)),
        OtlpAttribute::int("afl.checkpoints.count", node.checkpoint_count as i64),
        OtlpAttribute::int("afl.decisions.pending", node.pending_decisions as i64),
    ];
    if let Some(pin) = &node.pin_digest {
        attributes.push(OtlpAttribute::str("afl.pin.digest", pin));
    }
    if let Some(frame) = &node.parent_frame {
        attributes.push(OtlpAttribute::str("afl.parent_frame", frame));
    }

    out.push(OtlpSpan {
        trace_id: child_trace.clone(),
        span_id: child_span.clone(),
        parent_span_id: None,
        name: "afl.subrun".to_string(),
        kind: 1,
        start_time_unix_nano: "0".to_string(),
        end_time_unix_nano: "0".to_string(),
        attributes,
        links,
    });

    for grandchild in &node.children {
        append_subrun_spans(
            store_id,
            &node.run_id,
            &child_trace,
            &child_span,
            grandchild,
            out,
        );
    }
}

/// Sink configuration for synchronous OTLP Span Links export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OtlpSink {
    Disabled,
    File(PathBuf),
    Http { endpoint: String, timeout_ms: u64 },
}

/// Configuration for synchronous OTLP export. Defaults to disabled (strict no-op).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtlpExportConfig {
    pub(crate) sink: OtlpSink,
}

impl OtlpExportConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            sink: OtlpSink::Disabled,
        }
    }

    pub(crate) fn file(path: PathBuf) -> Self {
        Self {
            sink: OtlpSink::File(path),
        }
    }

    pub(crate) fn http(endpoint: impl Into<String>, timeout_ms: u64) -> Self {
        Self {
            sink: OtlpSink::Http {
                endpoint: endpoint.into(),
                timeout_ms,
            },
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        !matches!(self.sink, OtlpSink::Disabled)
    }

    /// Reads optional OTLP export configuration from environment variables.
    ///
    /// - `AF_AFL_OTLP_FILE`: append one OTLP/HTTP JSON payload line to this file.
    /// - `AF_AFL_OTLP_ENDPOINT`: synchronous `http://host:port/v1/traces` collector URL.
    ///
    /// When neither is set (or empty), returns `disabled()` (strict no-op).
    pub(crate) fn from_env() -> Self {
        if let Ok(path) = std::env::var("AF_AFL_OTLP_FILE")
            && !path.trim().is_empty()
        {
            return Self::file(PathBuf::from(path));
        }
        if let Ok(endpoint) = std::env::var("AF_AFL_OTLP_ENDPOINT")
            && !endpoint.trim().is_empty()
        {
            return Self::http(endpoint.trim(), DEFAULT_HTTP_TIMEOUT_MS);
        }
        Self::disabled()
    }
}

/// Outcome of a synchronous OTLP export attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExportOutcome {
    Disabled,
    Exported {
        span_count: usize,
        link_count: usize,
    },
}

/// Fail-closed error returned when OTLP export is enabled but misconfigured or unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OtlpError {
    InvalidConfig(String),
    Io(String),
    HttpStatus(u16),
}

impl std::fmt::Display for OtlpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid OTLP export configuration: {msg}"),
            Self::Io(msg) => write!(f, "OTLP export I/O error: {msg}"),
            Self::HttpStatus(code) => write!(f, "OTLP collector rejected batch with HTTP {code}"),
        }
    }
}

/// Exports a run snapshot synchronously according to `config`.
///
/// When `config` is disabled, performs zero I/O and returns `Ok(ExportOutcome::Disabled)`.
/// When enabled with invalid configuration or unreachable sink, fails closed with `Err(OtlpError)`.
pub(crate) fn export_run_snapshot(
    config: &OtlpExportConfig,
    store_id: &str,
    snapshot: &RunSnapshot,
) -> Result<ExportOutcome, OtlpError> {
    if !config.is_enabled() {
        return Ok(ExportOutcome::Disabled);
    }

    let payload = build_otlp_payload(store_id, snapshot);
    let span_count = payload.spans().len();
    let link_count: usize = payload.spans().iter().map(|s| s.links.len()).sum();
    let body = serde_json::to_vec(&payload)
        .map_err(|error| OtlpError::Io(format!("serialize OTLP JSON: {error}")))?;

    match &config.sink {
        OtlpSink::Disabled => Ok(ExportOutcome::Disabled),
        OtlpSink::File(path) => {
            if path.as_os_str().is_empty() {
                return Err(OtlpError::InvalidConfig("empty OTLP file path".to_string()));
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|error| OtlpError::Io(format!("open {}: {error}", path.display())))?;
            file.write_all(&body)
                .and_then(|()| file.write_all(b"\n"))
                .and_then(|()| file.flush())
                .map_err(|error| OtlpError::Io(format!("write {}: {error}", path.display())))?;
            Ok(ExportOutcome::Exported {
                span_count,
                link_count,
            })
        }
        OtlpSink::Http {
            endpoint,
            timeout_ms,
        } => {
            post_otlp_http(endpoint, *timeout_ms, &body)?;
            Ok(ExportOutcome::Exported {
                span_count,
                link_count,
            })
        }
    }
}

/// Best-effort hook for CLI commands: exports when env-configured and reports telemetry-only
/// problems to stderr without affecting command exit codes (ADR-0153 clause 7).
pub(crate) fn maybe_export_from_env(store_path: &Path, snapshot: &RunSnapshot) {
    let config = OtlpExportConfig::from_env();
    if !config.is_enabled() {
        return;
    }
    let store_id = match af_telemetry::trace::store_id(store_path) {
        Ok(id) => id,
        Err(error) => {
            eprintln!("af: AFL OTLP export skipped (store_id): {error}");
            return;
        }
    };
    match export_run_snapshot(&config, &store_id, snapshot) {
        Ok(ExportOutcome::Disabled) => {}
        Ok(ExportOutcome::Exported {
            span_count,
            link_count,
        }) => {
            tracing::debug!(
                run_id = %snapshot.run_id,
                span_count,
                link_count,
                "exported AFL OTLP span links"
            );
        }
        Err(error) => {
            eprintln!("af: AFL OTLP export problem (command unaffected): {error}");
        }
    }
}

fn parse_http_endpoint(endpoint: &str) -> Result<(String, u16, String), OtlpError> {
    let rest = endpoint.strip_prefix("http://").ok_or_else(|| {
        OtlpError::InvalidConfig(
            "only plain http:// OTLP/HTTP endpoints are supported by the sync exporter".to_string(),
        )
    })?;
    if rest.is_empty() || rest.contains('\r') || rest.contains('\n') || rest.contains(' ') {
        return Err(OtlpError::InvalidConfig(
            "malformed HTTP endpoint".to_string(),
        ));
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/v1/traces".to_string()),
    };
    if authority.is_empty() {
        return Err(OtlpError::InvalidConfig(
            "missing host in endpoint".to_string(),
        ));
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let port: u16 = p
            .parse()
            .map_err(|_| OtlpError::InvalidConfig(format!("invalid port `{p}`")))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(OtlpError::InvalidConfig(
            "empty host in endpoint".to_string(),
        ));
    }
    Ok((host, port, path))
}

fn post_otlp_http(endpoint: &str, timeout_ms: u64, body: &[u8]) -> Result<(), OtlpError> {
    let (host, port, path) = parse_http_endpoint(endpoint)?;
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|error| OtlpError::Io(format!("resolve {host}:{port}: {error}")))?
        .next()
        .ok_or_else(|| OtlpError::Io(format!("no address resolved for {host}:{port}")))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| OtlpError::Io(format!("connect {addr}: {error}")))?;
    stream
        .set_write_timeout(Some(timeout))
        .and_then(|()| stream.set_read_timeout(Some(timeout)))
        .map_err(|error| OtlpError::Io(format!("configure socket timeout: {error}")))?;

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|error| OtlpError::Io(format!("send OTLP request: {error}")))?;

    let mut response = Vec::new();
    stream
        .take(4096)
        .read_to_end(&mut response)
        .map_err(|error| OtlpError::Io(format!("read OTLP response: {error}")))?;

    let status_line = std::str::from_utf8(&response)
        .ok()
        .and_then(|s| s.lines().next())
        .ok_or_else(|| OtlpError::Io("empty or non-UTF8 HTTP response".to_string()))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| OtlpError::Io(format!("malformed HTTP status line: {status_line}")))?;
    if !(200..300).contains(&status_code) {
        return Err(OtlpError::HttpStatus(status_code));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use afl_engine::storage::{
        BarrierRecord, CheckpointRecord, DecisionDisposition, DecisionRecord, FrameKey, SubrunNode,
    };

    fn sample_snapshot() -> RunSnapshot {
        RunSnapshot {
            run_id: "run-parent-001".to_string(),
            pin_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                .to_string(),
            header_bytes: b"{}".to_vec(),
            checkpoints: vec![
                CheckpointRecord {
                    frame: FrameKey::new("fk1:workflow/fetch").unwrap(),
                    bytes: br#"{"ok":true}"#.to_vec(),
                },
                CheckpointRecord {
                    frame: FrameKey::new("fk1:workflow/spawn_child").unwrap(),
                    bytes: br#"{"child_run_id":"run-child-002"}"#.to_vec(),
                },
            ],
            effects: Vec::new(),
            decisions: vec![DecisionRecord {
                frame: FrameKey::new("fk1:workflow/fetch").unwrap(),
                step_id: "approve_pr".to_string(),
                nonce: "nonce-abc".to_string(),
                expires_at_ms: 1_900_000_000_000,
                consuming_choice: "approve".to_string(),
                op_id: "@af/git@1.open_pr".to_string(),
                status: DecisionDisposition::Pending,
            }],
            memory: Vec::new(),
            barriers: vec![BarrierRecord {
                name: "review_join".to_string(),
                epoch: 2,
                frame: Some("fk1:workflow/fetch".to_string()),
            }],
            grants: Vec::new(),
            monitors: Vec::new(),
            subruns: vec![SubrunNode {
                run_id: "run-child-002".to_string(),
                parent_frame: Some("fk1:workflow/spawn_child".to_string()),
                pin_digest: Some(
                    "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                        .to_string(),
                ),
                depth: 1,
                checkpoint_count: 3,
                pending_decisions: 1,
                children: Vec::new(),
            }],
        }
    }

    #[test]
    fn deterministic_trace_and_span_id_derivation() {
        let store_id = "a".repeat(64);
        let trace_a = run_trace_id(&store_id, "run-1");
        let trace_b = run_trace_id(&store_id, "run-1");
        let trace_other = run_trace_id(&store_id, "run-2");

        assert_eq!(trace_a, trace_b);
        assert_eq!(trace_a.len(), 32);
        assert!(trace_a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(trace_a, trace_other);

        let span_run = entity_span_id(&store_id, "run-1", SpanKindTag::Run, "run-1");
        let span_step_a = entity_span_id(&store_id, "run-1", SpanKindTag::Step, "fk1:s1");
        let span_step_b = entity_span_id(&store_id, "run-1", SpanKindTag::Step, "fk1:s1");
        let span_barrier = entity_span_id(&store_id, "run-1", SpanKindTag::Barrier, "fk1:s1");

        assert_eq!(span_step_a, span_step_b);
        assert_eq!(span_step_a.len(), 16);
        assert_ne!(span_run, span_step_a);
        assert_ne!(span_step_a, span_barrier);
    }

    #[test]
    fn parent_child_span_link_correlation_across_steps_barriers_decisions_and_subruns() {
        let store_id = "b".repeat(64);
        let snap = sample_snapshot();
        let payload_1 = build_otlp_payload(&store_id, &snap);
        let payload_2 = build_otlp_payload(&store_id, &snap);
        assert_eq!(payload_1, payload_2, "OTLP payload must be deterministic");

        let spans = payload_1.spans();
        let parent_trace = run_trace_id(&store_id, "run-parent-001");
        let child_trace = run_trace_id(&store_id, "run-child-002");
        let parent_run_span = entity_span_id(
            &store_id,
            "run-parent-001",
            SpanKindTag::Run,
            "run-parent-001",
        );
        let spawn_step_span = entity_span_id(
            &store_id,
            "run-parent-001",
            SpanKindTag::Step,
            "fk1:workflow/spawn_child",
        );
        let child_subrun_span = entity_span_id(
            &store_id,
            "run-child-002",
            SpanKindTag::Subrun,
            "run-child-002",
        );

        // Root run span links forward to child subrun.
        let run_span = spans.iter().find(|s| s.name == "afl.run").unwrap();
        assert_eq!(run_span.trace_id, parent_trace);
        assert_eq!(run_span.span_id, parent_run_span);
        assert!(run_span.links.iter().any(|l| {
            l.trace_id == child_trace
                && l.span_id == child_subrun_span
                && l.attributes
                    .contains(&OtlpAttribute::str("afl.link.relation", "parent_to_subrun"))
        }));

        // Child subrun span lives under child_trace and links back to parent spawn step span.
        let subrun_span = spans.iter().find(|s| s.name == "afl.subrun").unwrap();
        assert_eq!(subrun_span.trace_id, child_trace);
        assert_eq!(subrun_span.span_id, child_subrun_span);
        assert!(subrun_span.links.iter().any(|l| {
            l.trace_id == parent_trace
                && l.span_id == spawn_step_span
                && l.attributes
                    .contains(&OtlpAttribute::str("afl.link.relation", "subrun_to_parent"))
        }));

        // Barrier span links to both run and step frame.
        let barrier_span = spans.iter().find(|s| s.name == "afl.barrier").unwrap();
        let fetch_step_span = entity_span_id(
            &store_id,
            "run-parent-001",
            SpanKindTag::Step,
            "fk1:workflow/fetch",
        );
        assert!(
            barrier_span
                .links
                .iter()
                .any(|l| l.span_id == parent_run_span)
        );
        assert!(
            barrier_span
                .links
                .iter()
                .any(|l| l.span_id == fetch_step_span)
        );

        // Decision span links to both run and step frame.
        let decision_span = spans.iter().find(|s| s.name == "afl.decision").unwrap();
        assert!(
            decision_span
                .links
                .iter()
                .any(|l| l.span_id == parent_run_span)
        );
        assert!(
            decision_span
                .links
                .iter()
                .any(|l| l.span_id == fetch_step_span)
        );
    }

    #[test]
    fn disabled_exporter_is_strict_noop_and_invalid_config_fails_closed() {
        let store_id = "c".repeat(64);
        let snap = sample_snapshot();

        // Disabled -> strict no-op.
        let outcome = export_run_snapshot(&OtlpExportConfig::disabled(), &store_id, &snap)
            .expect("disabled export must succeed as no-op");
        assert_eq!(outcome, ExportOutcome::Disabled);

        // Unsupported scheme -> fail-closed InvalidConfig.
        let err = export_run_snapshot(
            &OtlpExportConfig::http("https://collector.invalid/v1/traces", 500),
            &store_id,
            &snap,
        )
        .unwrap_err();
        assert!(matches!(err, OtlpError::InvalidConfig(_)));

        // Empty file path -> fail-closed InvalidConfig.
        let err = export_run_snapshot(&OtlpExportConfig::file(PathBuf::new()), &store_id, &snap)
            .unwrap_err();
        assert!(matches!(err, OtlpError::InvalidConfig(_)));

        // Valid file sink -> writes parseable OTLP JSON deterministically.
        let dir = tempfile::tempdir().unwrap();
        let out_file = dir.path().join("otlp.ndjson");
        let outcome =
            export_run_snapshot(&OtlpExportConfig::file(out_file.clone()), &store_id, &snap)
                .expect("file export succeeds");
        assert_eq!(
            outcome,
            ExportOutcome::Exported {
                span_count: 6,
                link_count: 8,
            }
        );
        let raw = std::fs::read_to_string(&out_file).unwrap();
        let parsed: ExportTraceServiceRequest = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed, build_otlp_payload(&store_id, &snap));
    }
}
