//! Integration tests for Stage 5C isolated async `crates/af-gateway`.

use af_gateway::auth::{
    HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP_MS, IngressKind, compute_h_redelivery,
    sha256_hex, sign_request,
};
use af_gateway::clock::{ContiguousWindow, RetentionHorizon, TestClock, UtcInterval, err_local_ms};
use af_gateway::config::GatewayConfig;
use af_gateway::http::HttpRequest;
use af_gateway::redact::{REDACTED_VALUE, redact_diagnostic_bytes, redact_headers};
use af_gateway::server::GatewayServer;
use af_gateway::service::GatewayService;
use af_gateway::store::GatewayStore;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const TEST_SECRET: &str = "test-gateway-hmac-secret-0123456789";
const TEST_RUNTIME_SECRET: &str = "test-gateway-runtime-secret-9876543210";

fn test_config() -> GatewayConfig {
    let mut cfg = GatewayConfig::with_secrets(TEST_SECRET, TEST_RUNTIME_SECRET);
    cfg.max_clock_width_ms = 2_000;
    cfg.max_skew_ms = 30_000;
    cfg.max_header_bytes = 2_048;
    cfg.max_webhook_bytes = 1_024;
    cfg.max_upload_bytes = 4_096;
    cfg
}

fn register_test_token(
    service: &GatewayService,
    token: &str,
    deadline_anchor_utc_hi_ms: u64,
) -> u64 {
    service
        .register_wait_token(
            token,
            RetentionHorizon {
                deadline_anchor_utc_hi_ms,
                reconcile_timeout_ms: 60_000,
                cancel_grace_ms: 5_000,
                grace_g_ms: 10_000,
                max_slew_ppm: 100_500,
                max_clock_width_ms: 2_000,
            },
        )
        .expect("register test wait token")
}

fn send_raw_http(addr: SocketAddr, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect to af-gateway");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    stream.write_all(raw).expect("write HTTP request");
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).expect("read HTTP response");
    let head_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("valid HTTP response head");
    let head = std::str::from_utf8(&resp[..head_end]).expect("UTF-8 response headers");
    let body = resp[head_end + 4..].to_vec();
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status code");
    (status, head.to_string(), body)
}

fn build_signed_request_bytes_with_secret(
    secret: &str,
    method: &str,
    path: &str,
    ts_ms: u64,
    delivery_id: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let explicit_ct = extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| *v);
    let content_type = explicit_ct.unwrap_or("application/json");
    let sign_target = path.strip_suffix('?').unwrap_or(path);
    let sig = sign_request(
        secret,
        method,
        sign_target,
        ts_ms,
        delivery_id,
        Some(content_type),
        body,
    );
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if explicit_ct.is_none() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\n{HEADER_TIMESTAMP_MS}: {ts_ms}\r\n{HEADER_SIGNATURE}: {sig}\r\n",
        body.len()
    ));
    if let Some(id) = delivery_id {
        head.push_str(&format!("{HEADER_DELIVERY_ID}: {id}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut raw = head.into_bytes();
    raw.extend_from_slice(body);
    raw
}

fn build_signed_request_bytes(
    method: &str,
    path: &str,
    ts_ms: u64,
    delivery_id: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    build_signed_request_bytes_with_secret(
        TEST_SECRET,
        method,
        path,
        ts_ms,
        delivery_id,
        extra_headers,
        body,
    )
}

fn build_signed_runtime_request_bytes(
    method: &str,
    path: &str,
    ts_ms: u64,
    delivery_id: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    build_signed_request_bytes_with_secret(
        TEST_RUNTIME_SECRET,
        method,
        path,
        ts_ms,
        delivery_id,
        extra_headers,
        body,
    )
}

#[test]
fn bounded_clock_width_and_contiguous_window_validation() {
    // Host UTC interval [100_000, 101_500] has width 1_500 <= max_clock_width_ms (2_000).
    // With max_skew_ms = 30_000:
    //   window.lo_ms = 101_500 - 30_000 = 71_500
    //   window.hi_ms = 100_000 + 30_000 = 130_000
    let clock = Arc::new(TestClock::new(UtcInterval::new(100_000, 101_500)));
    let store = GatewayStore::open_in_memory().expect("in-memory store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let window = ContiguousWindow::from_interval(UtcInterval::new(100_000, 101_500), 2_000, 30_000)
        .expect("valid window");
    assert_eq!(window.lo_ms, 71_500);
    assert_eq!(window.hi_ms, 130_000);

    // 1. Exact lower and upper boundary timestamps succeed for a registered token.
    register_test_token(&service, "wait_tok_1", 200_000);
    let path = "/v1/webhooks/wait_tok_1";
    let body = br#"{"event":"ready"}"#;
    let (status_lo, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes("POST", path, window.lo_ms, Some("del-lo"), &[], body),
    );
    assert_eq!(status_lo, 202);

    let (status_hi, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes("POST", path, window.hi_ms, Some("del-hi"), &[], body),
    );
    assert_eq!(status_hi, 202);

    // 2. Timestamp 1ms too old is rejected with 401 and no side effect.
    let (status_old, _, body_old) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            window.lo_ms - 1,
            Some("del-old"),
            &[],
            br#"{"event":"stale"}"#,
        ),
    );
    assert_eq!(status_old, 401);
    let err_old: serde_json::Value = serde_json::from_slice(&body_old).expect("json error");
    assert_eq!(err_old["code"], "timestamp_out_of_window");

    // 3. Timestamp 1ms too far in the future is rejected with 401 and no side effect.
    let (status_future, _, body_future) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            window.hi_ms + 1,
            Some("del-future"),
            &[],
            br#"{"event":"future"}"#,
        ),
    );
    assert_eq!(status_future, 401);
    let err_future: serde_json::Value = serde_json::from_slice(&body_future).expect("json error");
    assert_eq!(err_future["code"], "timestamp_out_of_window");

    // 4. Widening host clock uncertainty beyond max_clock_width_ms (2_001 > 2_000) fails closed with 503.
    clock.set(UtcInterval::new(100_000, 102_001));
    let (status_wide, _, body_wide) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            101_000,
            Some("del-wide"),
            &[],
            br#"{"event":"wide"}"#,
        ),
    );
    assert_eq!(status_wide, 503);
    let err_wide: serde_json::Value = serde_json::from_slice(&body_wide).expect("json error");
    assert_eq!(err_wide["code"], "clock_width_exceeded");

    // /healthz also fails closed with 503 while clock uncertainty exceeds max_clock_width_ms.
    let (health_status, _, _) =
        send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(health_status, 503);

    // Inverted clock interval also fails closed with 503.
    clock.set(UtcInterval::new(105_000, 100_000));
    let (inv_status, _, _) =
        send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(inv_status, 503);

    // Only the two valid boundary deliveries were committed.
    assert_eq!(service.store_counts().expect("counts").callbacks, 2);

    handle.shutdown().expect("clean shutdown");
}

#[test]
fn h_redelivery_idempotency_across_restart_and_conflict_detection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("gateway.sqlite");
    let clock = Arc::new(TestClock::new(UtcInterval::new(500_000, 500_500)));

    let webhook_path = "/v1/webhooks/tok_durable_1";
    let webhook_body = br#"{"status":"completed","artifact":"sha256:abc"}"#;
    let upload_path = "/v1/uploads/tok_durable_1";
    let upload_body = b"binary-upload-payload-0123456789";

    let (first_wh_status, first_wh_body, first_up_status, first_up_body);
    {
        let store = GatewayStore::open(&db_path).expect("open sqlite store");
        let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
        let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
            .expect("bind")
            .spawn()
            .expect("spawn");
        let addr = handle.local_addr();

        register_test_token(&service, "tok_durable_1", 1_000_000);

        // First webhook delivery.
        let (st1, _, b1) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                webhook_path,
                500_100,
                Some("wh-delivery-42"),
                &[],
                webhook_body,
            ),
        );
        assert_eq!(st1, 202);
        first_wh_status = st1;
        first_wh_body = b1;

        // Duplicate webhook delivery signed 5 seconds later within W -> exact byte-for-byte identical response.
        clock.advance_ms(5_000);
        let (st2, _, b2) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                webhook_path,
                505_100,
                Some("wh-delivery-42"),
                &[],
                webhook_body,
            ),
        );
        assert_eq!(st2, first_wh_status);
        assert_eq!(b2, first_wh_body);

        // Same delivery ID with a DIFFERENT payload -> 409 Conflict (no duplicate side effect).
        let (st_conflict, _, b_conflict) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                webhook_path,
                505_200,
                Some("wh-delivery-42"),
                &[],
                br#"{"status":"tampered"}"#,
            ),
        );
        assert_eq!(st_conflict, 409);
        let err: serde_json::Value = serde_json::from_slice(&b_conflict).expect("json");
        assert_eq!(err["code"], "redelivery_conflict");

        // First upload delivery (without explicit delivery ID -> content-addressed H_redelivery).
        let (up1, _, ub1) = send_raw_http(
            addr,
            &build_signed_request_bytes("POST", upload_path, 505_100, None, &[], upload_body),
        );
        assert_eq!(up1, 201);
        first_up_status = up1;
        first_up_body = ub1;

        let counts = service.store_counts().expect("counts");
        assert_eq!(counts.callbacks, 1);
        assert_eq!(counts.uploads, 1);
        assert_eq!(counts.redeliveries, 2);

        handle.shutdown().expect("shutdown first instance");
    }

    // Reopen the durable SQLite store after daemon restart and replay both deliveries.
    {
        clock.advance_ms(2_000);
        let store = GatewayStore::open(&db_path).expect("reopen sqlite store");
        let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
        let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
            .expect("bind")
            .spawn()
            .expect("spawn");
        let addr = handle.local_addr();

        let (st_replayed_wh, _, b_replayed_wh) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                webhook_path,
                507_100,
                Some("wh-delivery-42"),
                &[],
                webhook_body,
            ),
        );
        assert_eq!(st_replayed_wh, first_wh_status);
        assert_eq!(b_replayed_wh, first_wh_body);

        let (st_replayed_up, _, b_replayed_up) = send_raw_http(
            addr,
            &build_signed_request_bytes("POST", upload_path, 507_100, None, &[], upload_body),
        );
        assert_eq!(st_replayed_up, first_up_status);
        assert_eq!(b_replayed_up, first_up_body);

        let counts = service.store_counts().expect("counts after restart");
        assert_eq!(counts.callbacks, 1);
        assert_eq!(counts.uploads, 1);
        assert_eq!(counts.redeliveries, 2);

        // Verify H_redelivery matches canonical formula.
        let expected_h = compute_h_redelivery(
            IngressKind::Webhook,
            "tok_durable_1",
            Some("wh-delivery-42"),
            "application/json",
            &sha256_hex(webhook_body),
        );
        let ack: serde_json::Value = serde_json::from_slice(&b_replayed_wh).expect("ack json");
        assert_eq!(ack["h_redelivery"], format!("sha256:{expected_h}"));

        handle.shutdown().expect("shutdown second instance");
    }
}

