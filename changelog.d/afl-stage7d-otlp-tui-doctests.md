- Implement AFL Stage 7D: synchronous OTLP Span Links exporter in `crates/af` (preserving zero
  `af-telemetry` edges in `crates/afl-*` and `crates/af-connector`), read-only live TUI monitor
  `af lang watch <run-id>` (with deterministic `--once` and `--json` snapshot modes), read-only
  `Store::inspect_run` snapshot queries in `afl-engine`, and the full Appendix A CI parser-closure
  doctest suite in `crates/afl-lang/tests/appendix_a_doctests.rs`.
