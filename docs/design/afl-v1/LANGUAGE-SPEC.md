# AFL V1 (`AFactory Lang`) — Public Specification, Extension Model & Blueprints

**Product Release:** AFL V1 (`1.0`) · **Language Header:** `afl 1` (`.afl`) · **Lockfile:** `afl.lock` (`afl-lock/1`) · **Trust Policy:** `afl-trust.toml` (`afl-trust/1`) · **Env Binding:** `afl.env.toml` (`afl-env/1`)  
**Crates:** `crates/afl-lang` (~1.8k LOC frontend) · `crates/afl-ir` (`verify` + `optimize`) · `crates/afl-engine` · `crates/afl-sim` · `crates/af-connector`  
**Schemas (independently versioned):** `afl/ir@7` · `afl/compilation@8` · `afl/opt-report@1` · `afl/sourcemap@1` · `afl/diagnostics@1` · `afl/help@1` · `afl/decision@3` · `afl/signed-decision@3` (compat: `@2`) · `afl/auth-challenge@1` · `afl/status@1` · `afl/policy@9` · `afl-trust/1` · `afl-bundle/1` · `afl-lock/1` · `afl-ext/1` (manifest) · `afl-ext/rpc@1` (wire RPC) · `afl-harness@1` · `afl-env/1` · `afl/ext-test-report@1` · `afl/sim-suite@2`\
**CLI:** `af lang <init|check|validate|compile|test|dev|explain|help|ext|pkg|trust-dev-init|trust-preimage|auth-challenge|pin|start|resume|wait|restart|decide|status> [--json]`

> **Design Status Notice (Pre-Implementation):** This specification defines the target **AFL V1 (`afl 1`)** language, type system, verifier, optimizer, and machine schemas. As of baseline `PakhomovAlexander/afactory` (`v0.15.3-rc.8` / `4c66a994d`), AFL crates (`crates/afl-*`) are **specified and planned, not yet implemented in Rust**. See [IMPLEMENTATION-PLAN.md](IMPLEMENTATION-PLAN.md) for the exact `Stages 0–3 -> AFL V1.0-rc.1` delivery path vs deferred `Stages 4–7` capabilities.

---

Find proposed changes and their review and availability records in the
[AFL Improvement Proposal registry](../../aflip/README.md).

## 1. Core Values & Public Philosophy

AFL is a **public, domain-agnostic, agent-native language for Durable Agent-Native Pipelines**. It is NOT a general-purpose scripting language; five hard invariants are enforced directly in its syntax, type system, and pre-run verifier:

1. **Durability as Syntax (Zero Replay Landmines):** Every `step` is an explicit durable checkpoint (`FrameKey@1`), surviving process crashes, OS sleep, host reboots, and multi-week waits without Temporal/DBOS-style host replay non-determinism bugs.
2. **Provenance, Choice-Bound & Principal-Deduplicated Authority:** LLM outputs (`TaskOutput`), unpinned `--inputs` (`Untrusted`), and mutable memory cannot steer privileged sinks without a single-use `decide` receipt whose RFC 8785 JCS preimage commits to the permitted `authorized_choices`, exact consumer arguments (`E0506`), and principal-deduplicated signatures.
3. **Single-Stage Semantics (Zero Staging Cliffs):** Every operator (`&&`, `||`, `is`, `within`, `-`, `branch`, `match`) evaluates in one deterministic IR semantics — never dual build-time vs runtime evaluation.
4. **Total, Bounded, Optimizable Graphs:** No unrestricted recursion, unbounded `while`, or raw `memory` reads inside pure expressions. Workflows lower to finite, provably bounded `afl/ir@7` DAGs eligible for observational-equivalence optimization (`~_obs`).
5. **Cross-OS, Unconditionally Confined Extensions (`afl-ext/1`):** Host paths, credentials, and worker pools live in `afl.env.toml`; out-of-process workers always execute inside network-denied sandboxes with a forced broker proxy (or in-process pure WASM) across Linux, macOS, and Windows.

---

## 2. 60-Second Quickstart & Developer Ergonomics

### 2.1 Zero-Friction Hello World (`< 60s` to First Verified Simulation)

`af lang init quick_pr_check.afl --from @af/review/quick_pr_check` materializes `quick_pr_check.afl`, its starter strict simulation suite `quick_pr_check.afl.sim.json`, starter `afl.lock` (`af lang pkg lock`), and starter templates [afl.env.example.toml](scenarios/afl.env.example.toml), [afl-policy.example.toml](scenarios/afl-policy.example.toml) (allowlists and bounded multipliers like `policy.allowed_repos`, distinct from `[owners]` quorum groups in `afl-trust.toml`), and [afl-trust.example.toml](scenarios/afl-trust.example.toml). Notice: `check`, `validate`, `compile`, and `test` evaluate `env.*` and `policy.*` **symbolically** (using `policy { ... }` bounds when `--policy` is omitted, zero config flags needed in the 60s quickstart); **`af lang pin`** seals `--env`, `--trust`, and (if used) `--policy` into an immutable `Pin`, which `start` and `resume` consume directly (`af lang trust-dev-init --unsafe-local-dev` generates a dev-only trust root accepted **only** when BOTH host-controlled `/etc/af/host-admission.toml` sets `allow_unsafe_local_trust = true` AND `--allow-unsafe-local-trust` is passed on `pin`/`start`/`resume`, strictly rejected in production with exit `3`):

```bash
af lang init quick_pr_check.afl --from @af/review/quick_pr_check
af lang validate --opt=none quick_pr_check.afl
af lang test quick_pr_check.afl.sim.json
```

```afl
afl 1

import "@af/git@1" as git

defaults @af/git@1 {
  timeout: 2m
  retries: 2
}

agent template reviewer {
  read_only: true
  timeout: 15m
}

workflow quick_pr_check {
  inputs {
    repo: git.RepoSlug within policy.allowed_repos
    pr_number: Int<1..999999>
    head_sha: git.Sha
  }

  limits {
    max_active_wall: 1h
    max_wall: 26h
    max_cost_usd: 10
  }

  agent auditor from reviewer {
    provider: env.codex_sol
    model: "gpt-6.2-sol"
    role: "Quick PR safety reviewer"
    result_schema: "@std/agent@1/ReviewReport"
  }

  step diff = call git.fetch_pr@1(repo: in.repo, pr_number: in.pr_number, head_sha: in.head_sha)

  context ctx {
    include: [diff.title, diff.changed_files_summary]
    mounts: { patch: diff.diff_ref }
    max_tokens: 32000
    on_overflow: fail
  }

  step report = agent.run(agent: auditor, context: ctx, timeout: 15m)

  require report.blockers == 0 else cancel("Safety review blocked merge: " + report.summary)

  // `with approval(...)` attaches to `call` only, binding authorized_choices=["approve"],
  // excluding run.started_by + diff.contributors, and requiring atomic base/head CAS.
  step merged = call git.merge@1(
    repo: in.repo
    pr_number: in.pr_number
    base_branch: diff.base_branch
    base_sha: diff.base_sha
    head_sha: in.head_sha
    diff_digest: diff.diff_digest
    review_summary: report.summary
  ) with approval(policy.maintainers, quorum: 1, exclude: [diff.contributors], expires: 24h)

  outputs {
    merge_sha: merged.commit_sha
    report_summary: report.summary
  }
}
```

### 2.2 Ergonomic Shortcuts & Built-in Aliases
- **Core Generic Aliases:** `Receipt<C>` (`DecisionReceipt<C>`), `Maybe<T>` (`Optional<T>`), and `<ident>.settled` (desugaring syntactically to `settled("<ident>")`). Domain/format types (`std.Url`, `std.Slug`, `std.DateIso`, `std.Email`, `git.RepoSlug`, `git.Sha`, `git.Branch`) live in `@std/types@1` and `@af/*` rather than Core grammar builtins.
- **Deterministic Scalar Stringification:** Binary `+` with a `Text` operand accepts `Int | Bool | Duration | Principal | Digest | Uri | Identifier` plus package domain types refining `Text`/`Uri` (`std.Slug`, `std.DateIso`, `std.Email`, `git.Sha`, `git.Branch`, `git.RepoSlug`, stringified via their canonical normalized scalar form), so prompts like `"DLQ: " + transformed.dlq_count`, `"Partition " + in.partition_date`, and `" (" + snap.diff_digest + ")"` typecheck deterministically without `Bytes` or arbitrary structs.
- **Layer-0 Surface Sugar (zero extra IR opcodes):**
  - `defaults @pkg@v { timeout: <DURATION>, retries: <INT> }` injects step-level timeout/retry metadata during `afl-lang` lowering.
  - `agent template <name> { ... }` + `agent x from <template> { ... }` factors agent defaults, and `agent.run(...)` lowers to `Call(@std/agent@1.run, harness: afl-harness@1)` with static tool/memory exclusivity checks (`E0407`) and base `output_trust = TaskOutput` (meeting input/context trust via the standard `call` rule). Every `agent` / `template` / `agent.run` producing typed record projections MUST resolve a pinned `result_schema` string (`"@pkg/Schema"`, e.g. `result_schema: "@af/git@1/PatchCandidate"`) via precedence **`step > agent > agent template`** (validated statically as `E0201` and at harness output before checkpointing). Timeout/retry precedence is strictly: `step property > agent block > agent template > defaults @pkg@v` (else `E0702`).
  - `call op(...) with approval(<group>, quorum: K, exclude: [...], expires: D)` desugars deterministically under normative `StepPath` `<step_name>/approval` into `decide(choice: ["approve", "reject"], authorized_choices: ["approve"], exclude: [run.started_by, ...], bind: [<all consumer business args>], expires: D)` + `require` + `endorse_with` (`decide.expires` is mandatory everywhere, `E0702`). Self-approval requires `allow_self_approval: true`; any signed-policy-flagged mutating op with `requires_principal_exclusion: true` and `affected_principal_args: [...]` (e.g., repository contributors or payment recipients) emits `E0503` if no `VerifiedOp` exclusion covering those principals is configured.
- **Key Verifier Diagnostics (`af lang explain <code>`):** `E0401` (Untrusted sink/locator), `E0406`/`E0507` (Unpinned RBAC / Untrusted exclude), `E0501`/`E0502` (Affine double-spend / loop capture), `E0506` (Unbound consumer choice or args), `E0605` (Incomparable benchmark / worker fingerprint mismatch), `E0305` (Non-total `revise` exit), `E0701`/`E0702` (Wall / missing timeout or expiry), `E0901` (Deferred post-RC1 feature).

---

## 3. Core Architecture: Minimal Core, Maximum Extensibility

### 3.1 Normative Inclusion Test & Five-Layer Boundary Model

**Core Inclusion Rule:** A construct belongs in **Layer 0 Core** *only* when durability checkpointing, static `Trust`/`pc_trust` provenance, affine single-use authority, finite termination bounds, or control/data-plane safety cannot be enforced soundly across an opaque package `call`. Domain concepts, harnesses, VCS providers, benchmark runners, calendars, media, and ETL kernels MUST live outside Core.

| Layer | Boundary & Contents | Why Here / What Stays Out |
| --- | --- | --- |
| **Layer 0: Core (`afl 1`, `afl-lang`, `afl-ir`, `afl-engine`)** | **10 Core IR Primitives:** `Let` (pure), `Call` (universal op/subflow/harness call), `Decide` (affine human quorum), `Grant` (bounded delegated capability), `Parallel` (bounded concurrency), `Branch`/`Match` (total dispatch), `Revise` (`on_exhaust: emit_state \| cancel \| escalate`), `ForEach`/`SeqFor` (bounded item loops), `ForBatch` (bounded streaming shard loop), `Monitor` (+ `Hook`, `Cleanup`, `Obligation`, linearizable `Memory`).<br>**Core Types:** `Bool`, `Int`, `Text`, `Bytes`, `Duration`, `Timestamp`, `Uri`, `Identifier`, `Principal`, `Digest`, `ArtifactRef<Mime>`, `ManifestRef<T>`, `QuarantinedShard`, `EntryHandle`, `List<T>`, `Record`, `Optional<T>`, `DecisionReceipt<C>`, `Grant<T>`, `EventLog<T>`, `KeyValue<K, V>`.<br>**Layer-0 Lowering Sugar:** **RC1:** `defaults`, `agent`, `agent template`, `context`, `agent.run`, `with approval(...)`, `Maybe<T>`, `Receipt<C>`; **Stage 5:** `<id>.settled`. | **Kept in Core:** e.g. `for_batch` requires compile-time `buffer_batches <= 1024`, upfront `(in+out)` `max_batch_shm_bytes` credit checks, `cursor_bitmap` checkpoints, and trap-safe pure fusion.<br>**Excluded from Core:** no top-level `provider` decls or `schedule` blocks in `.afl` (host bindings live in `afl.env.toml`), no separate `await` keyword (external waits use `call` with `execution_mode = "suspend_wait"`), no duplicate synonyms (`scenario`/`sub_scenario`/`ant`), no domain types (`GitSha`, `RepoSlug`, `Email`), and domain-agnostic `revise.on_exhaust: emit_state` only. |
| **Layer 1: Standard Library (`@std/*`, domain-agnostic)** | `@std/types@1` (`Email`, `Slug`, `DateIso`, `Url`), `@std/agent@1` (`run`, `triage_untrusted@1`, `ReviewReport`, `EvalVerdict`), `@std/exec@1` (`run(tree_ref, profile)` — VCS/Rust-free isolated runner), `@std/notify@1`, `@std/control@1` (`spawn_subrun`), `@std/bytestore@1`, `@std/etl_wasm@1`. | Universal domain-neutral building blocks bundled with `af`. Zero VCS/media/finance concepts in `@std/*`. |
| **Layer 2: Domain Packages (`@af/*`)** | `@af/git@1` (`RepoSlug`, `Sha`, `Branch`, `PatchCandidate`, `fetch_pr`, `checkout_worktree`, `apply_patch`, `seal_snapshot`, `release_worktree`, `merge`, `open_pr`), `@af/github@2` (`fetch_issue`), `@af/review@1` (`summarize_reviews`, `evaluate_gate`, `verify_goal`), `@af/bench@1` (`ExperimentMetric`, `HypothesisNote`), `@af/calendar@1`, `@af/media@1`, `@af/ledger@1`, `@af/podcast@1`, `@af/warehouse@1`, `@af/release@1`. | Implemented on standard `afl-ext/1` + `afl-ext/rpc@1` + `afl-harness@1` ABIs. Package-qualified types resolve statically through imported package schemas with explicit generic arity checks. |
| **Layer 3: Custom Extensions (`@ext/*`)** | User Python pools (`--rpc-fd` / named pipes), Rust binaries, pure WASM (`af:pure-transform/world@1`), custom agent harnesses (`afl-harness@1`), e.g. `@ext/issue_sync_ref@1` (Stage 5) & `@ext/geo_enricher@1` (Stage 6). | Confined identically to `@af/*` inside unconditional no-net sandboxes + broker proxy. |
| **Environment & Policy Plane** | `afl.env.toml` (`afl-env/1`), `afl-policy.toml` (`afl/policy@9`), `afl-trust.toml` (`afl-trust/1`), `afl.lock` (`afl-lock/1`). | Host credentials/pools live in `afl.env.toml`; workflow allowlists/bounds live in `afl-policy.toml`; root keys, `[owners.*]`, identity/payee directories & package ceilings live in signed `afl-trust.toml`. |