#[test]
fn early_callback_buffering_and_retention_horizon() {
    let clock = Arc::new(TestClock::new(UtcInterval::new(1_000_000, 1_000_200)));
    let store = GatewayStore::open_in_memory().expect("store");
    let cfg = test_config();
    let service = GatewayService::new(cfg, clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // Webhook arriving BEFORE wait_token is registered fails closed without acknowledging.
    let (st_unreg, _, body_unreg) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/early_tok_9",
            1_000_100,
            Some("early-1"),
            &[],
            br#"{"phase":"early"}"#,
        ),
    );
    assert_eq!(st_unreg, 404);
    let err_unreg: serde_json::Value = serde_json::from_slice(&body_unreg).expect("json error");
    assert_eq!(err_unreg["code"], "unknown_wait_token");
    assert_eq!(service.store_counts().expect("counts").callbacks, 0);
    assert_eq!(service.store_counts().expect("counts").redeliveries, 0);
    assert_eq!(
        service.storage_usage().expect("usage").total_stored_bytes,
        0
    );

    // Runtime registers wait token with exact LANGUAGE-SPEC.md retention horizon BEFORE RPC dispatch:
    // deadline_anchor_utc_hi_ms + (reconcile_timeout + cancel_grace + G) + err_local(...) + max_clock_width_ms.
    let horizon = RetentionHorizon {
        deadline_anchor_utc_hi_ms: 2_000_000,
        reconcile_timeout_ms: 60_000,
        cancel_grace_ms: 5_000,
        grace_g_ms: 10_000,
        max_slew_ppm: 100_500,
        max_clock_width_ms: 2_000,
    };
    let tail = 60_000 + 5_000 + 10_000;
    let expected_retain =
        2_000_000 + tail + err_local_ms(tail, 100_500).expect("err_local") + 2_000;
    let retain_until = service
        .register_wait_token("early_tok_9", horizon)
        .expect("register wait token");
    assert_eq!(retain_until, expected_retain);

    // Early webhook arriving during Phase-1 (after wait_token registration) is acknowledged and
    // durably buffered through the full authoritative retention horizon.
    let (st, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/early_tok_9",
            1_000_100,
            Some("early-1"),
            &[],
            br#"{"phase":"early"}"#,
        ),
    );
    assert_eq!(st, 202);

    // Signed poll endpoint requires runtime credentials (webhook ingress secret is rejected).
    let (poll_unauth, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "GET",
            "/v1/tokens/early_tok_9/callbacks",
            1_000_150,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(poll_unauth, 401);

    // Signed poll endpoint returns the early-buffered callback with extended retention.
    let (poll_st, _, poll_body) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/early_tok_9/callbacks",
            1_000_150,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(poll_st, 200);
    let poll_json: serde_json::Value = serde_json::from_slice(&poll_body).expect("json");
    assert_eq!(poll_json["callbacks"].as_array().unwrap().len(), 1);
    assert_eq!(
        poll_json["callbacks"][0]["retention_until_utc_ms"],
        expected_retain
    );

    // Pruning at conservative utc_lo == expected_retain keeps the callback;
    // pruning at expected_retain + 1 removes it.
    clock.set(UtcInterval::new(expected_retain, expected_retain + 100));
    assert_eq!(service.prune_expired().expect("prune at boundary"), 0);
    assert_eq!(
        service
            .list_buffered_callbacks("early_tok_9", false)
            .expect("list")
            .len(),
        1
    );

    clock.set(UtcInterval::new(expected_retain + 1, expected_retain + 200));
    assert!(service.prune_expired().expect("prune past horizon") >= 1);
    assert_eq!(
        service
            .list_buffered_callbacks("early_tok_9", true)
            .expect("list after prune")
            .len(),
        0
    );

    handle.shutdown().expect("shutdown");
}

#[test]
fn oversized_payload_and_header_refusal() {
    let clock = Arc::new(TestClock::new(UtcInterval::new(200_000, 200_100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "size_tok", 1_000_000);

    // 1. Exact webhook limit (1024 bytes) succeeds.
    let exact = vec![b'a'; 1_024];
    let (st_ok, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/size_tok",
            200_050,
            Some("exact-1024"),
            &[],
            &exact,
        ),
    );
    assert_eq!(st_ok, 202);

    // 2. Oversized webhook (1025 bytes) via Content-Length is refused with 413 upfront.
    let oversized_wh = vec![b'b'; 1_025];
    let (st_wh_413, _, body_wh_413) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/size_tok",
            200_050,
            Some("over-1025"),
            &[],
            &oversized_wh,
        ),
    );
    assert_eq!(st_wh_413, 413);
    let err_wh: serde_json::Value = serde_json::from_slice(&body_wh_413).expect("json");
    assert_eq!(err_wh["code"], "payload_too_large");

    // 3. Oversized upload (4097 bytes) via Transfer-Encoding: chunked is refused with 413.
    let chunk_data = "c".repeat(4_097);
    let chunked_raw = format!(
        "POST /v1/uploads/size_tok HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n{HEADER_TIMESTAMP_MS}: 200050\r\n{HEADER_SIGNATURE}: sha256:{}\r\n\r\n{:x}\r\n{chunk_data}\r\n0\r\n\r\n",
        "0".repeat(64),
        chunk_data.len()
    );
    let (st_up_413, _, body_up_413) = send_raw_http(addr, chunked_raw.as_bytes());
    assert_eq!(st_up_413, 413);
    let err_up: serde_json::Value = serde_json::from_slice(&body_up_413).expect("json");
    assert_eq!(err_up["code"], "payload_too_large");

    // 4. Oversized HTTP header block (> 2048 bytes) is refused with 431.
    let huge_header = "x".repeat(2_200);
    let oversized_head =
        format!("GET /healthz HTTP/1.1\r\nHost: localhost\r\nX-Noise: {huge_header}\r\n\r\n");
    let (st_431, _, body_431) = send_raw_http(addr, oversized_head.as_bytes());
    assert_eq!(st_431, 431);
    let err_head: serde_json::Value = serde_json::from_slice(&body_431).expect("json");
    assert_eq!(err_head["code"], "headers_too_large");

    // 5. In-process direct call also enforces payload size limits.
    let direct_resp = service.handle_request(&HttpRequest {
        method: "POST".to_string(),
        path: "/v1/webhooks/size_tok".to_string(),
        query: None,
        headers: vec![],
        body: vec![0u8; 1_025],
    });
    assert_eq!(direct_resp.status, 413);

    // Only the single exact-size webhook was stored.
    let counts = service.store_counts().expect("counts");
    assert_eq!(counts.callbacks, 1);
    assert_eq!(counts.uploads, 0);

    handle.shutdown().expect("shutdown");
}

