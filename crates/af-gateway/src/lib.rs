//! Isolated async HTTP upload and webhook ingress daemon for AFL (`Stage 5C`).
//!
//! `af-gateway` stays completely decoupled from `crates/afl-*`, `crates/af-connector`,
//! and `crates/af-telemetry`:
//! - Enforces bounded host UTC clock uncertainty (`max_clock_width_ms`) and signed
//!   ingress timestamp skew validation against the contiguous validity window `W`.
//! - Persists durable `H_redelivery` deduplication records in SQLite (`af-gateway/store@1`)
//!   so duplicate webhook and upload deliveries replay identical responses with zero
//!   duplicate side effects.
//! - Keys early-buffered callbacks exclusively on `host_wait_token` through the conservative
//!   `deadline_anchor_utc_hi_ms + (reconcile_timeout + cancel_grace + G) + err_local + max_clock_width_ms`
//!   retention horizon.
//! - Enforces strict upfront header and payload size limits and routes all diagnostics,
//!   headers, and error messages through `crates/af-redact`.

pub mod auth;
pub mod clock;
pub mod config;
pub mod error;
pub mod http;
pub mod redact;
pub mod server;
pub mod service;
pub mod store;

pub use auth::{
    DEFAULT_CONTENT_TYPE, HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP_MS, IngressKind,
    MAX_CONTENT_TYPE_BYTES, canonicalize_content_type, compute_h_redelivery, sha256_hex,
    sign_request, verify_signature,
};
pub use clock::{
    CachedClock, ClockSource, ContiguousWindow, RetentionHorizon, SystemClock, TestClock,
    UtcInterval, err_local_ms,
};
pub use config::GatewayConfig;
pub use error::{ErrorBody, GatewayError, Result};
pub use http::{HttpRequest, HttpResponse};
pub use redact::{REDACTED_VALUE, redact_diagnostic_bytes, redact_headers, redact_line};
pub use server::{GatewayHandle, GatewayServer};
pub use service::{AuditEvent, GatewayService};
pub use store::{
    BufferedCallback, BufferedCallbackSummary, DEFAULT_PAGE_LIMIT, GATEWAY_STORE_SCHEMA,
    GatewayStore, IngressOutcome, MAX_PAGE_LIMIT, PageCursor, StorageCapacity, StorageUsage,
    StoreCounts, StoredResponse, StoredUpload, StoredUploadSummary, SummaryPage,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{validate_delivery_id, validate_wait_token};
    use crate::http::{BodyFraming, parse_request_head, try_decode_chunked};

    #[test]
    fn config_rejects_invalid_clock_width_and_short_secret() {
        let short = GatewayConfig::new("too-short", "independent-runtime-secret-01234");
        assert!(matches!(
            short.validate(),
            Err(GatewayError::InvalidConfig(_))
        ));

        let derived = GatewayConfig::new("0123456789abcdef", "runtime:0123456789abcdef");
        assert!(matches!(
            derived.validate(),
            Err(GatewayError::InvalidConfig(_))
        ));

        let mut wide = GatewayConfig::new("0123456789abcdef", "fedcba9876543210");
        wide.max_clock_width_ms = 50_000;
        wide.max_skew_ms = 10_000;
        assert!(matches!(
            wide.validate(),
            Err(GatewayError::InvalidConfig(_))
        ));

        let mut bad_cap = GatewayConfig::new("0123456789abcdef", "fedcba9876543210");
        bad_cap.max_total_stored_bytes = 0;
        assert!(matches!(
            bad_cap.validate(),
            Err(GatewayError::InvalidConfig(_))
        ));

        // deny_unknown_fields rejects unexpected keys in JSON config.
        let bad_json = r#"{"signing_secret":"0123456789abcdef","runtime_secret":"fedcba9876543210","unknown_field":1}"#;
        assert!(serde_json::from_str::<GatewayConfig>(bad_json).is_err());
    }

    #[test]
    fn cached_clock_fails_closed_on_host_suspend_and_backward_wall_jump() {
        let base = UtcInterval::new(1_000_000, 1_000_100);
        // Normal 500ms advance succeeds.
        let ok =
            CachedClock::evaluate_sample(base, 1_000_050, 500, 1_000_550, 30_000, 100_500, 1_000)
                .expect("normal advance");
        assert!(ok.lo_ms <= 1_000_500 && ok.hi_ms >= 1_000_600);

        // Simulated host suspend: mono advanced 500ms while wall advanced 60_000ms -> fail closed!
        let suspended =
            CachedClock::evaluate_sample(base, 1_000_050, 500, 1_060_050, 30_000, 100_500, 1_000);
        assert!(matches!(
            suspended,
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // Backward wall jump -> fail closed!
        let backward =
            CachedClock::evaluate_sample(base, 1_000_050, 100, 999_000, 30_000, 100_500, 1_000);
        assert!(matches!(
            backward,
            Err(GatewayError::ClockUnsynchronized(_))
        ));
    }

    #[test]
    fn token_and_delivery_id_validation_rejects_traversal() {
        assert!(validate_wait_token("tok_123-abc.4").is_ok());
        assert!(validate_wait_token("").is_err());
        assert!(validate_wait_token("..").is_err());
        assert!(validate_wait_token("a/b").is_err());
        assert!(validate_wait_token("has space").is_err());

        assert!(validate_delivery_id("deliv:123-abc_1.0").is_ok());
        assert!(validate_delivery_id("").is_err());
        assert!(validate_delivery_id("bad/id").is_err());
    }

    #[test]
    fn http_parser_rejects_request_smuggling_and_conflicting_lengths() {
        let smuggle = b"POST /v1/webhooks/t1 HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(matches!(
            parse_request_head(smuggle),
            Err(GatewayError::BadRequest(_))
        ));

        let conflicting =
            b"POST /v1/webhooks/t1 HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 8\r\n\r\n";
        assert!(matches!(
            parse_request_head(conflicting),
            Err(GatewayError::BadRequest(_))
        ));

        let ok = b"POST /v1/webhooks/t1?ignored=1 HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let head = parse_request_head(ok).expect("valid chunked head");
        assert_eq!(head.path, "/v1/webhooks/t1");
        assert_eq!(head.query.as_deref(), Some("ignored=1"));
        assert_eq!(head.framing, BodyFraming::Chunked);

        let decoded = try_decode_chunked(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n", 32)
            .expect("decode chunked");
        assert_eq!(decoded.as_deref(), Some(b"hello world".as_slice()));
    }

    #[test]
    fn signature_verification_fails_closed_on_tampering() {
        let secret = "0123456789abcdef0123456789abcdef";
        let body = br#"{"k":"v"}"#;
        let body_hash = sha256_hex(body);
        let sig = sign_request(
            secret,
            "POST",
            "/v1/webhooks/t1",
            1_000,
            Some("d1"),
            Some("application/json"),
            body,
        );
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_000,
                Some("d1"),
                Some("Application/JSON"),
                &body_hash,
                &sig
            )
            .is_ok()
        );
        // Wrong content-type fails.
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_000,
                Some("d1"),
                Some("text/plain"),
                &body_hash,
                &sig
            )
            .is_err()
        );
        // Wrong timestamp fails.
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_001,
                Some("d1"),
                Some("application/json"),
                &body_hash,
                &sig
            )
            .is_err()
        );
        // Wrong delivery_id fails.
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_000,
                Some("d2"),
                Some("application/json"),
                &body_hash,
                &sig
            )
            .is_err()
        );
        // Wrong body hash fails.
        let other_hash = sha256_hex(br#"{"k":"tampered"}"#);
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_000,
                Some("d1"),
                Some("application/json"),
                &other_hash,
                &sig
            )
            .is_err()
        );
    }

    #[test]
    fn content_type_canonicalization_and_h_redelivery_sensitivity() {
        assert_eq!(
            canonicalize_content_type(None).expect("none"),
            DEFAULT_CONTENT_TYPE
        );
        assert_eq!(
            canonicalize_content_type(Some("   \t ")).expect("ows"),
            DEFAULT_CONTENT_TYPE
        );
        // Only type/subtype and parameter names are lowercased; parameter values keep exact case.
        assert_eq!(
            canonicalize_content_type(Some("  Application/JSON ; Charset=UTF-8 ")).expect("json"),
            "application/json; charset=UTF-8"
        );
        // Case-sensitive multipart boundary is preserved exactly.
        assert_eq!(
            canonicalize_content_type(Some("Multipart/Form-Data; Boundary=AaB03x"))
                .expect("multipart"),
            "multipart/form-data; boundary=AaB03x"
        );
        // Quoted-string parameter with embedded ';', escaped '\"', and escaped '\\' is not split
        // and preserves exact case and contents.
        assert_eq!(
            canonicalize_content_type(Some(
                r#"Text/Plain; Note="Keep;Case=\"Yes\";Path=C:\\Temp"; Charset=UTF-8"#
            ))
            .expect("quoted"),
            r#"text/plain; note="Keep;Case=\"Yes\";Path=C:\\Temp"; charset=UTF-8"#
        );

        // Distinct boundary cases produce distinct signatures and distinct H_redelivery digests.
        let secret = "0123456789abcdef0123456789abcdef";
        let body = b"--AaB03x\r\nhello\r\n--AaB03x--";
        let body_hash = sha256_hex(body);
        let sig_mixed = sign_request(
            secret,
            "POST",
            "/v1/uploads/tok1",
            1_000,
            Some("d1"),
            Some("multipart/form-data; boundary=AaB03x"),
            body,
        );
        let sig_lower = sign_request(
            secret,
            "POST",
            "/v1/uploads/tok1",
            1_000,
            Some("d1"),
            Some("multipart/form-data; boundary=aab03x"),
            body,
        );
        assert_ne!(sig_mixed, sig_lower);
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/uploads/tok1",
                1_000,
                Some("d1"),
                Some("Multipart/Form-Data; BOUNDARY=AaB03x"),
                &body_hash,
                &sig_mixed,
            )
            .is_ok()
        );
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/uploads/tok1",
                1_000,
                Some("d1"),
                Some("multipart/form-data; boundary=aab03x"),
                &body_hash,
                &sig_mixed,
            )
            .is_err()
        );

        let h_mixed = compute_h_redelivery(
            IngressKind::Upload,
            "tok1",
            Some("d1"),
            "multipart/form-data; boundary=AaB03x",
            &body_hash,
        );
        let h_lower = compute_h_redelivery(
            IngressKind::Upload,
            "tok1",
            Some("d1"),
            "multipart/form-data; boundary=aab03x",
            &body_hash,
        );
        assert_ne!(h_mixed, h_lower);

        let h_json = compute_h_redelivery(
            IngressKind::Webhook,
            "tok1",
            Some("d1"),
            "application/json",
            &body_hash,
        );
        let h_json_upper = compute_h_redelivery(
            IngressKind::Webhook,
            "tok1",
            Some("d1"),
            "Application/JSON",
            &body_hash,
        );
        let h_text = compute_h_redelivery(
            IngressKind::Webhook,
            "tok1",
            Some("d1"),
            "text/plain",
            &body_hash,
        );
        assert_eq!(h_json, h_json_upper);
        assert_ne!(h_json, h_text);

        // Malformed RFC 9110 syntax and lengths > MAX_CONTENT_TYPE_BYTES are rejected.
        for bad in [
            "application",
            "application/",
            "/json",
            "application/json; charset = utf-8",
            "application/json; charset=",
            "application/json; =utf-8",
            "application/json; note=\"unterminated",
            "application/json; note=\"bad-escape\\",
            "application/json\r\nX-Injected: 1",
        ] {
            assert!(
                canonicalize_content_type(Some(bad)).is_err(),
                "expected malformed Content-Type to be rejected: {bad:?}"
            );
        }
        let exact_1024 = format!("text/plain; x={}", "a".repeat(MAX_CONTENT_TYPE_BYTES - 14));
        assert_eq!(exact_1024.len(), MAX_CONTENT_TYPE_BYTES);
        assert!(canonicalize_content_type(Some(&exact_1024)).is_ok());

        let over_1024 = format!("text/plain; x={}", "a".repeat(MAX_CONTENT_TYPE_BYTES - 13));
        assert_eq!(over_1024.len(), MAX_CONTENT_TYPE_BYTES + 1);
        assert!(canonicalize_content_type(Some(&over_1024)).is_err());
    }

    #[test]
    fn store_requires_registered_wait_token_enforces_total_capacity_and_allows_replay() {
        use crate::store::IngressRecord;

        let mut store = GatewayStore::open_in_memory().expect("store");
        let payload = vec![b'x'; 256];
        let payload_sha = sha256_hex(&payload);
        let h1 = compute_h_redelivery(
            IngressKind::Webhook,
            "tok_1",
            Some("d1"),
            "application/json",
            &payload_sha,
        );
        let resp_body = b"{\"ok\":true}".to_vec();

        let rec1 = IngressRecord {
            kind: IngressKind::Webhook,
            host_wait_token: "tok_1",
            h_redelivery: &h1,
            delivery_id: Some("d1"),
            content_type: "application/json",
            payload: &payload,
            payload_sha256: &payload_sha,
            signed_timestamp_ms: 1_000,
            received_utc_lo_ms: 1_000,
            received_utc_ms: 1_000,
            min_retention_until_utc_ms: 5_000,
        };
        let generous = StorageCapacity {
            max_total_stored_bytes: 1_000_000,
        };

        // 1. Unregistered token fails closed without persisting or consuming storage.
        let unreg_err = store.commit_ingress(&rec1, generous, |_| StoredResponse {
            status: 202,
            content_type: "application/json".to_string(),
            body: resp_body.clone(),
        });
        assert!(matches!(unreg_err, Err(GatewayError::UnknownWaitToken)));
        assert_eq!(store.storage_usage().expect("usage").total_stored_bytes, 0);
        assert_eq!(
            store.counts().expect("counts"),
            StoreCounts {
                redeliveries: 0,
                callbacks: 0,
                uploads: 0,
            }
        );

        // 2. Registered token whose horizon has already expired also fails closed.
        store
            .register_wait_token("expired_tok", 500, 999, generous.max_total_stored_bytes)
            .expect("register expired tok");
        let h_exp = compute_h_redelivery(
            IngressKind::Webhook,
            "expired_tok",
            Some("d-exp"),
            "application/json",
            &payload_sha,
        );
        let rec_exp = IngressRecord {
            host_wait_token: "expired_tok",
            h_redelivery: &h_exp,
            delivery_id: Some("d-exp"),
            ..rec1
        };
        assert!(matches!(
            store.commit_ingress(&rec_exp, generous, |_| StoredResponse {
                status: 202,
                content_type: "application/json".to_string(),
                body: resp_body.clone(),
            }),
            Err(GatewayError::UnknownWaitToken)
        ));
        assert_eq!(store.counts().expect("counts").callbacks, 0);
        assert_eq!(store.prune_expired(1_000).expect("prune expired"), 1);

        // 3. Probe exact stored byte size for rec1 using a generous initial budget, then tighten.
        let mut probe_store = GatewayStore::open_in_memory().expect("probe store");
        probe_store
            .register_wait_token("tok_1", 2_000, 10_000, generous.max_total_stored_bytes)
            .expect("probe register");
        let tok1_bytes = probe_store
            .storage_usage()
            .expect("probe tok usage")
            .total_stored_bytes;
        probe_store
            .commit_ingress(&rec1, generous, |_| StoredResponse {
                status: 202,
                content_type: "application/json".to_string(),
                body: resp_body.clone(),
            })
            .expect("probe commit");
        let one_record_bytes = probe_store
            .storage_usage()
            .expect("probe usage")
            .total_stored_bytes
            - tok1_bytes;

        let tok2_bytes = ("tok_2".len() as u64) + crate::store::RECORD_OVERHEAD_BYTES;
        let capacity = StorageCapacity {
            max_total_stored_bytes: tok1_bytes + tok2_bytes + one_record_bytes + 8,
        };

        store
            .register_wait_token("tok_1", 2_000, 10_000, capacity.max_total_stored_bytes)
            .expect("register tok_1");
        store
            .register_wait_token("tok_2", 2_000, 20_000, capacity.max_total_stored_bytes)
            .expect("register tok_2");

        let out1 = store
            .commit_ingress(&rec1, capacity, |_| StoredResponse {
                status: 202,
                content_type: "application/json".to_string(),
                body: resp_body.clone(),
            })
            .expect("first delivery fits");
        assert!(!out1.is_replayed());
        assert_eq!(
            store.storage_usage().expect("usage").total_stored_bytes,
            tok1_bytes + tok2_bytes + one_record_bytes
        );

        // Wait reconciliation is scoped to the token and the host's UTC deadline.
        assert_eq!(store.wait_callback("tok_1", 999, 1024).unwrap(), None);
        assert_eq!(store.wait_callback("tok_2", 1_000, 1024).unwrap(), None);
        assert!(matches!(
            store.wait_callback("tok_1", 1_000, 1),
            Err(GatewayError::PayloadTooLarge { .. })
        ));
        for _ in 0..2 {
            assert_eq!(
                store.wait_callback("tok_1", 1_000, 1024).unwrap(),
                Some(rec1.payload.to_vec())
            );
        }

        // 4. Second distinct delivery must be refused with CapacityExhausted("total").
        let h2 = compute_h_redelivery(
            IngressKind::Webhook,
            "tok_2",
            Some("d2"),
            "application/json",
            &payload_sha,
        );
        let rec2 = IngressRecord {
            host_wait_token: "tok_2",
            h_redelivery: &h2,
            delivery_id: Some("d2"),
            min_retention_until_utc_ms: 5_000,
            ..rec1
        };
        let err = store.commit_ingress(&rec2, capacity, |_| StoredResponse {
            status: 202,
            content_type: "application/json".to_string(),
            body: resp_body.clone(),
        });
        assert!(matches!(
            err,
            Err(GatewayError::CapacityExhausted { scope: "total", .. })
        ));

        // 5. Idempotent replay of rec1 STILL succeeds while total storage is full.
        let replay = store
            .commit_ingress(&rec1, capacity, |_| unreachable!("must replay"))
            .expect("replay while full");
        assert!(replay.is_replayed());

        // 6. Pruning past tok_1's horizon removes rec1 and tok_1, freeing capacity for rec2.
        assert!(store.prune_expired(10_001).expect("prune tok_1") >= 3);
        let out2 = store
            .commit_ingress(&rec2, capacity, |_| StoredResponse {
                status: 202,
                content_type: "application/json".to_string(),
                body: resp_body.clone(),
            })
            .expect("second delivery succeeds after pruning tok_1");
        assert!(!out2.is_replayed());

        // 7. Pruning past tok_2's horizon reclaims rec2 and tok_2 and frees all capacity.
        assert!(store.prune_expired(20_001).expect("prune tok_2") >= 3);
        let usage_empty = store.storage_usage().expect("usage empty");
        assert_eq!(usage_empty.total_stored_bytes, 0);
    }

    #[test]
    fn store_summary_queries_paginate_and_cap_limit() {
        use crate::store::IngressRecord;

        let mut store = GatewayStore::open_in_memory().expect("store");
        let capacity = StorageCapacity {
            max_total_stored_bytes: 10 * 1024 * 1024,
        };
        store
            .register_wait_token("page_tok", 10_000, 50_000, capacity.max_total_stored_bytes)
            .expect("register page_tok");
        for idx in 0..5u64 {
            let payload = vec![b'a'; (idx as usize + 1) * 10];
            let sha = sha256_hex(&payload);
            let deliv = format!("up-{idx}");
            let h = compute_h_redelivery(
                IngressKind::Upload,
                "page_tok",
                Some(&deliv),
                "application/octet-stream",
                &sha,
            );
            let rec = IngressRecord {
                kind: IngressKind::Upload,
                host_wait_token: "page_tok",
                h_redelivery: &h,
                delivery_id: Some(&deliv),
                content_type: "application/octet-stream",
                payload: &payload,
                payload_sha256: &sha,
                signed_timestamp_ms: 1_000 + idx,
                received_utc_lo_ms: 1_000 + idx,
                received_utc_ms: 1_000 + idx,
                min_retention_until_utc_ms: 50_000,
            };
            store
                .commit_ingress(&rec, capacity, |_| StoredResponse {
                    status: 201,
                    content_type: "application/json".to_string(),
                    body: b"{}".to_vec(),
                })
                .expect("commit upload");
        }

        let p1 = store
            .list_upload_summaries("page_tok", false, 2, None)
            .expect("page 1");
        assert_eq!(p1.items.len(), 2);
        assert_eq!(p1.items[0].size_bytes, 10);
        assert_eq!(p1.items[1].size_bytes, 20);
        assert!(p1.has_more);
        let cursor1 = p1.next_after_id.as_deref().expect("cursor 1");
        let seq1 = p1.next_after_seq.expect("seq cursor 1");

        // Concurrent earlier-timestamped delivery committed AFTER page 1 must get a higher seq
        // and appear on subsequent pages instead of being skipped!
        let late_payload = vec![b'z'; 77];
        let late_sha = sha256_hex(&late_payload);
        let late_h = compute_h_redelivery(
            IngressKind::Upload,
            "page_tok",
            Some("up-late-earlier-ts"),
            "application/octet-stream",
            &late_sha,
        );
        let late_rec = IngressRecord {
            kind: IngressKind::Upload,
            host_wait_token: "page_tok",
            h_redelivery: &late_h,
            delivery_id: Some("up-late-earlier-ts"),
            content_type: "application/octet-stream",
            payload: &late_payload,
            payload_sha256: &late_sha,
            signed_timestamp_ms: 900,
            received_utc_lo_ms: 900,
            received_utc_ms: 900,
            min_retention_until_utc_ms: 50_000,
        };
        store
            .commit_ingress(&late_rec, capacity, |_| StoredResponse {
                status: 201,
                content_type: "application/json".to_string(),
                body: b"{}".to_vec(),
            })
            .expect("commit earlier-timestamped concurrent upload");

        let p2 = store
            .list_upload_summaries("page_tok", false, 2, Some(PageCursor::AfterId(cursor1)))
            .expect("page 2");
        assert_eq!(p2.items.len(), 2);
        assert_eq!(p2.items[0].size_bytes, 30);
        assert_eq!(p2.items[1].size_bytes, 40);
        assert!(p2.has_more);
        let seq2 = p2.next_after_seq.expect("seq cursor 2");
        assert!(seq2 > seq1);

        let p3 = store
            .list_upload_summaries("page_tok", false, 2, Some(PageCursor::AfterSeq(seq2)))
            .expect("page 3");
        assert_eq!(p3.items.len(), 2);
        assert_eq!(p3.items[0].size_bytes, 50);
        assert_eq!(p3.items[1].size_bytes, 77);
        assert!(p3.items[1].seq > p3.items[0].seq);
        assert!(!p3.has_more);
        assert!(p3.next_after_id.is_none());
        assert!(p3.next_after_seq.is_none());
    }

    #[test]
    fn store_fails_closed_on_unrecognized_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("foreign.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).expect("open");
            conn.execute_batch("CREATE TABLE legacy (id INTEGER PRIMARY KEY);")
                .expect("create legacy table");
        }
        assert!(matches!(
            GatewayStore::open(&path),
            Err(GatewayError::UnrecognizedStore)
        ));
    }

    #[test]
    fn err_local_rounds_up_conservatively() {
        assert_eq!(err_local_ms(0, 100_500).unwrap(), 0);
        assert_eq!(err_local_ms(1, 1).unwrap(), 1);
        assert_eq!(err_local_ms(1_000_000, 100_500).unwrap(), 111_729);
        assert!(err_local_ms(1_000, 1_000_000).is_err());
        assert!(err_local_ms(1_000, 1_500_000).is_err());
    }

    #[test]
    fn system_clock_sync_file_applies_configured_max_slew_ppm() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sync_file = dir.path().join("clock-sync.json");
        std::fs::write(
            &sync_file,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500000,"boot_id":"boot-a"}"#,
        )
        .expect("write sync file");

        // Reject invalid slew bounds.
        assert!(SystemClock::from_sync_file(&sync_file, 30_000, 100).is_err());
        assert!(SystemClock::from_sync_file(&sync_file, 30_000, 1_000_000).is_err());
        let configured =
            SystemClock::from_sync_file(&sync_file, 30_000, 500_000).expect("valid 500_000 ppm");
        assert_eq!(configured.max_slew_ppm(), 500_000);

        // Over 1_000 ms elapsed:
        // - at 100_500 ppm: err_local = ceil(1000 * 100_500 / 899_500) = 112 ms -> half = 162 ms (width = 324 ms)
        // - at 500_000 ppm: err_local = ceil(1000 * 500_000 / 500_000) = 1_000 ms -> half = 1_050 ms (width = 2_100 ms)
        let default_slew = SystemClock::probe_sync_file_at(
            &sync_file, 30_000, 100_500, 1_001_000, 501_000, "boot-a",
        )
        .expect("default slew interval");
        let wide_slew = SystemClock::probe_sync_file_at(
            &sync_file, 30_000, 500_000, 1_001_000, 501_000, "boot-a",
        )
        .expect("wide slew interval");

        assert_eq!(default_slew, UtcInterval::new(1_000_838, 1_001_162));
        assert_eq!(wide_slew, UtcInterval::new(999_950, 1_002_050));
        assert!(wide_slew.width_ms().unwrap() > default_slew.width_ms().unwrap());
    }

    #[test]
    fn system_clock_sync_file_fails_closed_on_wall_clock_step_and_missing_boottime() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Unanchored sync file without observed_boottime_ms must fail closed.
        let unanchored = dir.path().join("unanchored.json");
        std::fs::write(
            &unanchored,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"boot_id":"boot-a"}"#,
        )
        .expect("write unanchored");
        assert!(matches!(
            SystemClock::probe_sync_file_at(
                &unanchored,
                30_000,
                100_500,
                1_000_100,
                500_100,
                "boot-a",
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // 2. Anchored sync file: simulate a +2_000 ms forward wall-clock step while boottime only
        //    advanced 100 ms (still well inside 30s max_age_ms) -> MUST fail closed.
        let anchored = dir.path().join("anchored.json");
        std::fs::write(
            &anchored,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500000,"boot_id":"boot-a"}"#,
        )
        .expect("write anchored");
        let stepped = SystemClock::probe_sync_file_at(
            &anchored, 30_000, 100_500, 1_002_100, 500_100, "boot-a",
        );
        assert!(matches!(stepped, Err(GatewayError::ClockUnsynchronized(_))));

        // 3. Backward wall-clock step -> MUST fail closed.
        let wall_back =
            SystemClock::probe_sync_file_at(&anchored, 30_000, 100_500, 999_900, 500_100, "boot-a");
        assert!(matches!(
            wall_back,
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // 4. Boot clock reset (host reboot) -> MUST fail closed.
        let boot_back =
            SystemClock::probe_sync_file_at(&anchored, 30_000, 100_500, 1_000_100, 100, "boot-a");
        assert!(matches!(
            boot_back,
            Err(GatewayError::ClockUnsynchronized(_))
        ));
    }

    #[test]
    fn system_clock_sync_file_fails_closed_on_reboot_boot_id_mismatch_and_empty_boot_id() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Verify current_boot_id() returns a stable, non-empty trimmed host boot identifier.
        let host_boot_id = SystemClock::current_boot_id().expect("host boot_id");
        assert!(!host_boot_id.is_empty());
        assert_eq!(host_boot_id, host_boot_id.trim());
        assert_eq!(
            SystemClock::current_boot_id().expect("cached host boot_id"),
            host_boot_id
        );

        // 1. Reboot where the new boot clock (1000 ms) exceeds prior-boot observed_boottime_ms
        //    (500 ms) and wall-clock age matches boot-clock age (500 ms) -> MUST fail closed on
        //    boot_id mismatch.
        let prior_boot = dir.path().join("prior-boot.json");
        std::fs::write(
            &prior_boot,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500,"boot_id":"boot-old"}"#,
        )
        .expect("write prior boot sync file");
        assert!(
            SystemClock::probe_sync_file_at(
                &prior_boot,
                30_000,
                100_500,
                1_000_500,
                1_000,
                "boot-old",
            )
            .is_ok(),
            "matching boot_id with consistent boot/wall ages must succeed"
        );
        let rebooted = SystemClock::probe_sync_file_at(
            &prior_boot,
            30_000,
            100_500,
            1_000_500,
            1_000,
            "boot-new",
        );
        assert!(
            matches!(rebooted, Err(GatewayError::ClockUnsynchronized(_))),
            "prior-boot sync file must fail closed after reboot even when now_boottime_ms > observed_boottime_ms"
        );

        // 2. Missing boot_id field -> MUST fail closed.
        let missing_boot_id = dir.path().join("missing-boot-id.json");
        std::fs::write(
            &missing_boot_id,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500}"#,
        )
        .expect("write missing boot_id");
        assert!(matches!(
            SystemClock::probe_sync_file_at(
                &missing_boot_id,
                30_000,
                100_500,
                1_000_500,
                1_000,
                "boot-new",
            ),
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // 3. Empty or whitespace-only boot_id -> MUST fail closed.
        for bad_boot_id in ["", "   \n\t "] {
            let empty_boot_id = dir.path().join("empty-boot-id.json");
            std::fs::write(
                &empty_boot_id,
                format!(
                    r#"{{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500,"boot_id":{}}}"#,
                    serde_json::to_string(bad_boot_id).expect("json string")
                ),
            )
            .expect("write empty boot_id");
            assert!(matches!(
                SystemClock::probe_sync_file_at(
                    &empty_boot_id,
                    30_000,
                    100_500,
                    1_000_500,
                    1_000,
                    bad_boot_id,
                ),
                Err(GatewayError::ClockUnsynchronized(_))
            ));
            assert!(matches!(
                SystemClock::probe_sync_file_at(
                    &empty_boot_id,
                    30_000,
                    100_500,
                    1_000_500,
                    1_000,
                    "boot-new",
                ),
                Err(GatewayError::ClockUnsynchronized(_))
            ));
        }
    }

    #[test]
    fn store_accounts_wait_tokens_toward_total_capacity_and_allows_existing_extension() {
        use crate::store::RECORD_OVERHEAD_BYTES;

        let mut store = GatewayStore::open_in_memory().expect("store");
        let tok1 = "wait_tok_one";
        let tok2 = "wait_tok_two";
        let tok1_bytes = (tok1.len() as u64) + RECORD_OVERHEAD_BYTES;
        let tok2_bytes = (tok2.len() as u64) + RECORD_OVERHEAD_BYTES;
        // Budget fits exactly tok1, not tok1 + tok2.
        let max_total = tok1_bytes;

        store
            .register_wait_token(tok1, 1_000, 5_000, max_total)
            .expect("first wait token fits");
        let usage = store.storage_usage().expect("usage after tok1");
        assert_eq!(usage.total_stored_bytes, tok1_bytes);

        // Inserting a second new wait_token must fail with CapacityExhausted.
        let err = store.register_wait_token(tok2, 1_000, 5_000, max_total);
        assert!(matches!(
            err,
            Err(GatewayError::CapacityExhausted {
                scope: "total",
                current_bytes,
                incoming_bytes,
                limit_bytes,
            }) if current_bytes == tok1_bytes
                && incoming_bytes == tok2_bytes
                && limit_bytes == max_total
        ));

        // Extending the ALREADY-EXISTING wait_token's horizon must still succeed at capacity
        // and keep total_stored_bytes unchanged.
        store
            .register_wait_token(tok1, 2_000, 9_000, max_total)
            .expect("extending existing wait token succeeds at capacity");
        let usage_after_ext = store.storage_usage().expect("usage after ext");
        assert_eq!(usage_after_ext.total_stored_bytes, tok1_bytes);

        // Pruning before the extended horizon retains tok1; pruning after removes it and frees capacity.
        assert_eq!(store.prune_expired(8_999).expect("prune before"), 0);
        assert_eq!(
            store.storage_usage().expect("usage").total_stored_bytes,
            tok1_bytes
        );
        assert_eq!(store.prune_expired(9_001).expect("prune after"), 1);
        assert_eq!(
            store
                .storage_usage()
                .expect("usage after prune")
                .total_stored_bytes,
            0
        );

        // After pruning, tok2 can now be registered within max_total.
        store
            .register_wait_token(tok2, 10_000, 15_000, max_total)
            .expect("tok2 fits after tok1 pruned");
        assert_eq!(
            store
                .storage_usage()
                .expect("usage tok2")
                .total_stored_bytes,
            tok2_bytes
        );
    }

    #[test]
    fn incremental_chunked_decoder_handles_many_small_chunks_and_bounds_lines_and_trailers() {
        use crate::http::{ChunkedDecoder, MAX_CHUNK_LINE_BYTES};

        // 5,000 1-byte chunks -> 30,005 wire bytes, 5,000 decoded bytes.
        let mut raw = Vec::new();
        for i in 0..5_000usize {
            raw.extend_from_slice(b"1\r\n");
            raw.push(b'a' + (i % 26) as u8);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\nX-Trailer: ok\r\n\r\n");

        let mut decoder = ChunkedDecoder::new(8_192, 1_024);
        let mut wire = Vec::new();
        let mut done = false;
        for piece in raw.chunks(13) {
            wire.extend_from_slice(piece);
            done = decoder.decode(&mut wire).expect("incremental decode");
            // Completed chunks are drained immediately so wire buffer stays tiny.
            assert!(
                wire.len() <= 32,
                "wire buffer should remain small, got {}",
                wire.len()
            );
        }
        assert!(done);
        let body = decoder.into_body();
        assert_eq!(body.len(), 5_000);
        assert_eq!(body[0], b'a');
        assert_eq!(body[4_999], b'a' + (4_999 % 26) as u8);

        // Oversized chunk size line fails closed with BadRequest.
        let mut line_decoder = ChunkedDecoder::new(8_192, 1_024);
        let mut long_line = vec![b'0'; MAX_CHUNK_LINE_BYTES + 16];
        assert!(matches!(
            line_decoder.decode(&mut long_line),
            Err(GatewayError::BadRequest(_))
        ));

        // Oversized trailer section fails closed with HeadersTooLarge.
        let mut trailer_decoder = ChunkedDecoder::new(8_192, 64);
        let mut big_trailers = format!("0\r\nX-Big: {}\r\n\r\n", "v".repeat(128)).into_bytes();
        assert!(matches!(
            trailer_decoder.decode(&mut big_trailers),
            Err(GatewayError::HeadersTooLarge { limit_bytes: 64 })
        ));
    }
}
