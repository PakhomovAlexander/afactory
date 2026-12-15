- Implement Stage 4C `afl-env/1` homelab worker pool dispatch and placement admission in
  `afl-engine` (`launch.lock`, worker readiness, hardware fingerprint/label/capacity checks, and
  minimum disk-floor refusal), and enable `memory`, `@af/bench@1`, and `env.bench_pool` placement
  so `autoresearch.afl` compiles and passes `af lang test --faults --seed 1..100`.
- Load host-admitted worker adapters before serving pool requests. Coordinate local placement
  and daemon dispatch on the worker volume, journal invocations and signed outcomes, and keep
  the worker lease until a cancelled handler stops.
- Record each client's run before reserving effects in the pool cancellation regression test.
  Check that the worker journals the original run and idempotency key before reconciliation.
- Record the sealed Stage 4C executable's read-only placed call and 500 passing autoresearch
  fault-simulation case-seed combinations in the
  [Stage 4C validation receipt](../docs/design/afl-v1/STAGE-4C-VALIDATION.md).
- Reserve control capacity for worker lease release, retry interrupted release exchanges, and
  fence local and remote placement when a worker crashes with an unconfirmed adapter exit.
  Preserve pending invocations when the original adapter cannot confirm an outcome.
- Record the installed provider harness namespace under the worker launch lock so interrupted
  calls can recover their original completion after termination is verified. Settle successful
  placed Connector calls with their signed usage when the worker supplies it.
- Write portable compilations as `afl/compilation@4` with `afl/ir@3`. Require candidate-bound
  contributor exclusions for issue-free PR approvals in autoresearch.