#[test]
fn credential_redaction_via_af_redact_in_config_headers_and_audit() {
    let cfg = test_config();
    let debug_text = format!("{cfg:?}");
    assert!(
        !debug_text.contains(TEST_SECRET),
        "GatewayConfig Debug must redact signing_secret"
    );
    assert!(debug_text.contains("[redacted]"));

    let clock = Arc::new(TestClock::new(UtcInterval::new(300_000, 300_100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(cfg, clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "redact_tok", 1_000_000);

    let bearer_secret = "sk-proj-syntheticTokenValue998877665544332211";
    let github_pat = "ghp_SyntheticPatValue1234567890abcdef1234";
    let raw = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/redact_tok",
        300_050,
        Some("redact-1"),
        &[
            ("Authorization", &format!("Bearer {bearer_secret}")),
            ("X-Custom-Note", &format!("token={github_pat}")),
            ("X-Api-Key", "super-secret-api-key-value"),
        ],
        br#"{"ok":true}"#,
    );
    let (status, _, _) = send_raw_http(addr, &raw);
    assert_eq!(status, 202);

    let events = service.audit_events();
    assert_eq!(events.len(), 1);
    let serialized = serde_json::to_string(&events).expect("serialize audit events");
    assert!(!serialized.contains(bearer_secret));
    assert!(!serialized.contains(github_pat));
    assert!(!serialized.contains("super-secret-api-key-value"));
    assert!(!serialized.contains(TEST_SECRET));
    assert_eq!(
        events[0].headers.get("authorization").map(String::as_str),
        Some(REDACTED_VALUE)
    );
    assert_eq!(
        events[0].headers.get("x-af-signature").map(String::as_str),
        Some(REDACTED_VALUE)
    );
    assert_eq!(
        events[0].headers.get("x-api-key").map(String::as_str),
        Some(REDACTED_VALUE)
    );
    assert_eq!(
        events[0].headers.get("x-custom-note").map(String::as_str),
        Some(REDACTED_VALUE)
    );

    // Direct helper checks against af-redact rules.
    let redacted_map = redact_headers(&[
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "X-Forward".to_string(),
            "https://alice:hunter2@internal.example/hook".to_string(),
        ),
    ]);
    assert_eq!(
        redacted_map.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        redacted_map.get("x-forward").map(String::as_str),
        Some(REDACTED_VALUE)
    );

    let withheld = redact_diagnostic_bytes(b"Visit https://auth.openai.com/codex/device?code=ABCD");
    assert_eq!(withheld, af_redact::WITHHELD_LINE);

    handle.shutdown().expect("shutdown");
}

#[test]
fn concurrent_async_redeliveries_produce_identical_responses_and_single_side_effect() {
    let clock = Arc::new(TestClock::new(UtcInterval::new(400_000, 400_100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "concurrent_tok", 1_000_000);

    let payload = br#"{"job":"podcast-transcribe","id":7}"#;
    let raw = Arc::new(build_signed_request_bytes(
        "POST",
        "/v1/webhooks/concurrent_tok",
        400_050,
        Some("race-delivery-1"),
        &[],
        payload,
    ));

    let mut threads = Vec::new();
    for _ in 0..8 {
        let raw = Arc::clone(&raw);
        threads.push(thread::spawn(move || send_raw_http(addr, &raw)));
    }

    let results: Vec<(u16, String, Vec<u8>)> = threads
        .into_iter()
        .map(|t| t.join().expect("client thread"))
        .collect();

    let first_body = &results[0].2;
    for (status, _, body) in &results {
        assert_eq!(*status, 202);
        assert_eq!(body, first_body);
    }

    let counts = service.store_counts().expect("counts");
    assert_eq!(counts.callbacks, 1);
    assert_eq!(counts.redeliveries, 1);

    handle.shutdown().expect("shutdown");
}

#[test]
fn workspace_dependency_isolation_for_afl_connector_and_gateway() {
    let workspace_root = std::env::var_os("AF_WORKSPACE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .expect("workspace root")
                .to_path_buf()
        });
    let lock_text =
        std::fs::read_to_string(workspace_root.join("Cargo.lock")).expect("read Cargo.lock");

    // Parse [[package]] entries from Cargo.lock without adding an extra dev-dependency.
    let mut deps_by_pkg: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_name: Option<String> = None;
    let mut in_deps = false;
    for line in lock_text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            current_name = None;
            in_deps = false;
        } else if let Some(rest) = trimmed.strip_prefix("name = \"")
            && let Some(name) = rest.strip_suffix('"')
        {
            current_name = Some(name.to_string());
            deps_by_pkg.entry(name.to_string()).or_default();
        } else if trimmed == "dependencies = [" {
            in_deps = true;
        } else if in_deps && trimmed == "]" {
            in_deps = false;
        } else if in_deps
            && let Some(pkg) = &current_name
            && let Some(dep_quoted) = trimmed.strip_prefix('"')
            && let Some(dep_spec) = dep_quoted.split('"').next()
        {
            let dep_name = dep_spec.split_whitespace().next().unwrap_or(dep_spec);
            deps_by_pkg
                .entry(pkg.clone())
                .or_default()
                .push(dep_name.to_string());
        }
    }

    let transitive_deps = |root: &str| -> HashSet<String> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        if let Some(direct) = deps_by_pkg.get(root) {
            for dep in direct {
                if visited.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
        while let Some(pkg) = queue.pop_front() {
            if let Some(nexts) = deps_by_pkg.get(&pkg) {
                for next in nexts {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
        }
        visited
    };

    // 1. Zero direct or transitive dependency from crates/afl-* or crates/af-connector
    //    onto af-gateway or af-telemetry.
    let isolated_crates: Vec<String> = deps_by_pkg
        .keys()
        .filter(|name| name.starts_with("afl-") || name.as_str() == "af-connector")
        .cloned()
        .collect();
    assert!(
        !isolated_crates.is_empty(),
        "expected afl-* and af-connector crates in Cargo.lock"
    );
    for crate_name in &isolated_crates {
        let closure = transitive_deps(crate_name);
        assert!(
            !closure.contains("af-gateway"),
            "{crate_name} must not depend on af-gateway"
        );
        assert!(
            !closure.contains("af-telemetry"),
            "{crate_name} must not depend on af-telemetry"
        );
    }

    // 2. crates/af must remain decoupled from af-gateway.
    let af_closure = transitive_deps("af");
    assert!(
        !af_closure.contains("af-gateway"),
        "af CLI crate must not depend on af-gateway"
    );

    // 3. af-gateway itself must not depend on af-telemetry or tokio/axum/hyper/tonic.
    let gw_closure = transitive_deps("af-gateway");
    for forbidden in ["af-telemetry", "tokio", "axum", "hyper", "tonic"] {
        assert!(
            !gw_closure.contains(forbidden),
            "af-gateway must not depend on {forbidden}"
        );
    }
    assert!(
        gw_closure.contains("af-redact"),
        "af-gateway must depend on af-redact for credential scrubbing"
    );
}

#[test]
fn signed_callback_replays_through_the_runtime_store() {
    use af_contracts::afl_callback;

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("gateway.sqlite");
    let cfg = test_config();
    let clock = Arc::new(TestClock::new(UtcInterval::new(1_000, 1_100)));
    let gateway =
        GatewayService::new(cfg.clone(), clock, GatewayStore::open(&database).unwrap()).unwrap();

    let token = "early_wait";
    let mut runtime = afl_callback::attach(&database).unwrap();
    afl_callback::register_wait_token(
        &mut runtime,
        token,
        2_000,
        35_000,
        cfg.max_total_stored_bytes,
    )
    .unwrap();
    assert_eq!(
        afl_callback::wait_callback(&runtime, token, 2_000, 1024).unwrap(),
        None
    );
    drop(runtime);

    let path = format!("/v1/webhooks/{token}");
    let body = br#"{"status":"complete"}"#.to_vec();
    let sig = sign_request(
        &cfg.signing_secret,
        "POST",
        &path,
        1_050,
        None,
        Some("application/json"),
        &body,
    );
    let ingress = gateway.handle_request(&HttpRequest {
        method: "POST".into(),
        path,
        query: None,
        headers: vec![
            (HEADER_SIGNATURE.into(), sig),
            (HEADER_TIMESTAMP_MS.into(), "1050".into()),
            ("content-type".into(), "application/json".into()),
        ],
        body: body.clone(),
    });
    assert_eq!(ingress.status, 202);

    for _ in 0..2 {
        let runtime = afl_callback::attach(&database).unwrap();
        assert_eq!(
            afl_callback::wait_callback(&runtime, token, 1_099, 1024).unwrap(),
            None
        );
        assert!(matches!(
            afl_callback::wait_callback(&runtime, token, 1_100, 1),
            Err(afl_callback::Error::PayloadTooLarge { .. })
        ));
        assert_eq!(
            afl_callback::wait_callback(&runtime, token, 1_100, 1024)
                .unwrap()
                .as_deref(),
            Some(body.as_slice())
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess helper for the installed AFL suspend-wait tests"]
fn suspend_wait_ingress_process() {
    use std::io::BufRead;
    use std::time::{SystemTime, UNIX_EPOCH};

    let database = std::env::var_os("AF_FIXTURE_GATEWAY_DB").expect("private gateway database");
    let clock = Arc::new(TestClock::new(UtcInterval::new(0, 0)));
    let service = GatewayService::new(
        test_config(),
        clock.clone(),
        GatewayStore::open(Path::new(&database)).unwrap(),
    )
    .unwrap();
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service)
        .unwrap()
        .spawn()
        .unwrap();
    println!("gateway-fixture:ready");
    for request in std::io::stdin().lock().lines() {
        let request: serde_json::Value = serde_json::from_str(&request.unwrap()).unwrap();
        let token = request["token"].as_str().unwrap();
        let authenticated = request["authenticated"].as_bool().unwrap();
        let now = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        clock.set(UtcInterval::centered(now, 1));
        let body = serde_json::to_vec(&request["body"]).unwrap();
        let raw = build_signed_request_bytes_with_secret(
            if authenticated {
                TEST_SECRET
            } else {
                TEST_RUNTIME_SECRET
            },
            "POST",
            &format!("/v1/webhooks/{token}"),
            now,
            Some("suspend-wait-fixture"),
            &[],
            &body,
        );
        let (status, _, body) = send_raw_http(handle.local_addr(), &raw);
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        println!("gateway-fixture:{}", serde_json::json!([status, body]));
    }
    handle.shutdown().unwrap();
}

#[test]
fn daemon_horizon_registration_payload_delivery_consume_and_slew_pruning_boundary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("daemon-runtime.sqlite");
    let clock = Arc::new(TestClock::new(UtcInterval::new(10_000_000, 10_000_100)));

    let store = GatewayStore::open(&db_path).expect("open store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // 1. Webhook arriving before wait-token registration fails closed (404 unknown_wait_token).
    let payload = br#"{"event":"pr_merged","sha":"deadbeef"}"#;
    let (st_unreg, _, body_unreg) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/wait_tok_rt",
            10_000_050,
            Some("wh-rt-1"),
            &[("Content-Type", "application/json")],
            payload,
        ),
    );
    assert_eq!(st_unreg, 404);
    let unreg_json: serde_json::Value = serde_json::from_slice(&body_unreg).expect("unreg json");
    assert_eq!(unreg_json["code"], "unknown_wait_token");

    // Reject horizon request with margins below gateway policy (0 width / 0 slew).
    let weak_horizon = serde_json::to_vec(&serde_json::json!({
        "deadline_anchor_utc_hi_ms": 20_000_000u64,
        "reconcile_timeout_ms": 600_000u64,
        "cancel_grace_ms": 300_000u64,
        "grace_g_ms": 100_000u64,
        "max_slew_ppm": 0u64,
        "max_clock_width_ms": 0u64
    }))
    .expect("json");
    let (st_weak, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            "/v1/tokens/wait_tok_rt/horizon",
            10_000_050,
            None,
            &[("Content-Type", "application/json")],
            &weak_horizon,
        ),
    );
    assert_eq!(st_weak, 400);

    // 2. Runtime registers horizon via authenticated HTTP POST /v1/tokens/{token}/horizon.
    //    tail_ms = 600_000 + 300_000 + 100_000 = 1_000_000 ms; max_slew_ppm = 100_500 =>
    //    err_local = ceil(1_000_000 * 100_500 / 899_500) = 111_729 ms.
    let horizon_body = serde_json::json!({
        "deadline_anchor_utc_hi_ms": 20_000_000u64,
        "reconcile_timeout_ms": 600_000u64,
        "cancel_grace_ms": 300_000u64,
        "grace_g_ms": 100_000u64,
        "max_slew_ppm": 100_500u64,
        "max_clock_width_ms": 2_000u64
    });
    let horizon_bytes = serde_json::to_vec(&horizon_body).expect("json");
    let (st_h, _, body_h) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            "/v1/tokens/wait_tok_rt/horizon",
            10_000_050,
            None,
            &[("Content-Type", "application/json")],
            &horizon_bytes,
        ),
    );
    assert_eq!(st_h, 200);
    let h_json: serde_json::Value = serde_json::from_slice(&body_h).expect("horizon ack");
    let expected_retain = 20_000_000u64 + 1_000_000 + 111_729 + 2_000;
    assert_eq!(h_json["retention_until_utc_ms"], expected_retain);

    // 3. Now that wait_tok_rt is registered, the early webhook is acknowledged with 202.
    let (st_wh, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/wait_tok_rt",
            10_000_050,
            Some("wh-rt-1"),
            &[("Content-Type", "application/json")],
            payload,
        ),
    );
    assert_eq!(st_wh, 202);

    // 3. List callbacks to discover callback_id, then fetch exact payload bytes via HTTP.
    let (st_list, _, body_list) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/wait_tok_rt/callbacks",
            10_000_050,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_list, 200);
    let list_json: serde_json::Value = serde_json::from_slice(&body_list).expect("list json");
    let cb_id = list_json["callbacks"][0]["callback_id"]
        .as_str()
        .expect("callback_id")
        .to_string();

    let payload_path = format!("/v1/tokens/wait_tok_rt/callbacks/{cb_id}");
    // Ingress credential must NOT be able to fetch runtime callback payload.
    let (st_unauth_get, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes("GET", &payload_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_unauth_get, 401);

    let (st_get, _, body_get) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &payload_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_get, 200);
    assert_eq!(body_get, payload);

    // 4. Prune just inside the 111_729 ms slew margin (would have been prematurely pruned under
    //    the old 100_500 ms formula): callback MUST survive!
    clock.set(UtcInterval::new(expected_retain, expected_retain + 100));
    assert_eq!(service.prune_expired().expect("prune at boundary"), 0);

    // 5. Consume callback via authenticated HTTP POST .../consume and verify durability across restart.
    let consume_path = format!("/v1/tokens/wait_tok_rt/callbacks/{cb_id}/consume");
    let (st_cons, _, body_cons) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            &consume_path,
            expected_retain + 50,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_cons, 200);
    let cons_json: serde_json::Value = serde_json::from_slice(&body_cons).expect("consume json");
    assert_eq!(cons_json["consumed"], true);
    assert_eq!(cons_json["newly_consumed"], true);

    handle.shutdown().expect("shutdown");

    // Restart daemon on the same SQLite store: consumed callback is absent from unconsumed list,
    // and pruning strictly past expected_retain removes it.
    let store2 = GatewayStore::open(&db_path).expect("reopen store");
    let service2 = GatewayService::new(test_config(), clock.clone(), store2).expect("service2");
    assert!(
        service2
            .list_buffered_callbacks("wait_tok_rt", false)
            .expect("list unconsumed")
            .is_empty()
    );
    clock.set(UtcInterval::new(expected_retain + 1, expected_retain + 101));
    assert!(service2.prune_expired().expect("prune past horizon") >= 1);
}

