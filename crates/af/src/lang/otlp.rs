//! Synchronous OTLP Span Links exporter for AFL runs.
//!
//! Lives strictly inside `crates/af` (the composition boundary) so `crates/afl-*` and
//! `crates/af-connector` retain zero direct or transitive dependency on `af-telemetry`.
//!
//! Correlates AFL runs, steps, barriers, decisions, and recursive subruns using deterministic
//! W3C TraceContext trace/span IDs derived via `af_telemetry::trace`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use afl_engine::storage::{
    BarrierRecord, CheckpointRecord, DecisionChange, DecisionDisposition, DecisionRecord,
    RunCommit, RunSnapshot, Store, SubrunNode,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::lifecycle::TERMINAL_FRAME;

const SCOPE_NAME: &str = "af.lang.otlp";
const SCOPE_VERSION: &str = env!("CARGO_PKG_VERSION");
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_HEADERS: usize = 4096;
const MAX_RESPONSE_BODY: usize = 64 * 1024;

/// Kind discriminator for deterministic AFL span ID derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SpanKindTag {
    Run,
    Step,
    Barrier,
    Decision,
}

impl SpanKindTag {
    fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Step => "step",
            Self::Barrier => "barrier",
            Self::Decision => "decision",
        }
    }
}

/// Deterministic 32-hex-char W3C `traceId` derived from `(store_id, run_id)` via `af-telemetry`.
pub(crate) fn run_trace_id(store_id: &str, run_id: &str) -> String {
    af_telemetry::trace::trace_id(store_id, run_id)
}

/// Canonical 16-hex-char W3C root `spanId` for an AFL run, identical whether exported
/// independently or referenced as a parent/child subrun link.
pub(crate) fn run_span_id(store_id: &str, run_id: &str) -> String {
    entity_span_id(store_id, run_id, SpanKindTag::Run, run_id)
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

fn is_afl_run_id(value: &str) -> bool {
    value
        .strip_prefix("run-")
        .is_some_and(|hex| hex.len() == 32 && af_telemetry::redact::is_lower_hex(hex))
}

/// Redacts and bounds any untrusted run-derived string through the shared `af-redact` rules.
fn sanitize_untrusted_attr(value: &str) -> String {
    af_telemetry::redact::bounded_cli_line(value)
}

/// Preserves validated kernel/AFL identities and redacts anything else through `af-redact`.
fn sanitize_identity_attr(value: &str) -> String {
    if af_telemetry::redact::is_kernel_identity(value) || is_afl_run_id(value) {
        value.to_string()
    } else {
        sanitize_untrusted_attr(value)
    }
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
    fn static_str(key: impl Into<String>, value: &'static str) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::StringValue(value.to_string()),
        }
    }

    fn identity(key: impl Into<String>, value: &str) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::StringValue(sanitize_identity_attr(value)),
        }
    }

    fn untrusted(key: impl Into<String>, value: &str) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::StringValue(sanitize_untrusted_attr(value)),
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

/// Commit observations from this invocation, plus the runtime's durable admission time.
#[derive(Default)]
struct SpanTimes(HashMap<(String, SpanKindTag, String), u64>);

impl SpanTimes {
    fn record(&mut self, run: &str, kind: SpanKindTag, key: &str, time: u64) {
        self.0.insert((run.to_owned(), kind, key.to_owned()), time);
    }

    fn get(&self, run: &str, kind: SpanKindTag, key: &str) -> Option<u64> {
        self.0.get(&(run.to_owned(), kind, key.to_owned())).copied()
    }

    fn completed_run(&self, run: &str) -> Option<(u64, u64)> {
        let start = self.get(run, SpanKindTag::Run, run)?;
        let end = self.get(run, SpanKindTag::Step, TERMINAL_FRAME)?;
        (end >= start).then_some((start, end))
    }
}

fn decision_key(frame: &str, step: &str, nonce: &str, state: &str) -> String {
    // Frame data can contain delimiters. The length prefixes preserve tuple identity.
    format!(
        "{}:{frame}{}:{step}{}:{nonce}{state}",
        frame.len(),
        step.len(),
        nonce.len()
    )
}

fn decision_state(status: &DecisionDisposition) -> &'static str {
    match status {
        DecisionDisposition::Pending => "pending",
        DecisionDisposition::Revoked => "revoked",
        DecisionDisposition::Denied => "denied",
        DecisionDisposition::Consumed { .. } => "consumed",
    }
}