### 3.2 High-Throughput ETL, Content-Addressed Shards & Tiered Admission
1. **O(1) `ManifestRef<T>`, Merkle Chunking & `for_batch` Range Semantics:**
   - Core defines `ManifestRef<T> := { digest: Digest, shard_count: Int, rows: Int, roaring_bitmap_digest: Digest }` (~256 B control metadata backed by a 256-ary Merkle chunk tree — O(N) CAS writes, zero O(N^2) rewrites, and **zero** domain source URIs inside Core) plus closed `QuarantinedShard := { shard_id: Identifier, error_code: Identifier, receipt_digest: Digest }`. Domain scan ops return typed wrappers (e.g. `@std/bytestore@1.scan_parquet` returns `{ manifest: ManifestRef<ParquetShard>, verified_source_uri: Uri }`).
   - `for_batch <ident> in <PathExpr> with (batch_size: N, max_items: M, parallel: P, buffer_batches: K, max_batch_shm_bytes: S, max_uncompressed_shard_bytes: U, batch_timeout: D, max_quarantine: Q, checkpoint: cursor_bitmap, on_item_error: quarantine) { ... }` returns `{ output_manifest: ManifestRef<OutT>, dlq_manifest: ManifestRef<QuarantinedShard>, dlq_count: Int }`: Gate 6 enforces **`1 <= batch_size <= 256`** (`E0701`), and `min(parallel, ceil(max_items / batch_size)) <= K <= 1024` (fixed `<= 128 B` sliding window bitset in the `< 1 KiB` Etcd coordinator slot). `max_items` and `max_quarantine` count underlying shard units: if runtime `manifest.shard_count > max_items` (or `len(list) > max_items` in `for_each`/`SeqFor`), execution **fails closed before dispatching item `0`** (never silently truncating). Coalesced batches (`batch_size > 1`) produce a typed union shard view and fall back to **sequential binary bisection inside the owning worker's single `(owner_epoch, gen)` lease** before quarantining failing shards (preserving 1-bit coordinator state and single `/receipts/<for_batch_id>/<batch_idx>` key fencing).
   - **Windowed Batch Wave Time, Joint Admission & Monotonic Release (`B >= 1`):** Let `B = batch_size`, `M_b = ceil(max_items / B)`. For `per_tenant_profile` pools and host SHM, run admission atomically reserves `peak_run_pool_lanes(run, p)` AND `limits.max_shm_bytes` (+ frontier direct-commit credits) **before `max_active_wall` starts** (`queueing` or failing admission `E0703`), setting **`P_eff = min(parallel, min_{p in body_pools} floor(reserved_pool_concurrency(p) / peak_body_concurrency(body, p)), floor(reserved_shm_credits / max_batch_shm_bytes))`** (and summing `P_eff * peak_body_concurrency(body, p)` across concurrent outer `parallel` arms; defaulting pool factor to `parallel` if `body_pools` is empty — pure WASM). Each reservation on pool `p` or SHM monotonically releases once the committed DAG frontier passes the last reachable node referencing it (freeing `@ext/geo_enricher` before post-ETL `decide` waits). When `B == 1`, `batch_waves = ceil(M_b / P_eff) * batch_timeout`. When `B > 1`, let `K_eff = max(1, buffer_batches)`, `W_win = ceil(M_b / K_eff)` and `M_w = min(K_eff, M_b)`; unless a lower `max_splits: S` limit is declared and runtime-enforced (failing with `E0701`), coalesced healthy batches can legitimately overflow batch ceilings and succeed on singleton retries (consuming zero `max_quarantine`), so Gate 6 charges worst-case splits over all batches: `batch_waves = W_win * (ceil((M_w * (2 * B - 1)) / P_eff) + (2 * B - 2)) * batch_timeout` (with `S` replacing `M_w` inside `ceil((M_w + S * (2 * B - 2)) / P_eff)` when `max_splits: S` is declared) and verifies `inner_steps_critical_path <= batch_timeout` (`E0702`).
2. **Per-`RecordBatch` WASM Streaming (`af:bytestore/stream@1`):**
   - `let` pure WASM stages compile against a stateless per-`RecordBatch -> RecordBatch` WIT kernel interface (`af:bytestore/stream@1`) with explicit static scratch ceiling `max_wasm_scratch_bytes` (default `16MiB`), enabling single-pass streaming without buffering 128 MiB intermediate shards. `af-connector` normatively enforces host-side Arrow IPC stream slicing so every incoming `RecordBatch` entering a WASM kernel satisfies **`max_record_batch_bytes <= floor(max_wasm_scratch_bytes / 4)`** (default `4 MiB`): any single row exceeding that ceiling raises canonical `PureTransformTrap` (`OversizedRecordRow`) and quarantines the **entire containing shard** into `ManifestRef<QuarantinedShard>` (bisecting when `B > 1`, preserving 1-bit `is_dlq` receipts and shard-unit `max_quarantine`).
3. **Content-Addressed Shard Staging (`afl/batch-item@2`) & Atomic `<= 64`-Batch Merkle Compaction:**
   - Staged shard outputs and `QuarantinedShard` DLQ receipts hash deterministically: `receipt_digest = SHA256("afl/batch-item@2" || canonical_receipt_bytes)`.
   - Workers write `(batch_idx, shard_range, receipt_digest, is_dlq)` (or a `sub_receipts[]` array smaller than 48 KiB of canonical JSON in Stage 7A) strictly via `(owner_epoch, gen)`-fenced writes: locally via the Stage 6 SQLite receipt index, and distributed in Stage 7 at out-of-slot Etcd keys `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>`.
     Stage 7A persists the out-of-slot record as `afl/batch-item@4` and addresses the
     compact sub-receipt payload under `afl/sub-receipts-cas@3`. For a batch of `n`
     sub-receipts, each shard ID and optional error code share an ASCII byte allowance
     of `floor((49151 - 24) / n) - 60`. That leaves 131 bytes per entry at 256 shards.
     At that size, a 128-byte shard ID leaves three bytes for the optional error code.
     Before dispatch, the producer derives the bound for each batch from the ordered shard
     inventory and the longest code in the vocabulary, including all quarantine outcomes.
     The final partial batch uses its actual width. The coordinator atomically binds a
     digest of the inventory, code vocabulary and receipt contract in the window's
     `af/cluster-batch-claim@5` record. Initialization retry and successor-owner
     resumption both require the same contract. The active fence and window progress gate
     work access. A receipt with per-shard outcomes must match the admitted shard ID at
     each index and use only declared codes. The admitted producer can fold a complete
     set of healthy outcomes into an ordinary aggregate. The aggregate carries the
     producing contract digest and the coordinator requires the producer-created value
     at submission. Decoding stored bytes does not create a submit-ready aggregate.
     The compact decoder enforces the same allowance and verifies complete coverage
     and the encoded size.

     The claim keeps one digest of the contract and exact canonical bytes for each live
     receipt. Receipt commit writes this evidence, the receipt and its bitmap bit in
     the same fenced transaction. Recovery and compaction validate stored content and
     matching CAS payloads before accepting progress. Compaction removes the corresponding
     live evidence in the transaction that anchors the validated receipt in the Merkle
     frontier. The live evidence stays outside the slot and the sub-receipt payload.
     The canonical payload is `[base, entries]`, where `base` is the lowest shard
     index (zero for an empty list). Each entry stores unpadded base64url of its one-byte
     relative index, eight-byte big-endian row count and 32-byte SHA-256 digest, followed
     by `!` for quarantined entries or `:` otherwise, the shard ID, `:` and its
     optional error code. An absent code leaves the suffix empty. The formula reserves
     24 bytes for outer framing and the full base, and 60 bytes per entry for metadata and
     delimiters. Staged shard digest preimages retain the `afl/batch-item@2` domain.
   - **Window-Anchored CAS Merkle Frontier Compaction:** A receipt must satisfy
     `batch_idx < last_compacted_cursor + buffer_batches`. When `contiguous_cursor >
     last_compacted_cursor`, each fenced Etcd transaction folds and deletes a slice of
     at most 64 contiguous receipts and advances the cursor with the new Merkle frontier.
     On HTTP Etcd, recovery, receipt commits, and compaction compare the revision of every
     validated live receipt, including those outside the selected slice. They also
     compare sub-receipt CAS entries or require their continued absence. Receipt
     commit validates and compares the incoming receipt's CAS entry as well, and
     completion binds its empty receipt-prefix observation to the closing transaction.
     The 128-operation transaction budget gives the HTTP coordinator 57 receipt credits,
     shared by dispatched batches and live receipts. The coordinator records a
     reservation in the claim before exposing shards to the dispatcher. If there is
     no compactable prefix, the missing batch at the cursor has first claim on the
     remaining credit. Receipt commit atomically converts a reservation to a live
     receipt. Compaction releases the credit. A dispatcher can cancel a reservation
     once its work has stopped and gives up any pending outcome. Cancellation advances
     the fence before the credit can be reused. Takeover retains reservations by batch
     index so a successor can reconcile outcomes or cancel abandoned dispatches.
     Retrying an ambiguous dispatch for the same batch reuses its reservation. Workers
     release SHM before waiting for frontier progress.
4. **Deadlock-Free Liveness SHM Accounting (`max_batch_shm_bytes` / `max_shm_bytes`):**
   - `for_batch` declares mandatory `max_batch_shm_bytes` and `max_uncompressed_shard_bytes`. Gate 6 verifies `batch_size * max_uncompressed_shard_bytes` (and any intermediate pure-WASM `max_output_shm_bytes`) `<= first_shm_step.max_input_shm_bytes` (without inspecting opaque package kwargs!), checks `peak_lane_shm_bytes <= max_batch_shm_bytes` across simultaneous liveness of `(initial shard.arrow_stream + max_wasm_scratch_bytes + active step input/output Arrow IPC arenas)`, verifies workflow-wide `peak_concurrent_shm_bytes <= limits.max_shm_bytes`, and Stage-2 admission checks `limits.max_shm_bytes <= host.max_shm_bytes`. Runtime Arrow stream overflows trigger clean `on_item_error: quarantine`.
   - At runtime, `af-connector` atomically pre-reserves the lane's `max_batch_shm_bytes` credit quantum at dispatch, while allocating and closing step `memfd_create(MFD_ALLOW_SEALING)` handles strictly along the static liveness schedule (`F_SEAL_WRITE | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` on Linux; RO `mmap` + copy-once RO CAS on macOS/Windows).
5. **Etcd `v2` Fenced Slots & Depth-Tiered Sub-Run Capacity (`E0703`):**
   - Active slots write to `/af/v2/runs/<id>/slots/<slot_id>` (`< 1 KiB`) via `(owner_epoch, gen)` CAS. Peak reservation is `1 + min(parallel, max_items) * peak_owners(body)` (`<= 48`).
   - `@std/control.spawn_subrun` lowers to a verifier-visible host effect: it statically pins acyclic children (`max_subrun_depth <= 4`), assigns deterministic idempotent `child_run_id = SHA256("afl/subrun@1" || parent_run_id || FrameKey@1)` so owner crash between child creation and parent checkpoint never spawns duplicate orphans, atomically records `(child_run_id, depth_quota_lease, SubrunSuspended)` under the parent's `(owner_epoch, gen)` fence, binds child authority to a subset of parent authority, propagates caller `pc_trust` and deadline truncation into child entry, releases the parent worker-pool slot upon `SubrunSuspended`, and enforces independent active and suspended `0..4` depth caps (charging child admission wait and parent slot reacquisition wait in Gate 6).

---

## 4. Formal Security Model (`Trust`, Principal RBAC, Choice Binding & Linearizable `Memory`)

### 4.1 Closed `Trust` Diamond Semilattice & Complete Control-Dependence `pc_trust`

```text
                       Top
                /               \
          PolicyLiteral      HumanSigned
                \               /
                    VerifiedOp
                        |
                    TaskOutput
                        |
                    Untrusted
```