#[test]
fn clock_sync_loss_and_recovery_fail_closed_across_healthz_ingress_and_pruning() {
    use af_gateway::ClockSource;
    use af_gateway::clock::SystemClock;

    // 1. TestClock loss and recovery of synchronization.
    let clock = Arc::new(TestClock::new(UtcInterval::new(500_000, 500_100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let (st_ok, _, _) = send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(st_ok, 200);

    register_test_token(&service, "sync_tok", 1_000_000);

    // Lose clock sync -> /healthz, ingress, and prune_expired all fail closed.
    clock.set_unsynchronized("ntp daemon lost upstream peers");
    let (st_503, _, body_503) =
        send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(st_503, 503);
    let err_json: serde_json::Value = serde_json::from_slice(&body_503).expect("err json");
    assert_eq!(err_json["code"], "clock_unsynchronized");

    let (st_ing, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/sync_tok",
            500_050,
            Some("sync-1"),
            &[],
            b"{}",
        ),
    );
    assert_eq!(st_ing, 503);
    assert!(service.prune_expired().is_err());

    // Recover clock sync -> /healthz and ingress succeed again.
    clock.set(UtcInterval::new(500_200, 500_300));
    let (st_rec, _, _) = send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(st_rec, 200);
    let (st_ing_ok, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/sync_tok",
            500_250,
            Some("sync-1"),
            &[],
            b"{}",
        ),
    );
    assert_eq!(st_ing_ok, 202);
    handle.shutdown().expect("shutdown");

    // 2. SystemClock::from_sync_file fails closed when missing/unsynchronized/unanchored/stale and recovers.
    let dir = tempfile::tempdir().expect("tempdir");
    let sync_file = dir.path().join("clock-sync.json");
    let sys_clock =
        SystemClock::from_sync_file(&sync_file, 10_000, af_gateway::config::DEFAULT_MAX_SLEW_PPM)
            .expect("valid system clock config");
    assert!(
        sys_clock.utc_interval().is_err(),
        "missing file must fail closed"
    );

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("epoch")
        .as_millis() as u64;
    let boot_ms = SystemClock::current_boottime_ms().expect("boottime");
    let boot_id = SystemClock::current_boot_id().expect("boot_id");
    std::fs::write(
        &sync_file,
        format!(
            r#"{{"synchronized":false,"utc_half_uncertainty_ms":50,"observed_unix_ms":{now_ms},"observed_boottime_ms":{boot_ms},"boot_id":"{boot_id}"}}"#
        ),
    )
    .expect("write unsynced");
    assert!(
        sys_clock.utc_interval().is_err(),
        "synchronized=false must fail closed"
    );

    // Unanchored observation (missing observed_boottime_ms) must fail closed.
    std::fs::write(
        &sync_file,
        format!(
            r#"{{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":{now_ms},"boot_id":"{boot_id}"}}"#
        ),
    )
    .expect("write unanchored");
    assert!(
        sys_clock.utc_interval().is_err(),
        "unanchored sync file must fail closed"
    );

    std::fs::write(
        &sync_file,
        format!(
            r#"{{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":{now_ms},"observed_boottime_ms":{boot_ms},"boot_id":"{boot_id}"}}"#
        ),
    )
    .expect("write synced");
    let interval = sys_clock.utc_interval().expect("synced clock interval");
    assert!(interval.width_ms().expect("width") >= 100);
}

#[test]
fn daemon_upload_runtime_listing_retrieval_and_consume_lifecycle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("daemon-uploads.sqlite");
    let clock = Arc::new(TestClock::new(UtcInterval::new(10_000_000, 10_000_100)));

    let store = GatewayStore::open(&db_path).expect("open store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // 1. Pre-register token and accept upload via POST /v1/uploads/{token}.
    register_test_token(&service, "upload_tok_1", 20_000_000);
    let payload = b"\x00\x01binary-upload-payload-xyz\xff";
    let (st_up, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/uploads/upload_tok_1",
            10_000_050,
            Some("up-deliv-1"),
            &[("Content-Type", "application/octet-stream")],
            payload,
        ),
    );
    assert_eq!(st_up, 201);

    // 2. Ingress secret must NOT authorize runtime upload listing.
    let (st_unauth_list, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "GET",
            "/v1/tokens/upload_tok_1/uploads",
            10_000_050,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_unauth_list, 401);

    // 3. Runtime lists unconsumed uploads for the token.
    let (st_list, _, body_list) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/upload_tok_1/uploads",
            10_000_050,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_list, 200);
    let list_json: serde_json::Value = serde_json::from_slice(&body_list).expect("uploads json");
    assert_eq!(list_json["schema"], "af-gateway/uploads@1");
    assert_eq!(list_json["uploads"].as_array().unwrap().len(), 1);
    let upload_id = list_json["uploads"][0]["upload_id"]
        .as_str()
        .expect("upload_id")
        .to_string();
    assert_eq!(list_json["uploads"][0]["size_bytes"], payload.len());
    assert_eq!(list_json["uploads"][0]["consumed"], false);

    // 4. Runtime retrieves exact upload payload bytes; wrong token or ingress secret is rejected.
    let payload_path = format!("/v1/tokens/upload_tok_1/uploads/{upload_id}");
    let (st_unauth_get, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes("GET", &payload_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_unauth_get, 401);

    let wrong_tok_path = format!("/v1/tokens/other_tok/uploads/{upload_id}");
    let (st_wrong_tok, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &wrong_tok_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_wrong_tok, 404);

    let (st_get, _, body_get) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &payload_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_get, 200);
    assert_eq!(body_get, payload);

    // 5. Runtime marks upload consumed; repeated consume is idempotent.
    let consume_path = format!("/v1/tokens/upload_tok_1/uploads/{upload_id}/consume");
    let (st_cons1, _, body_cons1) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("POST", &consume_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_cons1, 200);
    let cons1_json: serde_json::Value = serde_json::from_slice(&body_cons1).expect("consume1");
    assert_eq!(cons1_json["schema"], "af-gateway/upload-consume@1");
    assert_eq!(cons1_json["consumed"], true);
    assert_eq!(cons1_json["newly_consumed"], true);

    let (st_cons2, _, body_cons2) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("POST", &consume_path, 10_000_050, None, &[], b""),
    );
    assert_eq!(st_cons2, 200);
    let cons2_json: serde_json::Value = serde_json::from_slice(&body_cons2).expect("consume2");
    assert_eq!(cons2_json["consumed"], true);
    assert_eq!(cons2_json["newly_consumed"], false);

    // Unconsumed listing is now empty.
    let (st_list_after, _, body_list_after) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/upload_tok_1/uploads",
            10_000_050,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_list_after, 200);
    let list_after_json: serde_json::Value =
        serde_json::from_slice(&body_list_after).expect("list after");
    assert!(list_after_json["uploads"].as_array().unwrap().is_empty());

    handle.shutdown().expect("shutdown");

    // Restart on same SQLite store: consumed state is durable.
    let store2 = GatewayStore::open(&db_path).expect("reopen store");
    let service2 = GatewayService::new(test_config(), clock, store2).expect("service2");
    assert!(
        service2
            .list_uploads("upload_tok_1", false)
            .expect("unconsumed uploads")
            .is_empty()
    );
    assert_eq!(
        service2
            .list_uploads("upload_tok_1", true)
            .expect("all uploads")
            .len(),
        1
    );
}

