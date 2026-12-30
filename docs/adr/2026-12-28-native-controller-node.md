# ADR-2026-12-28-native-controller-node: Native Single-Active Controller Node (`af-controller`)

- **Status:** accepted
- **Date:** 2026-12-28

## Context

AFactory fleet operations previously coordinated multi-host job queuing, admission, grant
accounting, worker health, and crash recovery through ad-hoc Python scripts, systemd timers,
three separate SQLite databases, JSON markers, advisory locks, and SSH/QEMU-agent polling.
This created split state across tools, fragile crash-recovery boundaries, and no unified
contract for single-start dispatch or grant conservation.

Following 33 multi-model AFL design review rounds (Neon, Carbon, and Solana; final panel
`v2-r33-ec5928c4` recording `0` unresolved major findings across all three reviewers), the
owner locked Revision 33 as the final architecture baseline with two explicit scope decisions:

1. **Defer Etcd HA to Phase 7:** Start with a single-active controller backed by local
   SQLite WAL (`SingleNodeElector` enforcing per-directory-inode `flock(LOCK_EX | LOCK_NB)` on
   `<state_dir>` and `<state_dir>/controller.lock` plus held-fd `fstat` checks and best-effort
   point-in-time path-detachment detection; live external directory or ancestor swapping during
   startup or while a controller runs is unsupported — POSIX offers no atomic multi-component
   path-identity syscall — and cross-directory / restored-state authority is fenced by §3.2 Boot
   Fence-First), keeping v1 free of any Etcd dependency.
2. **Remove `af ant` from controller scope:** `af ant` is a workflow that schedules execution,
   not a controller client. The controller defines no `scheduled_occurrences` ledger or
   scheduled-occurrence API endpoints, and controller contract validators explicitly reject
   `ant:`-prefixed job, worker, grant, attempt, intent, event, and settlement identifiers to
   enforce this boundary.

## Considered Options

- **Option 1: Keep external Python orchestration and advisory locks.**
  Rejected because split SQLite stores and shell/SSH polling cannot enforce atomic
  commit-intent-before-dispatch, grant conservation across ACK loss, or fail-closed restore
  verification.
- **Option 2: Build an Etcd-backed HA controller immediately with multi-OS workers.**
  Rejected because distributed leadership, consensus failover, and non-Linux process-tree
  containment expand the safety surface before single-active SQLite durability and confined
  Linux cgroup v2 workers are proven in production.
- **Option 3: Native single-active `crates/af-controller` on SQLite WAL with signed Linux
  cgroup v2 workers and a 6-layer test suite (Chosen).**
  Isolates controller state and transport into a dedicated workspace crate with zero LLM
  runner, sandbox, connector, or telemetry dependencies, enforces fail-closed SQLite WAL
  recovery and worker fencing, and keeps Etcd HA as an independent Phase 7 rollout.

## Decision

AFactory introduces `crates/af-controller` (`NodeCapability::Controller`) and versioned
`af/controller-*@1` wire and persistence schemas in `crates/af-contracts`:

### 1. Crate Isolation & Dependency Boundaries

- `crates/af-controller` depends strictly on `af-contracts`, `af-process`, `af-redact`, and
  minimal synchronous/locked crates (`rusqlite`, `ed25519-dalek`, `hmac`, `sha2`, `subtle`,
  `serde`, `serde_json`, `thiserror`, `rustix`, and macOS-only `exacl` for Darwin ACL verification;
  `tempfile` is declared under `[dev-dependencies]` for test-only temporary directories).
- Per [ADR-2026-12-04-isolate-telemetry-from-new-crates](2026-12-04-isolate-telemetry-from-new-crates.md),
  `crates/af-controller` MUST have **zero** direct or transitive path to `af-telemetry`,
  `af-runner-*`, `af-sandbox`, `af-connector`, `tokio`, `axum`, `hyper`, or `tonic`.
- `unsafe_code = "forbid"` applies across the workspace.

### 2. Core Architectural Contracts

- **Single-active SQLite WAL (`af-controller/store@1`):** Serialized `BEGIN IMMEDIATE`
  writes (`PRAGMA journal_mode = WAL`, `synchronous = FULL`, `foreign_keys = ON`,
  `busy_timeout = 5000`, `0700`/`0600`), `<= 4 MiB` request cap, append-once `job_specs`,
  bounded `<= 1,000`-row `pending_dag_cascades`, and `32 MiB` / `64 MiB` WAL checkpoint
  backpressure.
- **Linux cgroup v2 production workers only:** Signed `PoolWorkerServer` protocol with
  persistent worker SQLite WAL journal (`journal_id`, 4-tuple `worker_floor = (G, E, I,
  fence_seq)`, `fenced_boot_seq`, journal-wide monotonic `boot_seq`/`daemon_seq`/`journal_seq`,
  `>= 72 h` retained tombstones/receipts, `0600` daemon-only Ed25519 keys, per-attempt runner
  receipt tokens) and confined Linux cgroup v2 GO-barrier (`cgroup.kill`, `cgroup.events`,
  unprivileged runner confinement probe). Non-Linux/macOS worker execution is out of v1 scope.
- **Single-start safety & strict grant ledger:** Commit-intent-before-dispatch with atomic
  `wire_sent` CAS, idempotent `lease` retries and `(lease_id, binding_digest)` dispatch
  checks, `lease-renew` serialized with watchdog expiry under `per-attempt lock ->
  worker_state_lock`, strict `token_cap` and per-job `max_tokens` (`new_reservation > 0`),
  `succeeded` and `{canceling, canceled}` precedence over budget exhaustion, and mechanical
  `Review <-> targeted repair` continuations driven by typed `af/controller-review-receipt@1`.