- **Refinement & Three Typed `within` Overloads (`E0401`/`E0402`/`E0201`):** `within` refines value domain without elevating trust (unpinned inputs remain `Untrusted`). Normatively, `x within S` supports three typed overloads (else `E0201`): (a) scalar membership `x: T` in `S: List<T>` (`PolicyLiteral` / `VerifiedOp` allowlist); (b) universal list subset `x: List<T>` in `S: List<T>` (evaluating `all e in x: e in S`, vacuously `true` for `[]`, and failing closed before `decide` on any `Unresolved(...)` principal unless policy explicitly permits it); and (c) hierarchical **`Uri` prefix containment** `x: Uri within S: List<Uri>` requiring exact RFC 3986 normalized `scheme` + `host` + `port` equality, mandatory trailing `/` path-segment boundary matching against empty-query/empty-fragment allowlist prefixes, and fail-closed rejection of dot-segments (`.`, `..`) or percent-encoded separators/dots (`%2e`, `%2f`, `%5c`). All three preserve **`Trust(x within S) = Trust(x) ⊓ Trust(S)`**. Every step input check enforces `pc_entry >= op.min_pc_trust` and `Trust(arg) ⊓ pc_entry >= op.required_in_trust[arg]` (`afl-ext/1` manifests declare `min_pc_trust` + `required_in_trust` map). Connector ops declaring non-empty credentials MUST enforce `required_in_trust >= VerifiedOp` or `within policy.<allowlist>` on locators (`E0401`, preventing caller-steered credentialed reads); `reconcilable_mutation`/`cas_mutation` sinks MUST declare `min_pc_trust >= VerifiedOp` unless `endorse_with` upgrades execution to `HumanSigned`, whereas credential-free, no-net `read_only`/`sandbox_exec` ops (e.g. `@ext/geo_enricher@1.lookup_region`) MAY declare `min_pc_trust = "Untrusted"` and `required_in_trust = { arrow_batch = "Untrusted" }`. `@std/notify@1.send` sets `recipient within policy.<allowlist>` (`PolicyLiteral`), plain-text-sanitized `message` `Untrusted`, and `min_pc_trust = Untrusted` per `FrameKey@1`. `Memory` `entity(...)` scope keys MUST satisfy `>= VerifiedOp` or `within policy.*` (`E0401`). `decide` accepts `pc_entry >= Untrusted` while requiring `quorum`/`require`/`exclude` expressions `>= VerifiedOp` (`E0507`); `endorse_with: receipt` upgrades bound arguments AND effective execution `pc` up to `HumanSigned` *for that specific consumer call only*.
- **Statement, Expression, Continuation & Loop `pc_trust`:**
  - `BranchStmt` / `MatchStmt`: arm `k` enters with `pc_arm_k = pc_entry ⊓ Trust(head_or_scrutinee) ⊓ ⊓_{j<=k} Trust(guard_j)` (fallthrough `else` meets all preceding failed guards).
  - **Value-Expression Arms (`BranchExpr` / `MatchExpr`):** Inside pure expressions (`let`), arms use `PureBlock` (pure `let` bindings + mandatory trailing `emit Expr` — forbidding `step`, `decide`, or missing exits statically) and meet `Trust(selector) ⊓ Trust(guards) ⊓ Trust(emitted_expr)`.
  - **Post-Branch, Trap & `call` Continuation Rule (`pc_call_done`):** Whenever any arm terminates execution (`cancel`, `escalate`, `abort`), reaching the statement *after* the branch/match depends on the guards selecting the non-terminating arm(s), so continuation `pc` retains those guard meets identically to `require p else ...`. Similarly, any data-dependent potentially trapping expression (`/`/`%` by non-constant divisor, checked overflow) meets its operand trust into subsequent `pc_stmt` (and `ReviseExit`) unless statically proven trap-free. Furthermore, because every fallible package `call` (even with discarded outputs) controls whether subsequent statements execute, every `call` and `agent.run` computes completion control label **`pc_call_done`** and meets it into *subsequent* statements (`pc_next = pc_entry ⊓ pc_call_done`, flowing into later statements and `ReviseExit`):
    - **Default Completion Formula:** `pc_call_done = min(op.completion_trust, pkg_ceiling.max_output_trust) ⊓ ⊓(Trust(args))` (where `op.completion_trust` defaults to the op's base output trust — `TaskOutput` for `agent.run` because schema validation on LLM text can fail! — and signed `pkg_ceiling` acts strictly as an upper bound; endorsed calls evaluate at `HumanSigned`).
    - **Attested Completion Overrides:** Only under signed `[packages."<pkg>"].allowed_attestations`: `"independent"` permits `completion_infallible: true` (`pc_call_done = pkg_ceiling.max_output_trust`) or `completion_attested_independent_of: [args]`; `"observation"` permits `completion_observation_of: [scope_locators]` where an attested read connector (`gh.fetch_issue@2`, `git.fetch_pr@1`, `git.checkout_worktree@1`, `bs.scan_parquet@1`, `bench.run_suite@1`, `cal.event_status@1`) discharges ONLY `scope_locators` under `within policy.*`, computing **`pc_call_done = op.completion_trust ⊓ pkg_ceiling.max_output_trust ⊓ pc_entry ⊓ ⊓(Trust(non_discharged_args))`** (never exceeding `pkg_ceiling`, never dropping `pc_entry` or non-discharged argument trust!). Thus discarded unannotated `agent.run` or `@ext/*` failures ALWAYS lower `pc_next` to `<= TaskOutput` (`E0401` on subsequent `VerifiedOp`-only effects).
  - **`call` Output Rule:** `Trust(call output field) = min(manifest.output_trust[field], pkg_ceiling.max_output_trust) ⊓ pc_entry ⊓ ⊓(Trust(influencing args))`, bounded by signed `afl-trust.toml` `[packages."<pkg>"]` (`Layer 3` `@ext/*` defaults to `max_output_trust = "TaskOutput", allowed_attestations = []`), exceeding influencing args ONLY via three attested manifest forms:
    1. `attested_independent_of: [args]` (`"independent"` ceiling): backed by cryptographic attestation (sandbox `harness_integrity_digest` and `worker_fingerprint`) proving `field` cannot be influenced by `args`. (`EventLog.append_entry.seq` is **NOT** `VerifiedOp`-attested: sequential `EventLog.append_entry.seq` has output trust bounded by `memory.min_trust ⊓ pc_entry`.)
    2. `attested_observation_of: [scope_locators, child_selectors]` (`"observation"` ceiling): for platform-authenticated read connectors where the output observes an authenticated upstream resource strictly selected inside `within policy.<allowlist>` scope (`scope_locators` must be `>= VerifiedOp` or `within policy.<allowlist>`, `child_selectors` select a sub-resource within that verified scope without cross-tenant escape, and every downstream `endorse_with` binds the verified output locator). Attested platform metadata (`contributors`, `author`, `editors`, `verified_repo`, `base_branch`, `base_sha`, `diff_digest`, `resolved_commit`, `verified_source_uri`, `arrow_stream`, `touches_protected_paths`) inherits `min(manifest.output_trust[field], pkg_ceiling) ⊓ pc_entry`, whereas unauthenticated prose (`issue.title`, `issue.requirements_ref`, `pr.title`) stays **`Untrusted`**. Note: `gh.fetch_issue@2.requirements_ref` fetches ONLY the pinned-revision body (excluding comments) and emits attested `editors[]`. Any `agent.run` reading `Untrusted` prose in `context` propagates `Untrusted` via the standard `call` rule (`TaskOutput ⊓ Untrusted = Untrusted`); non-privileged sandbox/read-only consumers (`git.seal_snapshot@1`, `@std/exec@1.run@1`, `@af/review@1.*`) declare `min_in_trust = "Untrusted"`. `git.seal_snapshot@1` is NOT an attested observer and ALWAYS emits **cumulative** `base_sha..commit_sha` `{ commit_sha, tree_ref, diff_ref, diff_digest, changed_paths }` inheriting `Trust(patch_ref)` (NOT `VerifiedOp`) until human `decide` endorsement; BOTH mutating sinks (`git.open_pr@1` and `git.merge@1`) require mandatory **`base_sha: git.Sha`** (bound in `decide.bind` / `consumer_binding`) and independently recompute cumulative `changed_paths` & `diff_digest == digest(diff(base_sha, head_sha))` at sink execution.
    3. `attested_measurement_of: [candidate_args]` (`"measurement"` ceiling): for hermetically isolated sandbox evaluators (`@af/bench@1.run_patch@1` over `[base_ref, patch_ref]`, `min_pc_trust = "Untrusted"`) where `score`, `report_digest`, `touches_protected_paths`, `harness_integrity_digest`, and `worker_fingerprint` evaluate strictly as `min(manifest.output_trust[field], pkg_ceiling) ⊓ pc_entry ⊓ ⊓(Trust(non_candidate_args))` (always preserving `pc_entry`!) — attesting measurement integrity independently of `candidate_args` while keeping `patch_sha`/`diff_*` `TaskOutput` and `git.open_pr@1` gated behind `decide`.
       For `run_suite@1` and `run_patch@1`, the host captures the selected Git commit
       objects and their trees and blobs in a pack capped at 64 MiB. The private
       receiver uses the host-bound commit IDs as shallow boundaries and strictly
       validates the pack before reading either tree. A retained trial replays its
       cumulative diff from a pack containing the origin snapshot.
       For `run_suite@1`, the artifact-owning host verifies the staged zero-byte patch before signing.
       The engine admits a signed baseline only when `empty_diff_ref` is the canonical zero-byte
       `text/x-patch` reference and `empty_diff_digest` is the SHA-256 digest of those empty bytes.
       For `run_patch@1`, the host applies the incremental patch in a private Git index
       and mounts the resulting candidate at `repo` read-only for both sandbox processes.
       The mounted patch and descriptor provide the original input bytes for reference.
       Candidate-written scratch is private to the candidate sandbox during patch trials.
       When a candidate executable is configured, both evaluator input paths
       (`_mounted_repo_path` and `_mounted_work_dir`) name the verified read-only tree.
       The host sends the commit for the mounted tree as `_mounted_patch_commit` to the evaluator.
       The evaluator returns it as `patch_sha`. The host resolves that commit in its private Git
       repository and verifies its tree against the mounted candidate before attesting.
       A changed tree uses the same deterministic commit as local snapshot sealing, parented
       by the origin. An unchanged tree uses the origin commit itself.
       The evaluator can read the host's canonical cumulative patch at
       `_mounted_cumulative_diff_path`, with its digest and size in
       `_mounted_cumulative_diff_ref`. This mount is read-only and available only to the
       evaluator. The original patch FD and path still identify the incremental input.
       The evaluator stages the canonical diff from `origin_base_sha` to that candidate in
       `diff_ref` or `cumulative_diff_ref`. For stacked trials, that diff includes changes
       inherited from previous trials. The host replays the staged artifact on the origin tree,
       checks the resulting tree identity, and compares the bytes to the canonical Git diff
       before attesting. It returns the verified evaluator artifact's reference and digest
       alongside the host-generated local snapshot for publication.
       The host also verifies the commit identity when reconstructing a retained predecessor.
       The host derives `changed_paths` and `touches_protected_paths` from the origin and measured
       trees, counting both endpoints of renames.
       The canonical `afl/bench-attestation@2` signature for `run_patch@1` binds
       `tree_ref`, `diff_ref`, `diff_digest`, and the ordered `changed_paths` alongside the
       commit and measurement fields. The artifact-owning adapter validates the artifact bytes.
       The reducer checks the signature and requires the diff reference and digest to agree.
       An external signer using the local adapter receives the read-only publication descriptor
       through `_mounted_tree_path` and `_mounted_tree_ref`. It stages that descriptor as
       `tree_ref`, and the host checks its identity against the measured tree before accepting
       the signature. The `run_suite@1` signature continues to use `afl/bench-attestation@1`.
       Benchmark and seal outputs use the same lossless path encoding as publication. Local overlay
       path permissions use raw repository paths. Both Git publication operations accept typed
       `sha1:<hex>` commit IDs and normalize them to the Git object IDs used in signed evidence.
  - **Loop Rule (`ReviseExit`, `SeqFor`, `for_each`, `for_batch`):** `revise(max_iterations: e)` sets `pc_body = pc_entry ⊓ Trust(e)` and carries per-field state + `pc_trust` across iterations; `SeqFor`, `for_each`, and `for_batch` likewise meet `Trust(PathExpr)` into **`pc_body` and `pc_after`** (when `len(list) == 0`, `SeqFor` emits `initial` under `pc_entry ⊓ Trust(PathExpr)`). Every `ReviseExit` terminal (`continue`, `break`, `abort`) computes its outgoing trust from exact statement continuation **`pc_stmt`**, carrying `pc_after = pc_stmt`. Executing `continue { next_state }` on final iteration `N - 1` atomically updates `state := next_state` before `on_exhaust: emit_state` emits `(state, pc_after)` (`break` on iteration `N - 1` takes normal exit precedence; `max_iterations == 0` emits `initial` under `pc_entry ⊓ Trust(e)`).
  - **Triage Promotion Contract (`@std/agent.triage_untrusted@1`):** Promoted identity/config fields (`VerifiedOp`) are verified at compile & runtime to be byte-identical (by canonical JCS) to arguments endorsed by `endorse_with` (`consumer_binding`); all LLM-synthesized text stays `TaskOutput`.
    Triage executes synchronously and rejects `suspend_wait` and `reconcile_timeout`.

For the local benchmark harness, `harness_integrity_digest` is the SHA-256 of the host-verified
evaluator executable. The captured adapter pin separately binds the evaluator, candidate and
effective mount configuration. Measurement admission and `evaluate_delta@1` receipt checks
validate both identities.

`evaluate_delta@1` resolves the candidate and any retained winning baseline to individual
admitted trial receipts. A report digest identifies report content and can recur across
signed trials with different frames, bases or commits. A known root suite rules out trials
recorded under other roots. Historical receipts without a recorded root remain eligible.
Multiple matching receipts normally cause the evaluation to fail before source-lineage checks.
For each historical winning delta, the evaluator excludes matching trials in strictly later
iterations of the same loop before checking producer uniqueness. Trials whose order is
uncertain remain eligible, and a delta with only later matches is refused.
During winning-baseline lookup for a known suite, the evaluator can skip an ambiguous historical
delta with no recorded root when it has at least one possible producer and every possible
producer records a different suite as its root. Each producer's signed lineage and base must
agree with that suite's attested baseline. The check uses each trial's root and exact source
binding even when suites share report content.
A trial can use the suite's initial measurement or the commit from a uniquely resolved
winning evaluation whose own report is the trial's baseline. Each prior winning evaluation
in that proof must precede the dependent trial in an earlier iteration of the same loop.
Before resolving a unique producer at each link or reconstructing the winner current at
that point, the proof excludes trials demonstrably later than the evaluation they match.
At each link, the referenced evaluation must still be the winning baseline for that suite
and search when the dependent trial ran. The initial measurement is eligible only while
that search has no winning trial. Later iterations cannot supersede a baseline retroactively,
and frame names and receipt order within an iteration cannot establish precedence.
The chain must reach the suite's initial measurement with matching source and measurement
bindings at every step. An unproven chain keeps the ambiguity blocking.

### 4.2 Choice-Bound RFC 8785 JCS Preimage, Principal RBAC, Identity Directory, Pin & TUF Roots
- **Normative Signed Object (`afl/signed-decision@3` w/ `@2` Compat, `E0506`):** Every `decide` MUST specify explicit `authorized_choices` (omitting `authorized_choices` is a compile-time `E0506` error; `with approval(...)` desugars it to `["approve"]`). Core bindable values encode recursively with disjoint type wrappers before RFC 8785 JCS so union alternatives (`Principal | Text`, `Identifier | Text`, `Uri | Text`) never collide: `Int` -> `{"$i64":"<decimal>"}`, `Duration` -> `{"$dur_ms":"<i64_decimal>"}`, `Timestamp` -> `{"$ts_ms":"<i64_utc_ms>"}`, `Bytes` -> `{"$b64u":"<unpadded_base64url>"}`, `Principal` -> `{"$principal":"<lowercase>"}`, `Identifier` -> `{"$ident":"<str>"}`, `Digest` -> `{"$digest":"<alg>:<hex>"}`, `Uri` -> `{"$uri":"<rfc3986_norm>"}`, `ArtifactRef` -> `{"$artifact_ref":"<canonical>"}`, `ManifestRef` -> `{"$manifest_ref":{"digest":...,"shard_count":...,"rows":...,"roaring_bitmap_digest":...}}`, with `List<T>` / `Record` / `Optional<T>` encoded recursively and unsupported types rejected at verification. The canonical `@3` signed JSON object (embedding complete resolved `AuthorityPredicate`; legacy `afl/signed-decision@2` receipts verify ONLY against their original `@2` bytes + Pin, reject cross-version reuse, and require fresh `@3` signing whenever `require_groups` / `all_of_groups` / `allow_self_approval` apply) is:
  ```json
  {
    "schema": "afl/signed-decision@3",
    "pin_digest": "sha256:...",
    "run_id": "run_...",
    "frame_key": "fk1:...",
    "decide_step_id": "approve_pr",
    "nonce": "n_...",
    "expires_at_ms": { "$i64": "1796472000000" },
    "authority": {
      "quorum": { "group": "maintainers", "k": { "$i64": "1" } },
      "require_groups": ["ci_owners"],
      "all_of_groups": [],
      "exclude_principals_digest": "sha256:...",
      "allow_self_approval": false
    },
    "authorized_choices": ["open_pr"],
    "choice": "open_pr",
    "prompt_digest": "sha256:...",
    "consumer_binding": { "op_id": "@af/git@1.open_pr@1", "args_jcs": "{...}" }
  }
  ```
  Signatures belong strictly to the bound `(pin_digest, run_id, frame_key, decide_step_id, nonce)` instance (cross-run/cross-frame replay fails verification; same-instance crash recovery preserves `frame_key` + `nonce`). An `endorse_with` consumer ONLY upgrades trust and dispatches when **every** path to `endorse_with` proves `receipt.choice in receipt.authorized_choices` (statically verified AND re-checked dynamically at consumption). Signer clients recompute SHA-256 over canonical RFC 8785 JCS bytes locally and display `choice`, `authorized_choices`, `authority`, and `consumer_binding.args_jcs` (WYSIWYS).
- **Principal-Based Counting, Satisfiability & Trust Root (`afl-trust/1`):**
  - Voting counts and deduplicates strictly by **`Principal`**. `afl-policy.toml` (`afl/policy@9`) holds ONLY workflow allowlists and numeric/path bounds; all `[owners.<group>]`, `principal -> pubkey` bindings, `[identity_directory]`, `[payee_directory]`, and `[packages."<pkg>"]` capability ceilings live **exclusively** in M-of-N root-signed `afl-trust.toml` (`afl-trust/1`), where exact package entries (e.g., `[packages."@std/bytestore@1"]`) override wildcard defaults (`[packages."@std/*"]`) deterministically.
  - Domain-neutral core `effect_class` mechanics enum shared across `afl-ext/1`, `afl-trust/1`, and reconciliation dispatch: `pure`, `read_only`, `sandbox_exec`, `idempotent_notify`, `cas_mutation`, `reconcilable_mutation` (paired with open package-scoped `allowed_ops[]` capability lists in `afl-trust/1`). Protected paths (e.g. `[packages."@af/git@1"].protected_paths = [".github/**", "build.rs", ".cargo/**"]` in `afl-trust.toml`) are enforced inside mutating sinks (`git.open_pr@1`, `git.merge@1`) over freshly recomputed cumulative `changed_paths`, requiring an explicit `require: [policy.ci_owners]` signer bound in `decide` or escalating/rejecting. Raw-`decide` `allow_self_approval` overrides live ONLY per-workflow inside signed `afl-trust.toml` (never `.afl`) and record into `afl/signed-decision@3.authority.allow_self_approval`.
  - Each principal casts at most 1 vote across `quorum` + `require` (`all of policy.<group>` supported via `AllOfSpec`). Before entering `waiting_decision`, exposing pending decisions, or firing `on_decision_requested` hooks, the runtime resolves all identities and solves the bipartite matching constraints across `quorum: K of group`, each `require` clause, and `eligible \ exclude`: if distinct principals cannot satisfy `quorum` + `require` simultaneously, `decide` transitions immediately to `"escalated"` (`"decide_unsatisfiable_escalated"`) **without** invoking `on_decision_requested`.
  - **Core Bounded Grant Issuance (`grant`):** Every `grant` declaration MUST name explicit delegation **`authority`** (either a signed `[grants.<workflow>.<name>]` policy delegation in `afl-trust.toml`, `all_of: policy.<group>`, or a parent `Receipt<...>` bound to canonical Core consumer `@std/control@1.issue_grant` with `{ targets, scope, max_sends, expires }` in `consumer_binding`, atomically consuming the parent receipt idempotently) AND bind concrete target resource **`scope: { <arg>: <VerifiedOp expr>, ... }`**. At dispatch, target ops verify `args.<arg> == grant.scope.<arg>` and retries under `(run_id, FrameKey@1)` / `E_idem` charge `max_sends` at most once.
    Each scope expression must meet `VerifiedOp` after combining its trust with the control
    context at issuance (`E0401`).
    A signed delegation names the workflow and grant, the owner group, the allowed target
    operations, the exact scope keys and the send ceiling. An `all_of` grant requires every
    member of its named group to approve the exact grant, including when a delegation exists.
    The unanimous decision may wait up to `expires` and counts toward the compiled wall bound.
    Issuance commits the absolute expiry, step checkpoint and any receipt consumption together.
    The first launch must claim the paid effect before the absolute expiry. A recovered claim
    can only reconcile under its original effect identity.
    Runtime bindings preserve Git SHA values verbatim. They accept canonical `sha1:` and
    `sha256:` values from compiled literals and bare object IDs from Git adapters, with exactly
    40 or 64 lowercase hexadecimal digits for SHA-1 or SHA-256 respectively.
  - Issue-free `git.open_pr@1` requires an exclusion from a trusted
    `git.inspect_candidate@1` observation of the same repository, base SHA, head SHA, diff
    reference and diff digest. The read connector verifies the cumulative candidate and resolves
    its affected contributors to authenticated principals. It returns the exact observed subject
    and a nonempty contributor list. The engine rejects missing or mismatched observations before
    requesting approval. The run starter remains excluded.
  - For PR/issue separation of duties: `gh.fetch_issue@2` returns `author` & `editors` via `[identity_directory]` (`Unresolved(platform_login)` if unmapped); requesters obtain a fresh challenge via `af lang auth-challenge <pin> --inputs <file> --on-behalf-of <p>` (`afl/auth-challenge@1` TTL single-use nonce binding `on_behalf_of` inside `canonical_preimage_jcs` and the consumed nonce record) and pass `--on-behalf-of <p> --requester-nonce <n> --requester-signature <sig>` to `af lang start` to set `run.requested_by` with `VerifiedOp` trust (verified against `[principals.<p>].pubkey` or a trust-listed delegating service key bound strictly to that exact `on_behalf_of` principal; omitting or replaying fails admission with exit `3`); `approve_pr.exclude` blocks `[issue.author, issue.editors, run.requested_by, run.started_by]`. `git.open_pr@1` persists its sponsor identities `[issue.author, issue.editors, signers[]]` with the pre-dispatch `E_idem` reservation and reconciles them into `afl/store@20` before PR review admission runs (concurrent review defers while an AFL-created PR's sponsor linkage is unsettled). `git.fetch_pr@1.contributors` elevates ONLY platform-authenticated opener/pushers, verified commit signers via `[identity_directory]`, and that store sponsor receipt (`VerifiedOp`). Every principal-valued `exclude`/`require`/`within` source (`contributors`, `payee_email`, `issue.author`, `issue.editors`) fails closed and escalates before collecting signatures if unmapped.
- **Expired `decide` Terminal Semantics:** When a `decide` reaches `expires` without sufficient valid signatures, it deterministically terminates the workflow as `status: "cancelled"` with normalized `reason`: `"decide_expired"` (no votes), `"decide_expired_short_quorum"` (partial valid votes short of `K`/`require`), or `"decide_excluded_and_expired"` (all submitted votes belonged to excluded principals while bipartite matching remained satisfiable).
- **Signed `Pin` Trust/Env Binding & Host-Controlled Trust Admission:** `Pin` commits to source digest, verified **`ir_digest`**, compiler/optimizer identity, `afl.lock` closure digest, `afl/policy@9` digest, canonical **`trust_digest` (`sha256:...`) + monotonic `trust_serial`** of signed `afl-trust/1`, AND canonical non-secret `env_digest` of `afl-env/1`. `af lang pin --env <file> --trust <file>` is **unconditionally mandatory** on every `af lang pin` invocation (`--policy <file>` is additionally mandatory whenever `.afl` references `policy.*`). Production hosts strictly reject starter, self-pinned, or `unsafe_local_dev` trust roots with exit `3`; `unsafe_local_dev` roots are permitted **ONLY** when BOTH host-controlled `/etc/af/host-admission.toml` (or `~/.config/af/host-admission.toml`, outside caller `Pin`/`afl.env.toml`) sets `allow_unsafe_local_trust = true` AND `--allow-unsafe-local-trust` is passed explicitly to `pin`/`start`/`resume`. `af lang start` and `af lang resume` consume pinned digests directly without `--env`/`--trust` override flags. Each optional `.afl` `agent.model` MUST equal its 1:1 `env.providers.<id>.model` binding when specified (`mismatch -> exit 3`; when omitted, `agent.model` defaults cleanly from pinned `env_digest`, enabling provider/model swaps via `afl.env.toml` without `.afl` edits). On `start`, `resume`, `decide`, and `endorse_with`, quorum membership, principal pubkeys, `[identity_directory]`, `[payee_directory]`, and package ceilings resolve against `(trust_digest, trust_serial)` with current CRL revocations applied strictly as an additive veto. `afl-trust.toml` requires M-of-N root signatures for root/ceiling changes and policy-admin quorum signatures for `[owners.*]`/`identity_directory`/`payee_directory` updates.

### 4.3 Atomic `cas_put` + `E_idem` & Barrier-Ordered `EventLog`
- **Structural `FrameKey@1` & Internal `E_idem` Partitioning:** `FrameKey@1` is purely **structural (run-independent)** across workflow call frames (`fk1:<structural_path_and_epochs>`). `afl-engine` prefixes `run_id` **strictly onto internal `E_idem` deduplication ledger keys** so cross-run `entity(...)` `EventLog.append_entry(..., idempotency_key: frame_key())` never collides across runs **without** mutating observable user keys in `KeyValue`.
- **Atomic `cas_put` Recovery:** Store commits `(E_idem, new_version, mutation, result_payload)` in one atomic transaction; `E_idem` records remain retained until terminal run archival/purge so replay always inspects `E_idem` + request identity and returns the saved result *before* re-evaluating the CAS precondition (eliminating false version-conflict aborts on crash after commit).
- **Scope-Global Conservative `E0407`, Join-Barrier Outboxes & Memory Transactions:** `E0407` forbids all overlapping R-W and W-W accesses across `parallel`, `for_each`, `hook`s, and nested `monitor` blocks (including agent tool outboxes), and **strictly forbids ALL `Memory` writes (`KeyValue` `put`/`cas_put` and `EventLog.append_entry`) inside `for_batch` and `optional` arms (`E0407`)** (keeping `for_batch` strictly data-plane `yield -> ManifestRef<OutT>` so working sets stay `O(buffer_batches)` without stop-the-world join commits). Two explicit exemptions apply across `parallel` and `for_each(parallel > 1)` under **identical join-barrier transactional discipline**: (a) concurrent `KeyValue` **blind `put`** writes whose keys are explicitly scoped and statically verified disjoint either on a `scope: run` `KeyValue` via `frame_key()` prefix OR on a cross-run `entity(...)` `KeyValue` via explicit composite `(run.id, frame_key(), ...)` partition key (keeping `put`/`get` key spaces identical; `cas_put` is forbidden in deferred outboxes); and (b) concurrent W-W `EventLog.append_entry` pairs (not concurrent `.recent()` reads). Whenever `for_each(parallel == 1)` is used, iterations execute strictly sequentially with immediate linearizable commits (all `parallel` and `for_each(parallel > 1)` blocks use per-arm outboxes under `E0407` committing atomically ONLY at the enclosing join barrier in canonical `(join_barrier_epoch, canonical_frame_key, local_seq)` order and discarding cleanly on `fail_fast`). Sequential `EventLog.append_entry` returns `{ seq: Int }` with trust bounded by `memory.min_trust ⊓ pc_entry` (never elevated above the target log's `min_trust`), whereas concurrent `EventLog.append_entry` inside `parallel` or `for_each(parallel > 1)` returns an opaque arm-local `{ handle: EntryHandle }`.

---

## 5. Cross-OS Extension Model (`afl-ext/1` & `afl-ext/rpc@1` — Unconditional Sandbox, `afl-harness@1` & Pure WIT)

### 5.1 Unconditional Network-Denied Sandbox & Bounded Cancellation
- **Unconditional No-Net Worker Confinement & Scoped Permits:** EVERY out-of-process Python/Rust worker and `harness` launches inside a network-denied sandbox (`CLONE_NEWNET` / no-net sandbox / Windows WFP block-all) **regardless of isolation mode or whether `secrets`/`egress` is empty**. Empty `egress = []` means deny-all; allowed destinations traverse ONLY the SNI/`Host` + pinned-DNS broker proxy using opaque `req.consume_permit(secret)` handles, and each broker permit constrains HTTP method/path/operation + resource locator to the admitted call (a `read_only` call permit is rejected by the broker on mutating endpoints/verbs).
- **Bounded Cancel Watchdog:** When timeout or `$/cancelRequest` triggers, host fences the worker from new pool admission immediately under an independent host-clock grace watchdog before single-worker `pgid`/`JobObject` kill and reconciles uncertain requests before retry.
- **Stateless Partitioned Pools & Two-Phase `suspend_wait` RPC (`afl-ext/rpc@1`):** Pools key on `(tenant_id, ext_pin_digest, op_secret_profile)` (`isolation = "per_run"` optional for stateful harnesses), shrinking idle workers to `0` on `decide`/`monitor` suspension. External webhook/upload waits declare `execution_mode = "suspend_wait"` in `[ops.<op>]` (`afl-ext/1`) and run a crash-safe two-phase durable handshake with dual boot+UTC anchors:
  1. `Initiate` sets **`reconcile_active_bound = (retries + 1) * (reconcile_timeout + cancel_grace)`** (where `cancel_grace` is host grace watchdog window, `0` for non-reconcilable ops), **`initiate_active_bound = timeout * (1 + retries) + max_retry_backoff_sum + retries * (reconcile_timeout + cancel_grace)`**, **`D = initiate_active_bound + suspend_timeout`**, **`deadline_anchor_boot_ns = initiated_boot_ns + D`**, and conservative reboot/failover UTC anchor **`deadline_anchor_utc_hi_ms = utc_hi(initiated_at) + D + err_local(D)`**, committing durable `Initiating(E_idem, host_wait_token, boot_id, deadline_anchor_boot_ns, deadline_anchor_utc_hi_ms)` *before* RPC dispatch (`af-gateway` keys callbacks **exclusively** on `host_wait_token` and buffers early callbacks in UTC through `deadline_anchor_utc_hi_ms + (reconcile_timeout + cancel_grace + G) + err_local(reconcile_timeout + cancel_grace + G) + max_clock_width_ms`; `Initiate` retries MUST inspect buffered callbacks and run remote `E_idem` reconciliation first). Upon `Initiate` settlement (or recovery), runtime checkpoints `(Suspended, host_wait_token, E_idem, boot_id, suspend_deadline = min(deadline_anchor, suspended_at + suspend_timeout))` using monotonic boot clock while `current_boot_id == boot_id` and falling back deterministically to `deadline_anchor_utc_hi_ms` across host reboots or Stage-7 node failovers (`E0702` requires `suspend_timeout` iff `execution_mode == "suspend_wait"`).
  2. `Resume` / `Timeout` (wait span bounded strictly by `1 * suspend_timeout`, clamped to `deadline_anchor`) settles via host/gateway notification without occupying an active worker (replacing Core `await` cleanly). If `suspend_deadline` expires on any `reconcilable_mutation` `suspend_wait` op, the engine MUST execute a bounded Phase-2 timeout remote `E_idem` reconciliation probe (`reconcile_timeout`, defaulting to step `timeout` if omitted, `E0702` if missing) before failing or escalating (`AmbiguousEffect` if still uncertain).
- **Universal Reconciliation & Atomic `base_sha` Merge CAS (`@af/git@1`):** EVERY externally mutating or session-creating op (`effect_class = "reconcilable_mutation"`, covering git PR/merge, ledger transfers, warehouse swaps, calendar proposals/reminders, podcast publishing, media captures, and releases) MUST declare an idempotent lookup query (`Committed | Absent | AmbiguousEffect`) and deterministic `E_idem` embedding, with pinned package-specific reconciliation evidence (`@af/git@1`: `(authenticated_author, base_branch, base_sha, head_sha, diff_digest)` + atomic leased-ref `expected-old-oid = ZERO_OID` + remote `base_branch == base_sha` precheck for `open_pr`; for **`git.merge@1`**, connector enforces **atomic ref-update CAS `expectedOid == base_sha` on `refs/heads/<base_branch>`** via GitHub GraphQL `createCommitOnBranch` (`expectedHeadOid`) / `updateRefs` (`beforeOid = base_sha`) or direct atomic lease ref-CAS, **failing closed** with `UnsupportedAtomicBaseCas` / `BaseMoved` if the host repository only permits REST merge or Merge Queue without atomic `expected_base_oid` enforcement!). Auto-redispatch runs **ONLY** when the remote provides atomic deduplication or fencing excluding late commits; empty/uncertain lookups escalate `AmbiguousEffect`.

### 5.2 Closed `afl-harness@1` Transport & Pure WASM Whitelist
- **Discriminated Mount Transport Union & `ToolDescriptor`:**
  - `MountHandle := { name, digest, size_bytes, artifact_ref?: string, transport: { kind: "unix_scm_rights_fd", ancillary_index: int, verified_ro: true } | { kind: "win_ro_mapping", mapping_handle_id: string, verified_ro: true } | { kind: "broker_artifact_stream", artifact_ref: string } }` (zero untyped `ro_path_or_fd`).
  - `ToolDescriptor := { name: string, args_schema_digest: string, args_schema: object, effect_class: "pure" | "read_only" | "sandbox_exec" | "cas_mutation", max_result_bytes: int }` (where `cas_mutation` is permitted ONLY for content-addressed artifact outputs such as `git.apply_patch@1` returning `{ patch_ref, tree_ref }` so `exec.run@1(tree_ref, profile)` tests patched trees safely inside no-net overlay sandboxes).
- **Authenticated Channel & Pure WASM Whitelist:** Named endpoints verify `SO_PEERCRED`/`getpeereid`/Windows client PID + launch nonce; `hello` negotiates `(afl-ext/rpc@1, harness_abi_version, harness_schemas_digest, wit_world_digest)`. Pure WIT `af:pure-transform/world@1` rejects relaxed SIMD, threads/atomics/shared-memory, and host I/O while canonicalizing IEEE-754 NaNs.

---

### Agent tool authority

Put `tool_contract "afl.tools/1"` immediately after `afl 1` and before imports to
select this contract. Each agent declares its ceiling with `accepts: [alias.operation@1]`.
A template supplies a ceiling a derived agent may narrow. Every `agent.run` chooses its own
subset with `tools: [alias.operation@1]`, `tools: [binding]`, or `tools: list_name`.
An omitted ceiling or a missing or empty choice gives zero permissions at that level.
Memory-bearing agents require empty ceilings and choices. Source without a selector can run
with zero callable tools. Agent and template declarations refuse the `tools` field,
including an empty list.

A direct operation choice or an empty binding record requires locked defaults for every
required binding field. The mediated workspace operations `list_files@1`, `read_file@1`,
and `search@1` have no path defaults. Select a named binding with a single restriction
such as `{ path: "crates/afl-ir/README.md" }`. Use a
canonical, non-root workspace-relative string literal. At dispatch, the request must name
that exact path. For listing and search, it is the starting point for the existing bounded
walk. Paths still pass through descriptor-relative, symlink-refusing resolution under the
admitted workspace. Other operations support empty binding records only. An immutable
`tool_list list_name = [binding, alias.operation@1]` expands at the call site. All references
resolve to exact built-in operations in the pinned package closure. Local packages imported
under the selector use `afl-package/2` with the same `tool_contract` in their descriptors.
The lock binds the exact selector and declarations through the source digest.

`workspace_access: readonly` limits workspace visibility. Choose workspace operations
explicitly to use the existing AF-mediated read-only route. The
[codebase planning example](scenarios/oneshot-readonly-codebase-plan.afl) selects separate
restricted bindings at each call. See the [migration preview](scenarios/oneshot-readonly-codebase-plan-migration.md)
for the per-site comparison and released-compiler baseline. Provider and host admission still apply.
The Codex and Claude subscription adapters and the Antigravity CLI adapter reject
`context.filesystem` before launch. Filesystem mounts confer zero tool authority.

The ordinary Claude subscription route requires a read-only call with an empty choice.
A configured Claude implementer requires a writable call with exactly
`@af/git@1.apply_patch@1` and `@std/exec@1.run@1` in either order. The latter runs the
configured task check only. Both operations must appear in the ceiling and at the call
site. The route checks the pinned model, role, result schema, source tree, local Git
configuration and signed trust before the implementer can act.
### Offline tool inspection

```sh
af lang tools list --locked
af lang tools inspect workspace.read_file@1 --json
af lang pkg lock plan.afl
af lang tools plan plan.afl --env afl.env.toml --json
af lang tools plan plan.afl --migration-preview legacy.afl
```

The locked catalog lists built-in agent operations and their binding schemas for
`afl.tools/1`. The list command requires `--locked`. Inspection accepts an exact operation
ID or a versioned built-in shorthand such as `workspace.read_file@1`. For an unknown
selector, inspection exits with status 1 and reports an unknown status in the
[JSON catalog](../../../schemas/afl-tools-catalog-v1.json).

Use `af help lang tools --json` to discover the three commands and their arguments.
The generated catalog declares each command token-free with no writes or human requirements.
Migration preview is an option of the plan command. Invalid command arguments exit with
status 2 and include an `af/error@2` usage document when `--json` is present.

Plan reads an existing adjacent `afl.lock`. It accepts AFL source or a portable
`.ir.json` compilation, which it checks against its embedded source and the adjacent lock.
Each expanded agent call reports its ceiling and explicit bindings. A workspace binding
shows its exact relative target. Paths must be nonempty, with no leading or trailing
whitespace, empty segments, `.` or `..` segments, backslashes, colons, or control
characters. The binding schema includes these rules and reports the compiler's UTF-8
byte limit as `x-maxUtf8Bytes`. Consumers must check that limit separately from JSON
Schema's character-based `maxLength`.

The workflow budget and per-call timeout, retries, and configured attempt cost are
separate from any observed spend. A literal workflow cost ceiling appears as
`budget.max_cost_usd`. When the compiler emits a cost expression, the plan leaves
that field null and reports `budget.max_cost_usd_static_upper_bound`. The effective
ceiling is resolved from authenticated inputs at run time.

A supported route that still needs host and run approval is **unapproved**. A declared backend
that cannot supply the operation for the compiled call is **unavailable**. Antigravity, Codex
subscription, and Claude subscription calls with remote pool placement are unavailable. Host
implementer calls require the exact `requirements`, `source_tree`, and `prior_diff` context mounts
and the implementer input record. The input's `base_tree_ref` must agree with `source_tree`.
Missing or incompatible bindings make the route unavailable. Missing offline metadata or a
binding comparison that depends on runtime values leaves the route **unknown**.
For Antigravity and Codex subscription read-only workspace routes, a literal call model
that differs from the configured provider model makes the route unavailable. A model expression
that cannot be resolved offline leaves the route unknown. An omitted model uses the configured
provider model, and a matching literal leaves the route subject to host and run approval.
Offline inspection does not resolve credentials, probe provider
processes, enroll connectors, or grant execution authority. The optional environment supplies
configuration evidence such as the attempt cost ceiling. Endpoint, model, and credential reference
values stay out of the report. See the [JSON plan schema](../../../schemas/afl-tools-plan-v3.json).

A migration preview compares a legacy source file with the verified candidate plan by expanded
call path. It reports which property won the legacy merge and preserves the difference between
omitting `tools` and writing `tools: []`. A partial list retains recognizable operations and
checks. The `afl/tools-plan@3` preview reports source spans for unresolved expressions in
`unresolved_tool_spans` and flags the incomplete selection in `unresolved_differences`.
The original unresolved expressions are redacted. Use a candidate that explicitly restricts each workspace
binding. Provider-native filesystem and shell powers require separate review.

## 6. Normative Schemas (`afl-env/1`, `afl-lock/1`, `afl-bundle/1`), Reference Package & Migration

- **Normative `afl-env/1` (`afl.env.toml`) & `afl/policy@9` (`afl-policy.toml`):** `afl-env/1` defines `[runtime]` (`max_slew_ppm`), `[providers.<id>]` (`backend`, `endpoint`, `model`, `reasoning_effort`, `max_attempt_cost_usd`, `budget_enforcement: "hard" | "soft_per_attempt"`, `credential_ref`), `[pools.<name>]` (`os_targets[]` using standardized OS tokens `linux|macos|windows`, `worker_fingerprint`, **`max_lanes`**, `max_shm_bytes`, `placement_labels[]`), and `[extensions.<pkg>]` (`cas_root_rel`, `target_override`). Host admission permissions (`allow_unsafe_local_trust = false` default) live in host-controlled `/etc/af/host-admission.toml`. `afl/policy@9` defines workflow allowlists and bounds (`allowed_repos[]`, `allowed_metrics[]`, `etl_sources[]`, `trusted_issue_authors[]`, `org_ns`, and integer bounds such as `max_dev_rounds`) — completely separate from `[owners.*]`/`identity_directory`/`payee_directory`/`packages` in signed `afl-trust.toml`. See starter [scenarios/afl-policy.example.toml](scenarios/afl-policy.example.toml).
- **Tagged Target Variants in `afl-lock/1` & `afl-bundle/1`:** Every extension target specifies a tagged variant using canonical OS tokens (`"linux" | "macos" | "windows"`):
  - `kind = "python"`: requires `{ os, arch, libc? (required on linux), python_abi, python_runtime_cas_sha256, stdlib_cas_sha256, wheel_tags[], wheel_cas_digests[], native_deps_cas[], uv_lock_sha256 }` (relocatable offline venv materialization).
  - `kind = "rust"`: requires `{ os, arch, libc? (required on linux), bin_cas_sha256, native_deps_cas[] }`.
  - `kind = "wasm"`: requires `{ os: "wasi", target: "wasm32-wasip2", wit_world_digest, wasm_cas_sha256 }`.
- **Reference Extension Manifests & Lock Split:** `afl-lock/1` closure digest computation, `af lang pkg lock`, & CAS verification (`pin`/`start`/`resume`) ship in **Stages 1–2** for RC1; offline cross-OS bundle export/mirroring (`afl-bundle/1`, `pkg export|mirror|import`) ships in **Stage 5** using the non-SHM JSON-RPC reference extension `@ext/issue_sync_ref@1` (`3-OS CI`), while [scenarios/ext/geo-enricher/afl-ext.toml](scenarios/ext/geo-enricher/afl-ext.toml) (`@ext/geo_enricher@1`) exercises live Arrow SHM CI in **Stage 6**.
- **Fail-Closed Prefix & Cutover State Machine (`verify_migration`):** Cutover executes a durable 4-state ledger `CutoverPending (fence old_pin) -> Reconciling (resolve unsettled E_idem) -> Committed (new_pin) | AbortedUnfenced (safe resume or escalate)`. Compatibility verifies not only `FrameKey@1` & schemas, but **committed-prefix IR equivalence** (preceding pure expressions, control dependencies, and op arguments must match old committed prefix semantics; arguments/guard changes force fail-closed rejection).

---

## 7. Optimizer (`~_obs`), Slewed Clock Bounds, Bounded Monitors & Machine Schemas

### 7.1 `~_obs` Proof Obligations & Trap-Safe Fusion
- **Formal Observation Relation (`ir ~_obs ir'`):** Two IR programs satisfy `ir ~_obs ir'` iff for every initial input, deterministic PRNG/fault trace, and matched logical oracle/clock trace, both produce identical workflow `outputs`, terminal `status`/`reason`, ordered committed effect tuples `(FrameKey@1, E_idem, canonical_args_digest)`, durable `Memory`/`Grant` state deltas, **total 1:1 correspondence over reachable `decide` requests** (matching `op_id`, `authorized_choices`, `authority`, `prompt_digest`, `consumer_args_jcs`, and `expires_at_ms` under Pin mapping), and `max_wall`/`max_active_wall`/`max_shm_bytes` bounds compliance. Transforming rewrites (`--opt != none`) are forbidden inside `optional(grace: ...)` or step-deadline-sensitive regions unless timing-invariance is statically proven.
- **`fuse_pure_transforms`:** Operates over `RecordBatch -> RecordBatch` pure kernels (`af:bytestore/stream@1`), enforces **independent per-stage WASM linear-memory ceilings (`per_stage_wasm_scratch_bytes[]`)**, independent per-stage fuel counters, independent **per-stage cumulative output byte counters** (`max_output_shm_bytes`), **per-stage maximum row byte ceilings `<= floor(stage_scratch / 4)`**, and **exact intermediate `RecordBatch` slicing boundaries** (or a static proof of `batch_boundary_invariant: true` & size-boundedness in `FusionWitness`). `QuarantinedShard.error_code` (and `afl/batch-item@2` receipt digests) MUST record strictly the single uniform code **`"PureTransformTrap"`** for all pure WASM fuel/memory/row/byte traps (keeping sub-diagnostics like `OversizedRecordRow` out-of-band in telemetry only), and canonicalize output Arrow IPC chunking before hashing.
- **`cse_hoist` & `auto_par`:** `cse_hoist` permits hoisting potentially trapping expressions **ONLY across pure, trap-free, effect-free regions** (crossing ANY `step`, `decide`, `monitor`, `Memory`/`Grant`, or failing/cancelling boundary requires a static trap-freedom proof in `AnticipationWitness`); `auto_par` is **strictly pure-only** (`pure: true`, zero external effects, zero `Memory`/`Grant` mutations, zero billed RPCs), preserves `FrameKey@1` checkpoints ordered deterministically in IR source order (discarding later checkpoints if an earlier element traps), and verifies resource peaks against workflow `limits`.
- **Closed Discriminated Witness Schema (`afl/opt-report@1`):** `witnesses[]` uses tagged variants (`ConstEvalWitness { node_id, op, lhs_i64, rhs_i64, checked_result_i64 }`, `DeadBindingWitness { node_id }`, `UnreachabilityWitness { guard_node_id, proven_const }`, `AnticipationWitness { expr_id, crossed_step_boundary, proven_trap_free, exit_paths_covered[] }`, `FusionWitness { fused_chain_ids[], per_stage_fuel[], per_stage_wasm_scratch_bytes[], per_stage_max_output_bytes[], per_stage_max_row_bytes[], batch_boundary_invariant, canonical_trap_mode }`, `AutoParWitness { parallel_node_id, lifted_step_ids[], source_frame_order[] }`, `ResourcePeakWitness { owner_peak, peak_shm_bytes }`), where `pass` is computed strictly by the independent verifier checker.

### 7.2 NTP Slew, Retention Drift (`err_remote`) & Quiet-Poll Durability
- **NTP Slew Bound on `CLOCK_BOOTTIME`:** Host runtime config in `afl.env.toml` defaults Linux sleep-aware timing to kernel-monotonic **`CLOCK_BOOTTIME`** (avoiding non-atomic userspace RTC 1-second quantization offsets) and reads `adjtimex()` / `chronyd` `maxslewrate` at daemon startup (failing closed or clamping `max_slew_ppm >= 100500` covering `ADJ_TICK + ADJ_FREQUENCY` if OS slew is unconstrained), enforcing `rho_local >= rho_oscillator + rho_max_slew`. Per-op `clock_contract.max_clock_rate_error_ppm` in `afl-ext/1` bounds remote clock rate `rho_remote`.
- **Run wall deadline.** On the origin boot, `max_wall` and the remaining wall allowance use
  elapsed sleep-aware boot time. After reboot, the remaining allowance uses the largest boot-time
  offset whose slew-inflated UTC projection from the persisted origin upper bound has been reached
  by the current UTC lower bound. A reading before the origin supplies no positive lower bound
  on elapsed time. Signed authority, admission and remote retention continue to use the
  conservative UTC upper bound. The Store commits elapsed wall time and the highest observed
  UTC upper bound before applying expiry checks. The run expires when elapsed time reaches
  `max_wall`. Time observed on subsequent boots adds to the recorded elapsed floor. Reopening the
  Store after a reboot or a backward clock adjustment cannot restore elapsed allowance or
  revive expired signed authority.
- **Exact Retention Check with `err_remote`:** Let `lo` = last durable cursor timestamp in UTC ms, `utc_hi(now)` = conservative upper UTC bound including host clock error, **`A = timeout * (1 + retries) + max_retry_backoff_sum + reconcile_active_bound`** (where `reconcile_active_bound = (retries + 1) * (reconcile_timeout + cancel_grace)` for every `reconcilable_mutation` op, `0` otherwise), `S` = suspend/poll worst-case jitter, `G` = reconciliation grace window, `W_susp` = `suspend_timeout` (`0` unless `execution_mode == "suspend_wait"`), `C_op = max_skew_ms + worst_accept_delay_ms + timestamp_granularity_ms` from `clock_contract`, and **`err_local(d) = ceil(d * rho_local / (1 - rho_local))`**. For sync-time-bounded remote services, `span = (utc_hi(now) - lo + C_op) + A + err_local(A) + W_susp + err_local(W_susp) + 2S + err_local(2S) + G + err_local(G)` and `err_remote(span) = ceil(span * rho_remote / (1 - rho_remote))`; retention safety requires:
  `span + err_remote(span) < min_retention_ms`.
- **`MonitorEpoch` Diff, `next_poll_at` & Quiet-Poll Durability:**
  - A `mode: on_tick` monitor launches its first watch one period after entry. After each watch
    and its handler, the next watch launches at the first strictly future slot on the original
    monitor cadence.
  - Every `mode: on_diff` monitor MUST declare finite `max_polls` (`>= 1` active diff check; poll `0` captures the silent initial baseline without increment ambiguity) and `max_events` (`E0701` otherwise).
  - Watch operations require an explicit read-only declaration in the compiler catalog and the pinned adapter. Notifications, worktree creation and command execution are ineligible. A confirmed read failure can consume another bounded attempt after the durable retry backoff. An ambiguous attempt must be reconciled before another launch. Installed local Connectors durably prepare the watch before claiming dispatch. A restart can send the original attempt only while the Store proves it was never dispatched. Once dispatch is claimed, an installed Connector without a durable receipt leaves the outcome unresolved. This applies to both `pure` and `read_only` declarations.
  - The Store binds the canonical result and any reported usage, or the confirmed read failure and its retry deadline, to the original watch attempt. A restart settles a recorded result with its original launch timestamp and uses the same poll accounting and retry cap as the uninterrupted path. A Connector that supplies no usage receipt retains the original reservation.
    A definitive failure commits its retry deadline and charge together. Replay checks the
    original cost and token reservation, and the run budget counts the settled charge.
  - Phase 1 `watch` invocations key `FrameKey@1` & `E_idem` on `poll_count` (`<monitor>#poll@<poll_count>`), whereas Phase 2 `on_event` steps key on `diff_epoch` (`<monitor>@<diff_epoch>/<step>`), preventing cache aliasing across quiet polls.
  - Both Phase-1 empty-diff commits `(poll_count, last_poll_digest, next_poll_at)` and Phase-2 completions persist durable `next_poll_at` `(boot_id, next_poll_boot_ns, next_poll_utc_ms)` clamped to the monitor schedule anchor (so crashes mid-`every` never hot-loop `max_polls` or exceed `max_wall`); empty diffs immediately evaluate `ev`-independent `until:` (`settled(...)`), and non-empty diffs atomically commit `(poll_count, last_poll_digest, diff_epoch, phase = Phase2Running, ev_payload_ref)` in ONE store transaction.
  - Each watch attempt stores a UTC lower bound at launch. A completed result replays with that same timestamp, which becomes the retention cursor when the monitor commits the poll. A continuation skips elapsed slots and schedules the first future slot on the original cadence. On the anchor boot, the deadline uses the boot clock. After reboot, the current UTC lower bound must reach the anchor UTC upper bound plus the full cadence offset and `err_local` of that offset. The signed run deadline still applies.
  - The installed Connector host durably captures a confirmed watch response before recording
    the watch outcome. The receipt is private to the host and bound to the signed run, exact
    invocation, Connector declaration, arguments, and launch timestamp. An installed Connector
    can report actual usage with the versioned `watch.result@1` terminal message. Its `params`
    contain `outcome` with `status` set to `completed` and the original `value`, or `status`
    set to `read_failed`. Optional `usage` contains integer `cost_microusd` and `tokens`.
    Ordinary `result` and `error` replies carry no usage evidence. The receipt keeps the
    original completion clock for definitive failure backoff. Resume can settle a dispatched
    watch from the receipt. A missing or invalid receipt leaves an unresolved dispatch and
    grants no authority to resend it.
  - The installed CLI reads external settlement from `[execution.settlement_sources."<repository>"]` in host admission. Map each observation name used by `until:` to an absolute path to a root-owned regular file in root-controlled directories. The signed execution binds the path. The authorized writer atomically replaces its contents with `true` or `false`, optionally followed by a newline. Missing, malformed or unauthorized sources fail evaluation.

### 7.3 Gate 6 Wall, Step Timeouts, Cost Reservation & Child Accounting (`E0701`/`E0702`)
Every `call` and `agent.run` step MUST resolve a finite active `timeout` via precedence `step > agent > template > defaults` (`E0702` if unresolved); `decide` steps MUST declare finite `expires` (`E0702`); ops declaring `execution_mode = "suspend_wait"` MUST additionally resolve finite `suspend_timeout` (plus finite `reconcile_timeout` if `reconcilable_mutation`, defaulting to step `timeout`, `E0702` otherwise). Ceiling-only substitution for `policy { <key>: Int<lo..hi> }` applies **strictly to monotone-increasing count bounds** (`max_iterations`, `max_items`, `max_events`, `max_polls`, `max_splits`); anti-/non-monotonic `for_batch` parameters (`batch_size`, `parallel`, `buffer_batches`) MUST be compile-time integer literals (`E0701`). `cleanup` and `hook` blocks forbid `decide` and `suspend_wait` ops (`E0701`); **`for_batch` statically forbids `decide`, `suspend_wait`, `monitor`, nested `for_batch` (`E0701`), and `Memory` writes (`E0407`)**; hook events `on_exhaust`, `on_drain`, and **`on_timeout`** ship in **Stage 5** (`E0901` in RC1, firing non-reentrantly at `depth == 0` when retries/wait exhaust); and `limits.on_budget_threshold` with `action: pause_for_decide` MUST declare finite `quorum` and `expires` using canonical resume choice `"resume_within_cap"` (`authorized_choices: ["resume_within_cap"]`, preserving pinned `max_cost_usd` and failing closed if insufficient balance remains for the next step's `max_attempt_cost_usd`). Gate 6 enforces:
`max_active_wall >= critical_path(active_step_timeouts * (1 + retries) + max_retry_backoff_sum + reconcile_active_bound + batch_waves + monitor_phase1_active_wall + monitor_phase2_active_wall + cleanup_obligation_hook_active_bounds + child.max_active_wall)` (multiplied by enclosing **`revise.max_iterations` / `for_each.max_items` / `SeqFor.max_items`** bounds, where `reconcile_active_bound = (retries + 1) * (reconcile_timeout + cancel_grace)` on `reconcilable_mutation` ops and `monitor_phase1_active_wall` charges `(1 + max_polls) * watch_active_bound` for `on_diff` or `max_events * watch_active_bound` for `on_tick`), and
`max_wall >= max_active_wall + critical_decide_expires + critical_monitor_spans + critical_suspend_wait_spans + child_admission_wait + child_suspended_spans + parent_slot_reacquire_wait`
where `critical_monitor_spans`, `critical_suspend_wait_spans`, `child_admission_wait`, and `child_suspended_spans` are each multiplied by their enclosing **`revise.max_iterations` / `for_each.max_items` / `SeqFor.max_items`** bounds, `critical_monitor_spans` uniformly charges `max_polls * every + max_events * phase2_wait_span` for `on_diff` and `max_events * (every + phase2_wait_span)` for `on_tick`, `critical_suspend_wait_spans` charges `1 * suspend_timeout` per non-re-suspending wait, and `critical_decide_expires` includes `(pause_for_decide.max_pauses * pause_for_decide.expires)` (`max_pauses = 1` default one-shot if omitted) plus enclosing loop `decide` `expires` bounds.
**Cost Budget & Pre-Dispatch Reservations:** Before dispatching any paid agent or extension attempt, `afl-engine` atomically reserves pinned `env.providers.<id>.max_attempt_cost_usd` (missing ceiling -> fail closed before admission) against the workflow's remaining `limits.max_cost_usd` balance in `afl/store@20`, settling actual billed usage upon receipt (retaining the max reservation across ambiguous timeouts until reconciled) and halting new dispatches upon `on_budget_threshold: { action: pause_for_decide }` while letting already in-flight steps settle cleanly. Provider adapters unable to cancel a single in-flight inference mid-token explicitly declare `budget_enforcement = "soft_per_attempt"` in `afl.env.toml`.

### 7.4 Normative CLI Grammar & Closed Machine Contracts
**Complete CLI Grammar (`af lang <subcommand>`):**
Flags (`--json`, `--opt=...`, `--policy=...`, `--trust=...`, `--env=...`, `--faults`, `--seed`, etc.) may appear before OR after positional file/run arguments (e.g., `af lang validate --opt=none f.afl`):
```text
af lang init <file.afl> --from <recipe> [--json]
af lang check [--opt=none|default|size|speculative] [--policy <p.toml>] [--trust <t.toml>] [--env <e.toml>] [--json] <file.afl|file.ir.json>
af lang validate [--bundle-only] [--opt=none|default|size|speculative] [--fit] [--write] [--policy <p.toml>] [--trust <t.toml>] [--env <e.toml>] [--json] <file.afl|file.ir.json>
af lang compile [--opt=none|default|size|speculative] [--policy <p.toml>] [--trust <t.toml>] [--env <e.toml>] [--json] <file.afl>
af lang test (<suite.afl.sim.json> | <file.afl>)+ [--faults] [--seed <N>..<M>] [--scaffold-mocks] [--json]
af lang dev <file.afl> [--json]
af lang explain <code> [--json]
af lang help [<construct>] [--json]
af lang ext <init|lint|test> <dir> [--json]
af lang pkg <lock|add|export|mirror|import> <arg> [--json]
af lang trust-dev-init --unsafe-local-dev --out <trust.toml> [--json]
af lang trust-preimage <trust.toml>
af lang auth-challenge <pin> --inputs <file.json> --on-behalf-of <principal> [--json]
af lang pin <file.afl> --env <afl.env.toml> --trust <trust.toml> [--policy <policy.toml>] [--allow-unsafe-local-trust] [--json]
af lang start <pin> --inputs <file.json> [--on-behalf-of <principal> --requester-nonce <n> --requester-signature <sig>] [--inputs-signature <sig>] [--allow-unsafe-local-trust] [--json]
af lang resume <run_id> [--allow-unsafe-local-trust] [--json]
af lang decide <run_id> --step <step_path> (--inspect [--show-diff] | --choice <c>) [--json]
af lang status <run_id> [--json]
af lang wait <run_id> [--json]
af lang restart <run_id> --pin <new_pin> --from <step_path> [--json]
```
`check`, `validate`, and `compile` default to `--opt=none` through RC1 (Stage 6 switches default to `--opt=default`), evaluate `env.*`/`policy.*` symbolically (using workflow `policy { ... }` bounds) when `--env`/`--policy` are omitted, and emit identical Gates 1–7 diagnostics (`check` disallows `--write`). `--env` and `--trust` are **unconditionally mandatory** on `af lang pin`, and `--policy` is mandatory whenever `.afl` uses `policy.*`; `af lang pkg lock` builds `afl.lock` at RC1 (`export|mirror|import` arrive Stage 5; `restart` arrives Stage 7); `af lang start` and `af lang resume` consume pinned digests directly (`--allow-unsafe-local-trust` requires host-controlled `/etc/af/host-admission.toml` `allow_unsafe_local_trust = true`), while `auth-challenge` issues `afl/auth-challenge@1` (`{ schema, pin_digest, inputs_digest, on_behalf_of, nonce, expires_at_ms, canonical_preimage_jcs, sha256 }`) verified against `[principals.<p>].pubkey`; `decide --inspect --show-diff` verifies displayed patch bytes match bound `diff_digest` before signing; `resume` re-verifies pinned digests + live CRLs. Exit codes: `0` success, `1` static error, `2` sim assertion failure (`E08xx`), `3` missing/mismatched pin/lock/env/trust/revocation.

Retry the same `af lang restart` request after an interruption. The Store retains
the migration ID, target run ID and restart step. An active cutover takes a new
fence epoch, and a committed cutover returns the recorded migration. A retry
with a different target pin or explicit restart step is refused. Before
installing a fence, cutover checks both compiled programs against the exact pin
preimages and validates the target admission. The target header binds the
target run ID, source workflow and input identity, and the repository under the
target pin's trust. Requester proof must match the target admission. Cutover
checks admission again before copying checkpoints and committing.

If the Store has no source run with the requested ID, restart exits with code 3
and emits an `af/error@2` document under `--json`.
The [Stage 7C CLI regression record](stage-7c-cli-regression-evidence.md) captures this refusal
alongside the deferred-command diagnostics and the isolated UI test pass.

When the pinned source adapter can confirm an effect under its original
idempotency key, restart records the observation before committing the cutover.
Unknown outcomes keep the migration in `Reconciling` and the source fenced,
including when the target pin or committed prefix fails verification.
When all outstanding reservations are provably unlaunched, restart durably
aborts and releases the source fence. The original run can resume with the same
reservations. A durable typed call result can restore a missing frame checkpoint
without another adapter call.

For a Git publication, restart replays the pinned source call and its
endorsement, including calls reached through a decision hook. It checks the
evaluated arguments against the reserved consumer binding before accepting the
typed result or reconstructing the workflow frame. For an opening call backed by
a local snapshot, the host verifies the descriptor against the reconstructed Git
repository and signs its exact artifact reference as the tree argument. The
portable report also binds the Git tree and cumulative diff for independent
repository verification. The original run retains
the dispatch and any merge claim for publication verification.

If the process stopped after dispatch and before recording the result, restart
looks up the original publication under the migration fence. A confirmed
outcome settles the existing effect and permits checkpoint reconstruction.
An unknown outcome keeps the source fenced for another lookup. Recovery sends
no mutation and creates no reservation.

Cutover replays each completed ordinary call's arguments against the
authenticated source execution and checks its authority and effect identity.
If the source lacks that execution binding, cutover refuses the completed
call. Its prefix checkpoint must match the typed transition derived from the
durable result before the target run is published. When recovery has written a
missing checkpoint, cutover applies the same check to that record. Every
copied structural checkpoint must decode as `afl/structural-checkpoint@7` or, when it
carries registered cleanups, `afl/structural-checkpoint@8`.

For a completed decision hook, restart verifies the registered body and its
triggering decision in the committed prefix. It checks the original execution
authority, repository, operation and consumer frame. Restart replays the pinned
source bindings in the call’s original context and compares the complete typed
consumer arguments before checking or reconstructing the frame from the durable
result. The same argument check applies to completed native verification calls.
A successful native verification inside a hook carries its publication gate
evidence at the address derived from the full trigger and body frame. Cutover
copies that evidence with the verified prefix and retains the source fence if
its binding or result is invalid.

When `--step` is omitted, a live restart infers the boundary in the transaction
that installs the source fence. It accounts for durable completed effects even
if their frame checkpoints are missing. After a completed call, a divergent or
unfinished named binding can be the boundary even when a later call follows it.
When outputs directly follow the last completed call, the compiled `$outputs`
opcode can be the boundary. Both cases require an equivalent committed prefix.
The restart step must follow every completed effect frame in the committed run
lineage so the target replays those checkpoints. For a completed decision hook,
the registered hook body and its triggering decision must both belong to the
equivalent prefix. Replay uses the original composite frame, including its
iteration, to avoid sending the hook effect again. Gate 6 accounts for settled
charges and retained reservations across that same lineage when admitting new
calls.

**Closed `afl/diagnostics@1` Schema & Self-Contained Byte-Verified Fixture:**
Required top-level fields: `{ schema, source_digest, error_count, warning_count, diagnostics[] }` (all nested objects closed `additionalProperties: false`). Each `Diagnostic` requires `{ code, severity: "error" | "warning", message, primary_span: Span, fixes: Fix[], related_spans?: Span[], next_actions?: NextAction[] }`, where `Span := { file, line, col, byte_start, byte_end }`, `Fix := { description, applicability: "machine_applicable" | "maybe_incorrect" | "has_placeholders", requires_source_digest, edits: Edit[] }` (`edits` non-overlapping per `file`), `Edit := { file, byte_start, byte_end, replacement }`, and `NextAction := { cmd: string[], actor: "human" | "agent" }`. Evaluated on the exact 2-line workflow snippet serialized as **UTF-8 with LF between lines and no terminal LF** (`source_digest = sha256:a049e9c642fbd3950c2864fc850015962dd7c26541a499b75e711ebff67f5826`):
```afl
step approve = decide(choice: ["ok"], authorized_choices: ["ok"], quorum: 1 of policy.owners, expires: 24h, bind: [in.repo])
step go = call git.tag@1(repo: in.repo, sha: in.target_sha, endorse_with: approve, timeout: 2m)
```
```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:a049e9c642fbd3950c2864fc850015962dd7c26541a499b75e711ebff67f5826",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0506",
      "severity": "error",
      "message": "Decision `approve` omits consumer argument `in.target_sha` passed to `git.tag@1` from `bind`",
      "primary_span": { "file": "snippet.afl", "line": 1, "col": 115, "byte_start": 114, "byte_end": 123 },
      "fixes": [
        {
          "description": "Append `in.target_sha` to `approve.bind` list",
          "applicability": "machine_applicable",
          "requires_source_digest": "sha256:a049e9c642fbd3950c2864fc850015962dd7c26541a499b75e711ebff67f5826",
          "edits": [
            { "file": "snippet.afl", "byte_start": 122, "byte_end": 123, "replacement": ", in.target_sha]" }
          ]
        }
      ],
      "next_actions": [{ "cmd": ["af", "lang", "explain", "E0506", "--json"], "actor": "agent" }]
    }
  ]
}
```

- **Normative JSON Contracts (`afl/help@1`, `afl/explain@1`, `afl/decision@3`, `afl/status@1`, `afl/ir@7`, `afl/compilation@8`):**
  - `afl/help@1` (closed discriminated union by `kind`): `{ schema: "afl/help@1", kind: "catalog", default_opt_mode: "none" | "default", constructs: [{ name, aliases?: [{ name, availability, unsupported_error_code? }], ebnf_rule, availability, unsupported_error_code? }], commands: [{ command, availability: "rc1" | "stage_4" | "stage_5" | "stage_6" | "stage_7", unsupported_error_code?: "E0901" }] } | { schema: "afl/help@1", kind: "construct", construct, aliases?: [{ name, availability, unsupported_error_code? }], ebnf_rule, availability, unsupported_error_code?: "E0901", properties: [{ name, type, required, default?, availability, unsupported_error_code? }], enum_variants?: [{ field, value, availability, unsupported_error_code? }], examples[] }` (reporting exact RC1 vs Stage 5 availability on both aliases like `.settled`, variants like `on_timeout`, and CLI subcommands like `pkg export` / `restart`).
    The implemented `on_exhaust`, `on_drain`, and `on_timeout` hook variants and their filters
    report `stage_5` and omit `unsupported_error_code`.
  - `afl/explain@1`: `{ schema: "afl/explain@1", code, title, summary, minimal_counterexample, remediation_steps[] }`.
  - `afl/decision@3`: `{ schema: "afl/decision@3", run_id, step_path, frame_key, pin_digest, nonce, authority: { quorum: { group, k }, require_groups[], all_of_groups[], exclude_principals_digest, allow_self_approval }, prompt_digest, state: "pending" | "approved" | "cancelled" | "escalated", signed_preimage_sha256?, consumer_op_id, consumer_args_jcs, changed_paths?, diff_ref?, authorized_choices[], choice_preimages: { "<choice>": { canonical_jcs_object, sha256 } }, received_principals[], excluded_principals[], expires_at_ms }` (exposing complete `AuthorityPredicate` and unsigned JCS preimages per choice; signers verify displayed patch matches `diff_digest` before signing).
  - `afl/status@1`: `{ schema, run_id, workflow_id, pin_digest, status: "running" | "waiting_decision" | "waiting_monitor" | "suspended_call" | "succeeded" | "cancelled" | "escalated" | "failed", reason?, error_code?, active_frames[], pending_decisions: afl/decision@3[], outputs? }`.
  - `afl/ir@7` records the optional `tool_contract` selector, agent ceiling and site choices
    separately. A restricted workspace choice carries its exact operation ID and path.
    Portable compilation uses `afl/compilation@8`. Recompile source for
    a new invocation. Captured runs use their original pinned executable and authority.
- **`afl/ext-test-report@1`:** Binds `manifest_digest` and requires exact non-empty set equality between `locked_targets[]` and the target closure in `afl.lock` (keyed by tagged `python|rust|wasm` target tuples, each binding `artifact_digest` and, when `kind == "harness"` or `runtime == "wasm"`, `harness_abi_version` / `wit_world_digest`); `cross_os_claim_eligible` is derived strictly as `true` iff every declared `os_support` platform in the manifest (and every locked target) has `status == "passed"` (zero `"not_tested"` or `"failed"`).
- **`afl/sim-suite@2` (Closed Simulation Contract):**
  - Top-level required: `schema: "afl/sim-suite@2"`, `scenario`, `mocks_mode: "strict" | "permissive"`, `policy` (allowlists and numeric/path bounds only), `trust` (`{ owners: { <group>: Principal[] }, identity_directory?, payee_directory?, grant_delegations?: { "<name>": { authority_group, allowed_ops[], max_sends, scope_keys[] } } }`), and `cases[]`. Retired `afl/sim-suite@1` fails closed per ADR-0145.
  - Each `case` requires `{ name, run_meta: { started_by, requested_by?, requester_attestation?: { nonce, verified, status?: "ok" | "missing" | "stale" | "replayed" }, start_time }, inputs, mocks, expect }` plus optional `bytestore_fixtures` (Arrow fixture shards/traps keyed by `manifest_digest` / `bytestore://`) and `cumulative_diff_proofs`.
  - `mocks` map `StepPath := Segment ("/" Segment)*; Segment := IDENT ("@" (INT | "*"))? ("#" IDENT)?` (`#IDENT` addresses `for_batch`/`for_each` shard item keys; named `step x = branch ...` / `match ...` scopes inner `step`s and `decide`s cleanly under `x/<inner_step>`) to a single composable mock object `{ expect_input?, expect_mounts?, expect_filesystem?, latency_ms?, present?, value?, decision?, signers?, bound_payload_digest?, error?, ...output_fields }`. In `"strict"` mode, any missing schema-declared or projected/bound output field fails with `E0803`. Exact selectors override `@*` wildcards; duplicate overlapping selectors fail schema validation; unused `@*` triggers `E0802`.
  - **Explicit filesystem dataflow** pairs typed `context.filesystem` entries with
    `filesystem_access: read_only`. The compiler checks normalized paths, overlapping mounts,
    source provenance and output trust. Native CLI turns requiring filesystem tools from a mount
    are refused by this release. The earlier filesystem execution path stays available to
    captures on their original pinned release.
  - `expect` supports closed `{ status, reason?, error_code?, outputs?, derived_for_batch?, audited_dropped_signers?, valid_quorum_count?, events_observed?, within_grant_limit? }`, with closed `expect.reason` set: `decide_expired`, `decide_expired_short_quorum`, `decide_excluded_and_expired`, `decide_unsatisfiable_escalated`, `max_quarantine_exceeded`, `monitor_exhausted`.

---

## 8. Ready Blueprints (`scenarios/*.afl` + `*.afl.sim.json`)

1. [scenarios/af-dev-issue.afl](scenarios/af-dev-issue.afl) + [scenarios/af-dev-issue.afl.sim.json](scenarios/af-dev-issue.afl.sim.json) — **First Useful RC1 Self-Hosting Blueprint** (uses strictly the RC1 subset: bounded `revise` repair loop, `@std/exec@1`, parallel read-only `bugs`+`correctness`+`evaluator` agents, `@af/review@1` gate evaluation, WYSIWYS `decide` -> `@af/git@1.open_pr`).
2. [scenarios/review-pipeline.afl](scenarios/review-pipeline.afl) + [scenarios/review-pipeline.afl.sim.json](scenarios/review-pipeline.afl.sim.json) — `max_active_wall: 2h` / `max_wall: 52h`, `snap.contributors` list exclusion, step-keyed `audited_dropped_signers`, canonical `/` selectors, atomic merge CAS precondition (works at RC1).
3. [scenarios/autoresearch.afl](scenarios/autoresearch.afl) + [scenarios/autoresearch.afl.sim.json](scenarios/autoresearch.afl.sim.json) — `policy.max_research_experiments` (`PolicyLiteral` loop bound), `on_exhaust: emit_state`, `baseline.resolved_commit`, `attested_independent_of` `harness_integrity_digest`, choice-bound `authorized_choices: ["open_pr"]` (Stage 4: adds `memory` + bench pool).
4. [scenarios/podcast-episode.afl](scenarios/podcast-episode.afl) + [scenarios/podcast-episode.afl.sim.json](scenarios/podcast-episode.afl.sim.json) — `max_active_wall: 5d`, `triage_untrusted` promotion, `payee_directory` 3-producer self-pay test reaching `payout_ok`, `on_tick` 0-based `MonitorEpoch` + `on_exhaust` (Stage 5: adds `monitor` + `grant`).
5. [scenarios/parquet-etl.afl](scenarios/parquet-etl.afl) + [scenarios/parquet-etl.afl.sim.json](scenarios/parquet-etl.afl.sim.json) + [scenarios/ext/geo-enricher/afl-ext.toml](scenarios/ext/geo-enricher/afl-ext.toml) — `source_uri within policy.etl_sources`, `max_shm_bytes: 16GiB`, `max_batch_shm_bytes: 768MiB`, `buffer_batches: 256`, `PureTransformTrap` quarantine case, input Arrow schema assertions on `enriched_batch` (Stage 6: adds `for_batch` + pure WASM + SHM).
6. [scenarios/readonly-codebase-plan.afl](scenarios/readonly-codebase-plan.afl) + [scenarios/readonly-codebase-plan.afl.sim.json](scenarios/readonly-codebase-plan.afl.sim.json) — Explicit filesystem dataflow (`@af/git@1.snapshot_repo@1` -> `RepoTree` mounted into `context.filesystem` with `cwd: "repo"`, paired with `filesystem_access: "read_only"` on both Neon planner and Astra evaluator, verified offline with `expect_filesystem`).

The [Kimi CLI review loop](scenarios/kimi-cli-review-loop.afl) uses the pinned
`env.kimi_cli` binding for its reviewer and repairer. It seals the input patch,
checks and reviews the candidate, and allows one repair followed by another check
and review. A clean candidate returns its tree and cumulative diff references.
Exhaustion cancels the run and releases the worktree. The
[strict suite](scenarios/kimi-cli-review-loop.afl.sim.json) runs offline.
The source supports live dispatch for a pinned `kimi-cli` backend using a
host-admitted Kimi Code CLI Node entrypoint. The signed environment names
the CLI catalog selector, the `default` effort, the HTTPS base endpoint, and
the configuration's credential reference. The execution profile pins the
runtime, entrypoint and optional module bundle, and admits a single Kimi
chat-completions request per Attempt. The host uses the selected profile's
API key or existing file-backed OAuth access token and keeps that credential
outside the CLI sandbox. Renew OAuth credentials through the admitted profile
before execution when needed. The broker admits neither a refresh request
nor an alternative endpoint.

Before signing the invocation, the host checks the final CLI prompt, including
the typed-reply instructions, against the request byte ceiling and the input
token allowance using a conservative one-byte-per-token bound. The signed
invocation binds the digest of that exact prompt.

The CLI emits stream-json in the network-denied sandbox. The host validates
the typed reply and mediates only the workflow's declared tools. Repair calls
can declare `git.apply_patch` and `exec.run` for the bound local tree and
`task` check profile. Only usage frames read after the broker relays inference
are eligible for settlement. AFL charges the first complete, valid counter tuple
once. Identical repeats carry no additional charge, and conflicting valid tuples
reject the result while retaining the first observation. Complete valid usage
remains available when later output is malformed or truncated, when the usage
frame itself crosses the aggregate stdout bound, or when the invocation is
cancelled or times out. When the CLI omits chargeable usage, AFL records unknown
usage and settles the reserved ceiling. Source support, release availability,
and validation with a real model are separate claims.

---

## Appendix A. Complete Closed Lexical & Syntactic EBNF (`afl 1`)

This grammar defines the complete lexer, layout rules (`Sep`/`OptNL`), and minimal Core parser productions with zero undefined symbols (`ProviderDecl`, `AwaitExpr`, and redundant synonyms `scenario`/`sub_scenario`/`ant` removed; providers live in `afl.env.toml`, waits use `call`, domain types use package-qualified names):

```ebnf
Program           := OptNL "afl" "1" (Sep TopDecl)* OptNL EOF ;
TopDecl           := ImportDecl | DefaultsDecl | TopItem ;
ImportDecl        := "import" STRING "as" IDENT ;
DefaultsDecl      := "defaults" PkgRef "{" OptNL PropList? OptNL "}" ;

TopItem           := AgentTemplateDecl | AgentDecl
                   | WorkflowDecl | MonitorDecl | SubflowDecl ;

AgentTemplateDecl := "agent" "template" IDENT "{" OptNL PropList? OptNL "}" ;
AgentDecl         := "agent" IDENT ("from" IDENT)? "{" OptNL PropList? OptNL "}" ;
HookDecl          := "hook" IDENT HookEvent "(" OptNL HookFilter? OptNL ")" "for" IDENT VoidBlock ;
HookEvent         := "on_step_start" | "on_step_complete" | "on_error"
                   | "on_budget_threshold" | "on_decision_requested" | "on_drain" | "on_timeout" | "on_exhaust" ;
HookFilter        := PropList | Expr ;

WorkflowDecl      := "workflow" IDENT WorkflowBody ;
MonitorDecl       := "monitor" IDENT MonitorBody ;
SubflowDecl       := "subflow" IDENT "(" OptNL ParamList? OptNL ")" "->" TypeExpr SubBody ;

WorkflowBody      := "{" OptNL (HeaderSection Sep)* StmtSeq? (OutputsSection OptNL)? "}" ;
MonitorBody       := "{" OptNL (HeaderSection Sep)* StmtSeq? "}" ;
SubBody           := "{" OptNL (AttrLimits Sep)? StmtSeq? ("emit" Expr OptNL)? "}" ;
StmtSeq           := Stmt (Sep StmtSeq?)? ;

HeaderSection     := InputsSection | PolicySection | AttrLimits ;
InputsSection     := "inputs" "{" OptNL (FieldDecl (PropSep FieldDecl)* PropSep?)? OptNL "}" ;
PolicySection     := "policy" "{" OptNL (PolicyDecl (PropSep PolicyDecl)* PropSep?)? OptNL "}" ;
PolicyDecl        := MemberName ":" TypeExpr ;
OutputsSection    := "outputs" "{" OptNL PropList? OptNL "}" ;
FieldDecl         := MemberName ":" TypeExpr ("within" QualifiedIdent)? ("=" Expr)? ;
AttrLimits        := "limits" "{" OptNL PropList? OptNL "}" ;
MemoryDecl        := "memory" IDENT ":" TypeExpr "{" OptNL PropList? OptNL "}" ;
ContextDecl       := "context" IDENT "{" OptNL PropList? OptNL "}" ;

ParamList         := Param (PropSep Param)* ","? ;
Param             := MemberName ":" TypeExpr ("=" Expr)? ;

Stmt              := LetStmt | StepStmt | RequireStmt | BranchStmt | MatchStmt
                   | EscalateStmt | MonitorExpr | MemoryDecl | ContextDecl | AgentDecl
                   | HookDecl | CleanupStmt | ObligationStmt ;
LetStmt           := "let" IDENT (":" TypeExpr)? "=" Expr ;
StepStmt          := "step" IDENT "=" StepExpr ;
RequireStmt       := "require" Expr "else" ("cancel" | "escalate") "(" Expr ")" ;
EscalateStmt      := "escalate" "(" Expr ")" ;
CleanupStmt       := "cleanup" "(" OptNL PropList OptNL ")" VoidBlock ;
ObligationStmt    := "obligation" IDENT "(" OptNL PropList OptNL ")" VoidBlock ;
BranchStmt        := "branch" Expr "{" OptNL (BranchArm OptNL)+ ("else" "=>" Block OptNL)? "}" ;
MatchStmt         := "match" Expr "{" OptNL (MatchArm OptNL)+ "}" ;
BranchArm         := (Pattern | "when" Expr) "=>" Block ;
MatchArm          := Pattern "=>" Block ","? ;
Block             := "{" OptNL BlockBody? "}" ;
BlockBody         := ("emit" Expr OptNL) | (Stmt (Sep BlockBody? | OptNL)) ;
VoidBlock         := "{" OptNL StmtSeq? OptNL "}" ;

StepExpr          := CallExpr | RunExpr | DecideExpr | GrantExpr
                   | ParallelExpr | ReviseExpr | ForBatchExpr
                   | ForEachExpr | SeqForExpr | BranchStmt | MatchStmt ;
WithApproval      := "with" "approval" "(" OptNL ArgList OptNL ")" ;
CallTarget        := QualifiedIdent ("@" INT)? ;
CallExpr          := "call" CallTarget "(" OptNL ArgList? OptNL ")" WithApproval? ;
RunExpr           := "agent" "." "run" "(" OptNL ArgList? OptNL ")" ;
DecideExpr        := "decide" "(" OptNL PropList OptNL ")" ;
GrantExpr         := "grant" "(" OptNL ArgList OptNL ")" "{" OptNL PropList? OptNL "}" ;
ParallelExpr      := "parallel" ("(" OptNL PropList OptNL ")")? "{" OptNL (ParallelArm Sep)* ParallelArm? OptNL "}" ;
ParallelArm       := IDENT ":" ("optional" "(" OptNL PropList OptNL ")")? StepExpr ;
ReviseExpr        := "revise" "(" OptNL PropList OptNL ")" "state" "{" OptNL (Stmt Sep)* ReviseExit OptNL "}" ;
ReviseExit        := ReviseTerminal | ReviseBranch | ReviseMatch ;
ReviseBranch      := "branch" Expr "{" OptNL (Pattern "=>" ReviseBlock OptNL)+ "else" "=>" ReviseBlock OptNL "}" ;
ReviseMatch       := "match" Expr "{" OptNL (Pattern "=>" ReviseBlock ","? OptNL)+ "}" ;
ReviseBlock       := "{" OptNL (Stmt Sep)* ReviseExit OptNL "}" ;
ReviseTerminal    := ("continue" "{" OptNL PropList? OptNL "}") | ("break" "{" OptNL PropList? OptNL "}") | ("abort" "(" Expr ")") ;
MonitorExpr       := "monitor" IDENT "{" OptNL (PropList Sep)? (GrantDecl Sep)? (("on_event" "(" (IDENT | "ev") ")" VoidBlock) OptNL)? "}" ;
GrantDecl         := "grant" IDENT "{" OptNL PropList? OptNL "}" ;
ForBatchExpr      := "for_batch" IDENT "in" PathExpr "with" "(" OptNL PropList OptNL ")" "{" OptNL (Stmt Sep)* ("yield" Expr OptNL)? "}" ;
ForEachExpr       := "for_each" IDENT "in" PathExpr "with" "(" OptNL PropList OptNL ")" "{" OptNL (Stmt Sep)* ("yield" Expr OptNL)? "}" ;
SeqForExpr        := "for" IDENT "in" PathExpr "acc" IDENT ":" TypeExpr "=" Expr "with" "(" OptNL PropList OptNL ")" "{" OptNL (Stmt Sep)* "emit" Expr OptNL "}" ;
PathExpr          := QualifiedIdent ;

TypeExpr          := PostfixType ("|" PostfixType)* ;
PostfixType       := TupleType | (QualifiedIdent ("<" TypeArg ("," TypeArg)* ">")?) ;
TupleType         := "(" OptNL TypeExpr "," OptNL TypeExpr ("," OptNL TypeExpr)* OptNL ")" ;
TypeArg           := TypeExpr | STRING | ExtId | (INT ".." INT) ;
PkgRef            := "@" MemberName "/" MemberName ("." MemberName)* ("@" INT)? ;
ExtId             := PkgRef | (MemberName ("." MemberName)* "@" INT) ;

Pattern           := PatternAlt ("|" PatternAlt)* ;
PatternAlt        := "_" | "none" | ("some" "(" IDENT ")") | (IDENT "(" PatternList? ")") | IDENT | Literal ;
PatternList       := Pattern ("," Pattern)* ","? ;

Expr              := BranchExpr | MatchExpr | OrExpr ;
BranchExpr        := "branch" Expr "{" OptNL (BranchExprArm OptNL)+ "else" "=>" PureBlock OptNL "}" ;
BranchExprArm     := (Pattern | "when" Expr) "=>" PureBlock ;
MatchExpr         := "match" Expr "{" OptNL (PureMatchArm OptNL)+ "}" ;
PureMatchArm      := Pattern "=>" PureBlock ","? ;
PureBlock         := "{" OptNL (LetStmt Sep)* "emit" Expr OptNL "}" ;
OrExpr            := AndExpr ( "||" AndExpr )* ;
AndExpr           := CmpExpr ( "&&" CmpExpr )* ;
CmpExpr           := AddExpr ( ("==" | "!=" | "<" | "<=" | ">" | ">=" | "is" | "within") AddExpr )* ;
AddExpr           := MulExpr ( ("+" | "-") MulExpr )* ;
MulExpr           := UnaryExpr ( ("*" | "/" | "%") UnaryExpr )* ;
UnaryExpr         := ("!" | "-") UnaryExpr | PostfixExpr ;
PostfixExpr       := Primary ( "." (MemberName | INT) | "(" OptNL ArgList? OptNL ")" | "[" Expr "]" )* ;
Primary           := Literal | IntrinsicCall | OpRef | RootIdent | TupleLit | ListLit | RecordLit | ("(" Expr ")") ;
IntrinsicCall     := ("frame_key" "(" ")") | ("settled" "(" STRING ")") | ("some" "(" Expr ")") ;
RootIdent         := NamespaceRoot | IDENT ;
OpRef             := RootIdent ("." MemberName)* "@" INT ;
QualifiedIdent    := (NamespaceRoot | IDENT) ("." MemberName)* ;
NamespaceRoot     := "in" | "out" | "policy" | "run" | "env" | "state" | "ev" ;
MemberName        := IDENT | ContextualKey ;
ContextualKey     := "step" | "model" | "timeout" | "suspend_timeout" | "reconcile_timeout" | "retries" | "target" | "recipient" | "role" | "provider" | "placement" | "tools" | "limit" | "entry" | "idempotency_key" | "every" | "mode" | "until" | "max_events" | "max_polls" | "on_exhaust" | "grant" | "targets" | "max_sends" | "expires" | "choice" | "authorized_choices" | "quorum" | "require" | "exclude" | "prompt" | "bind" | "payload_digest" | "endorse_with" | "include" | "mounts" | "max_tokens" | "on_overflow" | "initial" | "max_iterations" | "batch_size" | "batch_timeout" | "max_items" | "parallel" | "buffer_batches" | "max_shm_bytes" | "max_batch_shm_bytes" | "max_quarantine" | "checkpoint" | "on_item_error" | "agent" | "context" | "state" | "on_budget_threshold" | "branch" | "watch" | "settled" | "frame_key" | "some" | "on" | "run" | "authority" | "scope" ;
TupleLit          := "(" OptNL Expr "," OptNL Expr ("," OptNL Expr)* OptNL ")" ;
ListLit           := "[" OptNL (ListElem (PropSep ListElem)* ","?)? OptNL "]" ;
ListElem          := AllOfSpec | Expr ;
RecordLit         := "{" OptNL (Prop (PropSep Prop)* ","?)? OptNL "}" ;
ArgList           := Arg (PropSep Arg)* ","? ;
Arg               := Prop | Expr ;
PropList          := Prop (PropSep Prop)* ","? ;
Prop              := (MemberName | STRING) ":" (OnExhaustVal | QuorumSpec | AllOfSpec | Expr) ;
OnExhaustVal      := ("escalate" | "cancel") "(" Expr ")" ;
QuorumSpec        := INT "of" QualifiedIdent ;
AllOfSpec         := "all" "of" QualifiedIdent ;
PropSep           := ("," NEWLINE*) | NEWLINE+ ;
Sep               := NEWLINE+ ;
OptNL             := NEWLINE* ;

Literal           := STRING | DURATION | SIZE | INT | BOOL | "none" ;

(* Normative Maximal-Munch Lexer: longest match wins; tie-breaking priority:
   Hard Keywords > DURATION / SIZE > BOOL > "none" > INT > IDENT.
   Adjacent suffix characters without separator (e.g. `10msfoo`) are a lexical error.
   Zero nested comments; WS and COMMENT skipped between tokens. *)
WS                := [ \t]+ ;
COMMENT           := "//" [^\r\n]* ;
NEWLINE           := "\r"? "\n" ;
HEX               := [0-9A-Fa-f] ;
IDENT             := [A-Za-z_][A-Za-z0-9_]* ;
STRING            := '"' ( [^"\\\r\n] | '\\' (["\\/bfnrt] | 'u' HEX HEX HEX HEX) )* '"' ;
INT               := [0-9]+ ;  (* negative integer values parse via UnaryExpr *)
DURATION          := [0-9]+ ("ms" | "s" | "m" | "h" | "d") ;
SIZE              := [0-9]+ ("KiB" | "MiB" | "GiB" | "TiB") ;
BOOL              := "true" | "false" ;
```