#[test]
fn reactor_healthz_stays_responsive_while_sqlite_store_blocks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("blocking-store.sqlite");
    let clock = Arc::new(TestClock::new(UtcInterval::new(500_000, 500_100)));

    let store = GatewayStore::open(&db_path).expect("open store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "blocking_tok", 1_000_000);

    // Acquire an exclusive SQLite lock from a second connection so the gateway's SQLite commit
    // blocks inside SQLite's busy_timeout on a worker thread.
    let locker = rusqlite::Connection::open(&db_path).expect("open locker conn");
    locker
        .execute_batch("BEGIN EXCLUSIVE;")
        .expect("acquire exclusive sqlite lock");

    let webhook_raw = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/blocking_tok",
        500_050,
        Some("blocked-1"),
        &[],
        br#"{"blocked":true}"#,
    );
    let writer_thread = thread::spawn(move || send_raw_http(addr, &webhook_raw));

    // Give the webhook request time to enter SQLite and block on the lock.
    thread::sleep(Duration::from_millis(80));

    // While SQLite is exclusively locked, /healthz MUST respond immediately without blocking.
    let started = std::time::Instant::now();
    let (health_status, _, _) =
        send_raw_http(addr, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let health_elapsed = started.elapsed();
    assert_eq!(health_status, 200);
    assert!(
        health_elapsed < Duration::from_millis(300),
        "reactor was blocked by SQLite store: /healthz took {health_elapsed:?}"
    );

    // Release the SQLite lock and verify the in-flight webhook completes cleanly.
    locker.execute_batch("ROLLBACK;").expect("release lock");
    drop(locker);

    let (wh_status, _, _) = writer_thread.join().expect("writer thread");
    assert_eq!(wh_status, 202);
    assert_eq!(service.store_counts().expect("counts").callbacks, 1);

    handle.shutdown().expect("shutdown");
}

#[test]
fn redelivery_retained_and_replayed_after_prune_while_signature_valid() {
    let t0 = 1_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let mut cfg = test_config();
    // Configure max_skew_ms (60s) strictly larger than the registered token horizon (10s)
    // to exercise the signature acceptance window bound.
    cfg.max_skew_ms = 60_000;
    cfg.max_clock_width_ms = 2_000;

    let service = GatewayService::new(cfg, clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // Register a short horizon that expires at ~t0 + 10s (much earlier than t0 + 60s skew window).
    let short_horizon = RetentionHorizon {
        deadline_anchor_utc_hi_ms: t0 + 5_000,
        reconcile_timeout_ms: 1_000,
        cancel_grace_ms: 1_000,
        grace_g_ms: 1_000,
        max_slew_ppm: 100_500,
        max_clock_width_ms: 2_000,
    };
    let registered_retain = service
        .register_wait_token("sig_window_tok", short_horizon)
        .expect("register short horizon");
    assert!(registered_retain < t0 + 20_000);

    // Send an authenticated webhook signed at ts = t0.
    let signed_req = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/sig_window_tok",
        t0,
        Some("sig-window-1"),
        &[],
        br#"{"step":"once"}"#,
    );
    let (st1, _, body1) = send_raw_http(addr, &signed_req);
    assert_eq!(st1, 202);

    // Advance past registered_horizon (~10s), while ts = t0 is STILL valid within W
    // (t0 + 30s - 60s <= t0).
    clock.set(UtcInterval::new(t0 + 30_000, t0 + 30_100));
    assert_eq!(
        service
            .prune_expired()
            .expect("prune while signature valid"),
        0,
        "redelivery evidence must not be pruned while its signature remains valid"
    );

    // Replaying the exact same still-valid signed request MUST replay the original response
    // with zero duplicate side effects.
    let (st2, _, body2) = send_raw_http(addr, &signed_req);
    assert_eq!(st2, 202);
    assert_eq!(body2, body1);
    let counts = service.store_counts().expect("counts");
    assert_eq!(counts.callbacks, 1);
    assert_eq!(counts.redeliveries, 1);

    // Advance strictly past ts + max_skew_ms + max_clock_width_ms: signature is now rejected,
    // and pruning removes the expired records cleanly.
    let past_signature = t0 + 60_000 + 2_000 + 1;
    clock.set(UtcInterval::new(past_signature, past_signature + 100));
    let (st_expired, _, _) = send_raw_http(addr, &signed_req);
    assert_eq!(st_expired, 401);
    assert!(
        service
            .prune_expired()
            .expect("prune after signature expiry")
            >= 2
    );
    let counts_after = service.store_counts().expect("counts after prune");
    assert_eq!(counts_after.callbacks, 0);
    assert_eq!(counts_after.redeliveries, 0);

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_total_capacity_exhaustion_idempotent_replay_and_recovery() {
    let t0 = 2_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let mut cfg = test_config();
    // Allow 2 registered wait_tokens (~534 bytes) + 1 delivery (~1_650 bytes with metadata),
    // but refuse a 2nd delivery under max_total_stored_bytes.
    cfg.max_total_stored_bytes = 2_600;
    cfg.max_skew_ms = 5_000;

    let service = GatewayService::new(cfg, clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // Pre-register both wait tokens before ingress.
    let horizon1 = RetentionHorizon {
        deadline_anchor_utc_hi_ms: t0 + 10_000,
        reconcile_timeout_ms: 1_000,
        cancel_grace_ms: 1_000,
        grace_g_ms: 1_000,
        max_slew_ppm: 100_500,
        max_clock_width_ms: 2_000,
    };
    let retain1 = service
        .register_wait_token("cap_tok_1", horizon1)
        .expect("register cap_tok_1");
    let horizon2 = RetentionHorizon {
        deadline_anchor_utc_hi_ms: t0 + 30_000,
        reconcile_timeout_ms: 1_000,
        cancel_grace_ms: 1_000,
        grace_g_ms: 1_000,
        max_slew_ppm: 100_500,
        max_clock_width_ms: 2_000,
    };
    service
        .register_wait_token("cap_tok_2", horizon2)
        .expect("register cap_tok_2");

    // 1. First delivery succeeds.
    let payload1 = vec![b'a'; 500];
    let req1 = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/cap_tok_1",
        t0 + 50,
        Some("cap-1"),
        &[],
        &payload1,
    );
    let (st1, _, body1) = send_raw_http(addr, &req1);
    assert_eq!(st1, 202);

    // 2. Second delivery exceeds max_total_stored_bytes -> 507 Insufficient Storage.
    let payload2 = vec![b'b'; 500];
    let req2 = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/cap_tok_2",
        t0 + 50,
        Some("cap-2"),
        &[],
        &payload2,
    );
    let (st_full, _, body_full) = send_raw_http(addr, &req2);
    assert_eq!(st_full, 507);
    let err_full: serde_json::Value = serde_json::from_slice(&body_full).expect("507 json");
    assert_eq!(err_full["code"], "capacity_exhausted");
    assert_eq!(service.store_counts().expect("counts").callbacks, 1);

    // 3. Idempotent replay of req1 MUST still succeed even while total storage is full.
    let (st_replay, _, body_replay) = send_raw_http(addr, &req1);
    assert_eq!(st_replay, 202);
    assert_eq!(body_replay, body1);

    // 4. Consume and prune past retain1 -> expired cap_tok_1 + its delivery are pruned and capacity recovers.
    let cb_id = service
        .list_callback_summaries("cap_tok_1", false, 10, None)
        .expect("summaries")
        .items[0]
        .callback_id
        .clone();
    assert!(service.mark_callback_consumed(&cb_id).expect("consume"));
    clock.set(UtcInterval::new(retain1 + 1, retain1 + 101));
    assert!(service.prune_expired().expect("prune") >= 3);
    assert_eq!(service.store_counts().expect("counts").callbacks, 0);

    // 5. Now a delivery for still-active cap_tok_2 succeeds!
    let req2_after = build_signed_request_bytes(
        "POST",
        "/v1/webhooks/cap_tok_2",
        retain1 + 50,
        Some("cap-2"),
        &[],
        &payload2,
    );
    let (st2_ok, _, _) = send_raw_http(addr, &req2_after);
    assert_eq!(st2_ok, 202);

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_paginated_summary_listing_for_uploads_and_callbacks() {
    let t0 = 3_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // Commit 5 uploads and 5 callbacks with distinct sizes and timestamps.
    register_test_token(&service, "page_tok_http", t0 + 1_000_000);
    for i in 0..5u64 {
        clock.set(UtcInterval::new(t0 + i * 10, t0 + i * 10 + 100));
        let up_body = vec![b'u'; (i as usize + 1) * 32];
        let (st_u, _, _) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                "/v1/uploads/page_tok_http",
                t0 + i * 10 + 50,
                Some(&format!("up-{i}")),
                &[("Content-Type", "application/octet-stream")],
                &up_body,
            ),
        );
        assert_eq!(st_u, 201);

        let cb_body = format!(
            "{{\"seq\":{i},\"pad\":\"{}\"}}",
            "x".repeat(i as usize * 10)
        );
        let (st_c, _, _) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                "/v1/webhooks/page_tok_http",
                t0 + i * 10 + 50,
                Some(&format!("cb-{i}")),
                &[],
                cb_body.as_bytes(),
            ),
        );
        assert_eq!(st_c, 202);
    }

    // Page through all 5 uploads with limit=2.
    let mut seen_uploads = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let path = match &cursor {
            Some(c) => format!("/v1/tokens/page_tok_http/uploads?limit=2&after_id={c}"),
            None => "/v1/tokens/page_tok_http/uploads?limit=2".to_string(),
        };
        let (st, _, body) = send_raw_http(
            addr,
            &build_signed_runtime_request_bytes("GET", &path, t0 + 90, None, &[], b""),
        );
        assert_eq!(st, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).expect("uploads page json");
        let arr = json["uploads"].as_array().expect("uploads array");
        assert!(arr.len() <= 2);
        for item in arr {
            seen_uploads.push((
                item["upload_id"].as_str().unwrap().to_string(),
                item["size_bytes"].as_u64().unwrap(),
            ));
        }
        if json["has_more"].as_bool().unwrap() {
            cursor = Some(json["next_after_id"].as_str().unwrap().to_string());
        } else {
            assert!(json.get("next_after_id").is_none());
            break;
        }
    }
    assert_eq!(seen_uploads.len(), 5);
    assert_eq!(
        seen_uploads.iter().map(|(_, sz)| *sz).collect::<Vec<_>>(),
        vec![32, 64, 96, 128, 160]
    );

    // Individual upload payload retrieval still returns exact payload bytes.
    let first_up_path = format!("/v1/tokens/page_tok_http/uploads/{}", seen_uploads[0].0);
    let (st_get_u, _, body_get_u) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &first_up_path, t0 + 90, None, &[], b""),
    );
    assert_eq!(st_get_u, 200);
    assert_eq!(body_get_u, vec![b'u'; 32]);

    // Page through all 5 callbacks with limit=2.
    let mut seen_callbacks = Vec::new();
    let mut cb_cursor: Option<String> = None;
    loop {
        let path = match &cb_cursor {
            Some(c) => format!("/v1/tokens/page_tok_http/callbacks?limit=2&after_id={c}"),
            None => "/v1/tokens/page_tok_http/callbacks?limit=2".to_string(),
        };
        let (st, _, body) = send_raw_http(
            addr,
            &build_signed_runtime_request_bytes("GET", &path, t0 + 90, None, &[], b""),
        );
        assert_eq!(st, 200);
        let json: serde_json::Value = serde_json::from_slice(&body).expect("callbacks page json");
        let arr = json["callbacks"].as_array().expect("callbacks array");
        assert!(arr.len() <= 2);
        for item in arr {
            seen_callbacks.push(item["callback_id"].as_str().unwrap().to_string());
        }
        if json["has_more"].as_bool().unwrap() {
            cb_cursor = Some(json["next_after_id"].as_str().unwrap().to_string());
        } else {
            break;
        }
    }
    assert_eq!(seen_callbacks.len(), 5);

    // Invalid limit=0 and unknown query param return 400 Bad Request.
    let (st_zero, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/page_tok_http/uploads?limit=0",
            t0 + 90,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_zero, 400);

    let (st_bad_key, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/page_tok_http/callbacks?bogus=1",
            t0 + 90,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_bad_key, 400);

    let (st_bad_cursor, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/page_tok_http/uploads?after_id=upload-nonexistent",
            t0 + 90,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_bad_cursor, 400);

    handle.shutdown().expect("shutdown");
}

