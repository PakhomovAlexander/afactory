# AFL V1 (`AFactory Lang`) — Step-by-Step Implementation Plan & MVP/RC1 Roadmap

**Product Version:** AFL V1 (`1.0`) · **Language Header:** `afl 1`  
**Date:** 2026-12-04  
**Codebase Baseline:** `PakhomovAlexander/afactory` (`origin/main` at `4c66a994d`, `v0.15.3-rc.7` / `rc.8`; 100% synchronous `crates/af*` Rust workspace, `unsafe_code = "forbid"`, `af-telemetry` leaf invariant)  
**Companion Docs:** [../AGENTS.md](../AGENTS.md) · [LANGUAGE-SPEC.md](LANGUAGE-SPEC.md) · [DESIGN.md](DESIGN.md)  
**Self-Hosting RC1 Scenario:** [scenarios/af-dev-issue.afl](scenarios/af-dev-issue.afl) + [scenarios/af-dev-issue.afl.sim.json](scenarios/af-dev-issue.afl.sim.json)  
**Note:** Independently versioned protocols keep their own version IDs (`afl/policy@9`, `afl/decision@3`, `afl/signed-decision@3`, `afl/auth-challenge@1`, `afl/batch-item@2`, `afl/store@20`, `af/cluster-scenario@2`, `/af/v2/runs/` keyspace, `@af/github@2`). Historical `af/scenario@12` and `af/scenario-store@18` stores stay read-only (`AGENTS.md`).

---

## 1. Current Baseline State (Before Implementation Starts)

What already exists in `afactory` (`v0.15.3-rc.8`) and is reused (not rewritten):
- **Core Runtime & Store:** `crates/af-store` (SQLite persistence + artifact store), `crates/af-contracts` (`TaskReviewFindings`, `ReviewHistory`, `VerificationResult`), `crates/af-process`, `crates/af-sandbox`, `crates/af-check`, `crates/af-telemetry` (redacted event log; leaf crate linked only by `crates/af`), `crates/af-runtime` (task admission, retries, wake logic), `crates/af-scenario` (legacy TOML/JSON `af.pipeline/6` runner — kept intact under quarantine during migration).
- **Providers & Runners:** `crates/af-provider-api`, `crates/af-runner`, `crates/af-runner-codex`, `crates/af-runner-claude`, `crates/af-runner-pi`, `crates/af-runner-antigravity`, `crates/af-runner-kimi-cli`, plus `crates/af-source-git` and `crates/af-source-issue`.
- **Active Legacy Pipelines (`af.pipeline/6` / `af.task-catalog/2`):** `backlog/triage*`, `bugfix/light-kimi-terra-sol`, `bugfix/default-codex`, `impl/default-codex`, `impl/light-kimi-codex`, `design/astra-kimi*`, `perf/research-*`, multi-model review graphs.

What does **not** exist yet (this plan delivers incrementally, with design finalized first): `crates/af-redact`, `crates/afl-lang`, `crates/afl-ir`, `crates/afl-sim`, `crates/afl-engine`, `crates/af-connector`, `crates/af-gateway`, and `af lang ...` CLI commands.

---

## 2. Architecture Split: Before MVP/RC1 vs After MVP/RC1

```text
  STAGE 0 (Stabilize) ──▶ STAGE 1 (Frontend, IR, Sim) ──▶ STAGE 2 (Engine, Harness, Connectors) ──▶ STAGE 3: MVP / RC1 CUTOFF
                                                                                                         │  ▲
                                                ┌────────────────────────────────────────────────────────┘  │
                                                ▼   (Self-hosting: Stages 4–7 executed progressively via AFL RC1!)
  STAGE 4 (Memory, Bench, Pools) ──▶ STAGE 5 (Monitors, Grants, Gateway, Windows, TUF Bundles)
                                 ──▶ STAGE 6 (for_batch, Merkle ManifestRef, Pure WASM, SHM, ~_obs Opt)
                                 ──▶ STAGE 7 (Etcd v2 Slots, spawn_subrun, 4-State Live Migration -> AFL V1.0 GA)
```

---

## 3. Pre-RC1 Roadmap (Stages 0–3): Minimum Vertical Slice to Useful Self-Hosting RC1

### Stage 0 — Baseline Hygiene, Shared Redaction & Store Separation
- **Dependencies:** None (runs on current `v0.15.3-rc.8` workspace).
- **Milestones & Deliverables:**
  - `M0.1` **Fix Existing Runner/Release Friction:** Land Kimi fenced-JSON repair (`F35`), `.af.lock` mismatch notice (`F36`), design 1-round revision edge (`F15`–`F17`), gate failure classification (`F25`/`F26`/`F30`), and 3x host-load admission wait (`F19`/`F22`).
  - `M0.2` **Extract `crates/af-redact` & Isolate `afl-*` Telemetry Boundary:** Factor credential & PII scrubbing into zero-dependency `crates/af-redact` shared by `af-telemetry`, AFL `context` builders, and connector error emitters. Record the checked `4c66a994d` legacy `af-telemetry` reverse-dependency closure from the pinned Cargo graph (`af-check`, `af-runtime`, `af-store`, `af-sandbox`, `af-source-git`, `af-runner`, `af-runner-antigravity`, `af-runner-claude`, `af-runner-codex`) as an invariant baseline while enforcing that **all new `crates/afl-*` and `crates/af-connector` crates have zero direct or transitive dependency on `af-telemetry`** (only `crates/af` wires `af_telemetry` and runner crates at the composition boundary).
  - `M0.3` **Store Quarantine & `afl/store@20` Schema:** Keep historical `af/scenario-store@18` read-only and create new SQLite schema module for `afl/store@20` (run headers, `FrameKey@1` checkpoints, `E_idem` effect ledger, remote reconciliation states, single-use `DecisionReceipt` table).
- **Verifiable Acceptance Criteria:**
  - `cargo test -p af-redact -p af-runner-kimi-cli -p af-telemetry -p af-runtime -p af` green.
  - Dependency baseline check passes (`cargo tree -p af-telemetry --invert` equals the pinned `4c66a994d` legacy set and introduces zero direct or transitive edges from `crates/afl-*` or `crates/af-connector`).