fn commit_time() -> Option<u64> {
    #[cfg(test)]
    if let Ok(fixed) = std::env::var("AF_TEST_AFL_NOW_MS") {
        return fixed.parse::<u64>().ok()?.checked_mul(1_000_000);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
        .filter(|time| *time > 0)
}

pub(super) struct Export {
    endpoint: String,
    times: Arc<Mutex<SpanTimes>>,
}

impl Export {
    pub(super) fn observe(store: &mut Store) -> Option<Self> {
        let endpoint = std::env::var("AF_AFL_OTLP_ENDPOINT")
            .ok()?
            .trim()
            .to_owned();
        if endpoint.is_empty() {
            return None;
        }
        let times = Arc::new(Mutex::new(SpanTimes::default()));
        let observations = Arc::clone(&times);
        store.observe_commits(move |run, commit| {
            let Some(time) = commit_time() else {
                return;
            };
            let Ok(mut times) = observations.lock() else {
                return;
            };
            match commit {
                RunCommit::Admission => times.record(run, SpanKindTag::Run, run, time),
                RunCommit::Checkpoint(frame) => {
                    times.record(run, SpanKindTag::Step, frame.as_str(), time)
                }
                RunCommit::Barrier(frame) => {
                    times.record(run, SpanKindTag::Barrier, frame.as_str(), time)
                }
                RunCommit::Decision(key, change) => times.record(
                    run,
                    SpanKindTag::Decision,
                    &decision_key(
                        key.frame.as_str(),
                        &key.step_id,
                        &key.nonce,
                        match change {
                            DecisionChange::Pending => "pending",
                            DecisionChange::Revoked => "revoked",
                            DecisionChange::Denied => "denied",
                            DecisionChange::Consumed => "consumed",
                        },
                    ),
                    time,
                ),
            }
        });
        Some(Self { endpoint, times })
    }

    pub(super) fn send(self, store_path: &Path, store: &Store, run_id: &str) {
        if let Err(error) = self.try_send(store_path, store, run_id) {
            let _ = writeln!(
                io::stderr().lock(),
                "af: AFL OTLP export problem (command unaffected): {}",
                crate::terminal_text(&error)
            );
        }
    }

    fn try_send(self, store_path: &Path, store: &Store, run_id: &str) -> Result<(), String> {
        let mut times = self.times.lock().map_err(|error| error.to_string())?;
        if times.0.is_empty() {
            return Ok(());
        }
        if times
            .get(run_id, SpanKindTag::Step, TERMINAL_FRAME)
            .is_some()
            && let Some(start) = store
                .run_admitted_at_ms(run_id)
                .map_err(|error| error.to_string())?
                .and_then(|time| u64::try_from(time).ok())
                .filter(|time| *time > 0)
                .and_then(|time| time.checked_mul(1_000_000))
        {
            times.record(run_id, SpanKindTag::Run, run_id, start);
        }
        let snapshot = store
            .inspect_run(run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "run was not found".to_owned())?;
        let store_id =
            af_telemetry::trace::store_id(store_path).map_err(|error| error.to_string())?;
        let payload = build_otlp_payload(&store_id, &snapshot, &times);
        if !payload.spans().is_empty() {
            let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
            post_otlp_http(&self.endpoint, HTTP_TIMEOUT, &body)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

/// Builds a deterministic OTLP trace export payload with Span Links correlating the run, its
/// steps/checkpoints, barriers, decisions, and recursive subruns.
fn build_otlp_payload(
    store_id: &str,
    snapshot: &RunSnapshot,
    times: &SpanTimes,
) -> ExportTraceServiceRequest {
    let run_trace = run_trace_id(store_id, &snapshot.run_id);
    let run_span = run_span_id(store_id, &snapshot.run_id);

    let mut spans = Vec::new();
    let mut run_links = Vec::new();

    // Link root run span to direct child subruns using each child's canonical root run span ID.
    for child in &snapshot.subruns {
        let child_trace = run_trace_id(store_id, &child.run_id);
        let child_span = run_span_id(store_id, &child.run_id);
        run_links.push(OtlpSpanLink {
            trace_id: child_trace,
            span_id: child_span,
            attributes: vec![
                OtlpAttribute::static_str("afl.link.relation", "parent_to_subrun"),
                OtlpAttribute::identity("afl.subrun.id", &child.run_id),
                OtlpAttribute::int("afl.subrun.depth", i64::from(child.depth)),
            ],
        });
    }

    if let Some((start, end)) = times.completed_run(&snapshot.run_id) {
        spans.push(OtlpSpan {
            trace_id: run_trace.clone(),
            span_id: run_span.clone(),
            parent_span_id: None,
            name: "afl.run".to_string(),
            kind: 1, // SPAN_KIND_INTERNAL
            start_time_unix_nano: start.to_string(),
            end_time_unix_nano: end.to_string(),
            attributes: vec![
                OtlpAttribute::identity("af.store_id", store_id),
                OtlpAttribute::identity("afl.run.id", &snapshot.run_id),
                OtlpAttribute::identity("afl.pin.digest", &snapshot.pin_digest),
                OtlpAttribute::int("afl.checkpoints.count", snapshot.checkpoints.len() as i64),
                OtlpAttribute::int("afl.decisions.count", snapshot.decisions.len() as i64),
                OtlpAttribute::int("afl.barriers.count", snapshot.barriers.len() as i64),
                OtlpAttribute::int("afl.subruns.count", snapshot.subruns.len() as i64),
            ],
            links: run_links,
        });
    }

    for cp in &snapshot.checkpoints {
        if let Some(time) = times.get(&snapshot.run_id, SpanKindTag::Step, cp.frame.as_str()) {
            spans.push(build_step_span(
                store_id,
                &snapshot.run_id,
                &run_trace,
                &run_span,
                cp,
                time,
            ));
        }
    }

    for barrier in &snapshot.barriers {
        if let Some(time) = barrier
            .frame
            .as_deref()
            .and_then(|frame| times.get(&snapshot.run_id, SpanKindTag::Barrier, frame))
        {
            spans.push(build_barrier_span(
                store_id,
                &snapshot.run_id,
                &run_trace,
                &run_span,
                barrier,
                time,
            ));
        }
    }

    for decision in &snapshot.decisions {
        let key = decision_key(
            decision.frame.as_str(),
            &decision.step_id,
            &decision.nonce,
            decision_state(&decision.status),
        );
        if let Some(time) = times.get(&snapshot.run_id, SpanKindTag::Decision, &key) {
            spans.push(build_decision_span(
                store_id,
                &snapshot.run_id,
                &run_trace,
                &run_span,
                decision,
                time,
            ));
        }
    }

    for child in &snapshot.subruns {
        append_subrun_spans(
            store_id,
            &snapshot.run_id,
            &run_trace,
            &run_span,
            child,
            times,
            &mut spans,
        );
    }

    ExportTraceServiceRequest {
        resource_spans: vec![OtlpResourceSpans {
            resource: OtlpResource {
                attributes: vec![
                    OtlpAttribute::static_str("service.name", "af"),
                    OtlpAttribute::identity("af.store_id", store_id),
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
    time: u64,
) -> OtlpSpan {
    let frame = cp.frame.as_str();
    let span_id = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);
    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.step".to_string(),
        kind: 1,
        start_time_unix_nano: time.to_string(),
        end_time_unix_nano: time.to_string(),
        attributes: vec![
            OtlpAttribute::identity("afl.run.id", run_id),
            OtlpAttribute::untrusted("afl.frame_key", frame),
            OtlpAttribute::int("afl.checkpoint.bytes", cp.bytes.len() as i64),
        ],
        links: vec![OtlpSpanLink {
            trace_id: run_trace.to_string(),
            span_id: run_span.to_string(),
            attributes: vec![OtlpAttribute::static_str(
                "afl.link.relation",
                "step_to_run",
            )],
        }],
    }
}

fn build_barrier_span(
    store_id: &str,
    run_id: &str,
    run_trace: &str,
    run_span: &str,
    barrier: &BarrierRecord,
    time: u64,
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
        attributes: vec![OtlpAttribute::static_str(
            "afl.link.relation",
            "barrier_to_run",
        )],
    }];
    if let Some(frame) = &barrier.frame {
        let step_span = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);
        links.push(OtlpSpanLink {
            trace_id: run_trace.to_string(),
            span_id: step_span,
            attributes: vec![
                OtlpAttribute::static_str("afl.link.relation", "barrier_to_step"),
                OtlpAttribute::untrusted("afl.frame_key", frame),
            ],
        });
    }
    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.barrier".to_string(),
        kind: 1,
        start_time_unix_nano: time.to_string(),
        end_time_unix_nano: time.to_string(),
        attributes: vec![
            OtlpAttribute::identity("afl.run.id", run_id),
            OtlpAttribute::untrusted("afl.barrier.name", &barrier.name),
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
    time: u64,
) -> OtlpSpan {
    let frame = decision.frame.as_str();
    let key = decision_key(
        frame,
        &decision.step_id,
        &decision.nonce,
        decision_state(&decision.status),
    );
    let span_id = entity_span_id(store_id, run_id, SpanKindTag::Decision, &key);
    let step_span = entity_span_id(store_id, run_id, SpanKindTag::Step, frame);

    let mut attributes = vec![
        OtlpAttribute::identity("afl.run.id", run_id),
        OtlpAttribute::untrusted("afl.frame_key", frame),
        OtlpAttribute::untrusted("afl.decision.step_id", &decision.step_id),
        OtlpAttribute::static_str("afl.decision.status", decision_state(&decision.status)),
        OtlpAttribute::untrusted("afl.decision.op_id", &decision.op_id),
    ];
    if let DecisionDisposition::Consumed { receipt_id, .. } = &decision.status {
        attributes.push(OtlpAttribute::untrusted(
            "afl.decision.receipt_id",
            receipt_id,
        ));
    }

    OtlpSpan {
        trace_id: run_trace.to_string(),
        span_id,
        parent_span_id: Some(run_span.to_string()),
        name: "afl.decision".to_string(),
        kind: 1,
        start_time_unix_nano: time.to_string(),
        end_time_unix_nano: time.to_string(),
        attributes,
        links: vec![
            OtlpSpanLink {
                trace_id: run_trace.to_string(),
                span_id: run_span.to_string(),
                attributes: vec![OtlpAttribute::static_str(
                    "afl.link.relation",
                    "decision_to_run",
                )],
            },
            OtlpSpanLink {
                trace_id: run_trace.to_string(),
                span_id: step_span,
                attributes: vec![
                    OtlpAttribute::static_str("afl.link.relation", "decision_to_step"),
                    OtlpAttribute::untrusted("afl.frame_key", frame),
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
    times: &SpanTimes,
    out: &mut Vec<OtlpSpan>,
) {
    let child_trace = run_trace_id(store_id, &node.run_id);
    let child_span = run_span_id(store_id, &node.run_id);

    let mut links = vec![OtlpSpanLink {
        trace_id: parent_trace.to_string(),
        span_id: parent_run_span.to_string(),
        attributes: vec![
            OtlpAttribute::static_str("afl.link.relation", "subrun_to_parent"),
            OtlpAttribute::identity("afl.parent_run.id", parent_run_id),
        ],
    }];
    if let Some(frame) = node.parent_frame.as_deref() {
        let parent_step_span = entity_span_id(store_id, parent_run_id, SpanKindTag::Step, frame);
        links.push(OtlpSpanLink {
            trace_id: parent_trace.to_string(),
            span_id: parent_step_span,
            attributes: vec![
                OtlpAttribute::static_str("afl.link.relation", "subrun_to_parent_step"),
                OtlpAttribute::untrusted("afl.parent_frame", frame),
            ],
        });
    }

    for grandchild in &node.children {
        let grand_trace = run_trace_id(store_id, &grandchild.run_id);
        let grand_span = run_span_id(store_id, &grandchild.run_id);
        links.push(OtlpSpanLink {
            trace_id: grand_trace,
            span_id: grand_span,
            attributes: vec![
                OtlpAttribute::static_str("afl.link.relation", "parent_to_subrun"),
                OtlpAttribute::identity("afl.subrun.id", &grandchild.run_id),
                OtlpAttribute::int("afl.subrun.depth", i64::from(grandchild.depth)),
            ],
        });
    }

    let mut attributes = vec![
        OtlpAttribute::identity("afl.run.id", &node.run_id),
        OtlpAttribute::identity("afl.parent_run.id", parent_run_id),
        OtlpAttribute::int("afl.subrun.depth", i64::from(node.depth)),
        OtlpAttribute::int("afl.checkpoints.count", node.checkpoint_count as i64),
        OtlpAttribute::int("afl.decisions.pending", node.pending_decisions as i64),
    ];
    if let Some(pin) = &node.pin_digest {
        attributes.push(OtlpAttribute::identity("afl.pin.digest", pin));
    }
    if let Some(frame) = &node.parent_frame {
        attributes.push(OtlpAttribute::untrusted("afl.parent_frame", frame));
    }

    if let Some((start, end)) = times.completed_run(&node.run_id) {
        out.push(OtlpSpan {
            trace_id: child_trace.clone(),
            span_id: child_span.clone(),
            parent_span_id: None,
            name: "afl.subrun".to_string(),
            kind: 1,
            start_time_unix_nano: start.to_string(),
            end_time_unix_nano: end.to_string(),
            attributes,
            links,
        });
    }

    for grandchild in &node.children {
        append_subrun_spans(
            store_id,
            &node.run_id,
            &child_trace,
            &child_span,
            grandchild,
            times,
            out,
        );
    }
}

#[derive(Debug)]
enum OtlpError {
    InvalidConfig(&'static str),
    Io(std::io::Error),
    Deadline,
    HttpStatus(u16),
    InvalidResponse(&'static str),
    PartialSuccess(i64),
}

impl std::fmt::Display for OtlpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(message) => {
                write!(f, "invalid OTLP export configuration: {message}")
            }
            Self::Io(error) => write!(f, "OTLP export I/O error: {error}"),
            Self::Deadline => write!(f, "OTLP export deadline elapsed"),
            Self::InvalidResponse(message) => {
                write!(f, "invalid OTLP collector response: {message}")
            }
            Self::PartialSuccess(rejected) => write!(
                f,
                "OTLP collector reported partial success: rejected spans = {rejected}"
            ),
            Self::HttpStatus(code) => write!(f, "OTLP collector rejected batch with HTTP {code}"),
        }
    }
}

impl From<std::io::Error> for OtlpError {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Self::Deadline,
            _ => Self::Io(error),
        }
    }
}

fn parse_http_endpoint(endpoint: &str) -> Result<(&str, &str, u16, &str), OtlpError> {
    let rest = endpoint
        .strip_prefix("http://")
        .ok_or(OtlpError::InvalidConfig(
            "only plain http:// OTLP/HTTP endpoints are supported",
        ))?;
    if rest
        .bytes()
        .any(|byte| !byte.is_ascii_graphic() || byte == b'#')
    {
        return Err(OtlpError::InvalidConfig("malformed HTTP endpoint"));
    }
    let (authority, path) = rest
        .find('/')
        .map_or((rest, "/v1/traces"), |idx| (&rest[..idx], &rest[idx..]));
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let (host, port) = ipv6
            .split_once(']')
            .ok_or(OtlpError::InvalidConfig("invalid IPv6 host"))?;
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|_| OtlpError::InvalidConfig("invalid IPv6 host"))?;
        let port = if port.is_empty() {
            "80"
        } else {
            port.strip_prefix(':')
                .ok_or(OtlpError::InvalidConfig("invalid IPv6 authority"))?
        };
        (host, port)
    } else {
        let (host, port) = authority.split_once(':').unwrap_or((authority, "80"));
        if host.is_empty()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        {
            return Err(OtlpError::InvalidConfig("invalid HTTP host"));
        }
        (host, port)
    };
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(OtlpError::InvalidConfig("invalid HTTP port"))?;
    Ok((authority, host, port, path))
}

fn remaining(deadline: Instant) -> Result<Duration, OtlpError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(OtlpError::Deadline)
}

fn resolve(host: &str, port: u16, deadline: Instant) -> Result<Vec<SocketAddr>, OtlpError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host = host.to_owned();
    resolve_until(deadline, move || {
        (host.as_str(), port)
            .to_socket_addrs()
            .map(Iterator::collect)
    })
}

fn resolve_until(
    deadline: Instant,
    resolver: impl FnOnce() -> std::io::Result<Vec<SocketAddr>> + Send + 'static,
) -> Result<Vec<SocketAddr>, OtlpError> {
    // System DNS can block. The resolver owns no socket or request body and cannot
    // continue the export if the caller stops waiting.
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("afl-otlp-resolve".into())
        .spawn(move || {
            let _ = send.send(resolver());
        })?;
    match receive.recv_timeout(remaining(deadline)?) {
        Ok(result) => Ok(result?),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(OtlpError::Deadline),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(std::io::Error::other("resolver stopped").into())
        }
    }
}

fn post_otlp_http(endpoint: &str, timeout: Duration, body: &[u8]) -> Result<(), OtlpError> {
    let deadline = Instant::now() + timeout;
    let (authority, host, port, path) = parse_http_endpoint(endpoint)?;
    let mut error = std::io::Error::other("no collector address resolved");
    let mut connected = None;
    for addr in resolve(host, port, deadline)? {
        match TcpStream::connect_timeout(&addr, remaining(deadline)?) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(failure) => error = failure,
        }
    }
    let mut stream = connected.ok_or(error)?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    for mut bytes in [request.as_bytes(), body] {
        while !bytes.is_empty() {
            stream.set_write_timeout(Some(remaining(deadline)?))?;
            match stream.write(bytes) {
                Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into()),
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    let mut reader = BufReader::new(DeadlineReader { stream, deadline });
    read_export_response(&mut reader)?;
    remaining(deadline)?;
    Ok(())
}

struct DeadlineReader {
    stream: TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let timeout =
            remaining(self.deadline).map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?;
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.read(bytes)
    }
}

fn invalid_response(message: &'static str) -> OtlpError {
    OtlpError::InvalidResponse(message)
}

fn response_line(
    reader: &mut impl BufRead,
    budget: &mut usize,
    line: &mut Vec<u8>,
) -> Result<(), OtlpError> {
    line.clear();
    let read = reader.take(*budget as u64).read_until(b'\n', line)?;
    *budget -= read;
    if !line.ends_with(b"\r\n") {
        return Err(invalid_response("incomplete or oversized HTTP framing"));
    }
    line.truncate(line.len() - 2);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportResponse {
    partial_success: Option<PartialSuccess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialSuccess {
    rejected_spans: Option<RejectedSpans>,
    error_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RejectedSpans {
    Integer(i64),
    String(String),
}

fn read_export_response(reader: &mut impl BufRead) -> Result<(), OtlpError> {
    let mut framing_budget = MAX_RESPONSE_HEADERS;
    let mut line = Vec::new();
    response_line(reader, &mut framing_budget, &mut line)?;
    let status = std::str::from_utf8(&line).unwrap_or_default();
    let code: u16 = status
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status.strip_prefix("HTTP/1.0 "))
        .and_then(|fields| fields.split_ascii_whitespace().next())
        .filter(|code| code.len() == 3)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| invalid_response("invalid HTTP status line"))?;
    if code != 200 {
        return Err(OtlpError::HttpStatus(code));
    }

    let mut length = None;
    let mut chunked = false;
    loop {
        response_line(reader, &mut framing_budget, &mut line)?;
        if line.is_empty() {
            break;
        }
        let (name, value) = response_field(&line)?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(invalid_response("duplicate Content-Length"));
            }
            length = Some(
                value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
                    .then(|| value.parse::<usize>().ok())
                    .flatten()
                    .ok_or_else(|| invalid_response("invalid Content-Length"))?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(invalid_response("unsupported Transfer-Encoding"));
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-type")
            && !value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        {
            return Err(invalid_response("expected an OTLP JSON response"));
        }
    }

    let mut body = Vec::new();
    match (length, chunked) {
        (Some(_), true) => return Err(invalid_response("ambiguous HTTP body framing")),
        (Some(length), false) => read_body_bytes(reader, &mut body, length)?,
        (None, true) => read_chunked_body(reader, &mut body, line)?,
        (None, false) => {
            reader
                .take((MAX_RESPONSE_BODY + 1) as u64)
                .read_to_end(&mut body)?;
            if body.len() > MAX_RESPONSE_BODY {
                return Err(invalid_response("HTTP body exceeded limit"));
            }
        }
    }
    // Check the object shape explicitly. Serde also allows positional arrays for structs,
    // while protobuf JSON requires objects for messages.
    let document: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| invalid_response("invalid OTLP JSON body"))?;
    if !document.is_object()
        || document
            .get("partialSuccess")
            .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(invalid_response("invalid OTLP response shape"));
    }
    let response: ExportResponse = serde_json::from_value(document)
        .map_err(|_| invalid_response("invalid OTLP response fields"))?;
    if let Some(partial) = response.partial_success {
        let rejected = match partial.rejected_spans {
            None => 0,
            Some(RejectedSpans::Integer(value)) => value,
            Some(RejectedSpans::String(value)) => value
                .parse()
                .map_err(|_| invalid_response("invalid rejected span count"))?,
        };
        if rejected < 0 {
            return Err(invalid_response("invalid rejected span count"));
        }
        if rejected > 0
            || partial
                .error_message
                .is_some_and(|message| !message.is_empty())
        {
            return Err(OtlpError::PartialSuccess(rejected));
        }
    }
    Ok(())
}

