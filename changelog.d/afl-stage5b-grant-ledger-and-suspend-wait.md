- Implement Stage 5B bounded `grant` ledger `(authority_instance_id, effect_id)` in `afl-lang`,
  `afl-ir`, and `afl-engine` (`afl/store@24`) with explicit `authority`, verified resource `scope`,
  `obligation`, `.settled` tracking, `on_exhaust`/`on_drain`/`on_timeout` hook dispatch, and
  two-phase `Initiating(deadline_anchor) -> Suspended(min(deadline_anchor, suspended_at + suspend_timeout))`
  `execution_mode = "suspend_wait"` RPC handshake with `reconcile_active_bound` Phase-2 accounting
  and crash-safe resumption.