### Stage 1 — Language Frontend, Static Verifier (RC1 Subset) & Strict Simulator
- **Dependencies:** Stage 0 (`M0.2`).
- **Milestones & Deliverables:**
  - `M1.1` **`crates/afl-lang` (Frontend, `unsafe_code = "forbid"`, zero proc-macros):**
    - Maximal-munch lexer + unambiguous LL(2)/Packrat parser implementing closed **Appendix A** (`afl 1`, `PolicySection`/`InputsSection` w/ `PropSep`, `BranchStmt`/`MatchStmt` in `StepExpr`, `TupleType` in `PostfixType`, explicit `acc` delimiter + mandatory `emit` in `SeqForExpr`, single dotted `OpRef`/`PostfixExpr` expression tree, post-parse `ReviseExit` totality check), enforcing `Layer 0` minimalism (no `ProviderDecl`, no `AwaitExpr`, no `ScheduleSection`, no duplicate `scenario`/`sub_scenario`/`ant` synonyms; generalized `QualifiedIdent` type refs; `on_exhaust: emit_state | cancel | escalate`).
    - Lowering sugar (`defaults`, `with approval(...)`, `agent`/`agent template`, `context`, `agent.run`, `Maybe<T>`, `Receipt<C>`) into `afl/ir@1` + `afl/sourcemap@1` while tagging unsupported post-RC1 constructs (`MemoryDecl`, `MonitorDecl`/`MonitorExpr`, `ForBatchExpr`, `GrantExpr`, `ObligationStmt`, `.settled`, `on_exhaust`/`on_drain`/`on_timeout` hooks, `execution_mode = "suspend_wait"`, and `spawn_subrun`) with clear diagnostic `E0901: feature deferred to post-RC1 (Stage 4–7)`.
    - Safe descriptor-relative file imports (`openat2` / handle no-symlink checks on Linux & macOS) + RC1 **`af lang pkg lock`** + `afl-lock/1` closure digest & CAS binary verification (`pin`/`start`/`resume`).
  - `M1.2` **`crates/afl-ir` (Static Gates 1–7, `--opt=none` Identity Mode):**
    - Complete `Trust` diamond semilattice + typed scalar/list-subset/`Uri`-prefix `within` semantics + full `pc_trust` (heads, guards, trap/branch/`call` `pc_call_done` capped by op/pkg ceiling, `PureBlock`, `call` `attested_observation_of` / `attested_independent_of` / `attested_measurement_of`, `ReviseExit`), `@std/notify@1` trust floors, `result_schema` projection checks, mandatory `base_sha` on git sinks, and `git.seal_snapshot@1` unprivileged output rules.
    - Mandatory `authorized_choices` + lossless disjoint-union (`$i64`/`$dur_ms`/`$ts_ms`/`$b64u`/`$principal`/`$ident`/`$digest`/`$uri`/`$artifact_ref`/`$manifest_ref`) RFC 8785 JCS `consumer_binding` (`E0506`) + full `AuthorityPredicate`, principal-based bipartite quorum/exclude satisfiability (`decide_unsatisfiable_escalated` BEFORE `on_decision_requested`, `E0406`/`E0503`/`E0507`), signed `afl-trust.toml` (`afl-trust/1` `[identity_directory]`, `[owners.*]`, `[packages.*]` capability ceilings), affine single-use `DecisionReceipt` verification (`E0501`/`E0502`), total `ReviseExit` (`E0305`), Gate 6 wall w/ monotone `policy { ... }` bounds + `SeqFor.max_items` + `reconcile_active_bound` + `step > agent > template > defaults` timeout inheritance (`E0701`/`E0702`), and verified `Pin.ir_digest` + `trust_digest`/`trust_serial` + `env_digest` + `afl-lock/1` closure digest + optional `agent.model` defaulting/parity check.
    - Exact normative `afl/diagnostics@1` (closed schema w/ `fixes[]`/`edits[]`/`related_spans[]`/`next_actions[]` + `source_digest` w/ LF, no trailing LF), `afl/help@1` (with `ebnf_rule`, structured aliases & per-property/variant/command availability), `afl/decision@3` & `afl/signed-decision@3` (compat: `@2`), `afl/auth-challenge@1`, `afl/status@1`, and `afl/ir@1` JSON emitters. (Pre-run optimizer `~_obs` runs identity `--opt=none` in RC1; Stage 6 enables transforming passes.)
  - `M1.3` **`crates/afl-sim` + Offline CLI (`af lang check|validate|compile|test|explain|help`):**
    - Strict `afl/sim-suite@1` test runner (`mocks_mode: "strict"`, `/` `StepPath` + `#IDENT` precedence, unused wildcard `E0802`, `policy` RBAC/exclude evaluation, `requester_attestation`, `grant_delegations`, closed `expect.reason` terminal cancellation semantics, live typed digest decoders, `af lang dev`).
- **Verifiable Acceptance Criteria:**
  - `cargo test -p afl-lang -p afl-ir -p afl-sim` green (including single-parse AST conformance suite for `af-dev-issue.afl` + `podcast-episode.afl` `branch (...)`, discarded trusted-input `agent.run` continuation `E0401` test, list-`within` mixed/empty/unmapped editor tests, `Principal | Text` & `Identifier | Text` JCS union vectors, `afl/help@1` partial `hook` availability test w/ `on_timeout` + `.settled` alias, and malformed-digest live decoder negative test).
  - Quickstart (`2.1`, gated on `report.blockers == 0`), `scenarios/af-dev-issue.afl`, and `scenarios/review-pipeline.afl` compile to verified `afl/ir@1` and pass `af lang test scenarios/af-dev-issue.afl.sim.json scenarios/review-pipeline.afl.sim.json` (`exit 0`, zero warnings), covering all `9` dev-issue cases and all `7` review-pipeline cases.
  - Negative compiler suite rejects unendorsed/unallowlisted sink (`E0401`, incl. discarded-output `call`/`agent.run` continuation leakage), unpinned group (`E0406`), excluded/duplicate signer (`E0503`), omitted `authorized_choices` or disconnected `consumer_binding` (incl. dropped `base_branch`, `base_sha`, `pr_body`, or signed `"reject"` reuse: `E0506`), double-spent receipt (`E0501`), loop receipt capture (`E0502`), non-total `revise` (`E0305`), unbounded `policy.*` multiplier (`E0701`), unresolved step timeout (`E0702`), and stale `edits[].requires_source_digest`.
  - E0506 two-line fixture (LF, no trailing LF) reproduces exact `sha256:a049e9c642fbd3950c2864fc850015962dd7c26541a499b75e711ebff67f5826` digest and machine-applicable patch, and `afl/decision@3` conformance vectors reconstruct exact `afl/signed-decision@3` SHA-256 bytes (plus legacy `@2` read verification) from public inspection JSON alone.