fn response_field(line: &[u8]) -> Result<(&str, &str), OtlpError> {
    std::str::from_utf8(line)
        .ok()
        .and_then(|line| line.split_once(':'))
        .filter(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        })
        .map(|(name, value)| (name, value.trim_matches([' ', '\t'])))
        .ok_or_else(|| invalid_response("invalid HTTP header field"))
}

fn read_body_bytes(
    reader: &mut impl Read,
    body: &mut Vec<u8>,
    length: usize,
) -> Result<(), OtlpError> {
    let offset = body.len();
    if length > MAX_RESPONSE_BODY - offset {
        return Err(invalid_response("HTTP body exceeded limit"));
    }
    body.resize(offset + length, 0);
    reader.read_exact(&mut body[offset..]).map_err(body_error)
}

fn body_error(error: io::Error) -> OtlpError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        invalid_response("incomplete HTTP body")
    } else {
        error.into()
    }
}

fn read_chunked_body(
    reader: &mut impl BufRead,
    body: &mut Vec<u8>,
    mut line: Vec<u8>,
) -> Result<(), OtlpError> {
    let mut framing_budget = MAX_RESPONSE_BODY;
    loop {
        response_line(reader, &mut framing_budget, &mut line)?;
        let length = line.split(|&byte| byte == b';').next().unwrap_or_default();
        let length = std::str::from_utf8(length)
            .ok()
            .filter(|length| length.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|length| usize::from_str_radix(length, 16).ok())
            .ok_or_else(|| invalid_response("invalid HTTP chunk size"))?;
        if length == 0 {
            loop {
                response_line(reader, &mut framing_budget, &mut line)?;
                if line.is_empty() {
                    return Ok(());
                }
                response_field(&line)?;
            }
        }
        read_body_bytes(reader, body, length)?;
        let mut terminator = [0; 2];
        reader.read_exact(&mut terminator).map_err(body_error)?;
        if terminator != *b"\r\n" {
            return Err(invalid_response("invalid HTTP chunk terminator"));
        }
    }
}