#[test]
fn content_type_is_covered_by_hmac_signature_and_redelivery_conflict() {
    let t0 = 4_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let path = "/v1/webhooks/ct_tok_1";
    register_test_token(&service, "ct_tok_1", t0 + 1_000_000);
    let body = br#"{"hello":"world"}"#;

    // 1. Tampering with Content-Type without re-signing fails with 401 Unauthorized.
    let sig_for_json = sign_request(
        TEST_SECRET,
        "POST",
        path,
        t0 + 50,
        Some("ct-deliv-1"),
        Some("application/json"),
        body,
    );
    let tampered_raw = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: {sig_for_json}\r\n{HEADER_DELIVERY_ID}: ct-deliv-1\r\n\r\n",
        body.len(),
        t0 + 50
    );
    let mut tampered_bytes = tampered_raw.into_bytes();
    tampered_bytes.extend_from_slice(body);
    let (st_tampered, _, _) = send_raw_http(addr, &tampered_bytes);
    assert_eq!(st_tampered, 401);
    assert_eq!(service.store_counts().expect("counts").callbacks, 0);

    // 2. Validly signed delivery with mixed-case Content-Type succeeds and canonicalizes
    //    (lowercasing type/subtype and parameter names while preserving parameter value case).
    let (st_ok, _, ack_body) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            t0 + 50,
            Some("ct-deliv-1"),
            &[("Content-Type", "Application/JSON ; Charset=UTF-8")],
            body,
        ),
    );
    assert_eq!(st_ok, 202);

    // 3. Replaying with canonically equivalent Content-Type replays identically.
    let (st_replay, _, replay_body) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            t0 + 60,
            Some("ct-deliv-1"),
            &[("Content-Type", "application/json; charset=UTF-8")],
            body,
        ),
    );
    assert_eq!(st_replay, 202);
    assert_eq!(replay_body, ack_body);

    // 4. Replaying the same delivery_id + same body with a DIFFERENT validly signed Content-Type -> 409 Conflict!
    let (st_conflict, _, conflict_body) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            t0 + 70,
            Some("ct-deliv-1"),
            &[("Content-Type", "text/plain")],
            body,
        ),
    );
    assert_eq!(st_conflict, 409);
    let conflict_json: serde_json::Value = serde_json::from_slice(&conflict_body).expect("json");
    assert_eq!(conflict_json["code"], "redelivery_conflict");

    // 5. Request omitting Content-Type signs and verifies against canonical application/octet-stream.
    let sig_default = sign_request(
        TEST_SECRET,
        "POST",
        path,
        t0 + 80,
        Some("ct-default-1"),
        None,
        b"raw-bytes",
    );
    let mut no_ct_raw = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: {sig_default}\r\n{HEADER_DELIVERY_ID}: ct-default-1\r\n\r\n",
        t0 + 80
    )
    .into_bytes();
    no_ct_raw.extend_from_slice(b"raw-bytes");
    let (st_default, _, _) = send_raw_http(addr, &no_ct_raw);
    assert_eq!(st_default, 202);

    let summaries = service
        .list_callback_summaries("ct_tok_1", false, 10, None)
        .expect("summaries")
        .items;
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].content_type, "application/json; charset=UTF-8");
    assert_eq!(summaries[1].content_type, "application/octet-stream");

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_content_type_preserves_parameter_case_quoted_semicolons_and_rejects_malformed() {
    let t0 = 5_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let path = "/v1/uploads/ct_case_tok";
    register_test_token(&service, "ct_case_tok", t0 + 1_000_000);
    let body = b"--AaB03x\r\npayload\r\n--AaB03x--";

    // 1. Multipart boundary case is preserved through signing, storage, and retrieval.
    let (st1, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            t0 + 50,
            Some("mp-1"),
            &[("Content-Type", "Multipart/Form-Data; Boundary=AaB03x")],
            body,
        ),
    );
    assert_eq!(st1, 201);

    // Tampering boundary case AaB03x -> aab03x without re-signing fails with 401.
    let sig_mixed = sign_request(
        TEST_SECRET,
        "POST",
        path,
        t0 + 55,
        Some("mp-tamper"),
        Some("multipart/form-data; boundary=AaB03x"),
        body,
    );
    let mut tampered = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=aab03x\r\nContent-Length: {}\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: {sig_mixed}\r\n{HEADER_DELIVERY_ID}: mp-tamper\r\n\r\n",
        body.len(),
        t0 + 55
    )
    .into_bytes();
    tampered.extend_from_slice(body);
    let (st_tamper, _, _) = send_raw_http(addr, &tampered);
    assert_eq!(st_tamper, 401);

    // Quoted parameter with embedded ';' and escaped quotes/backslashes is preserved verbatim.
    let quoted_ct = r#"Text/Plain; Note="Keep;Case=\"Yes\";Path=C:\\Temp""#;
    let (st2, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            path,
            t0 + 60,
            Some("quoted-1"),
            &[("Content-Type", quoted_ct)],
            b"hello",
        ),
    );
    assert_eq!(st2, 201);

    // Retrieve stored uploads and confirm canonicalized Content-Type preserves exact parameter values.
    let summaries = service
        .list_upload_summaries("ct_case_tok", false, 10, None)
        .expect("summaries")
        .items;
    assert_eq!(summaries.len(), 2);
    assert_eq!(
        summaries[0].content_type,
        "multipart/form-data; boundary=AaB03x"
    );
    assert_eq!(
        summaries[1].content_type,
        r#"text/plain; note="Keep;Case=\"Yes\";Path=C:\\Temp""#
    );

    let get_path = format!("/v1/tokens/ct_case_tok/uploads/{}", summaries[0].upload_id);
    let (st_get, resp_head, resp_body) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &get_path, t0 + 70, None, &[], b""),
    );
    assert_eq!(st_get, 200);
    assert_eq!(resp_body, body);
    assert!(
        resp_head.contains("Content-Type: multipart/form-data; boundary=AaB03x\r\n"),
        "expected exact case-preserved Content-Type in response headers, got:\n{resp_head}"
    );

    // Malformed Content-Type (> 1024 bytes or invalid RFC 9110 syntax) returns 400 Bad Request.
    let too_long_ct = format!(
        "text/plain; p={}",
        "x".repeat(af_gateway::MAX_CONTENT_TYPE_BYTES)
    );
    let bad_req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {too_long_ct}\r\nContent-Length: 2\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: sha256:{}\r\n\r\nhi",
        t0 + 70,
        "0".repeat(64)
    );
    let (st_long, _, _) = send_raw_http(addr, bad_req.as_bytes());
    assert_eq!(st_long, 400);

    let malformed_req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain; note=\"unterminated\r\nContent-Length: 2\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: sha256:{}\r\n\r\nhi",
        t0 + 70,
        "0".repeat(64)
    );
    let (st_malformed, _, _) = send_raw_http(addr, malformed_req.as_bytes());
    assert_eq!(st_malformed, 400);

    handle.shutdown().expect("shutdown");
}