### Stage 2 — Pure Reducer Engine, Sandboxed Harness Bridge, Core Connectors & Trust Verification
- **Dependencies:** Stage 1 (`M1.1`–`M1.3`).
- **Milestones & Deliverables:**
  - `M2.1` **`crates/afl-engine` (Single-Host Sync Reducer + `afl/store@20`):**
    - Pure `AflReducer::apply` advancing `step` checkpoints (`FrameKey@1`), `parallel` branches, `branch`/`match`, `require`, `revise`, `for_each`/`SeqFor`, `hook` (`on_step_*`, `on_error`, `on_budget_threshold`, `on_decision_requested` — strictly `depth == 0`), and `cleanup`.
    - Sleep-aware boot clock (`CLOCK_BOOTTIME` w/ `adjtimex()`/`chronyd` `maxslewrate` startup check against `afl.env.toml` `max_slew_ppm` >= 100500 as the Linux default + complete `err_local`/`err_remote` retention margin, `mach_continuous_time()` on macOS, `boot_id` fallback).
    - Local M-of-N `afl-trust.toml` (`afl-trust/1`) root signature, policy-admin quorum, package capability ceilings, & local CRL revocation verification committed as `(trust_digest, trust_serial)` inside `Pin` and resolved against that pinned snapshot (with live CRL revocations applied as an additive veto) at admission, resume, receipt verification, `endorse_with` consumption, retry, and worker launch.
    - Local WYSIWYS `decide` (`af lang decide --step ... --inspect [--show-diff]` renders exact `afl/decision@3` preimage + `changed_paths` + unified diff from `diff_ref` before signing via `--choice`; verifies `[identity_directory]` + fails closed on unmapped `issue.author`/`issue.editors`/contributors or bipartite quorum unsatisfiability strictly BEFORE entering `waiting_decision` or invoking `on_decision_requested`).
    - Durable pre-dispatch `max_cost_usd` per-attempt reservations from pinned `env.providers.<id>.max_attempt_cost_usd` in `afl/store@20` (missing ceiling fails admission; uncertain timeout charges remain reserved until reconciled; `soft_per_attempt` disclosed when provider SDKs lack hard mid-inference cutoff).
    - Atomic idempotent effect reservation + remote reconciliation + atomic base-SHA merge CAS (`(authority_instance_id, effect_id, E_idem)` persisted before dispatch across ALL `reconcilable_mutation` ops; `@af/git@1.open_pr` persists sponsor identities `[issue.author, issue.editors, signers[]]` pre-dispatch, checks remote `base_branch == base_sha`, pushes to an exclusive leased branch/fork ref with atomic `expected-old-oid = ZERO_OID`, and reconciles sponsor linkage in `afl/store@20`; `@af/git@1.merge` enforces **atomic ref-update CAS `expectedOid == base_sha` on `refs/heads/<base_branch>`** via GitHub GraphQL `createCommitOnBranch` (`expectedHeadOid`) / `updateRefs` (`beforeOid = base_sha`) or direct lease ref-CAS, **failing closed** with `UnsupportedAtomicBaseCas` / `BaseMoved` if a repo permits only Merge Queue or REST `PUT /pulls/{n}/merge` without atomic `expected_base_oid` enforcement!).
  - `M2.2` **`crates/af-connector` + Out-of-Process No-Net Sandboxed Harness & Concrete Per-Provider RC1 Adapters (`afl-ext/1`, `afl-harness@1`):**
    - **Unconditional No-Net Agent Harness & Concrete Per-Provider RC1 Adapters (Linux/macOS):** Explicitly delivers four concrete Stage-2 RC1 adapters — `codex` (`af-runner-codex`), `claude` (`af-runner-claude`), `pi` (`af-runner-pi`), and `antigravity` (`af-runner-antigravity`) — each rewritten/wrapped inside `afl-harness@1` **out-of-process inside `CLONE_NEWNET` / `sandbox-exec` no-network confinement** (keeping runner crates wired strictly at `crates/af`'s composition boundary so `af-connector` has zero `af-telemetry` edges), with runner-native shell/network tools disabled, routing provider HTTP traffic exclusively through the operation- & resource-scoped forced host egress proxy (pinning the 1:1 `env_digest` endpoint), enforcing AFL attempt accounting + host cancel watchdog, and dispatching ONLY declared `pure | read_only | sandbox_exec | cas_mutation` `ToolDescriptor`s via broker RPC.
    - **Separate Per-Invocation No-Net Overlay Sandbox for `ToolDescriptor` & `@std/exec@1`:** `exec.run@1(tree_ref, profile)`, `git.apply_patch@1` (`effect_class = "cas_mutation"` scoped strictly to content-addressed artifact outputs, returning `{ patch_ref, tree_ref }` so `exec.run@1` runs inside `agent.run`), and `git.seal_snapshot@1(base_tree_ref, patch_ref, base_sha)` execute in an **isolated child sandbox with `egress = []` (zero proxy socket, zero provider `consume_permit`)** mounted over an ephemeral writable overlay derived solely from `base_tree_ref` + `patch_ref` (using `MountHandle.artifact_ref` URI metadata) and offline `--offline` / read-only pinned `CARGO_HOME` vendor cache. `git.seal_snapshot@1` ALWAYS emits **cumulative** `base_sha..commit_sha` `diff_ref`/`diff_digest`/`changed_paths[]` inheriting `Trust(patch_ref)` (NOT `VerifiedOp`) until `decide`; mutating sinks (`git.open_pr@1`, `git.merge@1`) independently recompute cumulative `changed_paths[]` & `diff_digest` at sink execution and enforce signed `afl-trust/1` `protected_paths` (`.github/**`, `build.rs`, `.cargo/**`) requiring an extra `policy.ci_owners` bound signer.
    - **Mandatory No-Net Out-of-Process Subprocess Connector (Linux/macOS):** Executes custom/domain connector calls (`afl-ext/rpc@1` over `--rpc-fd` / Unix domain socket; one-shot subprocess worker) inside the same no-net OS confinement + operation/resource-scoped host egress proxy (`consume_permit`) + bounded grace kill (`pgid`) — **never** executing external ops or agent harnesses unsandboxed.
  - `M2.3` **Essential Bundled RC1 Packages (Layer 1 & 2) & Portable Signed PR-Report CI Envelope:**
    - Layer 1: `@std/types@1` (`Email`, `Slug`, `DateIso`, `Url`), `@std/exec@1` (`run(tree_ref, profile)`), `@std/notify@1` (`send`).
    - Layer 2: `@af/git@1` (`RepoSlug`, `Sha`, `Branch`, `PatchCandidate`, `fetch_pr`, `checkout_worktree`, `apply_patch`, `seal_snapshot`, `release_worktree`, `merge`, `open_pr`), `@af/github@2` (`fetch_issue`), `@af/review@1` (`summarize_reviews`, `evaluate_gate`, `verify_goal`).
    - **Portable Signed PR-Report Envelope:** Before `approve_pr`, `rev.verify_goal@1` emits immutable `{ pr_body, evidence_digest }` anchored to `afl/store@20` check/review/eval digests; `approve_pr` binds `[..., eval_gate.pr_body, eval_gate.evidence_digest]`; after signing, `git.open_pr@1` creates a detached TUF-signed `afl/run-report@1` attestation envelope (keyed by pinned `pin_digest`, `head_sha`, `base_sha`, `checks_digest`, `evidence_digest`, `decision_receipt_digest`, and PR-opening publisher key) embedded directly in PR metadata/body so base-branch `.github/workflows/pr-report.yml` CI verifies check & approval authenticity purely from the live repo/PR + checked-in trust root with the author's Store offline.
  - `M2.4` **`crates/af` Live Execution Commands:**
    - `af lang init|pkg lock|trust-dev-init|auth-challenge|pin|start|resume|decide|status|wait|dev` enforcing mandatory `--env` and `--trust` binding on `pin` (and `--policy` whenever `policy.*` is referenced; `start`/`resume` consume pinned digests directly without override flags; `--allow-unsafe-local-trust` requires BOTH host-controlled `/etc/af/host-admission.toml` `allow_unsafe_local_trust = true` AND the CLI flag, rejecting local-dev Pins on production hosts with exit `3`), `Pin.trust_digest`/`trust_serial` + `env_digest` + `afl-lock/1` closure digest verification, `afl/auth-challenge@1` single-use requester signature verification (binding `on_behalf_of` via `--requester-nonce`), `launch.lock` admission, concurrent owner run caps, `>= 12 GiB` Mac disk floor (`AGENTS.md`), and local gates.
- **Verifiable Acceptance Criteria:**
  - `cargo test --workspace` green (zero `tokio`/`axum`/`hyper`/`tonic` in `af` and `afl-*`) plus Stage-2 adapter matrix tests across `codex`/`claude`/`pi`/`antigravity` broker proxy, op-scoped permit enforcement (read permit denied on write endpoint), tool dispatch, cancel watchdog, and usage accounting on Linux & macOS.
  - **Remote-Ambiguity, Late-Commit, Owner-Rotation, Ancestor Base-Move, Sponsor-Crash & Decoy-PR Kill-Recovery Proof:** Automated harness injects `SIGKILL` (a) mid-step during `revise`/`parallel`, (b) after pending `decide`, AND (c) **after remote `git.open_pr`/`git.merge` succeeds and before local SQLite result commit** — testing empty lookups after possibly dispatched POST (escalates `AmbiguousEffect`), deferred PR review admission while `open_pr` sponsor linkage is unsettled, pending decision stability across valid `afl-trust.toml` owner-group rotation (plus additive CRL revocation veto), remote base advancing **after final inspection/check even when the moved base commit is already an ancestor of `head_sha`** (`git.merge@1` atomic `updateRefs` `beforeOid` / `expectedHeadOid` CAS fails closed with `BaseMoved`), and decoy PRs matching `head_sha` without matching `(E_idem, authenticated_author, base_branch, diff_digest)`.
  - Plus Stage-2 tests rejecting missing/stale/replayed/`--on-behalf-of`-mismatched `auth-challenge` requester attestations (`exit 3`) and rejecting valid `local_dev` Pins on a production host (`allow_unsafe_local_trust = false`).
  - **Expanded No-Net Sandbox & Tool-Isolation Matrix (Linux & macOS):** Tests BOTH `egress = []` (empty secrets) AND non-empty `egress`/`secrets` across subprocess connectors, `@std/agent@1` harnesses, AND separate child `ToolDescriptor`/`@std/exec@1` overlay sandboxes: direct raw-socket `connect()` fails in every case, child build/test sandboxes fail to reach provider egress proxy, adversarial `.cargo/config.toml` / `build.rs` host/network escape attempts are denied, and allowlisted destinations succeed ONLY via host proxy.
  - **Offline-Store PR-Report Parity & Tamper Rejection Check:** Hosted `.github/workflows/pr-report.yml` CI verifies an exported `afl/run-report@1` PR body & signed envelope **with the author's local Store completely offline**, AND tampering with `commit_sha`/`checks_digest` (or substituting an unsigned JSON block) is rejected.

### Stage 3 — **MVP → FIRST RELEASE CANDIDATE CUTOFF (`AFL V1.0-rc.1`)**

> **Cutoff Definition:** `AFL V1.0-rc.1` is the **earliest practically useful product release** where an engineer can replace legacy TOML `af.pipeline/6` bugfix/impl/design/review graphs with durable, verified `.afl` scenarios *and* immediately begin developing Post-RC1 AFL stages through AFL itself.

#### Exact RC1 Supported Subset vs Deferred Capabilities

| Dimension | Supported at `AFL V1.0-rc.1` | Deferred to Stages 4–7 |
| --- | --- | --- |
| **Syntax & Types (`afl 1`)** | `workflow`, `subflow`, `inputs`, `outputs`, `limits`, `agent`, `agent template`, `context`, `hook` (`on_step_*`, `on_error`, `on_budget_threshold`, `on_decision_requested`), `cleanup`, `defaults`, `let`, `step`, `call`, `agent.run`, `decide`, `with approval(...)`, `parallel` (+ `optional(...)`), `branch`/`match`, `require`, `escalate`, `revise` (`continue`/`break`/`abort`/`emit_state`), `for_each`, `SeqFor`; Core primitives + `@std/types@1` + `@af/git@1` | `memory` (`KeyValue`/`EventLog`) [**S4**]; `monitor`, `grant`, `obligation`, `.settled` [**S5**]; `for_batch`, `ManifestRef` streaming [**S6**]; `@std/control.spawn_subrun` [**S7**] |
| **Verification & Optimizer** | Full static Gates 1–7 (`Trust`/`pc_trust`, `PureBlock`, `authorized_choices` + JCS `consumer_binding`, principal RBAC + local M-of-N `afl-trust.toml`, `env_digest`, affine receipts, `ReviseExit`, `E0701`/`E0702`); strict `afl/sim-suite@1` simulator; `opt=none` (verified identity lowering) | `~_obs` optimizing passes (`dce`, `cse_hoist`, `auto_par`, `fuse_pure_transforms`) & closed witness checker [**S6**] |
| **Runtime, Store & OS** | Single-host sync `afl-engine` + SQLite `afl/store@20` (`FrameKey@1`, remote `E_idem` reconciliation, slew-aware `CLOCK_BOOTTIME` + `err_remote`); Linux & macOS native; CLI minisign `decide`; out-of-process no-net sandboxed `@std/agent@1` harness + subprocess connector w/ host egress proxy | Homelab worker pool dispatch [**S4**]; `af-gateway` webhook ingress, Windows `AppContainer`/WFP, warm `--rpc-fd` pools, offline `afl-bundle/1` + remote TUF mirror sync [**S5**]; pre-reserved SHM + WASM WIT [**S6**]; Etcd `v2` cluster + live cutover `verify_migration()` [**S7**] |
| **`afl-bundle/1`, `@std/*` + `@af/*` Packages** | `@std/types@1`, `@std/agent@1`, `@std/exec@1`, `@std/notify@1`, `@af/git@1`, `@af/github@2`, `@af/review@1` | `@af/bench@1` [**S4**]; `@af/calendar@1`, `@af/media@1`, `@af/ledger@1`, `@af/podcast@1`, `@af/release@1`, `@ext/issue_sync_ref@1` [**S5**]; `@std/bytestore@1`, `@std/etl_wasm@1`, `@af/warehouse@1`, `@ext/geo_enricher@1` [**S6**] |

#### Direct Kimi Code CLI route

The source includes a bounded [Kimi CLI review loop](scenarios/kimi-cli-review-loop.afl)
with [strict simulations](scenarios/kimi-cli-review-loop.afl.sim.json) for a clean
candidate, one successful repair and exhaustion. The simulator binds `env.kimi_cli`
with the example environment's attempt ceiling. The blueprint declares explicit
operation and agent timeouts with zero retries.

The source implements live `agent.run` for the `kimi-cli` backend. The host
admits the Kimi Code CLI Node runtime and entrypoint by digest, checks the model
selector against the configured CLI profile, and binds the `default` effort
and a soft per-attempt ceiling to the signed execution profile. Kimi runs
native prompt mode in a separate process under the connector's network-denied
sandbox. A private stdio relay admits one native chat-completions request at
the configured address and path. The host applies the output token cap,
authenticates the request and returns the bounded response to the CLI.
The host renders declared read-only memory from the snapshots captured before
the attempt reservation. Those snapshots can supply the entire context. The
host applies the configured request byte ceiling before signing the CLI
inference permit and sending the prompt.

The shared Codex and Pi routes also check the complete rendered request before
signing. They count serialized UTF-8 bytes against both the request byte ceiling
and the reserved input token allowance, including memory and output schema
instructions. Both the shared model routes and the direct CLI retain observed
cost and tokens in `afl/store@29` when a valid usage receipt accompanies a
rejected result. The multi-turn Codex implementer keeps the observed total
through each turn. An unresolved attempt keeps at least its original
reservation in the budget ledger.

The root-controlled provider declaration uses `kimi_cli.binding` for the backend,
selector, effort and pricing. Set the harness executable and digest to the canonical
absolute path and digest of the installed Node binary. The binary must be executable
and root-owned. Its parent directories must also be root-owned, and the binary and
directories must deny group and world writes. Set `kimi_cli.entrypoint`,
`entrypoint_digest` and `profile` to the installed CLI entrypoint, its digest and the
canonical CLI profile directory.
For a provider shared by review and repair, the harness result schema admits
both `ReviewReport` and `PatchCandidate`. The broker uses each read-only step's
declared type to request and validate its reply. File-backed OAuth credentials
must use a private token file and directories controlled by the profile owner.
When the entrypoint has external dependencies, place them in its sibling
`node_modules` and set `modules_digest` to the SHA-256 of the compact JSON array
of sorted `[relative path, SHA-256 digest]` pairs for its regular files. Both
kinds of digest have a `sha256:` prefix. The broker mounts this admitted
dependency directory read-only.

The broker applies a repair only through the declared patch tool and checks
the resulting tree through the admitted `task` profile within the repair
attempt's deadline. The workflow then runs its own check before accepting the
candidate. The strict simulations exercise workflow behavior and budgets with
mock results. Fake
CLI tests exercise the transport and lifecycle. Release availability and
real-model validation require separate evidence.

#### Existing Pipeline Migration Matrix at RC1

| Existing Pipeline / Blueprint | RC1 Status | Exact Mapping & Blocker (if not RC1) |
| --- | --- | --- |
| **`impl/default-codex` & `impl/light-kimi-codex`** | **Can Migrate at RC1** | `impl/default-codex` replaced by `scenarios/af-dev-issue.afl`; because `agent.model` defaults from pinned `env.providers.<id>.model`, switching to `impl/light-kimi-codex` (or fallback pools) swaps only `afl.env.toml` without duplicating `.afl` files. |
| **`bugfix/light-kimi-terra-sol` & `bugfix/default-codex`** | **Planned at RC1** | Same `af-dev-issue.afl` topology with bugfix `afl.env.toml` / `policy.max_dev_rounds`; parity benchmarked at Stage 3. |
| **`design/astra-kimi` & `backlog/triage*` (trusted)** | **Planned at RC1** | Uses bounded 1-round `revise` + read-only parallel review + human `decide`; untrusted external triage (`triage_untrusted@1`) waits for Stage 4/5. |
| **`scenarios/review-pipeline.afl` (Multi-Model PR Review)** | **Can Migrate at RC1** | Uses only `agent template`, `parallel`, `optional`, `hook`, `decide`, and `@af/git@1`/`@af/review@1`. |
| **`perf/research-*` & `scenarios/autoresearch.afl`** | **Deferred -> Stage 4** | Needs linearizable `EventLog` `memory` (`lab_metrics`, `lab_notes`), `@af/bench@1` (`attested_independent_of`), and remote `env.bench_pool` worker placement. |
| **Release-train monitors & `scenarios/podcast-episode.afl`** | **Deferred -> Stage 5** | Needs durable 2-phase `monitor` (`MonitorEpoch`), scoped `grant` + `obligation`, `af-gateway` webhooks, and `@af/release@1`/`@af/media@1`. |
| **`scenarios/parquet-etl.afl` & Large Arrow ETL** | **Deferred -> Stage 6** | Needs `for_batch`, Merkle `ManifestRef`, pure WASM `af:bytestore/stream@1`, and pre-reserved SHM credits. |
| **>48-Lane Recursive Cluster Fan-Out & Zero-Downtime Upgrades** | **Deferred -> Stage 7** | Needs Etcd `v2` slots, `@std/control.spawn_subrun`, and committed-prefix `verify_migration()`. |

#### Self-Hosting Workflow at RC1
- [scenarios/af-dev-issue.afl](scenarios/af-dev-issue.afl) + [scenarios/af-dev-issue.afl.sim.json](scenarios/af-dev-issue.afl.sim.json) IS the concrete end-to-end RC1 product-development workflow: starting immediately at `AFL V1.0-rc.1`, Stage 4 issues in `afactory` are admitted via `af lang pin` + `af lang start` against `af-dev-issue.afl`, running AI implementers, cargo gates, parallel reviewers, evaluator checks, and human WYSIWYS PR opening on AFL itself.

#### Known RC1 Limitations, Temporary Solutions & Honest Consequences

| Limitation / Deferral | Acceptable RC1 Workaround | Security / Durability / Operational Consequence (Stated Explicitly) |
| --- | --- | --- |
| Identity optimizer (`--opt=none`) | No rewriting passes until Stage 6 `~_obs` witnesses | Zero semantic/soundness risk (`opt(ir) == ir`), at the cost of no automatic parallel lifting (`auto_par`) or WASM fusion yet. |
| Single-host SQLite (`afl/store@20`) | Runs execute on Mac or a single Linux worker | No multi-host HA failover or cluster Etcd slot sharing yet; crash durability holds on that host's local SQLite WAL. |
| Linux & macOS only | `afl/ext-test-report@1` emits `status: "not_tested"` for Windows and sets `cross_os_claim_eligible: false` | Honest exclusion — Windows hosts are unsupported until Stage 5 `AppContainer`/WFP confinement; native security guarantees on Linux/macOS are NOT relaxed. |
| CLI-only `decide` signing | Maintainer approves via `af lang decide` in terminal using local minisign key | No async HTTP webhook approval UI until Stage 5 `af-gateway`, while full cryptographic WYSIWYS JCS verification already holds. |
| Subprocess connector per step | One-shot/short-lived sandboxed subprocess without warm pool cache | Higher per-step spawn latency (~50–200ms), acceptable for LLM/git steps while keeping full `CLONE_NEWNET`/`sandbox-exec` isolation intact; throughput ETL waits for Stage 6 warm pools. |
| No live `af lang restart` cutover | Long-running RC1 runs finish on their pinned version or cancel cleanly before upgrading | Multi-week workflows (`podcast-episode.afl`, release trains) stay deferred until Stage 5/7 migration guarantees are implemented. |
| Untrusted prose inside `agent.run` | `issue.author` & pinned `editors` checked via allowlist; `issue.title`/`requirements_ref` stay `Untrusted` inside `agent.run` until `@std/agent.triage_untrusted@1` ships in Stage 4/5 | Human WYSIWYS `decide` (inspecting cumulative `diff_ref` + sink-checked `changed_paths`) is the security barrier preventing injected patches from opening PRs at RC1. |
| Protected-path CI countersign | `[packages."@af/git@1"].protected_paths` (`.github/**`, `build.rs`, `.cargo/**`) enforced at mutating sinks + `branch eval_gate.touches_protected_paths` | Self-hosting changes touching workflows, `build.rs`, or `.cargo/**` dynamically route through `approve_protected_pr` requiring an extra `policy.ci_owners` signer (`af-dev-issue.afl`). |
| >=2 distinct maintainers or non-maintainer requester | `exclude: [issue.author, run.requested_by, run.started_by]` requires another non-excluded maintainer | Owner-authored + owner-requested runs fail closed (`decide_unsatisfiable_escalated`) unless `allow_self_approval` is enabled in signed `afl-trust/1`. |

#### RC1 Acceptance & Release Gate (`M3.1`–`M3.3`)
1. `af lang test scenarios/af-dev-issue.afl.sim.json scenarios/review-pipeline.afl.sim.json --faults --seed 1..100` passes 100%.
2. **Kill-Recovery Proof:** Automated harness sends `SIGKILL` mid-run during `dev_loop@0`, after `approve_pr` signing, AND in the ambiguity window after remote `git.open_pr`/`git.merge` before local SQLite result commit; recovery reconciles cleanly with zero duplicated external mutations.
3. **Paired Shadow-Run Parity:** Run `af-dev-issue.afl` alongside legacy `impl/default-codex` and `impl/light-kimi-codex` (and 1 synthetic case each for `bugfix/*` and `design/*`) on closed/synthetic calibration issues verifying comparable gate pass/reject verdicts and clean `afl/store@20` audit logs.
4. **Live End-to-End Self-Hosting Demonstration (Open + Merge + Protected Path):** Using at least two non-contributor maintainers, one security lead, and one independent CI owner on a repo supporting atomic `updateRefs` `beforeOid` / ref-CAS, execute `af-dev-issue.afl` -> `review-pipeline.afl` end-to-end (incl. a protected-path change requiring `policy.ci_owners`) verifying cargo checks, parallel review, offline-store `afl/run-report@1` PR validation, WYSIWYS `af lang decide`, and atomic `git.merge@1`.
5. Signed Linux (`x86_64`) and macOS (`arm64`) RC1 binaries built with `unsafe_code = "forbid"`, historical `af/scenario-store@18` untouched.

---

## 4. Post-RC1 Roadmap (Stages 4–7 -> Full AFL V1.0 GA)

Each stage below advances via **self-hosted `af-dev-issue.afl` PRs**, keeping all security and formal invariants intact.

### Stage 4 — Durable Memory, Attested Benchmarking & Pool Placement (`autoresearch.afl` + `perf/*`)
- **Dependencies:** Stage 3 (`AFL V1.0-rc.1`).
- **Concrete Deliverables:**
  - Linearizable `EventLog<T>` and `KeyValue<K, V>` `Memory` in `afl-engine` + `afl/store@20`: atomic `cas_put` + `E_idem` + result replay before CAS precondition check, conservative `E0407` across scopes, deterministic `(join_barrier_epoch, canonical_frame_key, local_seq)` `EventLog` ordering, SHA-256 tenant scope keys.
  - `@af/bench@1` (`run_suite@1`, `run_patch@1` with `attested_independent_of` backed by `harness_integrity_digest`, `evaluate_delta@1`) and `@std/agent.triage_untrusted@1` JCS promotion checks.
    On Linux the local harness uses `/usr/bin/perl` to close inherited descriptors above
    standard I/O before launching `/usr/bin/bwrap`. The evaluator's private RPC socket is
    passed as standard input and carries both protocol frames and read-only descriptor transfers.
    Candidate process failures report the operation and exit status.
  - Homelab worker pool dispatch in `afl.env.toml` (`afl-env/1`, e.g., `env.bench_pool` obeying `launch.lock`, worker readiness & disk floor).
- **What It Adds:** Stateful multi-iteration memory across crashes and reproducible remote benchmark execution without trusting patched repo code.
- **Why Unnecessary for RC1:** Code-fix and review pipelines (`af-dev-issue`, `review-pipeline`) pass explicit state cleanly inside `revise` loop variables without shared `Memory` or hardware-pinned benchmark sandboxes.
- **Verifiable Acceptance Criteria:** `af lang test scenarios/autoresearch.afl.sim.json --faults --seed 1..100` green; crash-after-`cas_put`-commit replay test passes without spurious version conflict; `perf/research-*` migrates to AFL.

#### Stage 4C worker operation

Configure the worker volume, readiness, labels, connectors, and providers in the host admission
file. Start `af lang worker` with the admitted `--work-dir`, matching `--label` values,
`--repository`, `--signing-key`, and a `--listen unix://...` socket directly inside that directory.
Pass the installed `--pin` when serving read-only providers. Use `--print-identity` to obtain the
fingerprint and verifying key for the remote pool entry in `afl.env.toml`.

The worker socket lives in a private directory owned by the service user. A remote client needs a
host-authorized authenticated transport to that socket. After a serving worker crashes, restart
with the same work directory, signing key and listen path. The worker holds a separate lock for
each listen path and reclaims a socket only when its ownership link identifies that socket.
Preserve the `.af-listener-` entries in the worker directory. On Linux the worker binds a private
socket, sets its permissions and records its inode with a hard link before publishing the endpoint. A
restart after an interrupted publication stages a fresh socket. It leaves unpaired socket paths
intact and refuses an existing endpoint whose ownership is unknown. Listener names may start with
`.af-listener-` if that path is available. The worker loads the exact adapter declarations
before binding and uses the same worker-volume `launch.lock` as local placements.
A lease ID authorizes cancellation on a connection with reserved capacity when ordinary connections
are full. The client retries interrupted release exchanges within a bounded deadline. The worker
keeps its lease and lock until the handler returns.

Before a placed connector or provider can launch, the local client or remote worker syncs a
`launch.active` marker to the work volume. On Linux the supervisor records the connector's PID
namespace init from the trusted launcher before negotiating hello. A subsequent placement can
clear the marker while holding `launch.lock` after verifying that the recorded namespace has
terminated. The running supervisor can also clear a marker when it knows process creation
never succeeded. On Linux it holds the volume lock for a reaping grace of up to 100 ms after
supervision returns, so namespace teardown can finish before it checks the marker one last time.
After a crash or a possible launch, missing or unverifiable namespace evidence keeps the volume
fenced. Keep the invocation journal for reconciliation.

The worker syncs an invocation record before calling the adapter and persists the signed result
and observed usage before replying. Reconciliation uses the original pinned adapter and the
durable idempotency key and request digest recorded for that invocation. Pure connectors can
recompute their result. A read-only connector receives `afl/connector-dispatch@1` on the private
RPC socket. Recovery sends `afl/connector-reconcile@1` to the same pinned executable. A connector
can return `afl/connector-completed@1` with the original result and observed usage when its
authority can confirm that completion. Both paths require the response to match the identity.

Placed HTTPS inference sends `Idempotency-Key` and `AFL-Invocation-Digest` to the pinned endpoint.
Recovery uses GET on that endpoint with the same headers and credentials. A supporting endpoint
returns HTTP 200 with `afl/inference-completed@1` containing the original identity and raw
response. The original provider codec validates the response and derives usage. Unavailable
lookups, unsupported origins and unconfirmed outcomes leave the invocation pending. The provider's
GET can recover an existing completion while the execution fence still refuses new leases. The
[worker evidence schema](../../../schemas/afl-pool-worker-evidence-v1.json) defines the messages.

On 2026-12-12, the sealed Linux x86_64 `af` executable served a host-admitted worker and
completed a pinned, read-only placed call over a Unix socket. The same executable separately
passed all 500 autoresearch case-seed combinations with faults enabled. The
[Stage 4C validation receipt](STAGE-4C-VALIDATION.md) records the executable identity, signed
worker result verification, and simulation report digest. The final integrated 500-seed release
matrix remains pending.

### Stage 5 — Durable Monitors, Grants, Gateway, Windows Confinement & Offline Bundles (`podcast-episode.afl` + Release Trains)
- **Dependencies:** Stage 4 (for long-lived monitor checkpoints & `EventLog` audit consistency).
- **Concrete Deliverables:**
  - Two-phase `MonitorEpoch` in `afl-ir`/`afl-engine` (mandatory `max_polls` on `mode: on_diff`, quiet-poll `(poll_count, last_poll_digest)` durability, atomic Phase-1 diff commit `(diff_epoch, Phase2Running, ev_payload_ref)`, external `until:` evaluation, NTP slew-aware clocks + `err_remote`).
  - Bounded `grant` ledger `(authority_instance_id, effect_id)` w/ explicit `authority` + verified resource `scope` + `obligation` + `on_exhaust`/`on_drain`/`on_timeout` hooks; two-phase `Initiating(deadline_anchor) -> Suspended(min(deadline_anchor, suspended_at + suspend_timeout))` `execution_mode = "suspend_wait"` RPC handshake w/ `reconcile_active_bound` Phase-2 accounting.
  - Isolated async `crates/af-gateway` HTTP upload & webhook daemon (`H_redelivery`, bounded clock width).
  - Windows `AppContainer`/WFP no-net sandbox + `JobObject` kill + `win_ro_mapping`; warm multiplexed `--rpc-fd`/named-pipe worker pools w/ host-clock `$/cancelRequest` watchdog; complete tagged `python|rust|wasm` `afl-lock/1`, offline `afl-bundle/1` (`af lang pkg export|mirror|import`), remote TUF mirror sync, signed `afl-trust/1` `[payee_directory]`.
  - Domain packs `@af/calendar@1`, `@af/media@1`, `@af/ledger@1`, `@af/podcast@1`, `@af/release@1`, plus non-SHM JSON-RPC reference extension `@ext/issue_sync_ref@1` for 3-OS offline bundle validation. See the [native reference package](scenarios/ext/issue-sync-ref/README.md) for the installed worker and qualification commands.
- **What It Adds:** Multi-week low-cost event/webhook monitoring, non-CLI async approvals/uploads, offline airgapped cross-OS extension bundles, and `cross_os_claim_eligible == true`.
- **Why Unnecessary for RC1:** Short/medium coding issues and PR reviews (hours–2 days) use synchronous `revise` loops and local CLI signing on Linux/macOS.
- **Verifiable Acceptance Criteria:** `af lang test scenarios/podcast-episode.afl.sim.json --faults --seed 1..100` green; 3-OS native CI (Linux gnu/musl, macOS `arm64`, Windows `x86_64`) passes `@ext/issue_sync_ref@1` offline bundle execution + raw-socket denial + `cross_os_claim_eligible == true`.

### Stage 6 — Zero-Copy Arrow ETL (`for_batch`), Pure WASM Streaming & Verified `~_obs` Optimizer (`parquet-etl.afl`)
- **Dependencies:** Stage 5 (warm `--rpc-fd` pools + 3-OS tagged WASM/Python closures).
- **Concrete Deliverables:**
  - `for_batch` lowering & runtime (`1 <= batch_size <= 256` sequential bisection under single slot lease, `min(parallel, ceil(max_items/batch_size)) <= buffer_batches <= 1024`, 256-ary Merkle `ManifestRef<T>`, content-addressed `afl/batch-item@2`, Gate 6 joint pool/SHM/frontier `P_eff` w/ monotonic post-step release + worst-case `batch_waves` & liveness-based `peak_lane_shm_bytes`), plus **Stage-6 SQLite local batch-commit receipt index**, SHM release prior to frontier waits, and joint cursor-shard direct-commit + SHM credit reservation.
  - `af:bytestore/stream@1` & `af:pure-transform/world@1` (forbidding relaxed SIMD, threads, I/O; NaN canonicalization; host-enforced `max_record_batch_bytes <= floor(max_wasm_scratch_bytes / 4)` Arrow stream slicing raising uniform `"PureTransformTrap"` shard quarantine); upfront `(input + output)` `max_batch_shm_bytes` & `limits.max_shm_bytes` credit reservations with Linux `memfd_create` `F_SEAL_*` / macOS & Windows RO `mmap`.
  - `@std/bytestore@1`, `@std/etl_wasm@1`, `@af/warehouse@1`, and live Arrow SHM CI for `@ext/geo_enricher@1`.
  - `crates/afl-ir::optimize` (`dce`, checked `i64` constant folding, `cse_hoist`, pure-only `auto_par`, `fuse_pure_transforms` w/ `per_stage_wasm_scratch_bytes[]`, per-stage cumulative output byte counters, `per_stage_max_row_bytes[]`, intermediate `RecordBatch` slicing parity, uniform `"PureTransformTrap"` canonicalization & canonical output chunking) + independent closed witness verifier emitting `afl/opt-report@1` under normative `~_obs` (enforcing total 1:1 correspondence over reachable decision requests).
- **What It Adds:** High-throughput bounded-memory Arrow ETL and formally equivalence-checked compiler optimizations.
- **Why Unnecessary for RC1:** Repository/coding agents exchange compact git patches and text diffs via `ArtifactRef`s rather than multi-gigabyte columnar record batches.
- **Verifiable Acceptance Criteria:** `af lang test scenarios/parquet-etl.afl.sim.json --faults --seed 1..100` green (`PureTransformTrap` + `OversizedRecordRow` shard quarantine + `expect_input` + `@ext/geo_enricher@1` live Arrow SHM CI + SHM/pool release before `decide` + two-pool/SHM bottleneck `P_eff` Gate 6 test + zero-quarantine 8-pair split wave test + `batch_size=2, 3-window` sequential bisection + `buffer_batches = 16` Merkle frontier compaction failover + paired boundary-sensitive fused vs unfused parity verified); `opt(opt(ir)) == opt(ir)` and `sim(ir) == sim(opt(ir))` proven by independent witness verifier (incl. negative decision-correspondence tests) + negative witness tests across 100 seeds for `--opt=default`.

### Stage 7 — Cluster Etcd `v2` Coordination, Recursive Sub-Runs, Live Migration & GA (`AFL V1.0 GA`)
- **Dependencies:** Stages 4–6.
- **Concrete Deliverables:**
  - Cluster Etcd `v2` slot coordinator (`/af/v2/runs/<id>/slots/<slot_id>` `< 1 KiB`, window-anchored active batch receipts `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` where `last_compacted_cursor` advances **strictly inside the same atomic Etcd `Txn`** that folds and deletes each `<= 64`-key slice so live keys NEVER exceed `buffer_batches`. HTTP Etcd caps the combined count of dispatch reservations and live receipts at 57. Dispatch reserves a durable credit before exposing shards and leaves room for the missing cursor batch when no prefix is compactable. The coordinator can then atomically guard every validated receipt within 128 operations. Preserve compact `sub_receipts[]` in `afl/batch-item@4` capped below 48 KiB by the [language receipt contract](LANGUAGE-SPEC.md), Etcd v3 MVCC compaction & revision headroom budget, root header `<= 192 KiB`, depth-partitioned `0..4` quotas).
  - `@std/control@1.spawn_subrun` (`max_subrun_depth <= 4`, deterministic idempotent `child_run_id = SHA256("afl/subrun@1" || parent_run_id || FrameKey@1)` recorded atomically under parent fence w/ deadline/cancel propagation, reserved return slot capacity on `SubrunSuspended` preventing cross-parent same-depth starvation cycles, atomic per-depth slot/byte/worker fit checks, full loop-multiplicity parent reacquisition + child admission wait in Gate 6, split child active vs suspended wall accounting in `E0701`).
    - The local CLI reopens the child with the same signed trust and repository, acquires a
      store-wide execution lease, and journals the child handoff in SQLite before evaluating it.
      The synchronous local worker serves one tree at a time. Children can use structural steps,
      nested subruns and zero-cost read-only operations pinned by the root and delegated by
      the parent. The root binding includes eligible operations used only by a child when the
      compiled Pin and delegation list are explicit and each edge allows them under signed trust.
      The child result includes its deterministic ID, status, and output digest. Installed status
      reads that ID through the durable handoffs. Resume authenticates the parent chain and drives
      any pending work through the root.
      Each hop checks the original requester identity against the child workflow and repository.
      The immediate parent run ID and frame still determine the child's durable execution ID.
      Each child inherits the depth budget declared at its spawn, including when its own Pin
      omits a depth limit. Recovery retains the child's original admission time and checks it
      against the parent frame's admission window. Durable handoff and wake timestamps exclude
      descendant admission, execution, and slot reacquisition from the suspended parent's
      active allowance. The root reconstructs its active allowance from its signed clock origin
      and the same handoff and wake records. Total wall time continues during suspension.
      Before it records a child result, the reducer checks requester authority and cancellation
      again, including when a cancellation arrived during the child's last frame.
      If the child reducer reports an unresolved adapter outcome or a storage error, it
      propagates that error before settlement so the pending handoff can be replayed.
      Cancellation and deadline cleanup check the Store for durable ambiguous effects, including
      effects without an operation attempt, and for unsettled launch claims. Cleanup retains the
      handoff chain to each unresolved effect, reports its run and effect identity, and settles
      safe branches.
      On a retry with the same local coordinator, the original admission and reconstructed
      active clock must match before the run can reuse its slots. Child expiry releases settled
      descendant slots on that coordinator so the parent can reacquire its reserved return slot.
      On resume with a revoked requester or starter, the CLI verifies the original
      requester binding and applies the same cleanup from the leaves up under the execution lease.
      Settlement records the current trusted time and works after the pinned trust expires.
  - Durable 4-state live migration cutover (`CutoverPending -> Reconciling -> Committed | AbortedUnfenced`) + committed-prefix IR/arg equivalence checker (`verify_migration()`, `af lang restart --pin --from`), paid-key COW index, sync OTLP Span Links, TUI live view.
  - `af lang status` and `af lang watch` report a durable structural denial as cancelled
    before and after the decision frame is checkpointed. An effect-bound denial keeps the run
    active while the workflow follows the selected branch. Both commands give a committed
    terminal result precedence. Watch and OTLP
    use the same read-only subrun projection, requiring the completed host spawn effect,
    deterministic child ID and matching child header. Missing spawn evidence leaves the child absent.
  - Pre-LSP 2-week paired coding-agent `edit_file` + `afl/diagnostics@1` bake-off + full Appendix A CI parser-closure doctest suite.
- **What It Adds:** Multi-node horizontal scaling, bounded recursive workflow composition, and safe hot-upgrading of live multi-week runs.
- **Why Unnecessary for RC1:** Single-host runs finish in hours; re-running from latest PR head avoids live IR migration complexity in RC1.
- **Verifiable Acceptance Criteria:** Dedicated Etcd integration + fault-injection suite testing saturated depth tiers, stale owners, orphaned children, and crashes at every transition of 4-state live cutover (including unsettled external `E_idem`); 500-seed cluster chaos (`af lang test scenarios/*.afl.sim.json --faults --seed 1..500` + dedicated `spawn_subrun`/cutover suites) passes 100%; zero regressions in `afl-*` zero-telemetry or sync core checks.

#### Stage 7D OTLP interoperability check

The offline gate always runs the lifecycle and Store assertions. For the required Stage 7D
qualification, set `AF_TEST_AFL_OTLP_PYTHON` to a provisioned interpreter with
`opentelemetry-proto` and `protobuf` 6.31 or newer installed. Run this from the repository root
and retain the output with the candidate's verification evidence. When set, `AF_WORKSPACE_ROOT`
must point to the checkout whose decoder fixture the test should use.

```sh
(
  set -eu
  export AF_TEST_AFL_OTLP_PYTHON="${AF_TEST_AFL_OTLP_PYTHON:?set the offline Python interpreter}"
  qualification_log=$(mktemp)
  trap 'rm -f "$qualification_log"' EXIT
  test_name=lang::lifecycle::tests::lifecycle_exports_run_span_only_after_terminal_commit_in_another_invocation
  cargo nextest run --workspace --locked --profile ci --no-tests fail \
    --success-output final --no-output-indent \
    -E "binary_id(=af::bin/af) & test(=$test_name)" \
    >"$qualification_log" 2>&1 || { cat "$qualification_log"; exit 1; }
  cat "$qualification_log"
  grep -Fx 'OTLP qualification passed: decoded both CLI exports and rejected invalid timestamps' \
    "$qualification_log"
)
```

Qualification requires the proof line printed after the OpenTelemetry Protobuf decoder processes
the paused and terminal CLI exports, the lifecycle assertions verify resources, span timestamps,
identities and the bound child link, and the decoder rejects timestamps outside the Protobuf
uint64 range. A missing interpreter or package, a decoder failure, or a missing proof line fails
qualification. An offline gate pass alone records only the offline assertions.