#[cfg(test)]
pub(super) fn read_test_request(stream: &mut TcpStream) -> String {
    use std::io::{BufRead, BufReader};

    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "POST /v1/traces HTTP/1.1\r\n");
    let mut length = None;
    let mut json = false;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.trim().parse().unwrap());
        }
        json |= line == "Content-Type: application/json\r\n";
    }
    assert!(json, "OTLP/HTTP JSON content type");
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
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

    fn sample_times(snapshot: &RunSnapshot) -> SpanTimes {
        let mut times = SpanTimes::default();
        let run = &snapshot.run_id;
        times.record(run, SpanKindTag::Run, run, 1_700_000_000_000_000_001);
        times.record(
            run,
            SpanKindTag::Step,
            TERMINAL_FRAME,
            1_700_000_000_000_000_050,
        );
        for (index, cp) in snapshot.checkpoints.iter().enumerate() {
            times.record(
                run,
                SpanKindTag::Step,
                cp.frame.as_str(),
                1_700_000_000_000_000_002 + index as u64,
            );
        }
        for barrier in &snapshot.barriers {
            times.record(
                run,
                SpanKindTag::Barrier,
                barrier.frame.as_deref().unwrap(),
                1_700_000_000_000_000_010,
            );
        }
        for decision in &snapshot.decisions {
            times.record(
                run,
                SpanKindTag::Decision,
                &decision_key(
                    decision.frame.as_str(),
                    &decision.step_id,
                    &decision.nonce,
                    decision_state(&decision.status),
                ),
                1_700_000_000_000_000_020,
            );
        }
        for node in &snapshot.subruns {
            times.record(
                &node.run_id,
                SpanKindTag::Step,
                TERMINAL_FRAME,
                1_700_000_000_000_000_060,
            );
            times.record(
                &node.run_id,
                SpanKindTag::Run,
                &node.run_id,
                1_700_000_000_000_000_030,
            );
        }
        times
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
        let payload_1 = build_otlp_payload(&store_id, &snap, &sample_times(&snap));
        let payload_2 = build_otlp_payload(&store_id, &snap, &sample_times(&snap));
        assert_eq!(payload_1, payload_2, "OTLP payload must be deterministic");

        // Export the child run independently and verify its canonical root span ID matches
        // the parent's subrun link and emitted subrun span byte-for-byte.
        let child_snapshot = RunSnapshot {
            run_id: "run-child-002".to_string(),
            pin_digest: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                .to_string(),
            header_bytes: b"{}".to_vec(),
            checkpoints: Vec::new(),
            effects: Vec::new(),
            decisions: Vec::new(),
            memory: Vec::new(),
            barriers: Vec::new(),
            grants: Vec::new(),
            monitors: Vec::new(),
            subruns: Vec::new(),
        };
        let child_independent =
            build_otlp_payload(&store_id, &child_snapshot, &sample_times(&child_snapshot));
        let child_own_root = child_independent
            .spans()
            .iter()
            .find(|s| s.name == "afl.run")
            .unwrap();

        let spans = payload_1.spans();
        let parent_trace = run_trace_id(&store_id, "run-parent-001");
        let child_trace = run_trace_id(&store_id, "run-child-002");
        let parent_run_span = run_span_id(&store_id, "run-parent-001");
        let spawn_step_span = entity_span_id(
            &store_id,
            "run-parent-001",
            SpanKindTag::Step,
            "fk1:workflow/spawn_child",
        );

        // Root run span links forward to child's canonical root span ID.
        let run_span = spans.iter().find(|s| s.name == "afl.run").unwrap();
        assert_eq!(run_span.trace_id, parent_trace);
        assert_eq!(run_span.span_id, parent_run_span);
        assert!(run_span.links.iter().any(|l| {
            l.trace_id == child_own_root.trace_id
                && l.span_id == child_own_root.span_id
                && l.attributes.contains(&OtlpAttribute::static_str(
                    "afl.link.relation",
                    "parent_to_subrun",
                ))
        }));

        // Child subrun span uses the exact same (trace_id, span_id) as independent export and
        // links back to the parent's canonical root run span (plus parent step).
        let subrun_span = spans.iter().find(|s| s.name == "afl.subrun").unwrap();
        assert_eq!(subrun_span.trace_id, child_trace);
        assert_eq!(subrun_span.trace_id, child_own_root.trace_id);
        assert_eq!(subrun_span.span_id, child_own_root.span_id);
        assert!(subrun_span.links.iter().any(|l| {
            l.trace_id == parent_trace
                && l.span_id == parent_run_span
                && l.attributes.contains(&OtlpAttribute::static_str(
                    "afl.link.relation",
                    "subrun_to_parent",
                ))
        }));
        assert!(subrun_span.links.iter().any(|l| {
            l.trace_id == parent_trace
                && l.span_id == spawn_step_span
                && l.attributes.contains(&OtlpAttribute::static_str(
                    "afl.link.relation",
                    "subrun_to_parent_step",
                ))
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
    fn missing_timestamps_omit_spans_and_invalid_endpoint_is_refused() {
        let snap = sample_snapshot();
        let store_id = "c".repeat(64);
        assert!(
            build_otlp_payload(&store_id, &snap, &SpanTimes::default())
                .spans()
                .is_empty()
        );
        let mut times = SpanTimes::default();
        times.record(
            &snap.run_id,
            SpanKindTag::Run,
            &snap.run_id,
            1_700_000_000_000_000_001,
        );
        times.record(
            &snap.run_id,
            SpanKindTag::Barrier,
            "fk1:workflow/fetch",
            1_700_000_000_000_000_010,
        );
        let payload = build_otlp_payload(&store_id, &snap, &times);
        let [barrier] = payload.spans() else {
            panic!("expected only the timed barrier")
        };
        assert_eq!(barrier.name, "afl.barrier");
        assert_eq!(barrier.start_time_unix_nano, "1700000000000000010");
        assert_eq!(barrier.start_time_unix_nano, barrier.end_time_unix_nano);
        assert!(matches!(
            post_otlp_http(
                "https://collector.invalid/v1/traces",
                Duration::from_secs(1),
                b"{}"
            ),
            Err(OtlpError::InvalidConfig(_))
        ));
        assert_eq!(
            parse_http_endpoint("http://[::1]:4318").unwrap(),
            ("[::1]:4318", "::1", 4318, "/v1/traces")
        );
    }

    #[test]
    fn resolution_must_return_within_the_export_deadline() {
        let (finish, wait) = mpsc::channel();
        let result = resolve_until(Instant::now() + Duration::from_millis(20), move || {
            let _ = wait.recv_timeout(Duration::from_secs(5));
            Ok(Vec::new())
        });
        assert!(matches!(result, Err(OtlpError::Deadline)));
        let _ = finish.send(());
    }

    #[test]
    fn collector_cannot_extend_deadline_with_partial_headers() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (finish, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(read_test_request(&mut stream), "{}");
            let started = Instant::now();
            while wait.recv_timeout(Duration::from_millis(10)).is_err() {
                if started.elapsed() > Duration::from_secs(3) || stream.write_all(b"H").is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        let error = post_otlp_http(&endpoint, Duration::from_millis(250), b"{}").unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(error, OtlpError::Deadline), "{error}");
        let _ = finish.send(());
        server.join().unwrap();
    }

    #[test]
    fn collector_response_requires_bounded_framing_and_valid_otlp_json() {
        for response in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"[..],
            b"HTTP/1.0 200 OK\r\n\r\n{}",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n1\r\n}\r\n0\r\nTrailer: value\r\n\r\n",
        ] {
            read_export_response(&mut io::Cursor::new(response)).unwrap();
        }

        for response in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}"[..],
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 65537\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n",
        ] {
            assert!(matches!(
                read_export_response(&mut io::Cursor::new(response)),
                Err(OtlpError::InvalidResponse(_))
            ));
        }

        for count in ["7", "\"7\""] {
            let body = format!(r#"{{"partialSuccess":{{"rejectedSpans":{count}}}}}"#);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            assert!(matches!(
                read_export_response(&mut io::Cursor::new(response)),
                Err(OtlpError::PartialSuccess(7))
            ));
        }
    }

    #[test]
    fn collector_cannot_extend_deadline_with_stalled_body() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (finish, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(read_test_request(&mut stream), "{}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{")
                .unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(4));
        });
        let result = post_otlp_http(&endpoint, Duration::from_millis(250), b"{}");
        let _ = finish.send(());
        server.join().unwrap();
        assert!(matches!(result, Err(OtlpError::Deadline)), "{result:?}");
    }

    #[test]
    fn redacts_credential_like_attributes_in_http_otlp_sink() {
        let store_id = "d".repeat(64);
        let ghp_secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
        let sk_secret = "sk-proj-secret1234567890abcdefghijklmnop";
        let bearer_secret = "Bearer eyJhbGciOiJIUzI1NiJ9.payload1234567890.sig1234567890";

        let snap = RunSnapshot {
            run_id: "run-redact-001".to_string(),
            pin_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                .to_string(),
            header_bytes: b"{}".to_vec(),
            checkpoints: vec![CheckpointRecord {
                frame: FrameKey::new(format!("fk1:workflow/{bearer_secret}")).unwrap(),
                bytes: b"{}".to_vec(),
            }],
            effects: Vec::new(),
            decisions: vec![DecisionRecord {
                frame: FrameKey::new("fk1:workflow/approve").unwrap(),
                step_id: format!("step-{sk_secret}"),
                nonce: "nonce-1".to_string(),
                expires_at_ms: 1_900_000_000_000,
                consuming_choice: "approve".to_string(),
                op_id: format!("@af/git@1.open_pr?token={ghp_secret}"),
                status: DecisionDisposition::Pending,
            }],
            memory: Vec::new(),
            barriers: vec![BarrierRecord {
                name: format!("barrier-{sk_secret}"),
                epoch: 1,
                frame: Some(format!("fk1:workflow/{bearer_secret}")),
            }],
            grants: Vec::new(),
            monitors: Vec::new(),
            subruns: Vec::new(),
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_test_request(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
            body
        });
        let payload = build_otlp_payload(&store_id, &snap, &sample_times(&snap));
        post_otlp_http(
            &format!("http://{addr}"),
            HTTP_TIMEOUT,
            &serde_json::to_vec(&payload).unwrap(),
        )
        .unwrap();
        let body = server.join().unwrap();
        for secret in [ghp_secret, sk_secret, bearer_secret] {
            assert!(!body.contains(secret), "OTLP payload leaked credential");
        }
        assert!(body.contains(af_telemetry::redact::WITHHELD_LINE));
        assert_eq!(
            serde_json::from_str::<ExportTraceServiceRequest>(&body).unwrap(),
            payload
        );
    }

    #[test]
    fn ordinary_effect_child_run_id_is_not_exported_as_otlp_subrun() {
        use afl_engine::storage::{
            ConsumerBinding, EffectKey, EffectRequest, EffectState, RunHeader, Store,
        };

        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("runs.sqlite");
        let mut store = Store::create(&store_path).unwrap();
        let pin = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

        store
            .record_run(
                "run-parent-otlp",
                &RunHeader {
                    pin_digest: pin.to_string(),
                    bytes: br#"{"workflow":"parent"}"#.to_vec(),
                },
            )
            .unwrap();
        store
            .record_run(
                "some-other-run",
                &RunHeader {
                    pin_digest: pin.to_string(),
                    bytes: br#"{"workflow":"unrelated"}"#.to_vec(),
                },
            )
            .unwrap();
        let eff = EffectRequest {
            key: EffectKey {
                authority_instance_id: "auth-1".to_string(),
                effect_id: "eff-1".to_string(),
            },
            run_id: "run-parent-otlp".to_string(),
            frame: FrameKey::new("fk1:workflow/open_pr").unwrap(),
            idempotency_key: "idem-1".to_string(),
            consumer: ConsumerBinding {
                op_id: "@af/git@1.open_pr".to_string(),
                args_jcs: br#"{}"#.to_vec(),
            },
        };
        let _ = store.reserve_effect(&eff).unwrap();
        store
            .record_reconciliation(
                &eff,
                &EffectState::Completed(
                    br#"{"schema":"afl/subrun@1","child_run_id":"some-other-run"}"#.to_vec(),
                ),
            )
            .unwrap();

        let snap = store.inspect_run("run-parent-otlp").unwrap().unwrap();
        assert!(snap.subruns.is_empty());
        let payload = build_otlp_payload(&"e".repeat(64), &snap, &sample_times(&snap));
        assert!(
            payload.spans().iter().all(|s| s.name != "afl.subrun"),
            "ordinary effect must not emit afl.subrun span"
        );
        let root = payload
            .spans()
            .iter()
            .find(|s| s.name == "afl.run")
            .unwrap();
        assert!(
            root.links.is_empty(),
            "ordinary effect must not emit parent_to_subrun link"
        );
    }
}