- **Fail-closed boot fencing, restore hold & migration:** Fence-First boot recovery with
  incarnation-aware journal continuity (Rules i–iv), sticky `Excluded`, orthogonal durable
  `draining`, `fence_access ∈ {none, settle_only, scoped_recovery, full}`, `doctor
  --verify-restore`, and crash-safe forward cutover/rollback (`rollback_in_progress`,
  `export_frozen`). Every successful `POST /v1/worker/fence` (both strict floor advances and
  exact-4-tuple equal-floor fences) acquires `worker_state_lock` and atomically invalidates
  every remaining unclaimed pre-dispatch durable lease into a durable `not_started`
  (`lease_expired_unclaimed`) tombstone and every `launching` claim into a durable
  `not_started` (`fence_aborted_launching`) tombstone (preserving `lease_id`,
  `lease_boot_seq`, and reconstruction metadata across `>= 72 h` retention), advances
  `journal_seq += 1` and records `fenced_journal_seq = journal_seq` for every new
  `request_digest` (replaying idempotently only on an exact `request_digest` retry) before
  returning `200 OK`, ensuring zero live unclaimed leases survive any successful fence
  snapshot and that post-fence mutating RPCs requiring `expected_min_journal_seq >=
  fenced_journal_seq` reject any delayed pre-fence `/lease` arriving after an equal-floor
  fence.

### 3. Mandatory Implementation Guardrails (Revision 33 Final Panel)

The seven narrow edge-case findings and two minor findings recorded on Revision 33 are binding
implementation requirements enforced directly in Rust and Layer 1–6 tests:

- **G1 (`restore_hold_active` / `isolation_proof_fresh`):** Clear `workers.isolation_proof_fresh
  = 0` across all workers whenever `restore_hold_active` is armed or pre-armed; forbid
  rollback fresh-proof exemption and `export_frozen` while `boot_fencing_in_progress ||
  restore_hold_active`.
- **G2 (Final `isolated_worker_obligations` clearance):** Clearing a job's final
  `isolated_worker_obligations` row atomically sets `outcome_verified = true` (and, if
  terminal with recovery gates clear, finalizes state and enqueues
  `pending_dag_cascades`/`continuation_triggers`) **only when verified outcome evidence is
  sufficient** (no `exited_ambiguous` uncertainty and no unresolved restore/gap
  restrictions); when outcome evidence remains insufficient (such as `exited_ambiguous`
  without cancellation or verified terminal receipt), clearance preserves
  `outcome_verification = unverified` (`outcome_verified = false`) until verified evidence or
  an audited disposition resolves it.
- **G3 (Independent `not_started` counter reversal):** Reverse qualifying non-restore
  `not_started` provisional charges before `effective_max_no` checks and re-derive
  provisionally terminal jobs strictly from `effective_max_no` (preserving `spec_rejected`
  finality).
- **G4 (`!export_frozen` & RPC commit revalidation):** Enforce `export_frozen == 0` inside
  every export-affecting `BEGIN IMMEDIATE` write transaction. On `POST /v1/worker/fence`
  response commit (including initial qualification of an unbound worker starting with
  `journal_id = None` and `fence_access = 'none'`), revalidate `(fence_seq, fence_access ==
  'none', !isolation_proof_fresh, !continuity_loss_isolation_pending)` (plus authorized
  fencing context if `Excluded`) before binding `journal_id`/checkpoint and transitioning
  `fence_access` from `'none'` to `'scoped_recovery'` or `'full'`. On every **post-fence**
  worker RPC response commit (`lease`, `lease-renew`, `dispatch`, `cancel`,
  `reconcile-abort`, `reclaim`, `reclaim-abort`, `settle`), revalidate `(fence_seq,
  fence_access != 'none', !isolation_proof_fresh, !continuity_loss_isolation_pending)` AND
  transactionally compare and monotonically merge the reply incarnation against the
  **current** persisted SQLite worker checkpoint and `fenced_journal_seq`,
  rejecting continuity violations and any reply
  predating `fenced_journal_seq` (superseded by a newer equal-floor fence) while keeping
  `max(current_stored, reply)` so genuine in-fence concurrent RPCs arriving in reverse
  `journal_seq` order never regress the durable checkpoint.
- **G5 (Durable `reclaim-abort` tombstone):** Under `worker_state_lock`, `reclaim-abort`
  kills `launching`/`active` cgroups and persists a `>= 72 h` `reclaim_aborted` tombstone
  even for absent `reclaim_id`s (checked by `reclaim` dedup across un-settled and retained
  settled records), or requires a confirmed newer floor before clearing controller occupancy.
- **G6 (Deferred continuation receipt persistence):** Persist `receipt_digest` and
  authenticated `af/controller-review-receipt@1` / continuation fields durably before
  `POST /v1/worker/settle` ACK and preserve them across cutover/rollback snapshots.
- **G7 (Post-proof handoff serialization):** Acquire the exclusive write guard on
  `worker_rpc_handoff_rwlock` **before** committing `isolation_proof_fresh = 1` or
  `export_frozen = 1` and hold it across the commit.
- **M1–M2:** Assert `pending_dag_cascades` is empty inside the `export_frozen` transaction;
  use explicit `OutcomeVerification::Verified` setters in code.

## Consequences

- `crates/af-controller` lands incrementally across focused PRs (contracts/skeleton, store/DAG/
  grants, worker protocol/registry, dispatch/reconciliation, HTTP/CLI, continuations/handoff/
  chaos), verified by 6 test layers registered in `.config/devrec/`.
- `af ant` remains an independent scheduling workflow outside controller contracts and state.
- Etcd-based HA remains deferred to a separate Phase 7 ADR and qualification gate.