#[test]
fn unregistered_and_expired_tokens_fail_closed_and_registered_multi_day_horizon_survives_pruning() {
    let t0 = 6_000_000u64;
    let one_day_ms = 86_400_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let mut cfg = test_config();
    cfg.max_skew_ms = 20_000;
    cfg.max_clock_width_ms = 2_000;

    let service = GatewayService::new(cfg, clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // (a) Ingress webhook AND upload for an unregistered token MUST fail closed (404 unknown_wait_token),
    //     NOT persist any callback/upload/redelivery row, and NOT consume any storage.
    let payload = vec![b'a'; 500];
    let (st_wh_unreg, _, body_wh_unreg) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/unreg_fail_closed",
            t0 + 50,
            Some("unreg-wh-1"),
            &[],
            &payload,
        ),
    );
    assert_eq!(st_wh_unreg, 404);
    let err_wh: serde_json::Value = serde_json::from_slice(&body_wh_unreg).expect("err wh json");
    assert_eq!(err_wh["code"], "unknown_wait_token");

    let (st_up_unreg, _, body_up_unreg) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/uploads/unreg_fail_closed",
            t0 + 50,
            Some("unreg-up-1"),
            &[("Content-Type", "application/octet-stream")],
            &payload,
        ),
    );
    assert_eq!(st_up_unreg, 404);
    let err_up: serde_json::Value = serde_json::from_slice(&body_up_unreg).expect("err up json");
    assert_eq!(err_up["code"], "unknown_wait_token");

    let counts_unreg = service.store_counts().expect("counts");
    assert_eq!(counts_unreg.callbacks, 0);
    assert_eq!(counts_unreg.uploads, 0);
    assert_eq!(counts_unreg.redeliveries, 0);
    assert_eq!(
        service.storage_usage().expect("usage").total_stored_bytes,
        0
    );

    // (b) Runtime registers a multi-day authoritative horizon (7 days in the future) via HTTP
    //     BEFORE external RPC dispatch. Early webhook and early upload arriving immediately
    //     are acknowledged and survive pruning across multiple days (far past 1 hour) all the way
    //     through the full registered reconciliation horizon.
    let multi_day_horizon = serde_json::json!({
        "deadline_anchor_utc_hi_ms": t0 + 7 * one_day_ms,
        "reconcile_timeout_ms": 120_000u64,
        "cancel_grace_ms": 30_000u64,
        "grace_g_ms": 60_000u64,
        "max_slew_ppm": 100_500u64,
        "max_clock_width_ms": 2_000u64
    });
    let h_bytes = serde_json::to_vec(&multi_day_horizon).expect("horizon json");
    let (st_reg, _, body_reg) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            "/v1/tokens/multi_day_tok/horizon",
            t0 + 50,
            None,
            &[],
            &h_bytes,
        ),
    );
    assert_eq!(st_reg, 200);
    let reg_json: serde_json::Value = serde_json::from_slice(&body_reg).expect("reg ack");
    let retain_until = reg_json["retention_until_utc_ms"].as_u64().unwrap();
    assert!(retain_until > t0 + 7 * one_day_ms);

    let (st_wh_ok, _, body_wh_ok) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/multi_day_tok",
            t0 + 60,
            Some("early-wh-days"),
            &[],
            &payload,
        ),
    );
    assert_eq!(st_wh_ok, 202);
    let wh_ack: serde_json::Value = serde_json::from_slice(&body_wh_ok).expect("wh ack");
    assert_eq!(wh_ack["retention_until_utc_ms"], retain_until);

    let (st_up_ok, _, body_up_ok) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/uploads/multi_day_tok",
            t0 + 60,
            Some("early-up-days"),
            &[("Content-Type", "application/octet-stream")],
            &payload,
        ),
    );
    assert_eq!(st_up_ok, 201);
    let up_ack: serde_json::Value = serde_json::from_slice(&body_up_ok).expect("up ack");
    assert_eq!(up_ack["retention_until_utc_ms"], retain_until);

    // Advance clock by 3 days (well past any 1-hour buffer) -> prune_expired MUST remove 0 records.
    clock.set(UtcInterval::new(
        t0 + 3 * one_day_ms,
        t0 + 3 * one_day_ms + 100,
    ));
    assert_eq!(service.prune_expired().expect("prune after 3 days"), 0);
    assert_eq!(service.store_counts().expect("counts").callbacks, 1);
    assert_eq!(service.store_counts().expect("counts").uploads, 1);
    assert_eq!(service.store_counts().expect("counts").redeliveries, 2);

    // Advance to exact registered horizon boundary -> still 0 records pruned.
    clock.set(UtcInterval::new(retain_until, retain_until + 100));
    assert_eq!(service.prune_expired().expect("prune at boundary"), 0);

    // Advance 1 ms strictly past the registered horizon:
    // BEFORE pruning runs, a new ingress delivery for this expired token MUST fail closed!
    clock.set(UtcInterval::new(retain_until + 1, retain_until + 101));
    let (st_exp_ing, _, body_exp_ing) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/multi_day_tok",
            retain_until + 50,
            Some("late-after-expiry"),
            &[],
            b"{}",
        ),
    );
    assert_eq!(st_exp_ing, 404);
    let err_exp: serde_json::Value = serde_json::from_slice(&body_exp_ing).expect("err exp json");
    assert_eq!(err_exp["code"], "unknown_wait_token");

    // Pruning now reclaims the expired callback, upload, 2 redeliveries, and the wait_tokens row.
    assert_eq!(service.prune_expired().expect("prune past horizon"), 5);
    let counts_after = service.store_counts().expect("counts after prune");
    assert_eq!(counts_after.callbacks, 0);
    assert_eq!(counts_after.uploads, 0);
    assert_eq!(counts_after.redeliveries, 0);
    assert_eq!(
        service
            .storage_usage()
            .expect("usage after prune")
            .total_stored_bytes,
        0
    );

    handle.shutdown().expect("shutdown");
}

#[test]
fn large_content_type_headers_counted_against_storage_capacity() {
    let t0 = 7_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let mut cfg = test_config();
    cfg.max_header_bytes = 4_096;
    // Budget fits 2 wait_tokens (~530 bytes) + 1 tiny-payload delivery with a ~1000-byte Content-Type
    // (~3_200 bytes total because Content-Type is persisted in BOTH buffered_callbacks and redeliveries),
    // but MUST reject a 2nd delivery under max_total_stored_bytes.
    cfg.max_total_stored_bytes = 4_500;

    let service = GatewayService::new(cfg, clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "ct_cap_1", t0 + 1_000_000);
    register_test_token(&service, "ct_cap_2", t0 + 1_000_000);

    let large_ct = format!("text/plain; pad={}", "A".repeat(980));
    assert!(large_ct.len() <= af_gateway::MAX_CONTENT_TYPE_BYTES);

    let (st1, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/ct_cap_1",
            t0 + 50,
            Some("ct-cap-d1"),
            &[("Content-Type", &large_ct)],
            b"ok",
        ),
    );
    assert_eq!(st1, 202);
    let usage1 = service.storage_usage().expect("usage");
    // Must account for large_ct in BOTH buffered_callbacks and redeliveries (> 2 * 980 bytes).
    assert!(
        usage1.total_stored_bytes > (large_ct.len() as u64) * 2,
        "expected total_stored_bytes ({}) to count Content-Type in both tables (> {})",
        usage1.total_stored_bytes,
        (large_ct.len() as u64) * 2
    );

    // Second tiny-payload delivery with large Content-Type MUST be rejected with 507.
    let (st2, _, body2) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/ct_cap_2",
            t0 + 55,
            Some("ct-cap-d2"),
            &[("Content-Type", &large_ct)],
            b"ok",
        ),
    );
    assert_eq!(st2, 507);
    let err2: serde_json::Value = serde_json::from_slice(&body2).expect("json");
    assert_eq!(err2["code"], "capacity_exhausted");

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_pagination_monotonic_seq_does_not_skip_concurrent_earlier_timestamp_delivery() {
    let t0 = 8_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0 + 100, t0 + 200)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    // Commit 3 callbacks at t0+100, t0+110, t0+120.
    register_test_token(&service, "seq_tok", t0 + 1_000_000);
    for i in 0..3u64 {
        clock.set(UtcInterval::new(t0 + 100 + i * 10, t0 + 200 + i * 10));
        let (st, _, _) = send_raw_http(
            addr,
            &build_signed_request_bytes(
                "POST",
                "/v1/webhooks/seq_tok",
                t0 + 150 + i * 10,
                Some(&format!("cb-{i}")),
                &[],
                format!("{{\"i\":{i}}}").as_bytes(),
            ),
        );
        assert_eq!(st, 202);
    }

    // Fetch page 1 (limit=2).
    let (st_p1, _, body_p1) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "GET",
            "/v1/tokens/seq_tok/callbacks?limit=2",
            t0 + 170,
            None,
            &[],
            b"",
        ),
    );
    assert_eq!(st_p1, 200);
    let p1: serde_json::Value = serde_json::from_slice(&body_p1).expect("p1");
    assert_eq!(p1["callbacks"].as_array().unwrap().len(), 2);
    assert_eq!(p1["has_more"], true);
    let next_seq = p1["next_after_seq"].as_u64().expect("next_after_seq");
    let next_id = p1["next_after_id"]
        .as_str()
        .expect("next_after_id")
        .to_string();

    // Now simulate a concurrent delivery whose clock sample was EARLIER (t0 + 10) committing AFTER page 1.
    clock.set(UtcInterval::new(t0 + 10, t0 + 20));
    let (st_late, _, _) = send_raw_http(
        addr,
        &build_signed_request_bytes(
            "POST",
            "/v1/webhooks/seq_tok",
            t0 + 15,
            Some("cb-earlier-ts"),
            &[],
            br#"{"i":"earlier-ts"}"#,
        ),
    );
    assert_eq!(st_late, 202);

    // Fetch page 2 via after_seq: MUST include both cb-2 AND cb-earlier-ts!
    let p2_seq_path = format!("/v1/tokens/seq_tok/callbacks?limit=5&after_seq={next_seq}");
    let (st_p2, _, body_p2) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &p2_seq_path, t0 + 15, None, &[], b""),
    );
    assert_eq!(st_p2, 200);
    let p2: serde_json::Value = serde_json::from_slice(&body_p2).expect("p2");
    let p2_ids: Vec<&str> = p2["callbacks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["delivery_id"].as_str().unwrap())
        .collect();
    assert_eq!(p2_ids, vec!["cb-2", "cb-earlier-ts"]);
    assert!(
        p2["callbacks"][1]["seq"].as_u64().unwrap() > p2["callbacks"][0]["seq"].as_u64().unwrap()
    );

    // Fetch page 2 via after_id (mapped to durable seq): MUST ALSO include cb-earlier-ts!
    let p2_id_path = format!("/v1/tokens/seq_tok/callbacks?limit=5&after_id={next_id}");
    let (st_p2_id, _, body_p2_id) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes("GET", &p2_id_path, t0 + 15, None, &[], b""),
    );
    assert_eq!(st_p2_id, 200);
    let p2_by_id: serde_json::Value = serde_json::from_slice(&body_p2_id).expect("p2 by id");
    let p2_by_id_delivs: Vec<&str> = p2_by_id["callbacks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["delivery_id"].as_str().unwrap())
        .collect();
    assert_eq!(p2_by_id_delivs, vec!["cb-2", "cb-earlier-ts"]);

    handle.shutdown().expect("shutdown");
}

