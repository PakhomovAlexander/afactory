# AF Perfect Scenarios — System & Engine Design (`AFL V1`)

**Date:** 2026-12-04 (AFL V1 Finalized Minimal-Core Architecture & MVP/RC1 Roadmap)  
**Baseline:** `PakhomovAlexander/afactory` `origin/main` at `4c66a994d` (`v0.15.3-rc.7` / `rc.8`; PR #1303)  
**Target Schemas (independently versioned):** `afl/ir@1` · `afl/opt-report@1` · `afl/sourcemap@1` · `afl/diagnostics@1` · `afl/help@1` · `afl/policy@9` · `afl-trust/1` · `afl-bundle/1` · `afl-lock/1` · `afl-ext/1` (manifest) · `afl-ext/rpc@1` (wire RPC) · `afl-harness@1` · `afl-env/1` · `afl/ext-test-report@1` · `af/connector-error@1` · `afl/decision@3` · `afl/signed-decision@3` (compat: `@2`) · `afl/auth-challenge@1` · `af/template-recipe@1` · `afl/status@1` · `afl/event@1` · `afl/test-report@1` · `afl/sim-suite@1` · `afl/store@20` · `af/cluster-scenario@2`  
**Legacy Quarantine:** Historical `af/scenario@12` / `af/scenario-store@18` stores stay read-only (`AGENTS.md`).

---

## 1. Executive Vision, Layer Boundaries & Core Shift

**AFL V1 (`AFactory Lang V1`, header `afl 1`)** is a public, cross-OS, harness-agnostic language for **Durable Agent-Native Pipelines**. Guided by **Minimal Core, Maximum Extensibility**, it separates a minimal **Layer 0 Core** (10 IR opcodes: `Let`, `Call`, `Decide`, `Grant`, `Parallel`, `Branch`/`Match`, `Revise`, `ForEach`/`SeqFor`, `ForBatch`, `Monitor` + `Hook`/`Cleanup`/`Obligation`/`Memory`, plus zero-opcode syntactic sugar `defaults`, `with approval`, `agent`/`template`, `context`, `agent.run`, `.settled`, `Maybe<T>`, `Receipt<C>`) from:
- **Layer 1 (`@std/*`):** domain-agnostic standard library (`@std/types@1`, `@std/agent@1`, `@std/exec@1`, `@std/notify@1`, `@std/control@1`, `@std/bytestore@1`, `@std/etl_wasm@1`).
- **Layer 2 (`@af/*`):** domain packs (`@af/git@1`, `@af/github@2`, `@af/review@1`, `@af/bench@1`, `@af/calendar@1`, `@af/media@1`, `@af/ledger@1`, `@af/podcast@1`, `@af/warehouse@1`, `@af/release@1`).
- **Layer 3 (`@ext/*`):** user Python/Rust/WASM extensions & custom harnesses on `afl-ext/1`, `afl-ext/rpc@1`, and `afl-harness@1`.
- **Environment & Policy Plane:** `afl.env.toml` (`afl-env/1`), `afl-policy.toml` (`afl/policy@9`), `afl-trust.toml` (`afl-trust/1`), `afl.lock` (`afl-lock/1`) — external waits use `call` with `execution_mode = "suspend_wait"` rather than a dedicated `await` keyword, and provider bindings never appear inside `.afl` files.

### Four Orthogonal Runtime Identities
- **Task / Step Execution ID:** Bounded agent, transform, or extension unit of work inside a run.
- **Run ID:** Admitted `workflow`/`monitor` instance under an immutable signed `Pin` and full tagged `afl-lock/1` closure.
- **Attempt ID:** Individual bounded retry within a step (tokens, active wall clock, tagged target triple & runtime closure digest).
- **Effect ID:** Logical external mutation pinned by deterministic idempotency key `E_idem` and durable store reservation `(authority_instance_id, effect_id)`.

---

## 2. Workspace Crate Topology & Sync Core Rules

1. **100% Synchronous Core (`af` & `afl-*`):** Zero `tokio`, `axum`, `hyper`, or `tonic` in `af` or `afl-*`.
2. **`af-telemetry` & `afl-*` Boundary Invariant:** Existing `4c66a994d` workspace crates retain their checked `af-telemetry` dependencies, while ALL new `crates/afl-*` and `crates/af-connector` crates have **zero** dependencies on `af-telemetry` (only `crates/af` wires `af_telemetry`); shared secret scrubbing lives in zero-dependency `crates/af-redact`.
3. **Strict Control / Data Plane Separation:** `afl-ir` and `afl-engine` manipulate O(1) `ManifestRef<T>` (~256 B backed by 256-ary Merkle chunks) and content-addressed `afl/batch-item@2` shard receipts; bulk `RecordBatch` Arrow IPC streams stay inside `crates/af-connector` (Linux pre-allocated `memfd_create(MFD_ALLOW_SEALING)` + `F_SEAL_*`, macOS/Windows RO `mmap` + copy-once output RO CAS) gated by atomic upfront `(input + output)` `max_shm_bytes` credit reservations.

```text
  .afl Sources (afl 1) ──▶ afl-lang (~1.8k LOC) ──▶ afl-ir (Verify -> ~_obs Opt -> Independent Witness Check)
  (or open afl/ir@1 JSON)                          │ (afl/opt-report@1 closed witnesses + FrameKey@1 + pure WIT)
                         ┌─────────────────────────┴──────────────────────────┐
                         ▼                                                    ▼
  afl-sim (*.afl.sim.json / cargo test) ──▶ afl-engine (Pure Reducer) ◀── af-connector / afl-ext/1 Pool (+ af-redact)
                                                   │                       (Unconditional No-Net Sandbox + Egress Proxy)
                         ┌─────────────────────────┴──────────────────────────┐
                         ▼                                                    ▼
              crates/af (af lang CLI, Depth-Tiered               crates/af-gateway (Isolated async bin:
              Etcd v2 Slots, AfHost, TUI, Sync OTLP)               Live HTTP upload & Webhook intake)
```

| Crate | Status | Responsibility |
| --- | --- | --- |
| `crates/af-redact` | **New** | Dependency-free secret/PII scrubber shared across `context`, `af-telemetry`, and extension error paths. |
| `crates/afl-ir` | **New** | Sole static verifier (`verify()`) & pre-run optimizer (`optimize()`): `afl/ir@1` (`Pin.ir_digest` + pinned `trust_digest`/`trust_serial`), full `pc_trust` (heads, guards, typed scalar/list/`Uri`-prefix `within` overloads, trap/branch/call `pc_call_done` capped by op/pkg ceiling, `PureBlock`, `ReviseExit`), `call` output meets + signed `afl-trust/1` `[packages.*]` ceilings (`attested_independent_of` / `attested_observation_of` / `attested_measurement_of`), `E0407` forbidding `Memory` writes in `for_batch` & `cas_put` in deferred outboxes while permitting explicit-key blind `put` in `parallel`/`for_each(parallel>1)`, choice-bound disjoint-union JCS (`$i64`/`$dur_ms`/`$ts_ms`/`$b64u`/`$principal`/`$ident`/`$digest`/`$uri`/`$artifact_ref`/`$manifest_ref`) + `AuthorityPredicate` `consumer_binding` (`E0506`), principal-based bipartite quorum/exclude satisfiability (`E0503`/`E0507`) before `on_decision_requested`, mandatory `base_sha` on git sinks, bounded `grant { authority, scope }`, monotone `policy { ... }` bounds + mandatory `SeqFor` `emit` + literal `batch_size <= 256` sequential bisection + joint pool/SHM/frontier `P_eff`, liveness SHM peak w/ `max_wasm_scratch_bytes`, checked `i64` pure-only `cse_hoist` / `auto_par` / multi-memory boundary-faithful `fuse_pure_transforms` `~_obs` optimizer + closed witness union, `af:pure-transform/world@1`. |
| `crates/afl-lang` | **New** | ~1.8k LOC frontend (`unsafe_code = "forbid"`, zero proc-macros): maximal-munch lex + unambiguous LL(2)/Packrat parse matching closed Appendix A (`PolicySection` / `InputsSection` w/ `PropSep`, `Memory`/`Agent`/`Context`/`Hook` in `Stmt`, `BranchStmt`/`MatchStmt` in `StepExpr`, `TupleType` in `PostfixType`, single `OpRef`/`PostfixExpr` dotted expression tree, explicit `acc` delimiter + mandatory `emit` in `SeqForExpr`, `HEX`, `PureBlock`, `WS`/`COMMENT`/`Sep`/`OptNL`, unsigned `INT`, exhaustive `ContextualKey`, `WithApproval` on `CallExpr`, post-parse `ReviseExit` totality check), descriptor-relative no-symlink imports (`openat2` / Windows handle checks), optional `agent.model` defaulting from `env_digest`, RC1 `af lang pkg lock` + `afl-lock/1` closure digest verification, TUF M-of-N `afl-trust.toml` verification. |
| `crates/afl-engine` | **New** | Pure `AflReducer::apply`, sleep/hibernate clocks (Linux slew-checked `CLOCK_BOOTTIME >= 100500` ppm via `adjtimex()`, `mach_continuous_time()`, `QueryInterruptTime()`/`GetTickCount64()`) + dual boot/UTC persistence (`boot_id`) + complete `err_local`/`err_remote` retention margin w/ `reconcile_active_bound`, two-phase bounded `MonitorEpoch` (durable `next_poll_at`, partitioned `#poll` vs `@diff_epoch` `FrameKey@1`), two-phase `Initiating` -> `Suspended` dual-clock `suspend_wait` durability, join-barrier transactional `KeyValue`/`EventLog` outboxes, durable pre-dispatch `max_cost_usd` (`pause_for_decide` `"resume_within_cap"`) & monotonic-release joint pool/SHM reservations, deterministic `(parent_run_id, FrameKey@1)` `spawn_subrun` + fenced active/suspended handoff, atomic 4-state live migration state machine, SQLite `afl/store@20`. |
| `crates/afl-sim` | **New** | Virtual boot+UTC clock, closed `afl/sim-suite@1` (`policy` allowlists/bounds separated from signed `trust` `owners`, `identity_directory`, `payee_directory`, `grant_delegations`, `run_meta.requester_attestation`, Arrow `bytestore_fixtures` + `expect_input`, canonical `/` `StepPath` + `#IDENT` selectors, step-keyed `audited_dropped_signers`, strict `E0803` field checks, closed `expect.reason` enum), `af lang dev`, `af lang ext test` (`afl/ext-test-report@1` bound to `manifest_digest` covering all `os_support[]`). |
| `crates/af-connector` | **New** | `afl-ext/1` host & Forced Broker Proxy: **unconditional no-net worker sandbox (`CLONE_NEWNET` / `sandbox-exec` / WFP block-all) for ALL out-of-process workers and agent harnesses** + SNI/Host/pinned-DNS/op-scoped permit proxy redeeming opaque `consume_permit`; warm pools partitioned by `(tenant_id, ext_pin_digest, op_secret_profile)` w/ idle shrink; host Arrow `max_record_batch_bytes <= floor(max_wasm_scratch_bytes / 4)` stream slicing (`"PureTransformTrap"` shard quarantine); two-phase `suspend_wait` RPC; universal `reconcilable_mutation` remote `E_idem` reconciliation + atomic `updateRefs` (`beforeOid = base_sha`) / `createCommitOnBranch` merge CAS + pre-dispatched sponsor linkage; host-clock `$/cancelRequest` watchdog; `SO_PEERCRED` + launch nonce + `afl-ext/rpc@1` u32-LE handshake; closed `afl-harness@1` discriminated transports & `pure`/`read_only`/`sandbox_exec`/`cas_mutation` `ToolDescriptor`; Stage-2 `afl-env/1` (`max_lanes`) + runtime-closure CAS resolver. |
| `crates/af-gateway` | **New** | Async HTTP upload & webhook intake (`H_redelivery`, `max_clock_width_ms`, contiguous `W`, buffering early callbacks through `deadline_anchor + reconcile_timeout + G`). |
| `crates/af-contracts` | **Extended** | SQLite callback handoff shared by the CLI and gateway. The CLI registers the retention horizon and reads timely callbacks for replay. The gateway authenticates and commits ingress. |
| `crates/af` | **Extended** | Exact normative `af lang` CLI (`init\|check\|validate\|compile\|test\|dev\|explain [--json]\|help\|ext\|pkg\|trust-dev-init\|auth-challenge\|pin\|start\|resume\|wait\|restart\|decide [--inspect]\|status`) + depth-partitioned Etcd `v2` slots + sync OTLP Span Links. |

The canonical `afl-trust/1` signing body omits an absent or empty `grants` map. A populated map
binds each delegation's authority group, allowed operations, send limit, and scope keys.

Stage 7A uses the existing root-controlled `/etc/af/host-admission.toml` to opt newly admitted
`af lang start` runs into cluster coordination. Set `[cluster]` with `profile` pointing to an
absolute, root-controlled `af/cluster-profile@2` file. The CLI reuses the profile's TLS identity,
credentials and voter admission checks. The MVCC revision floor applies to a dedicated Etcd
cluster whose entire keyspace is fenced to the Stage 7A coordinator protocol. Etcd revisions
are cluster-wide, so reserving an AFL prefix on a shared Etcd cluster is insufficient. Exclude
foreign writers and foreign leases, and use the engine's configured revision and backend quota
limits.
Ordinary coordinator mutations, including compaction watermark publication, share one CAS guard key.
A single atomic Etcd range comparison also detects writes that leave a newer live key anywhere in
the cluster. A foreign deletion or foreign lease expiry can still consume MVCC headroom between
the last revision read and commit. When a successful transaction advances by more than one
revision from its admission snapshot, the coordinator reports the expected and committed revisions
and the managed lease-expiry reserve to stderr. This diagnostic cannot undo the commit or attribute
the drift to a specific writer. Admission reserves the impact of managed ownership lock expirations
and refuses inconsistent quota or lock prefix responses before issuing the transaction. Each slot
mutation compares its own lock revision in the same transaction. Recovery lists receipt keys in
bounded pages, checks the window bitmap and validates the actual receipt bytes against the claim
before taking ownership. Receipt writes update that claim atomically. Recovery and compaction compare
the observed revision and claim revision when committing.
Batch initialization compares the batch's receipt prefix for emptiness in the same
transaction that creates the claim, installs the window and advances the owner fence.

Resume and decision execution use the recorded cluster identity. Each invocation acquires the
root slot and renews its lease during execution. Clustered journal writes stage redo on the
existing host-local SQLite lineage. An Etcd transaction publishes the redo identity while
comparing the exact slot and lease revisions. SQLite applies the published redo and records its
settlement in one transaction. The internal CLI worker opens the run's admitted cluster from
its recorded binding and protected host configuration. The Store opens its journal writer within
the coordinator-checked operation. It checks the head and live fence after acquiring the SQLite
writer lock, before commit, and again before reporting success. Each Etcd single-key response must
agree with the requested key and any supplied count. Inconsistent reads leave pending redo intact.
A successor can recover a committed settlement if the former owner loses its fence during
SQLite commit.
The AFL TLS transport uses a root-controlled curl from the system executable directories and
a private trust directory under `/tmp`. Projection
requires a head committed after the current fence was installed. Recovery requires the
predecessor head to predate the new lease lock. Both verify the staged redo's hash before
applying it. A successor recovers the last published identity before discarding abandoned
staging. A waiting run releases ownership and retains its quota. Terminal completion retires
the slot and releases quota under the live fence.

---

## 3. Core Architecture & MVP/RC1 Delivery Boundary

- **Strict RC1 vs Post-RC1 Split (see `IMPLEMENTATION-PLAN.md`):**
  - **Pre-RC1 Vertical Slice (`AFL V1.0-rc.1`):** `afl-lang` + `afl-ir` Gates 1–7 (`--opt=none` identity optimizer, `env_digest`, `afl-lock/1` closure digest, & `afl-trust.toml` local M-of-N verification) + `afl-sim` strict runner + single-host `afl-engine` (`afl/store@20`, slew-aware `CLOCK_BOOTTIME` + `err_remote`, `call`, `agent.run`, `parallel`, `optional`, `branch`/`match`, `require`, `revise`, `decide` + CLI `--inspect` & minisign) + **out-of-process no-net sandboxed** `@std/agent@1` harness bridging `af-provider-api` via host egress proxy (with separate `egress = []` `exec.run` / `git.apply_patch` / `git.seal_snapshot` overlay child sandboxes) + Linux/macOS no-net subprocess connector (`@std/types@1`, `@std/exec@1`, `@std/notify@1`, `@af/git@1`, `@af/github@2`, `@af/review@1` + remote `E_idem` reconciliation). Immediately runs `af-dev-issue.afl` and `review-pipeline.afl` so AF development runs on AFL itself at RC1.
  - **Post-RC1 Stages (4–7 -> AFL V1.0 GA):** Durable `memory` + `@af/bench@1` (`autoresearch.afl`), 2-phase `monitor` + `grant`/`obligation` + `af-gateway` + Windows `AppContainer`/WFP + warm `--rpc-fd` pools + offline `afl-bundle/1` + remote TUF mirror (`podcast-episode.afl`), `for_batch` Merkle `ManifestRef` + pure WASM + SHM credits + pure-only `~_obs` optimizer (`parquet-etl.afl`), and Etcd `v2` cluster slots + `spawn_subrun` + 4-state `verify_migration()` cutover.
- **Lossless Choice-Bound WYSIWYS Decisions:** Signer tools compute SHA-256 locally over RFC 8785 JCS with disjoint type-wrappers (`$i64`, `$dur_ms`, `$ts_ms`, `$b64u`, `$principal`, `$digest`, component-aware `$uri`), full `AuthorityPredicate` (`quorum`, `require_groups`, `all_of_groups`, `exclude_principals_digest`, `allow_self_approval`), `authorized_choices`, `consumer_binding`, and `prompt_digest`. Principals (resolved exclusively via signed `afl-trust.toml` `[identity_directory]` / `[payee_directory]` + `[owners.*]` + `[packages.*]` ceilings, failing closed on unmapped identities or unsatisfiable bipartite quorum/exclude constraints before `on_decision_requested`) are deduplicated to at most 1 vote across `quorum` + `require`.
- **Content-Addressed ETL & Credit-Safe Streaming:** Staged item receipts key on `SHA256("afl/batch-item@2" || canonical_receipt_bytes)` stored in Stage-6 SQLite index locally and Stage-7 out-of-slot Etcd `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` (window-anchored at `batch_idx < last_compacted_cursor + buffer_batches` and compacted via atomic CAS `Txn`s each folding `<= 64` batches + updating `last_compacted_cursor` + deleting those exact `<= 64` keys so live keys NEVER exceed `buffer_batches`), enforcing `batch_size <= 256` sequential bisection within a single lease, worst-case split accounting in Gate 6 `batch_waves`, host Arrow stream slicing (`OversizedRecordRow` shard quarantine), joint pool/SHM/frontier `P_eff` w/ monotonic post-step release, and liveness-bounded `(input + WASM scratch + output)` `max_shm_bytes` quanta strictly deadlock-free while building O(N) 256-ary Merkle `ManifestRef` trees.
- **Depth-Partitioned Sub-Run Quotas & Prefix Migration Proof:** Etcd admission quotas partition by nesting depth `0..4`, `spawn_subrun` separates active vs suspended child wall clock, and `verify_migration()` verifies committed-prefix IR/arg equivalence inside an atomic recoverable cutover state machine.

### Benchmark baselines and publication timing

The benchmark host resolves the requested local branch once and captures the exact commit.
The candidate and evaluator mount the same private, read-only materialization of that commit.
Before attestation, the host verifies `resolved_commit` and checks that `tree_ref` names the
staged canonical Git tree object payload (`application/x-git-tree`). It also requires
`empty_diff_ref` to canonically name a staged zero-byte `text/x-patch` artifact and
`empty_diff_digest` to match the SHA-256 digest of those bytes. The loose checkout's tracked
edits and untracked files never enter the benchmark inputs.

The cross-crate snapshot pack tests run in `binary_id(af::it)`.
The `overlay::tests::snapshot_packs::` prefix in the connector becomes
`snapshot_packs::cases::` in that binary, with all three test names preserved.
The fixture compiles the connector reader with its private test transport. The `af` test
host already links the production pack writers, so the connector can keep its isolated
dependency graph.

Publication decision issuance and signed report timestamps use trusted observed UTC.
Conservative clock bounds govern authorization, expiry and the Run wall budget.
Preparation and dispatch each track clock advances starting with the sample that sets
their wall deadline, so rollback at the start of preflight is refused.
The host resamples after preflight and rechecks at each remote write. The signed report
and decision consumption are recorded atomically with the effect reservation. A restart
before reservation can sign a fresh report. A restart after reservation uses the original
signed request for read-only reconciliation.
