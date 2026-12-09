- Add isolated async `crates/af-gateway` HTTP upload and webhook ingress daemon (Stage 5C) with
  bounded UTC clock width and contiguous window `W` validation, durable SQLite `H_redelivery`
  idempotent deduplication, `host_wait_token` early callback buffering, upfront header and payload
  size limits, and `crates/af-redact` credential scrubbing while keeping `crates/afl-*` and
  `crates/af-connector` free of any `af-gateway` or `af-telemetry` dependency.