#[test]
fn runtime_list_request_tampering_with_pagination_query_returns_401() {
    let t0 = 9_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let service = GatewayService::new(test_config(), clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let signed_target = "/v1/tokens/tamper_tok/callbacks?limit=2";
    let sig = sign_request(
        TEST_RUNTIME_SECRET,
        "GET",
        signed_target,
        t0 + 50,
        None,
        Some("application/json"),
        b"",
    );

    let send_with_target = |target: &str| {
        let raw = format!(
            "GET {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 0\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: {sig}\r\n\r\n",
            t0 + 50
        );
        send_raw_http(addr, raw.as_bytes()).0
    };

    // Untampered signed request succeeds.
    assert_eq!(send_with_target(signed_target), 200);

    // Tampering with limit, injecting after_seq / after_id, or stripping query MUST fail with 401.
    assert_eq!(
        send_with_target("/v1/tokens/tamper_tok/callbacks?limit=50"),
        401
    );
    assert_eq!(
        send_with_target("/v1/tokens/tamper_tok/callbacks?limit=2&after_seq=1"),
        401
    );
    assert_eq!(
        send_with_target("/v1/tokens/tamper_tok/callbacks?limit=2&after_id=callback-1"),
        401
    );
    assert_eq!(send_with_target("/v1/tokens/tamper_tok/callbacks"), 401);

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_wait_token_registrations_enforce_total_storage_capacity_and_allow_extension() {
    let t0 = 10_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let tok1 = "wait_tok_cap_1";
    let tok2 = "wait_tok_cap_2";
    let tok1_bytes = (tok1.len() as u64) + af_gateway::store::RECORD_OVERHEAD_BYTES;

    let mut cfg = test_config();
    // Exact budget for 1 wait_tokens row; a 2nd distinct token MUST fail with 507.
    cfg.max_total_stored_bytes = tok1_bytes;

    let service = GatewayService::new(cfg, clock.clone(), store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    let horizon1 = serde_json::json!({
        "deadline_anchor_utc_hi_ms": t0 + 10_000,
        "reconcile_timeout_ms": 1_000,
        "cancel_grace_ms": 1_000,
        "grace_g_ms": 1_000,
        "max_slew_ppm": 100_500,
        "max_clock_width_ms": 2_000
    });
    let h1_bytes = serde_json::to_vec(&horizon1).expect("horizon1 json");

    // 1. Registering first wait token succeeds and counts toward total_stored_bytes.
    let (st1, _, body1) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            &format!("/v1/tokens/{tok1}/horizon"),
            t0 + 50,
            None,
            &[],
            &h1_bytes,
        ),
    );
    assert_eq!(st1, 200);
    let ack1: serde_json::Value = serde_json::from_slice(&body1).expect("ack1 json");
    let retain1 = ack1["retention_until_utc_ms"].as_u64().unwrap();
    let usage1 = service.storage_usage().expect("usage1");
    assert_eq!(usage1.total_stored_bytes, tok1_bytes);

    // 2. Registering a second distinct wait token exceeds max_total_stored_bytes -> 507.
    let (st2, _, body2) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            &format!("/v1/tokens/{tok2}/horizon"),
            t0 + 55,
            None,
            &[],
            &h1_bytes,
        ),
    );
    assert_eq!(st2, 507);
    let err2: serde_json::Value = serde_json::from_slice(&body2).expect("507 json");
    assert_eq!(err2["code"], "capacity_exhausted");

    // 3. Extending the ALREADY-EXISTING wait token's horizon still succeeds at capacity!
    let horizon_ext = serde_json::json!({
        "deadline_anchor_utc_hi_ms": t0 + 25_000,
        "reconcile_timeout_ms": 1_000,
        "cancel_grace_ms": 1_000,
        "grace_g_ms": 1_000,
        "max_slew_ppm": 100_500,
        "max_clock_width_ms": 2_000
    });
    let hext_bytes = serde_json::to_vec(&horizon_ext).expect("horizon ext json");
    let (st_ext, _, body_ext) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            &format!("/v1/tokens/{tok1}/horizon"),
            t0 + 60,
            None,
            &[],
            &hext_bytes,
        ),
    );
    assert_eq!(st_ext, 200);
    let ack_ext: serde_json::Value = serde_json::from_slice(&body_ext).expect("ack ext json");
    let retain_ext = ack_ext["retention_until_utc_ms"].as_u64().unwrap();
    assert!(retain_ext > retain1);
    assert_eq!(
        service
            .storage_usage()
            .expect("usage after ext")
            .total_stored_bytes,
        tok1_bytes
    );

    // 4. Pruning past the extended horizon removes tok1 and frees capacity so tok2 succeeds.
    clock.set(UtcInterval::new(retain_ext + 1, retain_ext + 101));
    assert_eq!(service.prune_expired().expect("prune expired token"), 1);
    assert_eq!(
        service
            .storage_usage()
            .expect("usage after prune")
            .total_stored_bytes,
        0
    );

    let (st2_ok, _, _) = send_raw_http(
        addr,
        &build_signed_runtime_request_bytes(
            "POST",
            &format!("/v1/tokens/{tok2}/horizon"),
            retain_ext + 50,
            None,
            &[],
            &h1_bytes,
        ),
    );
    assert_eq!(st2_ok, 200);

    handle.shutdown().expect("shutdown");
}

#[test]
fn http_chunked_upload_with_many_small_chunks_succeeds_without_wire_overhead_413() {
    let t0 = 11_000_000u64;
    let clock = Arc::new(TestClock::new(UtcInterval::new(t0, t0 + 100)));
    let store = GatewayStore::open_in_memory().expect("store");
    let mut cfg = test_config();
    cfg.max_upload_bytes = 8_192;

    let service = GatewayService::new(cfg, clock, store).expect("service");
    let handle = GatewayServer::bind("127.0.0.1:0".parse().unwrap(), service.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = handle.local_addr();

    register_test_token(&service, "many_chunks_tok", t0 + 1_000_000);

    // Valid 5,000-byte payload split into 5,000 1-byte chunks -> 30,005 wire bytes,
    // which exceeds max_upload_bytes + 16 KiB (24,576) if buffered raw on the wire,
    // but decodes cleanly to 5,000 <= 8,192 bytes when decoded incrementally.
    let payload: Vec<u8> = (0..5_000usize).map(|i| b'a' + (i % 26) as u8).collect();
    let path = "/v1/uploads/many_chunks_tok";
    let sig = sign_request(
        TEST_SECRET,
        "POST",
        path,
        t0 + 50,
        Some("chunk-5000"),
        Some("application/octet-stream"),
        &payload,
    );

    let mut raw = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n{HEADER_DELIVERY_ID}: chunk-5000\r\n{HEADER_TIMESTAMP_MS}: {}\r\n{HEADER_SIGNATURE}: {sig}\r\n\r\n",
        t0 + 50
    )
    .into_bytes();
    for &b in &payload {
        raw.extend_from_slice(b"1\r\n");
        raw.push(b);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"0\r\n\r\n");

    let (status, _, body) = send_raw_http(addr, &raw);
    assert_eq!(
        status,
        201,
        "expected 201 Created for valid 5000x1-byte chunked upload, got {status}: {}",
        String::from_utf8_lossy(&body)
    );
    let ack: serde_json::Value = serde_json::from_slice(&body).expect("ack json");
    assert_eq!(ack["size_bytes"], 5_000);
    assert_eq!(
        ack["payload_sha256"],
        format!("sha256:{}", sha256_hex(&payload))
    );

    let uploads = service
        .list_uploads("many_chunks_tok", false)
        .expect("list uploads");
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].payload, payload);

    handle.shutdown().expect("shutdown");
}
