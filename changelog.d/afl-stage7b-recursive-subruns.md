- Implement AFL Stage 7B (`@std/control@1.spawn_subrun@1`) in `afl-ir` and `afl-engine`, enforcing
  `max_subrun_depth <= 4` statically and at runtime, deterministic idempotent `child_run_id`
  derivation recorded atomically under the parent fence before child dispatch, deadline and
  cancellation propagation, deadlock-free reserved return slot capacity on `SubrunSuspended`,
  atomic per-depth slot/byte/worker fit checks, orphaned child cleanup, and Gate 6 (`E0701`)
  loop-multiplicity parent reacquisition, child admission wait, and split active vs suspended
  child wall accounting. Nested subruns check the original requester identity while retaining
  each child's deterministic execution ID for durable replay. Each child stays within the depth
  delegated at its spawn, and recovery checks the recorded start against its admission window.
  Resuming a run with a revoked requester or starter cancels its pending descendant subruns.
