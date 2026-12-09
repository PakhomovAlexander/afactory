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
    HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP_MS, IngressKind, compute_h_redelivery,
    sha256_hex, sign_request, verify_signature,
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
    BufferedCallback, GATEWAY_STORE_SCHEMA, GatewayStore, IngressOutcome, StoreCounts,
    StoredResponse, StoredUpload,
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
        let sig = sign_request(secret, "POST", "/v1/webhooks/t1", 1_000, Some("d1"), body);
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_000,
                Some("d1"),
                &body_hash,
                &sig
            )
            .is_ok()
        );
        // Wrong timestamp fails.
        assert!(
            verify_signature(
                secret,
                "POST",
                "/v1/webhooks/t1",
                1_001,
                Some("d1"),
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
                &other_hash,
                &sig
            )
            .is_err()
        );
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
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500000}"#,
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
        let default_slew =
            SystemClock::probe_sync_file_at(&sync_file, 30_000, 100_500, 1_001_000, 501_000)
                .expect("default slew interval");
        let wide_slew =
            SystemClock::probe_sync_file_at(&sync_file, 30_000, 500_000, 1_001_000, 501_000)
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
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000}"#,
        )
        .expect("write unanchored");
        assert!(matches!(
            SystemClock::probe_sync_file_at(&unanchored, 30_000, 100_500, 1_000_100, 500_100),
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // 2. Anchored sync file: simulate a +2_000 ms forward wall-clock step while boottime only
        //    advanced 100 ms (still well inside 30s max_age_ms) -> MUST fail closed.
        let anchored = dir.path().join("anchored.json");
        std::fs::write(
            &anchored,
            r#"{"synchronized":true,"utc_half_uncertainty_ms":50,"observed_unix_ms":1000000,"observed_boottime_ms":500000}"#,
        )
        .expect("write anchored");
        let stepped =
            SystemClock::probe_sync_file_at(&anchored, 30_000, 100_500, 1_002_100, 500_100);
        assert!(matches!(stepped, Err(GatewayError::ClockUnsynchronized(_))));

        // 3. Backward wall-clock step -> MUST fail closed.
        let wall_back =
            SystemClock::probe_sync_file_at(&anchored, 30_000, 100_500, 999_900, 500_100);
        assert!(matches!(
            wall_back,
            Err(GatewayError::ClockUnsynchronized(_))
        ));

        // 4. Boot clock reset (host reboot) -> MUST fail closed.
        let boot_back = SystemClock::probe_sync_file_at(&anchored, 30_000, 100_500, 1_000_100, 100);
        assert!(matches!(
            boot_back,
            Err(GatewayError::ClockUnsynchronized(_))
        ));
    }
}
