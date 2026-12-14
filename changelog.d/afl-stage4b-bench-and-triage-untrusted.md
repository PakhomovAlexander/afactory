- Implement AFL Stage 4B attested benchmarking (`@af/bench@1`: `run_suite@1`, `run_patch@1` with
  `attested_independent_of` backed by `harness_integrity_digest`, and `evaluate_delta@1`) and
  `@std/agent@1.triage_untrusted@1` canonical JCS promotion checks across `afl-ir`, `afl-engine`,
  and `afl-sim`, keeping `crates/afl-*` and `crates/af-connector` free of `af-telemetry`.
- Fix Linux benchmark launch when the caller holds multi-digit file descriptors. The launcher
  closes inherited descriptors above standard I/O before Bubblewrap starts. Benchmark failures
  identify the candidate operation and exit status. Evaluator frames and descriptor transfers
  use the same private Unix socket transport.
- Make the confined benchmark smoke fixture apply its one-line patch using only the mounted
  inputs and writable work directory. The test checks that the measured score and verified
  harness digest are recorded together.
- Record the verified evaluator executable digest in benchmark receipts and check the captured
  adapter binding independently. Refuse to resume runs captured with the previous benchmark
  binding. Clear Bubblewrap's injected working-directory variable before starting the confined
  benchmark so the workload receives an empty environment.
- Record the verified cumulative diff and protected-path status for stacked AFL benchmark trials,
  including changes inherited from earlier trials.
