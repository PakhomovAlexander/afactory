# AFactory Self-Improving Dogfooding Architecture: Full SDLC-as-AFL, Fail-Closed Gap-First Protocol & Meta-AFL Self-Optimization

**Document Status:** Architecture & Integration Design Specification (Consolidated Standalone
Specification with staged Astra xhigh review dispositions in §8)
**Target Repository:** `PakhomovAlexander/afactory`
**Historical Audit Baseline:** `origin/main` @ `d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1`
(`v0.16.0-rc.13`; PR #1510 `feat/ux-ax-one-shot-afl` open in CI — treated strictly as unmerged).
Current pinned `v0.16.0` on `main` already ships `afl/ir@5`, `afl/sim-suite@2`, and `afl/store@38`;
forward Waves 0–3 target post-`v0.16.0` conditional releases (`afl/ir@6..9`, `afl/sim-suite@3..4`,
`afl/store@39..42`) bound to verified release bytes and post-release conformance (§1.4).
**Operational Fleet Baseline:** `control-01` autonomous fleet (11 enabled systemd units, 6 bespoke
Python controller groups, 12 active workstreams)
**Authoring Role:** Principal AFactory Systems Architect & Formal Consolidator

---

## 1. Executive Vision & Core Philosophy

### 1.1 The Constitutional Principle: Everything as AFL, Including Evolution

AFactory operates as a **closed-loop, self-improving dogfooding system** governed by one
constitutional invariant:

> **Every consequential controlled operation performed inside AFactory's SDLC—research,
> architecture, ADR/AFLIP governance, issue implementation, multi-model review,
> local/hosted/Remote-Check verification, PR metadata & publication writes, Scenario automation,
> backlog triage, workspace maintenance, principal/credential enrollment, release engineering, fleet
> scheduling, and optimization itself—must enter through an authoritative admission boundary
> (`af-admission`) and execute under admitted, statically verified AFL (`afl 1`) authority, unless
> covered by an inspected, human-signed, executable-bound, single-domain temporary waiver with
> per-job authority reservation, live revocation checking, and active remediation tracking.**

Pure verification leaves (`scripts/verify.sh`, `aflip.py check`, Wave-1 ADR validator, `pr-lines.py`,
`pr-quarantine.py`, and read-only hosted CI inspectors) and read-only/control Task-ID commands (`af
task list|show|status|explain|output|logs|cancel` plus local Snapshot inspection/acceptance) inspect
or halt local state with zero remote-mutation authority. Every state-changing action requires
admitted AFL parent authority, a single-use hosted-dispatch attestation paired with a just-in-time
fenced write grant (`afl/hosted-dispatch@1` + `afl/hosted-write-grant@1`), or a live per-job
`WaiverInvocationLease` (§2.1, §3.3, §6.2). Positive capability gaps act as **first-class
architectural signals** driving a four-stage loop:

Hosted validation selection, fan-out and aggregation are AFL tasks (§6.2), including for exempt
contributions. After `E`, rollback may restore release bytes while keeping the destination in
recovery-only mode until equivalent positive admission enforcement passes R5 (§3.5.3).

1. **Detect & Classify Deterministically (§3.1):** Require positive capability-gap evidence
   (`EX_AFL_GAP = 42`) against `.af/coverage-catalog.toml`, separating confirmed product gaps from
   user errors, unknown origins (`$0` triage hold), retired commands, budget exhaustion, policy
   refusals, transient outages, and gap-infrastructure faults (`EX_GAP_INFRA_UNAVAILABLE = 43`).
   Persist an 8-class `ActiveEntityManifest@1`, 4-record `afl/blocked-intent@1` (`existing_afl |
   pre_afl_task`), and redacted `afl/gap-report@1` into cross-release `af/lineage-ledger@1` (§1.4)
   and `af backlog record`.
2. **Flag Owner Explicitly with Concrete Workaround or 24h Triage (§3.2):** Deliver
   escalation-tracked notifications with diagnostics, reproduction, default Fix-Before-Run plan, and
   a digest-bound temporary workaround—or run `workflows/triage_gap_workaround.afl` (24h SLA, 48h
   escalation hold) reaching `supplied` or owner-signed `afl/no-safe-workaround@1`.
3. **Fix-Before-Run by Default with Exclusive Transactional Settlement (§3.2–§3.5):** Unless an
   owner-signed `afl/workaround-waiver@1` (§3.3) is reserved per-job in `af/authority-ledger@1`,
   `af-gap-remediator.service` (W1; `gap_outbox_monitor.afl` in W2+) acquires applicable governance
   acceptance (`aflip_design_and_challenge.afl` first when required) and runs dependency-ordered
   remediation (`fix_afl_gap_seed.afl` + `af-genesis-seed-runner` -> `fix_afl_gap.afl` ->
   `fix_afl_gap_publish.afl`) on LKG `Bundle(vN)`. Four orthogonal fenced intent records coordinate
   atomic repinning (`af/project-selection@1`), live revocation/authority revalidation, and native
   replay or five-phase fence-first reconciliation over shared `BusinessMutationReservation@1`
   claims. Remaining obligations transfer only with fresh repaired AFL admission or newly
   consumed bounded waiver authority (§3.2.3).
4. **Optimize Everything via Pre-Qualified, Non-Self-Evaluating Meta-AFL (§5):**
   Project-pin-dispatched Meta-AFL workflows (`optimize_afl.afl`, `opt_publish_pr.afl`,
   `opt_shadow_canary_promote.afl`, `monitor gap_mining_to_aflip`) optimize eligible workflow/config
   closures under pre-qualified immutable `ConfirmedOptPlanCap` (refusing under-covered heavy runs
   before confirmation), strict 4-valued $G_{\text{base}} \cup G_{\text{cand}}$ 3-ring precedence,
   pre-search `PartitionCommitment@1` + single-use `HoldoutDisclosureCap` on global
   `af/holdout-ledger@1`, Ring-0 `MandatoryEvaluationUniverse@1` + 4x4 Pareto matrix, uncommitted
   Task-ID Snapshot delivery (`self-optimizer.md`) followed by separately approved commit
   preparation, immutable `CertifiedRolloutCap` across shadow/canary/promotion, reversible-only
   default canary ceilings, and pre-traffic durable `AutoRollbackCapability` watchdog supervision.

### 1.2 Four Non-Negotiable Architectural Axioms

1. **100% Synchronous Core (`crates/af`, `crates/afl-*`, `crates/af-connector`, `crates/af-redact`,
   `crates/af-contracts`):** All 30 non-gateway crates remain strictly synchronous (`0`
   `tokio`/`axum`/`hyper`/`tonic` edges). Isolated async `crates/af-gateway` holds zero signing keys
   and writes only `af/callback@2` SQLite (plus proxies stateless JIT hosted-write RPCs to
   `crates/af`); synchronous `crates/af` is the **sole callback consumer** and **sole dedicated
   Stage-7A Etcd `v2` writer** (§4.4).
2. **Strict `af-telemetry` Boundary (`ADR-2026-12-04`):** Pre-AFL crates retain checked
   `af-telemetry` edges (`DESIGN.md` §2), while all `crates/afl-*` crates and `crates/af-connector`
   maintain **zero** `af-telemetry` dependencies. `crates/af` is the sole telemetry/archive bridge;
   `crates/af-redact` owns zero-dependency scrubbing; `TaskOutput` observations never enter
   `evaluate_pareto@1` (`VerifiedOp` `@af/bench@1` only).
3. **Fail-Closed Versioned Persistence & Cross-Release `@1` Ledgers (`ADR-0045`, `ADR-0145`):**
   Every changed persisted, signed, or closed simulator shape allocates a fresh `@N` version frozen
   atomically with its parser, verifier, simulator, schemas, and parity tests in one release (§1.4).
   Per-release reducer stores (historically `afl/store@20` on `v0.16.0-rc.13`; currently `afl/store@38`
   on pinned `v0.16.0`, with prospective Waves 0–3 allocating fresh `@39..42`) never cross releases;
   cross-release `@1` ledgers (`authority`, `revocation-floor`, `lineage`, `holdout`, `activation`,
   `opt-capture-index`, `opt-archive`) are schema-immutable and transferred completely with SHA-256
   digest verification across backend transitions (§3.5, §6.4).
4. **Non-Self-Evaluating Safety, Live Revocation & 8-Link Protected-Base Provenance
   (`self-optimizer.md`, `AGENTS.md`):** Remediation and optimization never evaluate themselves
   under proposed changes or mutate Ring-0 verifiers/trust roots. Protected contributions use the
   protected-base Genesis profile until the Wave-1 enforcement commit, then the unbroken 8-link
   provenance and governance chain intersected with the live revocation floor (§3.5.1, §6.2).

### 1.3 System-Level Architecture Overview

```text
+===================================================================================+
|                            OWNER & GOVERNANCE PLANE                               |
|  Human Owners (afl-trust/2) | Interactive Decisions (afl/signed-decision@4)       |
|  Live Revocation Floor (af/revocation-floor@1) | G0 Ratified AFLIP + ADR Registry |
|  Read-Only CI Inspectors (GHA-01..05, 07..09, 11, 14; ADR-0268/0270 compliant)    |
+========================================+==========================================+
                                         | signed decisions, waivers, bundle pins
                                         v
+===================================================================================+
|                AUTHORITATIVE ADMISSION & META-AFL CONTROL PLANE                   |
|  af-admission (CLI / systemd / JIT afl/hosted-write-grant@1 / Tier-0 leaves)      |
|  G0 (0.16.0): AFLIP charter + fix_afl_gap_seed + af-genesis-{seed,waiver,adm}     |
|  W0 (post-0.16.0): @af/workspace@1 + closed schema + authority-ledger + rev-floor |
|  W1 (post-0.16.0): fix_afl_gap + aflip_design + hygiene + af-gap-remediator       |
|  W2 (post-0.16.0): fix_afl_gap_publish + release_train + scenario_triage + Etcd   |
|  W3 (post-0.16.0): optimize_afl + opt_publish_pr + opt_shadow_canary + gap_mining |
+========================================+==========================================+
                                         |
                                         v
+===================================================================================+
|               AFL V1 SYNC ENGINE & SANDBOXED CONNECTOR DATA PLANE                 |
|  afl-lang -> afl-ir (Gates 1-7, afl/ir@6..9) -> afl-engine (afl/store@39..42)     |
|  afl-sim (afl/sim-suite@3..4; @2 shipped in 0.16.0) | crates/af (sole host)       |
|  af-connector (CLONE_NEWNET, BusinessMutationReservation@1, CanaryEffectCeiling)  |
|  Cross-Release @1 Ledgers: authority | revocation | lineage | holdout | activation|
|  af-gateway (async webhook/Telegram/JIT proxy, 0 keys) -> af-contracts (SQLite)   |
+===================================================================================+
```

### 1.4 Canonical Per-Release Persisted-Shape & Cross-Release Ledger Matrix (`ADR-0145` Single Source of Truth)

`af/genesis-admission@1` and `af/genesis-evidence@1` are closed G0 helper contracts rooted in
`afl-trust/1` and `afl/signed-decision@3` (§3.5.1). The helpers own their WAL and export signed
interchange receipts. Wave 1 imports those receipts through its ledger writers and never opens
the Genesis WAL or an earlier reducer store.
The separately signed `af/genesis-cutover@1` transaction has its own controller WAL and remains
usable under the closed handover barrier. Freeze its writer and verifier in protected `P` before
reserving the transaction. Wave 1 verifies its signed settlement receipt through the interchange
interface (§§3.5.1, 6.4).

**Live revocation authority (W0 onward):** The protected authority endpoint is the sole writer of
`af/revocation-floor@1`. Its signed canonical body binds the authority domain, increasing revision,
predecessor digest, trust-serial minimum, cumulative revoked key IDs and cumulative revoked
`(principal, epoch)` pairs. The writer CAS advances the revision with the new immutable body
and records publication of that exact body as a durable obligation in the same commit. The
protected Git ref mirrors it by CAS and can advance only along the signed chain. On lag or
restart, reconcile the mirror forward from the authority head. Revocation takes effect at the
authority commit. Readers requiring the Git proof refuse while the mirror differs from the head.
Each verifier obtains a nonce-bound, signed linearizable head response (domain, revision, body
digest and bounded observation time) from the protected endpoint and verifies the body and any
required mirror against it. Refuse unavailable, stale, regressing or inconsistent head evidence.
The freshness window bounds the head response and gives no grace period to a predecessor.

Resolve each relied-on key to its authenticated principal and epoch in the enrolled directory
for that credential. Require both to be unrevoked in addition to the captured trust and policy
checks. Apply this to every consequential sink and to the authority-bearing evidence it consumes,
including admission, decisions, waiver and recovery use, hosted writes, protected publication,
merge and selector changes. Serialize effect admission with floor updates in the authority domain
and record the checked revision. Rechecking the floor never changes captured plans or trust.

Freeze the W1 selector, authority and lineage contracts with the promotion and recovery records
in §§3.5.1–3.5.3. Freeze the archive interchange and source writers as specified in §5.1.
Non-recursive self-describing digests exclude only their own digest/signature slot before RFC 8785
JCS hashing (§3.3 tagging): `gap_digest = SHA256("af:gap:v1\0" || JCS(tagged(gap \
{"gap_digest"})))`, `bundle_digest = SHA256("af:bundle:v1\0" || JCS(tagged(bundle \
{"bundle_digest"})))`, `plan_digest = SHA256("af:opt-plan:v1\0" || JCS(tagged(plan \
{"plan_digest"})))`, and `waiver_digest = signing_preimage_sha256` (excluding top-level
`owner_signature`).

*Rebase note (`ADR-0145` vs. pinned `v0.16.0`):* The historical empirical audit in §2.3 and
[EMPIRICAL-GAPS-RC13.md](EMPIRICAL-GAPS-RC13.md) was executed on `v0.16.0-rc.13` (`afl/ir@4`,
`afl/sim-suite@1`, `afl/store@20`). Because the current pinned `v0.16.0` checkout on `main` already
ships `afl/ir@5`, `afl/sim-suite@2` (accepted in `AFLIP-2026-12-23-explicit-filesystem-dataflow`),
and `afl/store@38`, every prospective Wave 0–3 shape allocation below uses fresh unused `@N`
identities (`afl/ir@6..9`, `afl/sim-suite@3..4`, `afl/store@39..42`) so forward deliveries never
collide with shipped `v0.16.0` persistence shapes.

| Contract / Ledger Family | Shipped Baseline (`v0.16.0`, post-`rc.13`) | Target Wave & Conditional Release | Storage Scope & `ADR-0145` Frozen Shape Contract |
| :--- | :--- | :--- | :--- |
| `afl/ir@5` (`@4` in `rc.13`), `afl/policy@9`, `afl-trust/1`, `afl-lock/1`, `afl-env/1`, `afl/decision@3`, `afl/signed-decision@3`, `afl/status@1`, `afl/event@1`, `afl/sim-suite@2` (`@1` in `rc.13`), `afl/store@38` (`@20` in `rc.13`), `af/cluster-profile@2`, `afl-ext/1`, `afl-ext/rpc@1`, `afl-harness@1`, `aflip-registry/1`, `af.pipeline/6`, `FindingSet@1` | Shipped `v0.16.0` baseline (historical audit conducted on `v0.16.0-rc.13`) | Frozen baseline (`v0.16.0` + Genesis G0) | Immutable baseline. `afl/event@1`, `af/cluster-profile@2`, `afl-ext/1`, `afl-ext/rpc@1`, `afl-harness@1`, `aflip-registry/1` stay schema-unchanged in Waves 0–4. G0 ratifies `AFLIP-2026-12-09-aflip-process` on `main` using `afl/signed-decision@3` + `ADR-0142` authority and ships `af/genesis-schema-validator@1` + `af/genesis-admission-wal@1`. |
| `@af/workspace@1`, closed `schema`, schema lockfile, session grants, authority & live revocation ledgers | Unmerged PR #1510 + G0 | **Wave 0 (`v0.16.1-rc.1` / post-`v0.16.0` conditional)** | **Per-release:** `afl/ir@6`, `afl-lock/2`, `afl-env/2`, `afl/store@39`.<br>**Cross-release `@1`:** `af/authority-ledger@1` (`GrantConsumption`, per-job `WaiverConsumption` & cost/effect reservations, `ChildBudgetGrant`, `AuthChallengeNonce`, `TrustFloor`) + **`af/revocation-floor@1`** (monotonic signed `min_rollback_trust_serial`, `revoked_key_ids`, `revoked_principal_epochs`, published to `refs/af-authority/revocation-floor` & authority endpoint). |
| Gap Protocol, Signed Trust v2 (incl. Standing Autonomy Grants), Prospective/Interactive Decisions v4, Report v2, Sim v3, Worktree/Proposal/Hygiene Caps, `@af/{review,aflip,gap,git,scenario,maintenance,task}@1`, Bundle Selector & Lineage Ledger | Proposed (Wave 1) | **Wave 1 (next conditional release)** | **Per-release:** `afl-trust/2` (`af:trust:v2\0` signature, all packages declared, Standing Autonomy Grants, `sole_owner_interactive_self_approval`, `holdout_authority_endpoint`), `afl/decision@4` & `afl/signed-decision@4` (`RequesterChain@1`, prospective `sole_owner_interactive_fallback`, `auth_challenge_id`, `interaction_mode`), `StandingGrantAuth@1`, `afl-run-report@2` (`AuthorizationProof` + issue/non-issue origin), `afl/ir@7` (`workspace_cap`/`AttemptWorktreeCap`, `Receipt<Decide>`, `StandingGrantAuth@1`, `decide` `on_timeout` + `sole_owner_interactive_fallback`, `AcceptedProposalCap`), `afl/policy@10`, `afl/store@40`, `afl/status@2`, `afl-env/3`, **`afl/sim-suite@3`** (`capability_fixtures`, binary `artifact_fixtures`, RFC 8032 test keyring), `af/callback@2`, `afl/coverage-catalog@1`.<br>**Cross-release `@1`:** `af/project-selection@1`, `af/release-bundle@1`, `afl/hosted-dispatch@1`, **`afl/hosted-write-grant@1`**, `afl/recovery-attestation@1`, `afl/workaround-waiver@1`, `afl/auth-challenge@1`, `RollbackTransaction@1`, `HygieneSweepJournal@1`, and **`af/lineage-ledger@1`** (8-class `ActiveEntityManifest@1`, **`CapturedDispatchBinding@1`**, 4-record `afl/blocked-intent@1`, **`PublicationSubject@1`**, **`BusinessMutationReservation@1`**, `afl/gap-report@1`, `afl/no-safe-workaround@1`, `afl/reconciled-effect-ledger@1`, `afl/successor-plan@1`, `LineageHandoff@1`, `PreDispatchEffectRecord@1`, `UnsettledEntityFence@1`). |
| Dedicated Fleet Stage-7A Etcd `v2` Extensions, `@af/pool@1`, Two-Phase `monitor(poll(cursor)/epoch)`, Atomic Claimed Subruns, `@af/{github@2,release@1,enroll@1}`, Native Gate-Branch `@af/scenario@1`, `@ext/homelab_broker@1` | Shipped Stage-7A base -> Fleet extension | **Wave 2 (next conditional release)** | **Per-release:** `afl/ir@8` (`run_subworkflow_sync@1`, `dispatch_claimed_child_cas@1`, `monitor` `poll(cursor)`/`epoch(delta)`/`schedule`, `sublimit_scope`), `afl/store@41`.<br>**Cross-release `@1`:** `ClusterClaimQueue@1` & `CutoverBarrier@1` in `af/lineage-ledger@1` mirrored bidirectionally with dedicated Etcd `v2`. |
| Meta-AFL (`light` + M4 `heavy`), Top-Level `memory`, `for_batch`, `exit_revise`, Sim v4, Pre-Search Partition & Universe Proofs, Global Holdout Vault, Snapshot->Commit Lineage, Certified Rollout & Watchdog | Shipped M1–M3 `af self optimize` -> Meta-AFL | **Wave 3 (next conditional release)** | **Per-release:** `afl/ir@9` (top-level `memory`, `for_batch` pure WASM, `exit_revise`), `afl/policy@11`, `afl/store@42`, `afl/status@3`, **`afl/sim-suite@4`** (Arrow IPC binary stream validation + opt capabilities), `af/opt-plan-preview@1`, `af/opt-confirmed-plan@1`, `af/opt-strategy@1`, `af/opt-observation@1`, `af/opt-policy@1`, `af/opt-experiment-spec@1`, `af/opt-result@1`, `PartitionCommitment@1`, `MandatoryEvaluationUniverse@1`, `SnapshotDeliveryReceipt@1`, `CertifiedRolloutCap`, `IrreversibleCanaryRecoveryContract@1`.<br>**Cross-release `@1`:** `af/holdout-ledger@1` (global `PartitionCommitment@1` + `DisclosureBatchHeader` + `UNIQUE(case_digest)`), `af/activation-ledger@1` (fence, pre-traffic `AutoRollbackCapability`, 15m heartbeat), `af/opt-capture-index@1`, `af/opt-archive@1`. |

---

## 2. Full SDLC-as-AFL Taxonomy & Current Coverage Audit

### 2.1 Authoritative Admission Boundary (`af-admission`), Read-Only Inspection vs. Mutation & Coverage Audit

1. **Zero Unwaived Consequential Non-AFL Execution (`af-admission`):**
   - **Exact CLI Surface Reconciliation (W1 onward):** Resolve requested semantics, exact subject,
     required receipts and available admitted equivalents before classifying an invocation under
     §3.1. This applies to `af task run|impl|verify|retry|open-pr|merge`, `af lang open-pr|merge`,
     `af review`, mutating `af scenario` / `af ant`, and pre-W3 `af self optimize`. Native dispatch
     requires a single-use parent AFL connector token or live per-job `WaiverInvocationLease`.
     `af task list`, `af backlog show|list`, local Snapshot inspection and binary-management
     inspection remain directly available. Task-ID inspection, acceptance and control resolve
     the captured binding (§3.5.2). `af self update` manages installed binaries. Project trust and
     selector mutations follow §3.5.3. New `af lang start|preflight` requests resolve `--repo` via
     `af/project-selection@1` and fail closed on unverified pins (`E_UNSUPPORTED_WORKFLOW_PIN`).
     In W3, `af self optimize` becomes a project-pin-dispatched `af-admission` launcher minting
     `ConfirmedOptPlanCap` (§5.1).
   - **Closed Tier-0 Local Leaves (`@std/exec@1/run_verified_leaf@1`):** Restricted by
     `afl/policy@10.allowed_leaf_commands` to pure local verifiers (`scripts/verify.sh`,
     `scripts/adr.py`, `docs/aflip/aflip.py`, `scripts/pr-lines.py`, `scripts/pr-quarantine.py`,
     `cargo`) from frozen `base_sha` closures with `egress = []` and a hard ban on `af lang`, `af
     task`, `make worktree-sweep`, `make target-sweep`, `gh`, `ssh`, `curl`, or `systemctl`
     (`E_UNAPPROVED_LEAF_EXEC`).
   - **Read-Only Hosted Inspectors (`tier0_verifier`) vs. JIT-Fenced Hosted Mutations
     (`afl_parented`):**
     - All `tier0_verifier` GHA workflows (`GHA-01..05, 07..09, 11, 14, 19`) run with
       **read-only** `GITHUB_TOKEN` scopes (`contents: read, pull-requests: read, checks: read`)
       and **zero remote writes**. Wave 1 amends `ADR-0270` while preserving `ADR-0268` (§6.2):
       `GHA-04 (pr-report.yml)` **never mutates PR descriptions**; as a mandatory prerequisite
       **before** `pr-report.yml` drops `pull-requests: write` at enforcement commit `E`, Wave 1
       qualifies `af-legacy-broker` (`GAP-W1-PUB-01` `open_pr_with_report` and `repair_pr_metadata`)
       to render and refresh `<!-- af-pr-lines:v1 -->` and—**if and only if** the diff adds
       quarantined tests (`ADR-0268`)—`<!-- af-pr-quarantine:v1 -->` under
       `BusinessMutationReservation@1`, and Wave 2 hands that exact contract over to
       `@af/github@2/{open_pr_with_report@2, repair_pr_metadata@2}` while `pr-report.yml` purely
       inspects. `GHA-11 (performance-activation.yml)` is narrowed to a read-only qualification
       check; manual activation runs via `workflows/perf_activation.afl`.
     - `tier0_verifier` classifies bounded hosted leaves. The catalog separately tracks the
       validation orchestration task, its admitted AFL workflow and any temporary gap or waiver
       (§6.2). Contribution exemptions leave validation admission in force. `make gap-audit`
       checks event routes and rejects standalone YAML orchestration claimed as AFL coverage.
     - Effectful GHA workflows (`GHA-06 release.yml`, `GHA-10 performance-telemetry.yml`, `GHA-12
       performance-images.yml`, `GHA-13 performance-release.yml`, `GHA-15 attest-release.yml`,
       `GHA-16 cache-gc.yml`, `GHA-17 cargo-mirror-warm.yml`, `GHA-18 gate-verdict.yml`, `GHA-20
       reconcile-checks.yml`, `GHA-21 reconcile-release.yml`) verify **`afl/hosted-dispatch@1`** in
       the gate job, request one
       short-lived `afl/hosted-write-grant@1` per slot and submit it to the protected write broker.
       Only the broker holds mutation authority. It rechecks live authority and atomically redeems
       the grant at privileged submission (§6.2).
   - **`ADR-0140` Remote Check & `ADR-0274` Scenario Lifecycle:** Plan the declared check and
     obtain the operator's exact-subject approval. Reserve and push the authorized two-ref gate
     pair (`refs/heads/af-gate/<task-id>/{base,head}` per `ADR-0140`), open its draft gate PR
     between those two refs, inspect the declared PR-triggered check, then close the PR and delete
     both gate refs at their expected OIDs (§4.3). Only verified evidence from this sequence
     contributes to final verification. Wave 2 uses `@af/scenario@1` and `@af/github@2`;
     `GAP-W1-SCEN-01` brokers the same bounded sequence in Wave 1. Scenario publication retains its
     own authority and reservation.
   - **Exemptions & Pipeline Wrapper Ban:** Constitutional exemptions cover only Dependabot PRs
     (CI/deny/quarantine gated; zero auto-merge) and `release/` PRs carrying verified
     `release_train.afl` (or W1 waived release) provenance. `afl-ir` Gate 4 rejects
     `@af/task@1/run_pipeline@1` in any `status = "active"` workflow
     (`E_LEGACY_PIPELINE_WRAPPER_FORBIDDEN`).
2. **Independent Ingress & Permission Reconciliation (`make gap-audit`):** Dynamically enumerates
   (a) all `crates/af` clap subcommands (including `af lang open-pr|merge` and every `af task`
   subcommand), (b) active `.af/` authority/workflow definitions (noting that legacy root
   `.af/task-catalog.toml` and `.af/task-packages/*.toml` were retired on `main` via PR #1585),
   (c) **every** `.github/workflows/*.{yml,yaml}` file
   present on disk (all 21 current Tenant #1 workflows—14 historical `rc.13` workflows plus 7 added
   on `main`—and failing closed whenever any new workflow file appears without a catalog entry),
   including YAML `permissions:`, write sinks, and JIT grant checks, (d) `Makefile` targets &
   executable `scripts/*`, (e) `ADR-0140` Remote Check / `ADR-0274` Scenario / broker routes, and
   (f) all 11 `control-01` systemd units & 6 Python controller groups in `.af/fleet-inventory.toml`,
   failing closed (`E_UNCATALOGUED_INGRESS` / `E_EXCESS_SURFACE_AUTHORITY`) on any uncatalogued or
   over-privileged surface.
3. **Five-Clause `active` Contract (`afl/coverage-catalog@1`):** Requires (1) pinned `.afl`
   (`afl-lock/2`) passing Gates 1–7, (2) finite `limits` & `PolicyLiteral` bounds with reserved
   settlement headroom, (3) zero unapproved `exec`/`run_pipeline@1` wrappers and 100% declared pack
   operations, (4) signed receipt matching `af/release-bundle@1.status_schema_version` + `af lang
   run-report`, and (5) passing `afl-sim` + `binary_id(af::it)` suites.
   This classification starts at Wave-1 enforcement (§3.5.1). Wave-0 demonstrations use the
   Genesis profile and pinned `afl/status@1` evidence. After activation, each demonstrated task
   must satisfy all five clauses before gaining `active` status.

```toml
schema = "afl/coverage-catalog@1"
[[entries]]
task_kind = "workspace_hygiene"
ingress_surfaces = ["cli:af-lang", "make:worktree-sweep", "make:target-sweep"]
workflow = "workflows/workspace_hygiene.afl"
required_packs = ["@af/maintenance@1", "@std/notify@1"]
acceptance_receipt = "signed-afl-run-report+hygiene-sweep-receipt"
min_af_version = "0.16.2-wave1"
consumption_domain = "host:control-01"
conformance_fixture = "tests/afl_sim/workspace_hygiene.afl.sim.json"
owner = "owner:pakhomov"
status = "active" # active | waived | blocked_on_gap | tier0_verifier | afl_parented | layer_neg1_supervisor | constitutional_exempt
active_gap_id = ""
```

### 2.2 Complete SDLC (SDLC-1..8) & Hosted Workflow (GHA-01..21) Migration Inventory

*(Distinguishes the 14 workflows present in the historical `v0.16.0-rc.13` baseline [`GHA-01..14`]
from the 7 additional workflows currently present on `main` [`GHA-15..21`]; `make gap-audit`
dynamically enumerates every `.github/workflows/*.{yml,yaml}` file so new files fail closed until
classified.)*

| Surface | Baseline (`rc.13`) | Target AFL / Audited Role | Wave-1 Status & Final Wave | Authority / Evidence | Rollback Point |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **SDLC-1: Research & Design** | Manual + unmerged PR #1510 | `readonly-codebase-plan.afl` (`@af/workspace@1`, `schema`) | Genesis demonstration **W0**; `active` after W1 qualification | Genesis evidence, then signed bundle-bound AFL report + status | Mounted Git archive (`WVR-*`) |
| **SDLC-2: ADR & AFLIP Governance** | `adr.py`, `aflip.py`, manual review | Charter ratified **G0**; `aflip_design_and_challenge.afl` (`@af/aflip@1`) | `active` **W1** | `AcceptedProposalCap` + Link-8 | Waived dual-review + `aflip.py` |
| **SDLC-3: Issue Dev, Remote Check & PR** | Native `af task` (`af.pipeline/6`), `af lang open-pr\|merge`, `ADR-0140` | W1: `af-dev-issue.afl` (worktree); W2: + native gate-PR Remote Check, `af-dev-issue-publish.afl`, `pr_metadata_repair.afl` | Worktree `active` W1 (`GAP-W1-PUB-01`/`SCEN-01` `waived`); full **W2** | 8-link `<!-- afl-run-report@2 ... -->` (§6.2) | Waived Route 2 (§6.2) |
| **SDLC-4: Multi-Model Review** | Native `af review` (`FindingSet@1`) | `review-pipeline.afl` (`@af/review@1`; W2 subruns) | `active` **W1** / **W2** | Signed AFL report + bridge | Waived `af review` |
| **SDLC-5: Backlog & Gap Capture** | Passive `af backlog record` | `@af/gap@1` + `fix_afl_gap_seed` -> `aflip_design` -> `fix_afl_gap` + `af-gap-remediator` | Seed G0; `active` **W1** | `af/lineage-ledger@1` (4-record) | LKG `Bundle(vN)` |
| **SDLC-6: Self-Optimization** | Shipped M1–M3 `af self optimize` (Snapshot delivery) | `optimize_afl` (Snapshot) + `opt_publish_pr` (commit+PR) + `opt_shadow_canary_promote` + `gap_mining_to_aflip` | `blocked_on_gap`/`waived` W1–2; `active` **W3** | `ConfirmedOptPlanCap` + `CertifiedRolloutCap` | Pin `Bundle(W2)` |
| **SDLC-7: Scenario, Ant & Remote Check** | `af scenario` / `af ant` (`ADR-0274`, `ADR-0140`, `ADR-2026-12-01`) | `@af/scenario@1` + `@af/github@2` branch and gate-PR lifecycle in `scenario_triage.afl` & dev workflows | `waived` W1 (`GAP-W1-SCEN-01` via broker); `active` **W2** | Operator receipt, per-write reservations, signed check and cleanup evidence | Signed `/af/v2/hold/global` and orphan reconciliation |
| **SDLC-8: Workspace Maintenance** | `make worktree-sweep` / `target-sweep` | `workflows/workspace_hygiene.afl` (`@af/maintenance@1` `plan_hygiene_sweep@1` + `execute_hygiene_plan@1`) | `active` **W1** | `HygieneSweepReceipt@1` | Waived sweep (`WVR-*`) |
| **GHA-01..03: `ci`, `validate`, `deny`** | Hosted CI / matrix / crate-ban checks | `hosted_validation.afl` selects and dispatches read-only verifier leaves (§6.2) | `GAP-HOSTED-VALIDATION` in **W1**; AFL orchestration **W2** | Exact selection and authenticated check receipts | Pin qualified AFL closure or block |
| **GHA-04: `pr-report.yml`** | `ADR-0142` + `ADR-0268` + `ADR-0270` write | Read-only inspector for 8-link Routes 1–3, quarantine, live floor, opt cert and hosted validation (§6.2) | Read-only in **W1**; verifier leaf in `hosted_validation.afl` in **W2** | Subject-bound provenance and validation verdict | Block merge on inspection failure |
| **GHA-05: `afl-native-reference.yml`** | Reference AFL E2E checks | `hosted_validation.afl` orchestrates the reference suite with pinned AFL runs and verifier leaves | Genesis demonstrations **W0**; standalone gap in **W1**; AFL orchestration **W2** | Conformance reports bound to validation run | Pin qualified AFL closure or block |
| **GHA-06: `release.yml`** | Release build & signing (`ADR-0045`) | `afl_parented` (`afl/hosted-dispatch@1` + JIT `afl/hosted-write-grant@1`; G0/W1 pre-activation `af-waiver-verify issue-dispatch`; W2 `release_train.afl`) | `waived` W1 (`GAP-W1-REL-01`); `afl_parented` **W2** | `afl/hosted-write-grant@1` + bundle | `rollback-bundle` |
| **GHA-07..08: `release-*-proof.yml`** | Namespace & SHA tag proofs (`ADR-2026-11-25`) | `hosted_validation.afl` orchestrates proof leaves for `release_train.afl` and `verify_release_proof@1` | Standalone gap until AFL orchestration in **W2** | Proofs bound to exact version, SHA and binary | Block promotion |
| **GHA-09, 11, 14: `performance`, `activation`, `fixture-benchmark`** | Perf runs, activation, workspace fixtures | `hosted_validation.afl` orchestrates read-only measurement and qualification leaves; manual activation via `perf_activation.afl` | Standalone orchestration gap through **W2**; AFL orchestration in **W3** | Subject-bound benchmark and qualification receipts | Pin qualified AFL closure or block |
| **GHA-10, 12, 13: `perf-telemetry`, `perf-images`, `perf-release`** | Perf shard export, image build, release perf | `afl_parented` (`perf_telemetry_export.afl`, `perf_image_refresh.afl`, `release_train.afl` with JIT `afl/hosted-write-grant@1`) | `13` **W2**; `10, 12` **W3** | Verified JIT `afl/hosted-write-grant@1` | Disable ingest / pin image |
| **GHA-15: `attest-release.yml`** | Release provenance/SLSA attestation (`attestations: write`, `id-token: write`) | `afl_parented` (`release_train.afl` with JIT `afl/hosted-write-grant@1` for attestation publication; read-only verification jobs) | `waived` W1 (`GAP-W1-REL-01`); `afl_parented` **W2** | Verified JIT `afl/hosted-write-grant@1` + attestation digest | Block release promotion |
| **GHA-16..17: `cache-gc.yml`, `cargo-mirror-warm.yml`** | Hosted Actions cache eviction & mirror warm (`actions: write`) | `afl_parented` (`workspace_hygiene.afl` with JIT `afl/hosted-write-grant@1` scoped to cache/mirror slots) | `waived` W1 (`GAP-W1-HYG-01`); `afl_parented` **W2** | Verified JIT `afl/hosted-write-grant@1` + sweep/warm receipt | Disable scheduled cache write |
| **GHA-18: `gate-verdict.yml`** | Aggregate PR gate check-run publisher (`checks: write`) | `afl_parented` under `hosted_validation.afl` (read-only evaluation jobs + broker-redeemed check-run publication via JIT `afl/hosted-write-grant@1`) | `GAP-HOSTED-VALIDATION` in **W1**; `afl_parented` **W2** | Subject-bound validation verdict + JIT check-write receipt | Block merge on verdict failure |
| **GHA-19: `pin-gate.yml`** | Read-only pin classification (`contents: read`) | `tier0_verifier` leaf orchestrated by `hosted_validation.afl` | `GAP-HOSTED-VALIDATION` in **W1**; AFL orchestration **W2** | Authenticated check receipts bound to exact base/head | Pin qualified AFL closure or block |
| **GHA-20: `reconcile-checks.yml`** | Check-run & attempt-ledger reconciler (`GITHUB_TOKEN` `contents: read`, mutates `ci / gate-verdict` check runs via dedicated GitHub App token `AF_RECONCILER_TOKEN`) | `afl_parented` under `hosted_validation.afl` (read-only preflight/inspection + broker-redeemed check-run reconciliation via JIT `afl/hosted-write-grant@1`) | `GAP-HOSTED-VALIDATION` in **W1**; `afl_parented` **W2** | Subject-bound reconciliation verdict + JIT check-write receipt | Block merge on reconciliation failure |
| **GHA-21: `reconcile-release.yml`** | Release state ref CAS (`contents: write` on `refs/af-release/state` via GraphQL `updateRefs beforeOid`) | `afl_parented` (`release_train.afl` + broker-redeemed JIT `afl/hosted-write-grant@1` binding expected `beforeOid` and release state digest) | `waived` W1 (`GAP-W1-REL-01`); `afl_parented` **W2** | Verified JIT `afl/hosted-write-grant@1` + CAS state receipt | Refuse state-ref advance |

### 2.3 Empirical Audit of the 7 Genesis Blocking Gaps on `v0.16.0-rc.13` (Subset of the 12-Gap Register)

This table specifies the **7 Genesis bootstrap gaps (`GAP-RC13-01`–`07`)** requiring executable
baseline workarounds on **frozen `v0.16.0-rc.13`**. The complete **12-gap empirical register**
(11 runtime-observed failures plus 1 source-confirmed pre-execution diagnosis, `GAP-RC13-08`) is
maintained in [EMPIRICAL-GAPS-RC13.md](EMPIRICAL-GAPS-RC13.md), where the remaining 5 gaps map to
their respective closure waves and conformance gates:
- **Wave 0 (`GAP-RC13-09`, `GAP-RC13-12`):** Typed provider diagnostic codes
  (`E_TOKEN_CEILING_EXCEEDED`, `E_REDACT_AUTH_MATERIAL`, `E_PROMPT_TOO_LARGE`) persisted in
  `runs.sqlite` and first-class `af lang artifact export` CLI with digest/media-type verification.
- **Wave 1 (`GAP-RC13-08`, `GAP-RC13-10`, `GAP-RC13-11`):** Static mount-name & `AUTH_MARKERS`
  verification in `af lang check`, elimination of redundant `prior_diff` duplication + redacted
  `git apply` hunk-error retry diagnostics in `implementer.rs`, and `af lang doctor` preflight
  verification of `0700` Store ancestors and `/etc/af` ownership boundaries.

All 7 Genesis procedures below execute on **frozen `v0.16.0-rc.13`** using stock `rc.13` binaries (`git`,
`sha256sum`, `af`) plus Genesis G0 root utilities pinned in `/etc/af/genesis-verifier.toml`
(`af-waiver-verify`, `af-genesis-waiver-guard`, `af-genesis-admission-ctl`,
`af-genesis-seed-runner`, `af-genesis-dossier-pack`, `af-genesis-schema-validate`):

| Gap ID | `rc.13` Blocking Symptom | Executable `v0.16.0-rc.13` Baseline Workaround | Authority, Blast Radius & Crash/Reboot-Safe Cleanup | Retirement Condition |
| :--- | :--- | :--- | :--- | :--- |
| **GAP-RC13-01** (#1) | `read_only` agents lack live repo browse (PR #1510 unmerged). | Stock `git -C <repo> archive --format=tar <base_sha> docs/ crates/ > dossier.tar` (or G0 `/usr/local/sbin/af-genesis-dossier-pack --sha <base_sha>`), hash via `sha256sum`, mount in `context.mounts.codebase_dossier`. | Read-only snapshot; zero repo writes. | PR #1510 merged; Wave-0 release pinned. |
| **GAP-RC13-02** (#2) | `schema Foo` fails `E0101` (PR #1510 unmerged). | Emit JSON in `agent_pkg.ReviewReport.summary` (`max_result_bytes = 262144`); validate via G0 digest-pinned `/usr/local/sbin/af-genesis-schema-validate --schema <file>` (`af/genesis-schema-validator@1`). | `summary` remains `TaskOutput`. | Closed `schema` + `afl-lock/2` in Wave 0. |
| **GAP-RC13-03** (#3) | No fleet pool scheduler on `control-01` (legacy loops hold ambient authority). | Disable legacy daemon loops; invoke single-job `/usr/local/sbin/af-genesis-waiver-guard exec-oneshot --waiver /etc/af/waivers/<id>.waiver.json --job-spec <job.json>` in transient cgroup (`NoNewPrivileges=yes`, stripped PATs, pre-claimed `mutations.sqlite` `business_mutation_key`, 1 downstream action cap, `<= 7d` TTL; §6.4). | Single-host per-job cgroup + upfront cost/effect reservation; 4-step fenced drain into W1 SQLite. | W1 `af/authority-ledger@1` + `af-legacy-broker`; W2 dedicated Etcd `v2` + `@af/pool@1`. |
| **GAP-RC13-04** (#4) | Static `revise` `max_iterations` blocks multi-tranche runs. | Bounded run (`max_iterations: 3`); owner inspects `afl/status@1` and launches next tranche (`<= 3` manual tranches) under shared `mutations.sqlite` dedup. | Explicit human launch per tranche. | `dispatch_claimed_child_cas@1` + Etcd depth `0..4` in Wave 2. |
| **GAP-RC13-05** (#5) | `rc.13` worker requires an exact root-owned admission stanza. | `af-genesis-admission-ctl` stages it in the private job mount only, after fsync of `PendingInstall` with backup digest and cleanup sidecar. Atomically rename and fsync the staged file before marking `Installed`. Only the §6.4 worker launch guard may use this mount. | Launch is single-use and synchronously fenced. Boot recovery and the 5m GC replay the WAL and collect orphaned files after fencing. | W0 grants (`afl-env/2`) + W1 `afl-env/3` deployed BEFORE `sudo unshare` revocation. |
| **GAP-RC13-06** (#6) | `implementer.rs` hardcodes `codex_sol` / `gpt-6.2-sol` / fixed role. | Run `af task` (`af.pipeline/6`) via `af-genesis-waiver-guard exec-oneshot` binding `pipeline_closure_sha256` (§3.4A). | Provider-constrained until W1; emits genuine Genesis native Task evidence. | `implementer.rs` refactored to `afl-env/3` in Wave 1. |
| **GAP-RC13-07** (#7) | No `@af/gap@1` or `af lang gap` in `rc.13`. | From the registered checkout run `af backlog record --report-id ID --title TITLE --observed FACT --json` with available `--repro` and `--evidence-file`. After receipt validation and owner inspection, launch the admitted Genesis seed (§3.4A). | Private Project backlog capture, with a separate implementation and verification Task pair for any approved repository change. | Wave 1 ships `@af/gap@1`, `af-gap-remediator`, `pr-report.yml`, `make gap-audit`. |

For gap 07, durably preselect a unique report `ID` and retain the exact arguments, evidence bytes,
Workspace identity and source revision in the authorized private store before invoking capture.
Parse successful JSON for the receipt and verify the report ID and capture binding. On a lost
receipt retry the identical inputs from that Workspace and revision. An isolated Worker delegates
capture to its supervisor. Only the admitted implementation Task may create a repository artifact
from this report, using separately approved redacted content verified by its paired Task.

```toml
# Visible as /etc/af/host-admission.toml only in the guarded job mount (exact rc.13 keys)
[workflows."sha256:0000000000000000000000000000000000000000000000000000000000000002"]
authority_instance_id = "genesis-control-01-auth-v1"
pin_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000002"
executable_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000003"
runtime_closure_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000004"
result_schema = "@std/agent@1/ReviewReport"
```

### 2.4 Complete `control-01` Fleet Audit & Python Retirement Map (All 11 Units + All 6 Controller Groups)

| `control-01` Unit / Controller Group | Wave-1 Per-Job Guard & Isolation (§6.4) | Current Non-AFL Role | Target AFL / Layer -1 Replacement | Wave & Disposition |
| :--- | :--- | :--- | :--- | :--- |
| `afl-agy-lead.service` (`afl_agy_lead.py`) | Per-cycle `acquire-job-lease`; 0 PATs/egress | Release lead loop | `workflows/release_lead.afl` (`monitor` + `@af/release@1`) | **W2: Retire & Delete** |
| `afl-repair-queue.{timer,service}` (`repair_queue.py`) | Per-repair `acquire-job-lease` via broker | Receipt poll, `launch.lock`, `af task`/`review` | `workflows/repair_queue.afl` (`monitor` + `@af/pool@1` + Etcd `v2`) | **W2: Retire & Delete** |
| `afl-lead-dispatch.{timer,service}` (`afl_lead_dispatch.py`) | `<homelab-control-dir>` masked; per-op broker lease | `<homelab-control-socket>` ops | `@ext/homelab_broker@1` (`afl-ext/1` + `afl-ext/rpc@1`) | **W2: Retire & Delete** |
| `af-unified-provider-controller.service` (`afl_controller.py` + `worker_afl_driver.py`) | Per-node broker lease; moved to `afl-env/3` BEFORE `sudoers` revoke | 16-PR DAG; `sudo unshare`; `gh api` | `workflows/dag_delivery.afl` (`parallel` + `run_subworkflow_sync@1` + `@af/github@2`) | **W2: Retire & Delete** |
| `af-ci-slo-controller.service` (`ci_slo_controller.py`) & `af-ci-slo-orchestrator.service` | Per-incident broker lease; 0 direct egress | CI SLO monitor & orchestrator | `workflows/ci_slo_monitor.afl` (`@af/github@2/poll_ci_slo_window@2`) -> `optimize_afl` & `gap_mining` | **W3: Retire & Delete** |
| `controller-design-review/*/dispatch-wait.py` | Root launcher per-dispatch lease; moved to `afl-env/3` BEFORE `sudoers` revoke | Worker poll, RAM/disk floor, `unshare` | Native `af lang start` cluster admission (`@af/pool@1` + Etcd `v2`) | **W2: Retire & Delete** |
| `af-pool-dispatcher.service` & `af-travel-pool.{timer,service}` | Per-assignment sunset lease until W2 narrowing audit | Custom pool scheduling | `af lang worker` Layer -1 supervisor + Etcd depth slots `0..4` | **W2: Narrow to Layer -1** |
| `af-travel-telegram.service` & `afl-telegram-control.service` | Sunset lease; unsigned hold release banned | Telegram bot + local hold files | Stateless transport -> `af-gateway` -> `af/callback@2` -> `af --drain-callbacks` (§4.4) | **W2: Narrow to Transport** |
| `afl-personal-enrollment.service` | Per-enrollment broker lease | Personal Codex subscription/credential enrollment (`ADR-2026-12-20`) | `workflows/enroll_principal.afl` (`@af/enroll@1` governing `ADR-2026-12-20` subscription + `afl-trust/2` key enrollment) | **W2: Retire & Delete** |

All 12 workstreams (`afl-v016`, `ampire`, `ampire-speed-1220`, `ampire-velocity-1219`,
`astack-storage`, `ci-slo-implementation`, `controller-design-review`, `default`,
`self-improving-dogfooding`, `subscription-audit-1220`, `unified-provider`,
`unified-provider-design-review`) drain in-flight jobs on their captured release (`ADR-0145`), run
under W1 per-job broker leases, and transfer task ownership, Scenario watermarks, grant balances,
and outstanding receipts across `/af/v2/cutover/<service>/barrier` (§6.4) with 72h reversible
burn-in.
Every Genesis launch in this inventory must pass the worker-side guard in §6.4. A controller
transient scope tracks the local invocation. Remote workers supply their own authenticated fence
and drain receipts before the handover can advance.

---

## 3. Fail-Closed Gap Protocol: Detection, Owner Flagging, Workaround Waivers, Default Fix-Before-Run Automation & Bootstrap Ladder

### 3.1 Deterministic Classification: Positive Capability-Gap Evidence vs. Non-Gap & Infra Failures

| Category | Closed Taxonomy Codes | Deterministic Classification & Action |
| :--- | :--- | :--- |
| **Confirmed Capability Gap** (`EX_AFL_GAP = 42`, auto-remediation eligible) | `language_syntax_unsupported`, `ir_verifier_gap`, `runtime_primitive_missing`, `stdlib_or_pack_missing`, `provider_or_harness_gap`, `host_admission_gap`, `fleet_scheduler_gap`, `governance_gate_gap`, `bootstrap_tier1_regression` | **Positive capability-gap evidence required:** authenticated request matching a catalogued `.af/coverage-catalog.toml` domain or valid AFL `1` construct hitting an unshipped grammar/IR/op/provider/admission capability. Persist the manifest, intent, report and owner notification obligation. With a verified workaround, atomically enter `RemediationQueued`; otherwise enter `TriagePending` (§3.2.2). Waiver consumption independently authorizes bounded original-task execution. |
| **Covered Work Through Disallowed Ingress** (`EX_POLICY_DENIED`) | `admitted_equivalent_available` | Show the exact AFL entrypoint preserving the requested semantics, evidence and destination. Record the refusal without creating a gap, spending budget or launching the alternative implicitly. |
| **Ambiguous / Uncatalogued Ingress** (`E_UNCATALOGUED_INGRESS`) | `uncatalogued_task_origin` | Record the redacted request in `ClassificationPending` with `$0` authority and notify the owner or scoped steward. Only an exact-subject authorized classification with positive evidence can move it into the confirmed-gap path. |
| **Gap Infrastructure Fault** (`EX_GAP_INFRA_UNAVAILABLE = 43`) | `gap_infra_failure` | Ledger/outbox/disk unavailable: fails closed (`43`), writes minimal emergency record to `/run/af/gap-emergency/` + `journald`, alerts Layer -1 watchdog, and **never** spawns recursive paid remediation. |
| **Non-Gap Operational Failure** (non-42/43 exit) | `user_syntax_or_type_error`, `retired_or_invalid_command`, `unknown_third_party_package`, `invalid_user_config`, `budget_or_wall_exhausted`, `deliberate_policy_refusal`, `transient_infra_outage` | Standard exit (`EX_USER_ERROR`, `EX_BUDGET`, `EX_POLICY_DENIED`, `EX_TRANSIENT`); records receipt without filing a product gap. |

### 3.2 Total 4-Record Transactional Lifecycle (`af/lineage-ledger@1`), Dispatcher & Exclusive Business-Mutation Reservation

1. **Crash-Safe Outbox Sweeper, 24h Triage SLA & Two-Stage Wave-1 Dispatcher
   (`af-gap-remediator.service`):**
   - Before exiting `42`, `crates/af` atomically writes (`fsync` + `rename`) `afl/blocked-intent@1`
     + redacted `afl/gap-report@1` to `$XDG_STATE_HOME/af/gap-outbox/<intent_id>/`. Startup sweeping
     replays uncommitted outbox records idempotently into `af/lineage-ledger@1`
     (`ActiveEntityManifest@1`), `af backlog record`, and `af-contracts` (`gap_notification_outbox`,
     escalating at `15m`, `2h`, `12h`, `24h`).
   - `ClassificationPending` permits only zero-spend intake and owner escalation. The dispatcher
     requires a confirmed gap report and a `TriagePending` revision before reserving any triage
     spend. Bounded `workflows/triage_gap_workaround.afl` (`max_cost_usd: 5`,
     owner `decide` `expires: 24h`) producing `supplied` (bumping `revision`) or owner-signed
     **`afl/no-safe-workaround@1`** (`E_WAIVER_FORBIDDEN_NO_SAFE_WORKAROUND`). Unresolved triage `>
     48h` transitions to `TriageEscalatedBlocked` + `HoldOnTriageTimeout` (blocking release
     promotion of affected task kinds).
   - In Wave 1, `af-gap-remediator.service` claims `RemediationQueued` via lease-fenced CAS.
     Startup replays the same intake or classification operation ID. A committed classification
     with a verified workaround is immediately claimable subject to any existing holds and
     remains queued if the classifier crashes before replying or notifying the dispatcher.
     `aflip.classify_requirements@1` returns a provisional classification from the original
     Requirements and protected-base rules. For indicated AFLIP or ADR scope, acquire the scoped
     decision through `aflip_design_and_challenge.afl` (§6.5) before implementation. A provisional
     result never authorizes delivery. `verify_implemented_subject@1` always classifies the exact
     sealed diff. On changed applicability or missing or mismatched acceptance it records a
     typed return to proposal acquisition before failing the delivery guard. The dispatcher drains
     that claim and allows one budgeted return on the same base and Requirements (§6.5).

   ```json
   {
     "schema": "afl/no-safe-workaround@1",
     "gap_id": "GAP-20261228-019",
     "gap_revision": 2,
     "gap_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000005",
     "triage_owner": "owner:pakhomov",
     "rationale": "Fallback would bypass connector no-net isolation and risk unattributable remote mutation.",
     "disposition": "fix_before_run_only",
     "owner_signature": { "principal": "owner:pakhomov", "key_id": "minisign:<PUBKEY_PLACEHOLDER>", "signed_at_utc": "2026-12-28T09:00:00Z", "signature": "<SIG_PLACEHOLDER>" }
   }
   ```

2. **Four Orthogonal Fenced Sub-Records per `afl/blocked-intent@1` (Zero State-Overwrite Hazards):**
   - **Closed `PublicationSubject@1` Union (B42):** Every publication checkpoint, failure, hold, and
     reconciliation record binds an exact closed tagged union rather than assuming a PR number
     already exists:
     - `DeliveredWorktree { task_id, delivery_receipt_ref }` (pre-PR; `pr_number` absent),
     - `PreparedCommit { head_sha, tree_digest, diff_digest }` (pre-PR; `pr_number` absent),
     - `DispatchedPrCreation { creation_reservation_key, head_sha, pr_identity: "uncertain_pending_reconcile" }`
       (ambiguous `open_pr_with_report@2` reply; PR identity uncertain pending authenticated lookup),
     - `ResolvedPr { pr_number, head_sha }` (authenticated GitHub PR identity confirmed).
   - **`waiver_attempt_record`:** `NoWaiver | WaiverLeaseActive(waiver_id, invocation_id,
     lease_epoch, expires_at) | WaiverDrainingFence(invocation_id, lease_epoch) |
     WaiverSettledSucceeded(receipt_digest) | WaiverSettledFailed(failure_digest, retry_eligible)`.
   - **`remediation_track_record`:** `ClassificationPending | TriagePending(deadline_utc) |
     TriageEscalatedBlocked(deadline_utc) | RemediationQueued |
     RemediationClaimed(dispatcher_id, claim_epoch, lease_expires_at) | RemediationRunning(run_id,
     claim_epoch, lease_expires_at) | RemediationDrainingFence(claim_epoch) |
     WorktreeDelivered(task_id, delivery_receipt_ref, expires_at) | CommitPrepared(head_sha,
     tree_digest, diff_digest, expires_at) | PrOpen(pr_number, head_sha, expires_at) |
     PublicationFailedOrAbandoned(subject: PublicationSubject@1, reason) | Merged(merge_sha) |
     ReleaseCut(ver, release_bytes_sha256) | ConformanceVerified(repro_digest) |
     Repinned(bundle_digest) | RemediationTerminalFailed(reason, retry_count) |
     SupersededPendingDrain(target_gap_id, target_gap_digest, claim_epoch,
     prior_publication_subject: Option<PublicationSubject@1>, prior_merge_reservation_key:
     Option<Digest>, settled_merge_sha: Option<Sha>, settled_merge_evidence_digest: Option<Digest>)
     | SupersededSettled(target_gap_id, target_gap_digest, decision_digest,
     settled_merge_sha: Option<Sha>, settled_merge_evidence_digest: Option<Digest>)`.
   - **`disposition_hold_record`:** `Set<HoldKind>` over `{HoldOnNonRetryableWaiver(failure_digest),
     HoldOnRemediationFailure(reason), HoldOnPublicationFailure(subject: PublicationSubject@1,
     reason), HoldOnTriageTimeout, HoldOnAuthorityNarrowed(reason),
     HoldOnManualEffectCert(ledger_digest), HoldOnSynthesizedBinding}`.
   - **`intent_settlement_record`:** `IntentOpen | ReconcilingPostEffect(handoff_phase) |
     AdmittedNativeActive(run_id, lease_epoch) | IntentClosing(action, decision_digest) |
     SettledViaWaiverOnly(receipt_digest) | SettledViaWaiverAndFixed(receipt_digest, bundle_digest) |
     SettledNativeSucceeded(receipt_digest) | SettledNativeFailed(failure_digest) |
     SettledViaSuccessor(successor_plan_id) | SettledCancelled(actor, decision_digest) |
     SettledSuperseded(target_gap_digest, decision_digest)`.
   - `advance_intent_state@1` applies the table in one CAS over the four records, their shared
     revision and affected authority/fence entries. Every event names the intent, source revision,
     operation ID and affected epoch. Replays return the recorded result. Stale or unlisted
     transitions fail closed. Terminal intent outcomes are immutable. Later remediation can enrich
     the read projection of a waiver-only outcome with a fix receipt without changing settlement.

     | Event and source | Guard and atomic result |
     | :--- | :--- |
     | Consume waiver from `IntentOpen`, `NoWaiver` or retry-eligible settled failure | No holds or live original executor, permitted gap revision and fresh approval. Reserve and record the new `WaiverLeaseActive` epoch (preserving all authorized write slots up to `max_cumulative_writes`). Preserve previous attempt receipts. |
     | Journal authorized intermediate effect from `IntentOpen` + `WaiverLeaseActive` | **Separated from reconciliation (B43 — waiver path):** While the bounded waiver invocation remains live, unrevoked, unfenced, and within its dual-clock deadline, atomically set `has_any_recorded_effect = true`, append the slot's authenticated `CommittedFinal` receipt to the durable effect journal, and preserve `IntentOpen` and `WaiverLeaseActive` (plus its epoch and all remaining reserved write slots) intact across dispatcher restarts. Zero H1 fencing or lease revocation occurs during healthy multi-write waiver execution. |
     | Journal authorized intermediate effect from `AdmittedNativeActive(run_id, lease_epoch)` | **Separated from reconciliation (B43 — native path):** While the captured native run remains live, unrevoked, unfenced, and within its dual-clock deadline, atomically set `has_any_recorded_effect = true`, append the slot's authenticated `CommittedFinal` receipt to the durable effect journal, and preserve `AdmittedNativeActive(run_id, lease_epoch)` (its exact `run_id`, `lease_epoch`, and remaining authorized write slots) intact across dispatcher restarts. Never transitions to `IntentOpen`, `WaiverLeaseActive`, or `ReconcilingPostEffect` during healthy multi-write native execution. |
     | Waiver result, expiry or revocation from `WaiverLeaseActive` | Fence to `WaiverDrainingFence`, then require the drained receipt before recording success or failure. Authenticated complete execution of a live bounded waiver invocation takes precedence over successor creation: a verified original-task completion (including read-only or multi-write completion) settles the open intent directly to `SettledViaWaiverOnly` with zero replay. Failed non-retryable or unproven completion adds `HoldOnNonRetryableWaiver`. Any unsuccessful, crashed, expired, revoked, or fenced waiver attempt with `has_any_recorded_effect == true` OR **any** unsettled reservation (`PendingInFlight` or `UncertainNeedsReconcile` — including a crash immediately after committing `PendingInFlight` before any effect receipt or uncertainty classification is written) transitions to `ReconcilingPostEffect(H1)` before any further execution. During `IntentClosing`, record the attempt receipt and let closing settle the intent. |
     | Classify origin from `ClassificationPending` | Compare the exact request revision and an owner or scoped steward decision. In one CAS, verified positive evidence creates the confirmed gap, records the owner notification obligation and either records the verified workaround disposition and enters `RemediationQueued` or enters `TriagePending` for a missing workaround. Covered or invalid work closes intake with its non-gap disposition. Until classification, prohibit triage, waiver and remediation reservations. |
     | Workaround triage from `TriagePending` or `TriageEscalatedBlocked` | Record the signed disposition and enter `RemediationQueued` in one CAS. At 48h without disposition, CAS to escalated state with `HoldOnTriageTimeout`. The existing hold-clearance guard still applies. |
     | Remediation dispatch and progress | `RemediationQueued` → `RemediationClaimed` → `RemediationRunning` → `WorktreeDelivered` → `CommitPrepared` → `PrOpen` → `Merged` → `ReleaseCut` → `ConformanceVerified` → `Repinned`. Each edge requires the current epoch and an authenticated receipt for the exact input subject. During post-effect reconciliation, admit remediation and its publication under a separate claim epoch, budget and mutation scope, subject to applicable holds and normal governance. Keep original-task execution fenced throughout. Closing fences both scopes. Remediation may finish an independent fix after waiver completion. |
     | Remediation rejection, lost claim or expiry from claim/run | Fence to `RemediationDrainingFence`. After drain, retry a lost claimant within the two-retry ceiling or record `RemediationTerminalFailed` and `HoldOnRemediationFailure`. Preserve any concurrent waiver epoch. A governance reacquisition return uses the bounded §6.5 retry. |
     | Delivery/commit expiry, publication rejection, ambiguous PR creation, CI/CAS failure, PR closure or PR expiry from `WorktreeDelivered`, `CommitPrepared` or `PrOpen` | Fence publication at the deadline, rejection, or ambiguous `open_pr_with_report@2` reply, drain and reconcile. A verified committed merge takes precedence via the next row. Otherwise construct the exact `PublicationSubject@1` available at that checkpoint (`DeliveredWorktree` from `WorktreeDelivered`, `PreparedCommit` from `CommitPrepared`, `DispatchedPrCreation` on ambiguous PR creation reply, or `ResolvedPr` from `PrOpen`—never fabricating a PR number) and record `PublicationFailedOrAbandoned(subject, reason)` plus `HoldOnPublicationFailure(subject, reason)`. Variant recovery/retry guards: `DeliveredWorktree`/`PreparedCommit` require hold clearance + fresh owner publication approval & deadline; `DispatchedPrCreation` blocks replacement creation until authenticated GitHub inspection resolves the reservation to `ResolvedPr` or `ReleasedVerifiedNoOp`; `ResolvedPr` keeps any uncertain merge reservation fenced against re-publication until authenticated settlement. |
     | Authenticated committed merge from fenced `PrOpen`, `PublicationFailedOrAbandoned(ResolvedPr, _)`, or `SupersededPendingDrain` (with `prior_merge_reservation_key != null`) | CAS on the current revision, original publication/closing fence and exact merge reservation. Verify the original repo, protected ref, PR, approved base/head and committed merge OID from authenticated PR/ref evidence. Atomically seal that reservation `CommittedFinal` with its receipt and remove only the matching publication-failure hold while preserving audit history and unrelated holds. From `PrOpen` or `PublicationFailedOrAbandoned(ResolvedPr, _)`, enter `Merged(merge_sha)`. From `SupersededPendingDrain` (B41), record `(settled_merge_sha = merge_sha, settled_merge_evidence_digest)` on `SupersededPendingDrain` while retaining the `IntentClosing` closing fence, prohibiting any further publication or release activation, and marking the merge obligation drained so `Finish closing` can commit `SettledSuperseded` + `SupersededSettled` with complete merge evidence. Settlement grants zero new publication authority and remains valid after the original lease expires. |
     | Release construction or proof fails from `Merged` or `ReleaseCut`, reproduction fails from `ReleaseCut`, repin fails from `ConformanceVerified`, or authority narrows at any of these checkpoints | Accept a signed stage result, authenticated expiry or live narrowing event for the exact subject and epoch. Fence the failed stage, retain the checkpoint and its receipts, and add `HoldOnRemediationFailure` or `HoldOnAuthorityNarrowed`. Drain and reconcile tag, artifact and selector writes before authorizing further work. If a lost reply concealed a commit, preserve its receipt and verify it before advancing. |
     | Resume an eligible held `Merged`, `ReleaseCut` or `ConformanceVerified` checkpoint | Require owner approval binding the failed obligation, checkpoint, remaining budget and retry deadline, current authority, verified subject and completed drain. CAS-remove only the addressed hold and reserve a fresh epoch for the unfinished stage within the two-retry ceiling. Reuse verified committed outputs. Verify existing release bytes before accepting proof, rerun reproduction only on the exact proved bytes, and retry selector CAS only against its newly approved expected selector. |
     | Correct a deterministic or exhausted post-merge failure at a held checkpoint | After drain and exact owner approval, select a new bounded remediation epoch with the original Requirements, failure evidence and current protected base. Queue it through §3.2.1 for fresh governance, implementation, verification and publication of the corrective diff. Retain the old merge, release and selector evidence as immutable history. A corrective release has a fresh immutable release subject and its own proof and reproduction. Carry unrelated holds forward. A rejected or unfunded correction stays held for owner disposition or closing. |
     | Clear another hold from an eligible held revision | Owner-signed exact hold, reason and disposition. Verify corrected authority/binding, signed triage disposition, reconciled effect ledger, or reverified delivery/publication subject (including `DispatchedPrCreation` resolution to `ResolvedPr` or `ReleasedVerifiedNoOp`) as applicable. CAS-remove only that hold. Retry queues a fresh claim or reverified prepared commit with a fresh deadline and approval. Effects and terminal outcomes remain immutable. |
     | Admit original task from `IntentOpen` + `Repinned` | Empty hold set, zero execution authority, no unresolved or recorded original-task effect, and verified conformance on the selected bundle. Revalidate `RequesterChain@1` and scope against its trust and live floor. `pre_afl_task` also requires simulator pass and owner `BindSynthesizedWorkflow`. Atomically reserve and enter `AdmittedNativeActive`. |
     | Enter post-effect reconciliation from interrupted initial execution or fenced/failed/expired/revoked waiver (`IntentOpen` with `WaiverLeaseActive` absent/fenced) | Guard strictly on (a) interrupted initial execution (`initial_execution_phase != pre_admission`) with `has_any_recorded_effect == true` OR **any** unsettled reservation (`PendingInFlight` or `UncertainNeedsReconcile`, including a crash immediately after committing `PendingInFlight` before any effect receipt or uncertainty classification is written), or (b) an unsuccessful, crashed, expired, revoked, or fenced waiver attempt with `has_any_recorded_effect == true` OR **any** unsettled reservation (`PendingInFlight` or `UncertainNeedsReconcile`) — never triggered by healthy intermediate effect journaling under a live `WaiverLeaseActive`. Fence replay and enter `ReconcilingPostEffect(H1)`. H1–H4 drain and close the old original-task execution scope (reconciling all `PendingInFlight`, `UncertainNeedsReconcile`, and committed effects). H5 alone commits `SettledViaSuccessor`, in the same CAS that installs the authorized successor start obligation (§3.2.3). |
     | Cancel or supersede from `IntentOpen`, `ReconcilingPostEffect` or `AdmittedNativeActive` | Owner approval (scoped triage delegation for supersession) binds action, old gap digest and target ID/digest if applicable. CAS to `IntentClosing`, revoke unused admissions, fence native, waiver, remediation and handoff dispatches. Supersession records `SupersededPendingDrain` preserving claimant epoch, receipts, and any active `prior_publication_subject` and `prior_merge_reservation_key` (B41). |
     | Finish closing from `IntentClosing` | Require drained receipts, zero authority and no unsettled effects (including settled or verified no-op for any `prior_merge_reservation_key` on `SupersededPendingDrain`). Determine effects from the initial run and every waiver/native attempt. Require a signed reconciliation for any recorded effect. CAS to `SettledCancelled` or atomically to `SettledSuperseded` and `SupersededSettled` (carrying forward any `settled_merge_sha` and `settled_merge_evidence_digest`). |
     | Native completion, failure, expiry or revocation from `AdmittedNativeActive(run_id, lease_epoch)` | Single precedence rule: first fence `lease_epoch` and drain the captured native run (if a closing CAS already won `IntentClosing`, closing owns settlement). (1) Authenticated complete execution (`verified_complete`, all authorized writes settled) -> CAS directly to `SettledNativeSucceeded(receipt_digest)`. (2) Unsuccessful, expired, or revoked native run with `has_any_recorded_effect == false` AND **zero** `PendingInFlight` or `UncertainNeedsReconcile` reservations -> CAS directly to `SettledNativeFailed(failure_digest)`. (3) Unsuccessful, crashed, expired, or revoked native run with `has_any_recorded_effect == true` OR **any** unsettled reservation (`PendingInFlight` or `UncertainNeedsReconcile` — including a crash immediately after committing `PendingInFlight` before any effect receipt or uncertainty classification is written, as well as failure after the first of two writes) -> CAS directly from `AdmittedNativeActive` to **`ReconcilingPostEffect(H1)`** (fencing replay, draining/reconciling all `PendingInFlight`, `UncertainNeedsReconcile`, and committed effects through H1–H4, after which owner disposition either authorizes H5 `SettledViaSuccessor` or explicitly commits terminal `SettledNativeFailed(failure_digest)` once reconciled). |

   - Compute zero authority from independent counts of dispatchable leases, executor/issuer epochs
     without drained receipts, and `PendingInFlight` or `UncertainNeedsReconcile` reservations in
     the affected scope. A drain label may remain at count zero. A drained receipt binds fence
     epoch, stopped executors and issuance paths, released budgets and settled reservation IDs.
     Missing acknowledgements keep the fence in place. The same transition implementation drives
     CLI, expiry sweeper, dispatcher and recovery. Exercise every state/event pair and competing
     ordering in the contract-parity suite, including lost CAS replies, both waiver/remediation
     completion orders, native cancel versus completion, publication expiry or owner rejection
     before PR creation (`WorktreeDelivered`/`CommitPrepared`, B42), ambiguous `open_pr_with_report@2`
     creation replies (`DispatchedPrCreation`, B42), supersession winning before a lost successful
     merge response is recovered (`SupersededPendingDrain` -> committed-merge settlement, B41),
     two distinct successful writes under one bounded waiver including dispatcher restart
     between writes alongside failure-after-first-write reconciliation (B43), native
     multi-write journaling + native failure after the first of two writes, and a native process
     crash immediately after committing `PendingInFlight` before recording any effect routing from
     `AdmittedNativeActive` to `ReconcilingPostEffect(H1)` before H5 or terminal settlement.
     Intermediate checkpoints retain their last verified evidence for recovery.
     Every post-merge failure records an owner notification with the checkpoint and recovery choices.
     The stage dispatcher uses the same CAS for success, failure and restart. A retry that observes
     an already committed operation reconciles its original reservation and does not dispatch it
     again. Only a verified release, reproduction and selector receipt can reach `Repinned`.

   ```json
   {
     "schema": "afl/blocked-intent@1",
     "intent_id": "INT-20261227-9d4e1f2a",
     "active_gap_id": "GAP-RC13-01",
     "gap_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000006",
     "initial_execution_phase": "pre_admission",
     "has_any_recorded_effect": false,
     "requester_chain": { "effective_requester": "owner:pakhomov", "originating_human_requester": "owner:pakhomov", "submitting_service_principal": "service:control-01-dispatcher", "authenticated_via": "so_peercred_and_signed_request" },
     "intent_payload": {
       "kind": "pre_afl_task",
       "task_kind": "research_plan",
       "origin_surface": "workstream:self-improving-dogfooding",
       "repo_ref": "PakhomovAlexander/afactory",
       "source_commit_sha": "d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1",
       "source_tree_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000007",
       "immutable_requirements_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000008",
       "inputs_artifact_ref": "bytestore:sha256:0000000000000000000000000000000000000000000000000000000000000009",
       "canonical_inputs_jcs_sha256": "sha256:000000000000000000000000000000000000000000000000000000000000000a",
       "synthesized_workflow_binding": null
     },
     "authority_scope_digest": "sha256:000000000000000000000000000000000000000000000000000000000000000b",
     "captured_af_version": "0.16.0-rc.13",
     "captured_pin_digest": null,
     "accepted_proposal_cap_ref": null,
     "reconciled_effect_ledger_digest": null,
     "remediation_depth": 0,
     "remediation_lineage_root_id": "INT-20261227-9d4e1f2a",
     "waiver_attempt_record": "NoWaiver",
     "remediation_track_record": "RemediationQueued",
     "disposition_hold_record": [],
     "intent_settlement_record": "IntentOpen"
   }
   ```

3. **Shared Pre-Dispatch `BusinessMutationReservation@1` & Fence-First 5-Phase `LineageHandoff@1`:**
   - Every mutating connector op, `af-legacy-broker` route, and `afl/hosted-dispatch@1` issuer
     normalizes `(op_fqn, args, immutable_upstream_obligation)` into:
     `business_mutation_key = SHA256("af:biz-mutation:v2\0" || JCS({mutation_domain,
     canonical_action_kind, canonical_resource_id, business_obligation_key}))`
     plus `payload_equivalence_digest`. `business_obligation_key` is **host-derived strictly from
     the shared underlying business target** (`project_id`, canonical subject/issue/failing-SHA/PR
     identity, `canonical_obligation_slot`) — **excluding** `intent_or_trigger_digest`, cron
     occurrence timestamps, webhook delivery IDs, invocation UUIDs, and native Effect IDs (which
     are recorded strictly as provenance metadata outside the exclusivity key). Consequently, a
     scheduled cron repair racing a CI-failure webhook observing the same failing `main` commit
     derives the identical `business_mutation_key` and fails closed on the second claim (verified
     by a mandatory cron-vs-webhook race conformance case). Unresolved aliases fail via
     `E_UNRESOLVED_RESOURCE_ALIAS`; unnormalizable ops enter `HoldOnManualEffectCert` via
     `E_SEMANTIC_EQUIVALENCE_UNPROVABLE`.
   - **Atomic Shared Pre-Dispatch Claim:** SQLite W1 uses `PRIMARY KEY (reservation_attempt_id)`
     with an active partial unique index `UNIQUE (business_mutation_key) WHERE state IN
     ('PendingInFlight', 'UncertainNeedsReconcile', 'CommittedFinal')`; Etcd W2+ uses
     `/af/v2/mutations/<key>` with a `version == 0` comparison in the `Txn`.
     Connectors, the legacy broker and hosted dispatch use the same authoritative normalizer and
     claim `PendingInFlight(lineage_id, invocation_id, lease_epoch)` per canonical operation.
     Hosted dispatch creation and its individual writes have distinct obligations (§6.2). States
     `PendingInFlight`, `UncertainNeedsReconcile`, and `CommittedFinal` are
     **mutually exclusive** across all adapters/versions
     (`E_BUSINESS_MUTATION_IN_FLIGHT_OR_UNCERTAIN` / `E_DUPLICATE_BUSINESS_MUTATION_FORBIDDEN` /
     `E_CONFLICTING_BUSINESS_MUTATION_FORBIDDEN`). Reservations release to `ReleasedVerifiedNoOp` or
     transfer **only** via authenticated external inspection or owner-signed reconciliation. Once a
     reservation settles to `ReleasedVerifiedNoOp`, the coordinator archives that attempt as
     immutable history and **releases the active exclusivity lock** on `business_mutation_key` (in
     SQLite by leaving the partial unique index free; in Etcd by atomically writing
     `/af/v2/mutations-history/<key>/<attempt_id>` and deleting `/af/v2/mutations/<key>`),
     allowing a subsequent authorized replacement claim (new `invocation_id`/`lease_epoch` linked
     via `prior_reservation_attempt_digest`) to acquire `PendingInFlight` cleanly. In Etcd, that
     release transaction MUST compare-and-delete `/af/v2/mutations/<key>` guarded on exact
     `mod_revision` and original `reservation_attempt_id` (`Txn If(ModRevision(key) == expected &&
     Value(key).attempt_id == original_attempt_id)`), so a replayed or delayed no-op settlement can
     never delete a newer replacement claim.
     A merge reconciler uses the original reservation and receipt binding even when local expiry
     or an authorized supersession (`SupersededPendingDrain`) won the CAS. Before clearing a
     publication hold or authorizing a replacement obligation, require authenticated no-op for
     every attempted merge. If a merge committed, use the §3.2.2 committed-merge reconciliation
     CAS (entering `Merged` from `PrOpen`/`PublicationFailedOrAbandoned(ResolvedPr, _)`, or
     recording `settled_merge_sha` + `settled_merge_evidence_digest` on `SupersededPendingDrain`
     under the closing fence). Inconclusive inspection leaves the original reservation fenced.
   - **5-Phase `LineageHandoff@1` CAS:** Entered **only** after `ReconcilingPostEffect` on an
     interrupted initial execution or a failed/expired/revoked/fenced attempt (never during
     healthy intermediate effect journaling of a live `WaiverLeaseActive` invocation, B43). **H1
     (`OldDispatchFenced`):** revoke `R_old` leases & block new `BusinessMutationReservation@1`
     claims (`E_LINEAGE_FENCED`) -> **H2 (`ReservationsDrained`):** await exit of all in-flight
     `R_old` sockets/cgroups -> **H3 (`LedgerSealed`):** reconcile
     `PendingInFlight`/`UncertainNeedsReconcile` reservations into `CommittedFinal` or
     `ReleasedVerifiedNoOp` and seal `afl/reconciled-effect-ledger@1` -> **H4
     (`OldLineageClosed`):** write the fenced execution receipt. H1–H4 address the original-task
     scope. Independently admitted remediation may progress under §3.2.2 while H5 waits.
   - **H5 (`SuccessorOwned`):** Compare H4, the sealed ledger, current intent revision and fence,
     cleared holds and zero old original-task authority. Verify the owner-signed
     `afl/successor-plan@1` binds the deterministic successor, exact remaining slots and inputs,
     original Requirements and requester, reconciled ledger, scope and deadline. The default path
     requires `Repinned` on a conformant repaired bundle and fresh admission for the successor
     pin and inputs under that bundle and the live floor. For synthesized workflows require the
     simulator pass and exact owner `BindSynthesizedWorkflow` approval. The alternative requires
     fresh §3.3 consumption within the same CAS of a bounded owner waiver for the successor
     intent, exact remaining work and reconciled ledger. Preserve all prior consumption and caps.
     The CAS transfers the remaining obligation slots with their original mutation identities,
     records the fresh admission or consumed lease and durable single-use start obligation, and
     settles the old intent. `CommittedFinal` slots stay sealed. A retry recovers the same result.
     The successor launch guard redeems the start once under the recorded fence and rechecks live
     scope, floor and expiry at activation. If authority lapses, keep the transferred work fenced
     until fresh admission or new waiver consumption for that successor's remaining obligations.

### 3.3 Canonical `afl/gap-report@1`, `afl/workaround-waiver@1` Preimage & Prospective/Consumption Principal Chain

```json
{
  "schema": "afl/gap-report@1",
  "gap_id": "GAP-RC13-01",
  "revision": 1,
  "observed_at_utc": "2026-12-27T18:00:00Z",
  "intent_id": "INT-20261227-9d4e1f2a",
  "repo_ref": "PakhomovAlexander/afactory",
  "repo_sha": "d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1",
  "af_version": "0.16.0-rc.13",
  "afl_ir_version": "afl/ir@4",
  "pin_digest": null,
  "default_action": "fix_before_run",
  "taxonomy": "language_syntax_unsupported",
  "workaround_status": "supplied",
  "triage_owner": "owner:pakhomov",
  "origin": { "source_workflow_path": "docs/design/afl-v1/scenarios/readonly-codebase-plan.afl", "step_path": "/readonly_codebase_plan/planner", "detection_surface": "afl-lang", "diagnostic_code": "E0101", "error_excerpt": "unsupported custom schema declaration and workspace_access: readonly" },
  "concrete_workaround": { "kind": "mounted_artifact", "description": "Pack SHA-256 Git archive dossier and validate ReviewReport JSON via af-genesis-schema-validate", "reproducible_command_or_config": "af-genesis-dossier-pack --sha d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1", "executable_bytes_sha256": "sha256:000000000000000000000000000000000000000000000000000000000000000c", "blast_radius": "Read-only; zero repository mutation", "authority_requirements": "read_only; existing host trust only", "retirement_condition": "PR #1510 merged, conformance verified, and Wave-0 release pinned" },
  "remediation_plan": { "remediation_kind": "AFLIP", "target_crates": ["afl-lang", "afl-ir", "af-connector", "af"], "requires_aflip": true, "existing_aflip_or_adr_refs": ["PR#1510"], "proposed_fix_workflow": "workflows/fix_afl_gap_seed.afl", "bootstrap_tier": 1 },
  "gap_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000006"
}
```

```json
{
  "body": {
    "schema": "afl/workaround-waiver@1",
    "waiver_id": "WVR-20261227-001",
    "trust_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000011",
    "trust_serial": 42,
    "runtime_closure_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000012",
    "gap_id": "GAP-RC13-01",
    "gap_revision": 1,
    "gap_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000006",
    "intent_id": "INT-20261227-9d4e1f2a",
    "reconciled_effect_ledger_digest": null,
    "executable_binding": {
      "kind": "afl_workaround_workflow",
      "command_argv_canonical": ["af", "lang", "start", "--pin", "sha256:0000000000000000000000000000000000000000000000000000000000000013"],
      "executable_bytes_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000014",
      "script_or_workflow_tree_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000015",
      "input_args_jcs_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000016",
      "source_commit_sha": "d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1"
    },
    "consumption_domain": "host:control-01",
    "consumer_binding": { "allowed_consumer_principals": ["service:control-01-dispatcher"], "allowed_host_or_pool_ids": ["host:control-01"] },
    "authority_binding": { "allow_self_approval": false, "allowed_executors": ["worker:control-01-w1"], "auth_challenge_id": "CHL-20261227-0001", "effective_requester": "owner:pakhomov", "exclude_principals_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000017", "expires_at_utc": "2027-01-03T00:00:00Z", "max_cost_usd": 10, "max_runs": 3, "max_wall_ms": 1800000, "originating_human_requester": "owner:pakhomov", "sole_owner_interactive_fallback": true, "submitting_service_principal": "service:control-01-dispatcher" },
    "effect_constraints": { "permitted_effect_classes": ["read_only"], "permitted_op_scopes": ["@std/agent@1/run"], "allowed_repos": ["PakhomovAlexander/afactory"], "allowed_branches": ["main"], "allowed_recipients": ["owner:pakhomov"], "allowed_path_prefixes": ["docs/design/"], "canonical_arg_constraints_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000018" },
    "renewal_lineage": { "renewal_parent_waiver_digest": null, "renewal_depth": 0, "max_renewals": 2, "cumulative_runs_cap": 9, "cumulative_cost_usd_cap": 30, "cumulative_ttl_cap_utc": "2027-01-17T00:00:00Z" },
    "tracking_obligation": { "backlog_report_id": "GAP-RC13-01", "linked_issue_or_pr": "PakhomovAlexander/afactory#1510", "linked_aflip_id": null }
  },
  "owner_signature": { "principal": "owner:pakhomov", "key_id": "minisign:<PUBKEY_PLACEHOLDER>", "signed_at_utc": "2026-12-27T18:15:00Z", "signing_preimage_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000019", "signature": "<SIG_PLACEHOLDER>" }
}
```

**Canonical Signing Preimage (`af:waiver:v1\0`):** Top-level `"owner_signature"` is excluded;
`signing_preimage_sha256 = SHA256("af:waiver:v1\0" || JCS_RFC8785(tagged(body)))` (locked in
`crates/af/tests/golden/waiver_v1.sha256`; schematic `sha256:0000...` digests represent typed
32-byte slots verified against `SHA256(bytes)` at build/runtime). AFL JCS wrappers: `Int` ->
`{"$i64":"<base10>"}`; `Timestamp` -> `{"$ts_ms":"<unix_ms>"}`; `Digest` ->
`{"$digest":"sha256:<64hex>"}`; `Principal` -> `{"$principal":"<id>"}`; `Identifier` (`schema`,
`waiver_id`, `gap_id`, `intent_id`, `consumption_domain`, `allowed_host_or_pool_ids[*]`,
`executable_binding.kind`, `auth_challenge_id`, `permitted_effect_classes[*]`,
`permitted_op_scopes[*]`, `backlog_report_id`) -> `{"$ident":"<id>"}`; `Text` -> RFC 8785 string;
`Bool` -> boolean; `null` -> `null`:

```text
af:waiver:v1\0{"authority_binding":{"allow_self_approval":false,"allowed_executors":[{"$principal":"worker:control-01-w1"}],"auth_challenge_id":{"$ident":"CHL-20261227-0001"},"effective_requester":{"$principal":"owner:pakhomov"},"exclude_principals_digest":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000017"},"expires_at_utc":{"$ts_ms":"1798934400000"},"max_cost_usd":{"$i64":"10"},"max_runs":{"$i64":"3"},"max_wall_ms":{"$i64":"1800000"},"originating_human_requester":{"$principal":"owner:pakhomov"},"sole_owner_interactive_fallback":true,"submitting_service_principal":{"$principal":"service:control-01-dispatcher"}},"consumer_binding":{"allowed_consumer_principals":[{"$principal":"service:control-01-dispatcher"}],"allowed_host_or_pool_ids":[{"$ident":"host:control-01"}]},"consumption_domain":{"$ident":"host:control-01"},"effect_constraints":{"allowed_branches":["main"],"allowed_path_prefixes":["docs/design/"],"allowed_recipients":[{"$principal":"owner:pakhomov"}],"allowed_repos":["PakhomovAlexander/afactory"],"canonical_arg_constraints_digest":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000018"},"permitted_effect_classes":[{"$ident":"read_only"}],"permitted_op_scopes":[{"$ident":"@std/agent@1/run"}]},"executable_binding":{"command_argv_canonical":["af","lang","start","--pin","sha256:0000000000000000000000000000000000000000000000000000000000000013"],"executable_bytes_sha256":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000014"},"input_args_jcs_sha256":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000016"},"kind":{"$ident":"afl_workaround_workflow"},"script_or_workflow_tree_sha256":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000015"},"source_commit_sha":"d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1"},"gap_digest":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000006"},"gap_id":{"$ident":"GAP-RC13-01"},"gap_revision":{"$i64":"1"},"intent_id":{"$ident":"INT-20261227-9d4e1f2a"},"reconciled_effect_ledger_digest":null,"renewal_lineage":{"cumulative_cost_usd_cap":{"$i64":"30"},"cumulative_runs_cap":{"$i64":"9"},"cumulative_ttl_cap_utc":{"$ts_ms":"1800144000000"},"max_renewals":{"$i64":"2"},"renewal_depth":{"$i64":"0"},"renewal_parent_waiver_digest":null},"runtime_closure_digest":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000012"},"schema":{"$ident":"afl/workaround-waiver@1"},"tracking_obligation":{"backlog_report_id":{"$ident":"GAP-RC13-01"},"linked_aflip_id":null,"linked_issue_or_pr":"PakhomovAlexander/afactory#1510"},"trust_digest":{"$digest":"sha256:0000000000000000000000000000000000000000000000000000000000000011"},"trust_serial":{"$i64":"42"},"waiver_id":{"$ident":"WVR-20261227-001"}}
```

#### Six Canonical Waiver, Prospective/Consumption Decision & Recursion Invariants
1. **End-to-End `RequesterChain@1` & Two-Phase Prospective vs. Consumption Quorum Rule
   (`afl-trust/2` + `afl/decision@4` + `afl/signed-decision@4`):**
   - Service dispatch preserves `RequesterChain@1 = { effective_requester,
     originating_human_requester, submitting_service_principal }` (`E_WAIVER_REQUESTER_MISMATCH` on
     drift). Self-exclusion always excludes `excluded_self_set = {effective_requester} ∪
     Set(originating_human_requester) ∪ Set(submitting_service_principal)`.
   - **Prospective Satisfiability:** Resolve `V` from the exact decision voter set or protected
     waiver voter policy, intersecting authenticated principal, applicable role, trust and live
     floor membership. `S_std` removes explicit and requester-chain exclusions from `V`.
     `S_sole` contains the sole active owner only if that principal belongs to `V`, holds the
     applicable role, is excluded solely by the requester chain, and the signed subject declares
     `allow_self_approval: false` and `sole_owner_interactive_fallback: true`. The verified trust
     must enable `sole_owner_interactive_self_approval` with exactly one active owner and protected
     policy must enable `allow_sole_owner_interactive_approval`. The exception removes only the
     self-exclusion for this principal. The decision preimage binds the complete authority
     predicate, requester chain, fallback and challenge. For waivers, resolve the complete
     predicate from the protected policy bound at challenge issuance to the signed waiver digest.
   - **Matching at Issuance and Consumption:** Use the AFL V1 principal-based bipartite
     satisfiability check over `S_std ∪ S_sole` before `on_decision_requested` or waiver challenge
     issuance. Deduplicate keys by canonical principal. Match every quorum and `require_groups`
     slot, with edges only for eligible principals meeting that slot's membership constraints
     and the predicate's `all_of_groups` and exclusions. Each principal fills at most one slot.
     Refuse an incomplete matching (`E_DECISION_QUORUM_UNSATISFIABLE`). At submission and waiver
     consumption, recompute the same graph using only valid signers on the exact subject and
     choice under current authority. Add a conditional principal only with the proof below.
   - **Interactive Proof:** An independently authenticated, protected interactive verifier issues
     a signed `afl/interactive-approval@1` only after the eligible human inspects and confirms the
     exact subject and choice in a principal-authenticated session. Its signed body binds
     `interaction_mode = "interactive_wysiwys"`, decision or waiver digest and kind, authority
     predicate digest, choice, human principal and signing key, requester chain, consumer domain,
     challenge ID and dual-clock deadline. The host verifies the enrolled verifier, the human's
     subject signature and every proof binding, then consumes `afl/auth-challenge@1` atomically
     with the conditional approval in `af/authority-ledger@1`. A reused, expired or mismatched
     challenge fails with `E_SELF_APPROVAL_CHALLENGE_REQUIRED`. Waiver job consumption verifies
     the recorded approval and recomputes eligibility on every job. The nonce is consumed once at
     approval acceptance and each job still consumes its own run tranche. The separate signed
     proof authenticates the mode without changing the canonical waiver body or golden vector.
   - Per-job `consume-waiver` authenticates `caller ∈ allowed_consumer_principals`, atomically
     decrements 1 run AND reserves upfront `(cost_tranche_usd, effect_tranche)` against
     `max_cost_usd` & `cumulative_cost_usd_cap` in `af/authority-ledger@1` (`authority_lease` in
     `ActiveEntityManifest@1`), minting **`WaiverInvocationLease`** re-verified via `SO_PEERCRED` +
     live `af/revocation-floor@1` at every effect. Journaling an authorized intermediate
     `CommittedFinal` write under a live `WaiverInvocationLease` with remaining reserved slots
     preserves the active lease and remaining slots across dispatcher restarts until complete
     execution, failure, expiry, cancellation, or revocation (§3.2.2, B43).
2. **Exact Executable, Closure & Revision Binding:** Verifies binary/script/workflow tree SHA-256,
   canonical argv, input JCS, `source_commit_sha`, `runtime_closure_digest`, and `gap_revision`
   (`E_WAIVER_EXECUTABLE_MISMATCH`).
3. **Connector-Enforced Ceiling:** Enforces `HostCeiling ∩ PolicyCeiling ∩ TrustCeiling ∩
   WaiverEffectConstraints` + `BusinessMutationReservation@1`, emitting the Wave-1 8-link
   `waiver_execution_receipt` (§6.2).
4. **Single Consumption Domain:** Binds one `consumption_domain` (`host:<id>` or `cluster:<id>`,
   `E_MULTI_DOMAIN_AUTHORITY_FORBIDDEN`; fail-closed `E_LEDGER_UNREACHABLE`).
5. **Renewal Ancestry, Remaining-Wall Clamping & Dual-Clock Expiry:** Chains
   `renewal_parent_waiver_digest` (`renewal_depth <= 2`, cumulative caps); clamps every `decide`
   timeout to `min(expires, remaining_wall - 2h_headroom)` (`E_INSUFFICIENT_WALL_HEADROOM`); checks
   UTC + slew-checked `CLOCK_BOOTTIME >= 100500` ppm (`E_CLOCK_ROLLBACK`).
6. **Pre-Parse Recursion Cap:** Enforces `remediation_depth` before `.afl` parsing (`0 -> 1`; `> 1`
   rejected via `E_REMEDIATION_DEPTH_EXCEEDED`).

### 3.4 Dependency-Ordered Remediation & Maintenance Workflows (Zero Forward Wave Dependencies)

#### A. `workflows/fix_afl_gap_seed.afl` + `af-genesis-seed-runner` (Genesis G0 — Frozen `rc.13` Native Task Pair)

The Genesis launcher derives `originating_requester` from a signed request verified against
protected `afl-trust/1` and checks equality at seed admission. Under the scoped Genesis ceremony
(§3.5.1), stock `rc.13` runs the read-only planner, the `24h` decision within `48h`, and notification.
On a verified `authorize_seeded_native_task` receipt, `af-genesis-seed-runner` consumes the
single-job Genesis lease and executes genuine `af.pipeline/6` implementation and frozen-base
verification Tasks. It resolves the selected implementation and verification Attempts and sealed
tree/diff from the authoritative Task Store, retaining the no-net verification, independent review,
and applicable registry checks. It emits the native `<!-- af-task-report:v1 -->` and binds its
hash and evidence to the separate `af/genesis-evidence@1` receipt. For gap 07 the runner references
the parsed private backlog receipt (§2.3) without mounting unapproved evidence into the candidate.

```afl
afl 1
import "@std/agent@1" as agent_pkg
import "@std/notify@1" as notify

workflow fix_afl_gap_seed {
  inputs { gap_id: Text, base_sha: Text, originating_requester: Principal, owner_recipient: Principal within policy.owners, gap_report_mount: Text, codebase_dossier_mount: Text }
  policy { owners: List<Principal> }
  limits { max_active_wall: 2h, max_wall: 48h, max_cost_usd: 15 }

  agent planner { provider: env.agy_neon, timeout: 12m, read_only: true, result_schema: agent_pkg.ReviewReport }
  context seed_ctx { include: [in.gap_id, in.base_sha], mounts: { gap_report: in.gap_report_mount, codebase_dossier: in.codebase_dossier_mount }, max_tokens: 24000, on_overflow: truncate_tail }

  step plan = agent.run(agent: planner, context: seed_ctx, role: "Produce minimal ADR-0145 remediation spec and test plan for gap_report.", input: { base_sha: in.base_sha, gap_id: in.gap_id })
  step seed_gate = decide(
    prompt: "Authorize af-genesis-seed-runner single-job native af task impl+verify pair over approved plan?"
    subject: { gap_id: in.gap_id, base_sha: in.base_sha, originating_requester: in.originating_requester, plan_blockers: plan.blockers, plan_summary: plan.summary }
    choices: ["authorize_seeded_native_task", "reject"]
    quorum: 1 of policy.owners
    allow_self_approval: true
    expires: 24h
  )
  step notified = call notify.send(recipient: in.owner_recipient, message: "Seed gate " + in.gap_id + ": " + seed_gate.choice, timeout: 30s)
  outputs { gap_id: in.gap_id, seed_decision: seed_gate.choice, plan_summary: plan.summary }
}
```

#### B. `workflows/fix_afl_gap.afl` & `workflows/workspace_hygiene.afl` (Wave 1, `afl/ir@7`)

```afl
afl 1
import "@af/gap@1" as gap
import "@af/aflip@1" as aflip
import "@af/workspace@1" as workspace
import "@af/git@1" as git
import "@af/review@1" as review
import "@std/exec@1" as exec
import "@std/notify@1" as notify

schema GapRemediationDesign { root_cause_summary: Text, target_files: List<Text>, conformance_test_plan: List<Text>, implementation_spec: Text }
schema ImplementationNote { branch_name: Text, changed_files: List<Text> }

workflow fix_afl_gap {
  inputs { repo_ref: git.RepoSlug within policy.allowed_repos, gap_report_ref: Text, accepted_proposal_cap: Optional<aflip.AcceptedProposalCap> = none }
  policy { allowed_repos: List<git.RepoSlug>, owners: List<Principal>, target_branch: git.Branch, aflip_check_leaf: Identifier, adr_check_leaf: Identifier, verify_task_leaf: Identifier }
  limits { max_active_wall: 3h, max_wall: 48h, max_cost_usd: 35 }

  agent architect { provider: env.agy_neon, timeout: 12m, read_only: true, workspace_access: readonly, tools: [workspace.list_files, workspace.read_file, workspace.search], result_schema: GapRemediationDesign }
  agent implementer { provider: env.rust_implementer, timeout: 35m, workspace_access: isolated_worktree, tools: [git.apply_patch, exec.run_verified_leaf], result_schema: ImplementationNote }

  step loaded = call gap.load_and_verify@1(repo_ref: in.repo_ref, gap_report_ref: in.gap_report_ref, timeout: 2m)
  step base = call git.resolve_branch@1(repo_ref: loaded.verified_repo, branch: policy.target_branch, timeout: 2m)
  step verifier_closure = call git.freeze_verifier_closure@1(repo_ref: loaded.verified_repo, base_sha: base.resolved_commit, leaf_ids: [policy.aflip_check_leaf, policy.adr_check_leaf, policy.verify_task_leaf], timeout: 2m)
  step worktree = call git.prepare_isolated_worktree@1(repo_ref: loaded.verified_repo, base_sha: base.resolved_commit, optional_proposal_cap: in.accepted_proposal_cap, timeout: 2m)

  context design_ctx { include: [loaded.gap_summary, loaded.failing_snippet, loaded.target_crates], max_tokens: 24000, on_overflow: truncate_tail }
  step design = agent.run(agent: architect, context: design_ctx, role: "Design minimal ADR-0145 fix and conformance fixtures.", input: { base_sha: base.resolved_commit, gap_id: loaded.gap_id })
  step impl_note = agent.run(agent: implementer, workspace_cap: worktree.cap, context: design_ctx, role: "Implement fix in host-assigned worktree.", input: { base_sha: base.resolved_commit, design: design })

  step sealed = call git.seal_candidate@1(repo_ref: loaded.verified_repo, base_sha: base.resolved_commit, worktree_cap: worktree.cap, timeout: 3m)
  step gov_check = call aflip.verify_implemented_subject@1(base_sha: base.resolved_commit, requirement_digest: loaded.requirement_digest, sealed_tree_digest: sealed.tree_digest, sealed_diff_digest: sealed.diff_digest, accepted_proposal_cap: in.accepted_proposal_cap, timeout: 2m)
  require(gov_check.passed == true)

  step aflip_check = call exec.run_verified_leaf@1(leaf_id: policy.aflip_check_leaf, verifier_closure_digest: verifier_closure.closure_digest, base_sha: base.resolved_commit, candidate_tree_digest: Some(sealed.tree_digest), candidate_diff_digest: Some(sealed.diff_digest), timeout: 5m)
  require(aflip_check.passed == true)
  step adr_check = call exec.run_verified_leaf@1(leaf_id: policy.adr_check_leaf, verifier_closure_digest: verifier_closure.closure_digest, base_sha: base.resolved_commit, candidate_tree_digest: Some(sealed.tree_digest), candidate_diff_digest: Some(sealed.diff_digest), timeout: 5m)
  require(adr_check.passed == true)
  step gate_check = call exec.run_verified_leaf@1(leaf_id: policy.verify_task_leaf, verifier_closure_digest: verifier_closure.closure_digest, base_sha: base.resolved_commit, candidate_tree_digest: Some(sealed.tree_digest), candidate_diff_digest: Some(sealed.diff_digest), timeout: 25m)
  require(gate_check.passed == true)

  step peer_review = call review.run_independent_pair@1(repo_ref: loaded.verified_repo, base_sha: base.resolved_commit, candidate_tree_digest: sealed.tree_digest, candidate_diff_digest: sealed.diff_digest, candidate_patch_ref: sealed.patch_ref, verifier_evidence_digest: gate_check.evidence_digest, timeout: 20m)
  require(peer_review.accepted == true && peer_review.unresolved_blockers == 0)

  step delivery_decision = decide(
    prompt: "Deliver verified AFL gap fix commit into Task-ID worktree with signed 8-link AFL report?"
    subject: { gap_id: loaded.gap_id, requirement_digest: loaded.requirement_digest, governance_class: gov_check.required_governance_kind, governance_proof: gov_check.proof_digest, base_sha: base.resolved_commit, selected_attempt_id: sealed.selected_attempt_id, tree_digest: sealed.tree_digest, diff_digest: sealed.diff_digest, verify_digest: gate_check.evidence_digest, review_digest: peer_review.receipt_digest }
    choices: ["deliver_worktree", "reject"]
    on_timeout: "reject"
    quorum: 1 of policy.owners
    allow_self_approval: false
    sole_owner_interactive_fallback: true
    expires: 24h
  )

  step outcome = branch(delivery_decision.choice) {
    "deliver_worktree" => call git.deliver_sealed_worktree@1(repo_ref: loaded.verified_repo, base_sha: base.resolved_commit, requirement_digest: loaded.requirement_digest, governance_proof_digest: gov_check.proof_digest, sealed_candidate: sealed, verify_digest: gate_check.evidence_digest, review_digest: peer_review.receipt_digest, approval_receipt: delivery_decision.receipt, timeout: 3m)
    _ => {
      step n = call notify.send_all@1(recipients: policy.owners, message: "Gap remediation " + loaded.gap_id + " not delivered.", timeout: 30s)
      step rej = call git.record_delivery_rejection@1(sealed_candidate: sealed, reason: delivery_decision.choice, timeout: 1m)
      emit rej
    }
  }
  outputs { gap_id: loaded.gap_id, delivery_state: outcome.delivery_state, delivery_receipt_ref: outcome.delivery_receipt_ref, proposed_head_sha: outcome.proposed_head_sha, tree_digest: outcome.tree_digest }
}
```

```afl
afl 1
import "@af/maintenance@1" as maint
import "@af/git@1" as git
import "@std/notify@1" as notify

workflow workspace_hygiene {
  inputs { repo_ref: git.RepoSlug within policy.allowed_repos, max_worktrees: Int<1..64> = 16 }
  policy { allowed_repos: List<git.RepoSlug>, owners: List<Principal>, min_idle_age: Duration, target_cache_max_gb: Int<10..500> }
  limits { max_active_wall: 1h, max_wall: 16h, max_cost_usd: 2 }

  step plan = call maint.plan_hygiene_sweep@1(repo_ref: in.repo_ref, max_worktrees_to_prune: in.max_worktrees, min_idle_age: policy.min_idle_age, target_cache_max_gb: policy.target_cache_max_gb, timeout: 5m)
  step approval = decide(
    prompt: "Execute bounded workspace/target hygiene deletion plan (live & preserved sandboxes excluded)?"
    subject: { repo_ref: in.repo_ref, plan_digest: plan.plan_digest, candidate_count: plan.candidate_count, reclaimable_bytes: plan.reclaimable_bytes }
    choices: ["execute_sweep", "skip"]
    on_timeout: "skip"
    quorum: 1 of policy.owners
    allow_self_approval: false
    sole_owner_interactive_fallback: true
    expires: 12h
  )
  step swept = branch(approval.choice) {
    "execute_sweep" => call maint.execute_hygiene_plan@1(plan: plan, approval_receipt: approval.receipt, timeout: 20m)
    _ => {
      step n = call notify.send_all@1(recipients: policy.owners, message: "Workspace hygiene skipped.", timeout: 30s)
      step skipped = call maint.record_hygiene_skip@1(plan_digest: plan.plan_digest, timeout: 1m)
      emit skipped
    }
  }
  outputs { sweep_status: swept.status, reclaimed_bytes: swept.reclaimed_bytes, receipt_digest: swept.receipt_digest }
}
```

#### C. `workflows/fix_afl_gap_publish.afl` (Wave 2+, `afl/ir@8` — Head/Destination Bound & Feasibility-Clamped)

```afl
afl 1
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

workflow fix_afl_gap_publish {
  inputs { repo_ref: git.RepoSlug within policy.allowed_repos, delivery_receipt_ref: Text, sponsor_principal: Principal within policy.owners }
  policy { allowed_repos: List<git.RepoSlug>, owners: List<Principal>, target_branch: git.Branch }
  limits { max_active_wall: 1h, max_wall: 48h, max_cost_usd: 5 }

  step receipt_meta = call git.load_delivery_receipt@1(repo_ref: in.repo_ref, delivery_receipt_ref: in.delivery_receipt_ref, timeout: 1m)
  step verified = call git.verify_delivered_worktree@1(repo_ref: receipt_meta.verified_repo, delivery_receipt_ref: in.delivery_receipt_ref, expected_head_sha: receipt_meta.proposed_head_sha, expected_tree_digest: receipt_meta.tree_digest, expected_diff_digest: receipt_meta.diff_digest, timeout: 2m)
  require(verified.matches_sealed_commit == true)

  step pub_decision = decide(
    prompt: "Authorize PR publication (separate from merge) for verified commit and destination?"
    subject: { sponsor_principal: in.sponsor_principal, target_repo: verified.verified_repo, target_branch: policy.target_branch, base_sha: verified.base_sha, proposed_head_sha: verified.proposed_head_sha, proposed_tree_digest: verified.tree_digest, diff_digest: verified.diff_digest, governance_proof: verified.governance_proof_digest, verify_digest: verified.verify_digest, review_digest: verified.review_digest }
    choices: ["open_pr", "reject"]
    on_timeout: "reject"
    quorum: 1 of policy.owners
    allow_self_approval: false
    sole_owner_interactive_fallback: true
    expires: 12h
  )

  step outcome = branch(pub_decision.choice) {
    "open_pr" => {
      step pr = call github.open_pr_with_report@2(repo_ref: verified.verified_repo, sponsor_principal: in.sponsor_principal, base_sha: verified.base_sha, target_branch: policy.target_branch, delivery_receipt_ref: in.delivery_receipt_ref, opt_certificate_digest: none, expected_head_sha: verified.proposed_head_sha, expected_tree_digest: verified.tree_digest, expected_diff_digest: verified.diff_digest, approval_receipt: pub_decision.receipt, timeout: 5m)
      step ci = call github.wait_checks@2(repo_ref: verified.verified_repo, pr_number: pr.pr_number, expected_base_sha: verified.base_sha, expected_head_sha: verified.proposed_head_sha, timeout: 5m, suspend_timeout: 12h)
      require(ci.merge_eligible == true)
      step merge_decision = decide(
        prompt: "Authorize CAS merge of CI-green verified PR commit?"
        subject: { sponsor_principal: in.sponsor_principal, target_repo: verified.verified_repo, target_branch: policy.target_branch, pr_number: pr.pr_number, base_sha: verified.base_sha, pr_head_sha: verified.proposed_head_sha, tree_digest: verified.tree_digest, ci_evidence_digest: ci.evidence_digest }
        choices: ["merge_pr", "leave_open"]
        on_timeout: "leave_open"
        quorum: 1 of policy.owners
        allow_self_approval: false
        sole_owner_interactive_fallback: true
        expires: 12h
      )
      step merge_out = branch(merge_decision.choice) {
        "merge_pr" => {
          step m = call github.merge_cas@2(repo_ref: verified.verified_repo, pr_number: pr.pr_number, before_oid: verified.base_sha, expected_head_oid: verified.proposed_head_sha, ci_evidence_digest: ci.evidence_digest, approval_receipt: merge_decision.receipt, timeout: 5m)
          emit m.status
        }
        _ => {
          step n1 = call notify.send_all@1(recipients: policy.owners, message: "PR #" + pr.pr_number_text + " left open.", timeout: 30s)
          emit "left_open"
        }
      }
      emit merge_out
    }
    _ => {
      step n2 = call notify.send_all@1(recipients: policy.owners, message: "Publication not authorized.", timeout: 30s)
      emit "rejected"
    }
  }
  outputs { publication_status: outcome, proposed_head_sha: verified.proposed_head_sha, tree_digest: verified.tree_digest }
}
```

*Standing Autonomy Grant unattended path (`2026-12-29` owner directive, §4.2):* The workflow
listing above shows the **interactive-approval** variant (`AuthorizationProof::HumanReceipt` via
`decide`). When `fix_afl_gap_publish` (or any admitted cron workflow such as `green_ci`,
`flaky_test_autofixer`, `bugfix`, `implement`) is admitted under a live, unrevoked `afl-trust/2`
**Standing Autonomy Grant** whose scope covers the target repository, non-Ring-0 paths, and
rolling budget, the host coordinator mints exact-subject **`StandingGrantAuth@1`** tokens
(`AuthorizationProof::StandingAuth`) directly for `open_pr_with_report@2` (after `verify_delivered_worktree@1`)
and for `merge_cas@2` (immediately after `wait_checks@2` returns `ci.merge_eligible == true`),
bypassing the interactive `pub_decision` / `merge_decision` pauses while enforcing identical live
`af/revocation-floor@1`, rolling-budget, and `ci.evidence_digest` verification at the broker sink.
Interactive `decide()` remains mandatory for non-standing-grant runs, Ring-0 mutations, and
excluded high-risk operations.

*Publication-subject failure contract (`B42`):* When `pub_decision` resolves `"rejected"` (or
expires before `open_pr_with_report@2` executes), or when `StandingGrantAuth@1` issuance fails
closed **before** `open_pr_with_report@2` executes (e.g., revoked signer or exhausted rolling
budget), the dispatcher records
`PublicationFailedOrAbandoned(PreparedCommit { head_sha: verified.proposed_head_sha, tree_digest:
verified.tree_digest, diff_digest: verified.diff_digest }, reason)` and
`HoldOnPublicationFailure(PreparedCommit { ... }, reason)` with no PR number fabricated. If
`open_pr_with_report@2` produces an ambiguous reply, it records
`DispatchedPrCreation { creation_reservation_key, head_sha: verified.proposed_head_sha, pr_identity:
"uncertain_pending_reconcile" }` until authenticated GitHub inspection resolves the reservation to
`ResolvedPr` or `ReleasedVerifiedNoOp` (§3.2.2). Once `open_pr_with_report@2` succeeds and confirms
`pr.pr_number` (entering `PrOpen`), any subsequent failure—including `StandingGrantAuth@1` issuance
failure (revocation, stale `trust_serial`, or rolling-budget exhaustion) before `merge_cas@2`, CI
failure, or PR expiry—preserves the confirmed PR identity by recording
`PublicationFailedOrAbandoned(ResolvedPr { pr_number: pr.pr_number, head_sha:
verified.proposed_head_sha }, reason)` and `HoldOnPublicationFailure(ResolvedPr { ... }, reason)`,
never downgrading `PrOpen` back to `PreparedCommit`.

### 3.5 Authenticated Bootstrap & Hosted-Dispatch Bridge, 8-Class Manifest & Deadlock-Free 5-Step Rollback

1. **Authenticated Bootstrap & Pre-Activation Hosted-Dispatch Bridge (`v0.16.0` G0 -> Wave 0 ->
   Wave 1 -> Wave 2):**
   - **Genesis profile:** The first G0 PR uses the existing `ADR-0142` native implementation and
     verification Task route, stock CI and `rc.13` `afl-trust/1` with inspected `afl/signed-decision@3`
     owner assent. That PR adopts the charter and the closed Genesis profile. The exact-subject
     seed ceremony uses stock explicit self-approval only for the protected, digest-pinned seed
     gate with an authenticated originating request. The guard verifies the signed decision's
     choice, plan, requester, base and deadline against the inspected invocation before consuming
     `af/genesis-admission@1`. This signed admission binds exact executable/inputs, one job and
     consumption domain, consumer, effect and cost ceilings, nonce and deadline. The root guard
     verifies and consumes it with the Genesis WAL and trust snapshot, independently of §3.3.
   - **G0 protected enrollment PR:** Using the stock route and signed owner inspection again,
     enroll the scoped Genesis report and dispatch signer keys, protected verifier/authority
     identities, job identity policy and executable digests. Deploy the digest-pinned root helpers
     from the merged revision, including the schema/dossier helpers and seed workflow in §2.3.
     Subsequent Genesis PRs retain the native gate plus `af/genesis-evidence@1`, which binds the
     consumed admission, original Requirements, exact base/head/tree/diff, selected native Tasks
     and Attempts, frozen verification, independent review, governance evidence and native report.
   - **W0 and W1 prerequisites PRs:** Run the Genesis native pair for #1510 and the W0 additions.
     Cut the conditional Wave-0 release by inspected Genesis admission for `make release` and `release.yml`. Merge W1
     prerequisites under the same profile, placing v2 trust with enrolled report signers, catalog,
     classifiers, decision/waiver support, `afl-run-report@2`, and the new verifier in protected revision `P`.
     Keep Genesis contribution enforcement while deploying those prerequisites in shadow mode.
   - **Pre-activation release:** From the protected W1 release workflow in `P`, cut the conditional Wave-1 release using
     `GAP-G0-REL-W1`, a Genesis admission restricted to the exact release and write manifest.
     G0 `issue-dispatch` and its fixed-schema receipt bridge use a root-controlled, independently
     authenticated verifier/grant service with an identity pinned by the enrollment PR. The service
     validates the enrolled issuer key and hosted job identity against `P`, checks the live Genesis
     lease and fence in the sole Genesis WAL, and grants only the per-write obligations in §6.2.
     A candidate workflow cannot select the service, credentials or authority backend.
   - **First enforcing commit `E`:** Deploy the `P` verifier and verified Wave-1 bundle, trust and
     catalog outside candidate control. While Genesis is live, prepare and qualify the activation-only
     PR through the Genesis profile. The owner signs `af/genesis-cutover@1` binding repository,
     protected ref, PR number, exact base `P` and head OIDs, Genesis evidence, deployment proof,
     bundle/trust/catalog, expected and target gate configuration digests, enrolled controller
     identity, nonce and deadline. The controller reserves it once in its independent WAL before
     G-H1. This authority belongs only to the protected controller and cannot launch a job.
     Under the closed barrier, require G-H4's verified import receipt and current subject, authority
     and deadline. Consume the reserved transaction to perform only two ordered mutation slots:
     CAS-merge that PR against `P` and its approved head, and CAS-install the approved gate
     configuration bound to the verified resulting merge SHA `E`. Journal each slot before dispatch.
     Resolve lost replies by authenticated PR, ref and gate reads. Retry only an exact verified
     no-op with live authority. Drift, ambiguity or expiry holds the barrier closed. A fresh owner
     authorization may reserve only the reconciled unfinished slot against the observed state.
     Record both outcomes in a signed settlement receipt and verify deployed enforcement at `E`
     before enabling ordinary Wave-1 admissions. PRs targeting bases at or after `E` require
     §6.2 Routes 1–3. Outstanding Genesis PRs must rebase and requalify.
   - **W1 -> W2:** Built natively via `aflip_design_and_challenge.afl` +
     `fix_afl_gap.afl` (8-link Route 1); PR publication and Wave-2 `release.yml` dispatch
     execute via `af-legacy-broker` + Wave-1 `af-waiver-verify issue-dispatch` under
     `GAP-W1-PUB-01` & `GAP-W1-REL-01` per-job leases. Before shipping Wave 1, deploy the protected
     SQLite selector writer and exact-subject promotion verifier from `P`. After the release cut,
     the owner separately approves `GAP-W1-PROMOTE-01`, a single-job §3.3 waiver bound to that
     writer and one selector slot for `Bundle(W2)`. Verify the release proof, governance and
     conformance and mint the ordinary promotion capability (§4.3) under this waiver. Apply the
     same fenced selector CAS in SQLite before opening W2 admission, and import the settlement
     during the normal SQLite-to-Etcd cutover. Verify the receipt before retiring the bootstrap
     leases and enabling `release_train.afl` for subsequent releases.
2. **Unified Bundle Selector (`af/project-selection@1`) & 8-Class `ActiveEntityManifest@1`:**
   - Dispatch reads `/etc/af/projects/<id>/active-bundle.toml` (or Etcd
     `/af/v2/projects/<id>/active-bundle`). Before activating ANY entity, `crates/af` writes
     `ActiveEntityManifest@1` in `af/lineage-ledger@1` across **all 8 entity classes**:
     `workflow_run`, `pending_decision`, `blocked_intent`, `subrun_reservation`,
     `monitor_cluster_claim`, `authority_lease`, `pre_dispatch_effect`, and `remote_check_branch`.
   - The selector governs new admissions. Before activating a run or Task (including native or
     delegated Tasks, children and pending decisions), the coordinator publishes immutable
     `CapturedDispatchBinding@1` entries in the lineage ledger. Key them by project and run/Task
     ID, with decision IDs resolving through the parent run. Bind the verified bundle and binary
     digests, exact store namespace and schema, coordinator identity and captured pin or plan.
     Publish the bindings with the start obligation before exposing the IDs. Retries may recover
     an identical binding. Missing, conflicting or unverifiable bindings fail before any store open.
     Resolve resume, decide, wait, status, cancellation, reconciliation and Task-ID controls via
     that binding. Verify release bytes and live authority before dispatch and current coordinator
     fence before writes. Promotion never rewrites bindings. Retain captured binaries and their
     namespaces through outstanding settlement and the supported Task inspection retention period.

   ```json
   {
     "schema": "af/project-selection@1",
     "project_id": "PakhomovAlexander/afactory",
     "active_bundle_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000020",
     "active_bundle": {
       "schema": "af/release-bundle@1",
       "bundle_id": "BUNDLE-wave1-9a8b7c6d",
       "af_release_version": "0.16.2-wave1",
       "af_binary_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000021",
       "af_release_signer_key_id": "minisign:<PUBKEY_PLACEHOLDER>",
       "af_release_signature": "<SIG_PLACEHOLDER>",
       "trust_serial": 43,
       "trust_schema_version": "afl-trust/2",
       "status_schema_version": "afl/status@2",
       "ir_schema_version": "afl/ir@7",
       "store_schema_version": "afl/store@40",
       "lock_schema_version": "afl-lock/2",
       "policy_schema_version": "afl/policy@10",
       "sim_schema_version": "afl/sim-suite@3",
       "afl_trust_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000022",
       "afl_lock_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000023",
       "afl_policy_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000024",
       "afl_env_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000025",
       "project_config_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000029",
       "schedules_config_sha256": "sha256:000000000000000000000000000000000000000000000000000000000000002a",
       "coverage_catalog_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000026",
       "workflows_tree_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000027",
       "store_namespace": "stores/release-0.16.2-wave1-9a8b7c6d/",
       "previous_lkg_bundle_digest": "sha256:000000000000000000000000000000000000000000000000000000000000001f",
       "bundle_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000020"
     },
     "selection_decision_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000028"
   }
   ```

3. **Deadlock-Free 5-Step Restartable Rollback (`RollbackTransaction@1` WAL
   `/var/lib/af/rollback-journal.json`) & `af-lineage-reconciler`:**
   - From W1, `workflows/rollback_release.afl` stages the exact R1–R5 plan, obtains the owner
     decision and invokes `execute_release_rollback@1` through the protected host. Admit it on a
     verified management bundle outside the release scope fenced by R1. `rotate_project_trust.afl`
     stages and verifies the proposed trust and replacement bundle, binds the exact delta and
     selector to owner approval, then invokes `rotate_trust_cas@1`. For unbootable releases use §6.1.
   - **Step R1 (`QuiesceAndRevokeLeases`):** Persist `rolling_back` in WAL + active backend; revoke
     all `vN+1` worker, waiver, subrun, claim, hosted-dispatch/write, and canary leases; refuse new
     `ActiveEntityManifest@1` entries (`E_RELEASE_FENCED`). Fence remote dispatch and drain local
     connector sockets/cgroups. Retain the independent supervisor's receipt settlement capacity
     and the pre-reserved recovery domain for existing obligations (§§4.3–4.4).
   - **Step R2 (`FenceAndSettleViaReleaseIndependentReconciler` — BEFORE Zero-Active Barrier &
     Backend Export):** Standalone root binary **`/usr/local/sbin/af-lineage-reconciler`** (reading
     ONLY schema-immutable `@1` ledgers; **never** opening `afl/store@20..24`, succeeding even when
     `Bundle(vN+1)` cannot boot) fences all active `vN+1` entities across all 8
     `ActiveEntityManifest@1` classes, cancels `pending_decision`, and refunds only tranches proved
     unused and unattached to any dispatched child. Child claim, grant and start obligation move
     together under a fence until §4.4 settlement. A claim without a child can requeue after a
     coordinator CAS proves no dispatch committed and old dispatch authority is fenced. Execute
     Remote Check cleanup and approved compensation through the reserved §4.3 recovery domain.
     Settle interrupted runs/intents where evidence permits and transfer unresolved subjects and
     mutation reservations under `UnsettledEntityFence@1`. Retire only settled manifest entries.
   - **Step R3 (`VerifyRevocationContinuityTransferStateAndInstallShim`):**
     - At R3 and again at the R4 selector CAS, require the current authenticated §1.4 floor,
       rollback trust-serial minimum and non-revoked keys and principal epochs for the binary
       signer, trust signers and all target trust identities. A trust-only revocation may require
       an approved trust rotation. A revoked binary signer requires independently authorized
       replacement bytes or a new release attestation over independently verified exact bytes,
       signed under live release authority and bound to fresh conformance and rollback approval.
     - On Wave 2 (Etcd `v2`) -> Wave 1 (SQLite): Fence Etcd `/af/v2/guard`, export **every `@1`
       ledger table in full** (`af/authority-ledger@1`, `af/revocation-floor@1`, all
       `af/lineage-ledger@1` tables including `ActiveEntityManifest@1`, 4-record
       `afl/blocked-intent@1`, `BusinessMutationReservation@1`, `PreDispatchEffectRecord@1`,
       `UnsettledEntityFence@1`, `ClusterClaimQueue@1`, `af/holdout-ledger@1`,
       `af/activation-ledger@1`, `af/opt-capture-index@1`) into SQLite in one `IMMEDIATE`
       transaction, and verify exact row-count + canonical SHA-256 table digest parity.
     - On Wave 1 -> Wave 0: Confirm `active_non_fenced_count == 0` (settled or fenced in R2, avoiding
       deadlock), sync `af/revocation-floor@1`, grants, `BusinessMutationReservation@1`, and
       `UnsettledEntityFence@1` into `/var/lib/af/pre-wave1-guard.sqlite`, and activate root
       **`/usr/local/sbin/af-pre-wave1-fence-shim`** enforcing those fences and revocations
       **before** selector activation.
       Install the independent recovery-only guard (§6.4) before the swap. Keep all ordinary
       dispatch fenced, including fresh work with previously unseen identities and resources.
       Continue the protected admission intake and the post-`E` hosted contribution gate.
   - **Step R4 (`AtomicBundleSelectorSwap`):** Atomically swap `af/project-selection@1` to
     `Bundle(vN)` + `fsync`.
   - **Step R5 (`VerifyDestinationAndUnquiesce`):** Verify `Bundle(vN)` + shim/ledger enforcement,
     including exact transfer of pending child/recovery records and exclusive settlement ownership
     to one supervisor or recovery executor. Verify the destination rejects reuse of every fenced
     claim and resource and can consume the transferred settlement receipts.
     Before general admission, demonstrate denial of fresh unparented commands on CLI, worker,
     broker and hosted ingress, including new identities and resources. Verify covered-route
     handling and positive gap intake with owner notification and queued Fix-Before-Run, verify
     authorized independent recovery slot execution and receipt settlement, and verify the
     post-`E` contribution gate still rejects a native-only report on a protected subject.
     Verify successful fresh AFL admission and per-job waiver consumption under the current floor.
     Commit `RollbackTransaction@1(Completed)` and lift `rolling_back` only after all proofs pass.
     A pre-W1 destination without equivalent positive admission stays recovery-only. Restore a
     verified enforcing bundle through an exact §6.1 recovery transaction before reopening.
4. **Four-Tier Ladder:** **Tier 0:** LKG `Bundle(vN)` + `af-waiver-verify` +
   `af-lineage-reconciler`. **Tier 1A/1B/1C:** `fix_afl_gap_seed` (+ `af-genesis-seed-runner`) ->
   `aflip_design` + `fix_afl_gap` -> `+ fix_afl_gap_publish`. **Tier 2:** Waived `af task`
   (`max_runs: 1`, `<= 48h`, 8-link Route 2). **Tier 3:** Rollback or clean-LKG host
   (`Bundle(vN-1)`) 8-link Route 1/2 + `afl/recovery-attestation@1` (§6.2).

---

## 4. AFL Language, Stdlib, Trust & Runtime Extensions

### 4.1 Crate-Level Extension Architecture

| Crate | Wave-Scoped Additions | Purity & Dependency Invariants |
| :--- | :--- | :--- |
| **`crates/afl-lang`** | W0: `schema`, `workspace_access: readonly`, `afl-lock/2`. W1: `afl-trust/2`, `isolated_worktree`, `workspace_cap`, `Receipt<Decide>`, `decide` `on_timeout` + `sole_owner_interactive_fallback`, `AcceptedProposalCap`. W2: `run_subworkflow_sync@1`, `dispatch_claimed_child_cas@1`, `monitor(poll(cursor)/epoch)`, `sublimit_scope`. W3: top-level `memory`, `for_batch`, `exit_revise`. | `unsafe_code = "forbid"`, 0 proc-macros, 0 async, 0 `af-telemetry`. |
| **`crates/afl-ir`** | Freezes `afl/ir@6..9` (`@5` shipped in `0.16.0`), `afl/policy@10..11`; Gates 1–7 (`pc_trust`, `afl-trust/2` sole-owner & complete package ceiling check, `on_timeout ∈ choices`, pure WASM `batch_size <= 256`, `allowed_leaf_commands`, `@af/task@1/run_pipeline@1` active ban, `memory` holdout-write ban [`E_HOLDOUT_MEMORY_WRITE_FORBIDDEN`]). | Pure sync verifier & `~_obs` optimizer; 0 async, 0 `af-telemetry`. |
| **`crates/afl-engine`** | Per-release `afl/store@39..42` (`@38` shipped in `0.16.0`; historically `@20` in `rc.13`); pure `AflReducer::apply`; prospective `on_decision_requested` $S_{\text{std}} \cup S_{\text{sole}}$ check + consumption `on_decision_submitted` `afl/auth-challenge@1` check; headroom-clamped `decide` timeout (`Optional<Receipt<Decide>>`); dual-clock (`CLOCK_BOOTTIME >= 100500` ppm + UTC); `ManifestRef<T>`. | Pure sync state reducer; 0 network, 0 async, 0 `af-telemetry`. |
| **`crates/afl-sim`** | W0: `afl/sim-suite@2` (shipped in `0.16.0`); W1: `afl/sim-suite@3` (`capability_fixtures`, binary Git tree/patch `artifact_fixtures`, RFC 8032 test keyring); W3: `afl/sim-suite@4` (Arrow IPC binary stream validation + opt capabilities); `sim-from-trace`; same-PR parity gate. | Sync virtual clock; 0 placeholder bypass; 0 `af-telemetry`. |
| **`crates/af-connector`** | `openat2` readonly & hygiene sandboxes; live `WaiverInvocationLease` + `af/revocation-floor@1` check; reversible-only default `CanaryEffectCeiling`; 8-class `ActiveEntityManifest@1` + atomic pre-dispatch `BusinessMutationReservation@1`; all `@std/*`, `@af/*`, `@ext/*` packs in `CLONE_NEWNET` sandboxes. | 0 async, 0 `af-telemetry`; scrubbing via `af-redact`. |
| **`crates/af-redact`** | Fail-closed secret/token/PII/reasoning scrubbing across gap reports, observations, archives, `memory`, and logs. | Zero external dependencies. |
| **`crates/af-contracts`** | `af/callback@2` SQLite tables (`gap_notification_outbox`, `H_redelivery`, detached `minisign` payloads, emergency hold requests). | Sync SQLite; 0 async. |
| **`crates/af-gateway`** | Async webhook/Telegram ingress & stateless JIT hosted-write RPC proxy (`H_redelivery`, `max_clock_width_ms`); holds **0** signing keys; writes **only** `af/callback@2` SQLite. | Isolated async binary; 0 Etcd/store/ledger write access. |
| **`crates/af`** | Sole telemetry/archive bridge, sole `--drain-callbacks` consumer, sole `--activation-watchdog` & dedicated Stage-7A Etcd `v2` writer; `af-admission`; `af-gap-remediator`; `af/project-selection@1`; cross-release `@1` ledgers; `implementer.rs` (`afl-env/3`); `af-waiver-verify`, `af-lineage-reconciler`, `af-legacy-broker`. | 100% synchronous CLI & host coordinator. |

### 4.2 Language, Type-System & Complete Signed `afl-trust/2` Contract

Closed `schema` records compile to RFC 8785 JCS `schema_digests` in `afl-lock/2`. `@std/agent@1`
outputs stay `TaskOutput`. Capabilities (`AttemptWorktreeCap`, `Receipt<Decide>`,
`StandingGrantAuth@1`, `AcceptedProposalCap`, `ConfirmedOptPlanCap`, `HoldoutDisclosureCap`,
`CertifiedRolloutCap`, `ReleasePromotionCap`, `ClaimToken`, `DeliveryReceipt`,
`SnapshotDeliveryReceipt`, `AutoRollbackCapability`, `RingProof`, `WaiverInvocationLease`) are
host-minted `VerifiedOp` tokens.

**Dual Authorization Proof (`AuthorizationProof`):**
- `decide` with `on_timeout` returns `{ choice: Text, timed_out: Bool, receipt: Optional<Receipt<Decide>> }`.
- For unattended cron/event workflows admitted under an active `afl-trust/2` **Standing Autonomy
  Grant**, the synchronous host coordinator/broker mints a short-lived, exact-subject
  **`StandingGrantAuth@1`** token binding `(grant_digest, trust_serial, live_revocation_floor_rev,
  rolling_budget_reservation_id, dual_clock_expires_at, exact_subject_digest,
  required_evidence_digest)` after verifying live `af/revocation-floor@1` head evidence, unexhausted
  rolling budget, non-Ring-0 scope, and required check/rollout evidence.
- Mutating publication, merge, and Ring-2 workflow-pin rollout sinks (`open_pr_with_report@2`,
  `repair_pr_metadata@2`, `merge_cas@2`, `activate_bounded_canary@1`, `promote_workflow_pin@1`)
  plus unattended Ring-2 optimizer trial/disclosure/snapshot/commit steps (`run_paired_dev_trial@1`,
  `reserve_holdout_disclosure@1`, `deliver_verified_snapshot@1`, `prepare_commit_from_snapshot@1`)
  accept `AuthorizationProof = HumanReceipt(Receipt<Decide>) | StandingAuth(StandingGrantAuth@1)`
  and fail closed (`E_AUTHORIZATION_PROOF_REQUIRED`) if neither a valid `HumanReceipt` nor an
  eligible exact-subject `StandingAuth` is supplied.
- **Strict Exclusions (Human-Only / Deferred):** Ring-0 mutations (trust roots, CI verifiers,
  budget caps, holdout vault), signed binary **`ReleasePromotionCap`** authority (`promote_bundle@1`),
  break-glass overrides, and non-standing-grant interactive workflows **strictly require
  `HumanReceipt(Receipt<Decide>)`** (`E_HUMAN_RECEIPT_REQUIRED`). Ring-1 meta-optimizer self-edit
  publication, merge, and pin activation remain **blocked** from `StandingAuth` until the owner
  explicitly resolves the deferred Ring-1 promotion vs. 24-hour veto policy (`PLATFORM-DESIGN.md` §5).

`afl-trust/2` declares **every** privileged package (`E_UNTRUSTED_PACKAGE` on unknown imports) and
is signed over `SHA256("af:trust:v2\0" || JCS_RFC8785(tagged(trust_body)))`:

```toml
schema = "afl-trust/2"
serial = 43
identity_directory_digest = "sha256:0000000000000000000000000000000000000000000000000000000000000030"
revocation_floor_endpoint = "ledger:afactory-revocation-authority-v1"
sole_owner_interactive_self_approval = true # Gate 3 rejects unless active owners.len() == 1
holdout_authority_endpoint = "ledger:afactory-global-holdout-v1"
[owners.pakhomov]
key_id = "minisign:<PUBKEY_PLACEHOLDER>"
roles = ["owner", "opt_owner", "aflip_steward", "recovery_authority", "remote_check_operator"]
[packages]
"@std/agent@1" = { max_trust = "TaskOutput", attestations = [] }
"@std/notify@1" = { max_trust = "VerifiedOp", attestations = [] }
"@std/exec@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@std/etl_wasm@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@std/control@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/workspace@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/git@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/maintenance@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/task@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/gap@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/aflip@1" = { max_trust = "VerifiedOp", attestations = ["attested_independent_of", "attested_observation_of"] }
"@af/review@1" = { max_trust = "VerifiedOp", attestations = ["attested_independent_of"] }
"@af/scenario@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/enroll@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/github@2" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/pool@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/release@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/bench@1" = { max_trust = "VerifiedOp", attestations = ["attested_measurement_of", "attested_independent_of"] }
"@af/optimize@1" = { max_trust = "VerifiedOp", attestations = ["attested_measurement_of", "attested_independent_of"] }
"@af/opt-strategy-light@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@af/opt-strategy-heavy@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
"@ext/homelab_broker@1" = { max_trust = "VerifiedOp", attestations = ["attested_observation_of"] }
[standing_autonomy]
# Signed project-wide standing grant stanza (exact Tenant #1 ceilings & Ring-1 policy remain TBD pending owner sign-off)
enabled = true
grant_expires_at_utc = "2027-03-30T00:00:00Z"
allowed_workflows = ["green_ci", "flaky_test_autofixer", "bugfix", "implement", "fix_afl_gap_publish", "workflow_meta_improve"]
allowed_rings = ["product_non_ring0", "ring2"] # ring1 excluded until owner resolves deferred Ring-1 policy
rolling_ceilings = "TBD_OWNER_SIGN_OFF" # replaced by signed { window, max_runs, max_tokens, max_cost_usd } before Phase 1 activation
[trust_signature]
principal = "owner:pakhomov"
key_id = "minisign:<PUBKEY_PLACEHOLDER>"
signature = "<SIG_PLACEHOLDER>"
```

### 4.3 Complete Standard Library (`@std/*`), Domain Pack (`@af/*`) & Extension (`@ext/*`) Contract Table

| Pack & Declared Operations | Wave | Effect & Trust | Normative Contract |
| :--- | :--- | :--- | :--- |
| **`@std/agent@1`** (`run`) | Base | `read_only`/`sandbox_exec` (`TaskOutput`) | Binds `workspace_cap` for `isolated_worktree`; journals `selected_attempt_id` in host handle. |
| **`@std/notify@1`** (`send` [`Principal`], `send_all@1` [`List<Principal>`]) | Base/W1 | `external_notify` (`VerifiedOp`) | Scrubbed owner notification delivery & escalation via `af-contracts`. |
| **`@std/exec@1`** (`run`, `run_verified_leaf@1`) | Base/W1 | `sandbox_exec` (`attested_observation_of`) | `run_verified_leaf@1(..., candidate_tree_digest: Optional<Text>, candidate_diff_digest: Optional<Text>)` runs `allowed_leaf_commands` (`egress = []`). |
| **`@std/etl_wasm@1`** (`run_pure_wasm@1`) | W3 | `pure_compute` (`attested_observation_of`) | Deterministic fuel/memory-bounded pure WASM shard transform in `for_batch` (`<= 256`). |
| **`@std/control@1`** (`run_subworkflow_sync@1`, `claim_cluster_cas@1`, `extend_claim_for_decision_cas@1`, `dispatch_claimed_child_cas@1`, `settle_cluster_cas@1`) | W2 | `reconcilable_mutation`/`read_only` (`VerifiedOp`) | One `Txn` binds the deterministic child ID, `ChildBudgetGrant`, manifest, `ChildDispatched` claim and durable start obligation. Only the independent coordinator supervisor can activate and settle this obligation (§4.4). |
| **`@af/workspace@1`** (`list_files`, `read_file`, `search`) | W0 | `read_only` (`attested_observation_of`) | Symlink-free (`openat2`), snapshot-pinned repo inspection (masks `/var/lib/af-holdout-vault`). |
| **`@af/git@1`** (`resolve_branch@1`, `freeze_verifier_closure@1`, `prepare_isolated_worktree@1`, `seal_candidate@1`, `deliver_sealed_worktree@1`, `prepare_commit_from_snapshot@1`, `record_delivery_rejection@1`, `load_delivery_receipt@1`, `verify_delivered_worktree@1`, `apply_patch`) | W1/W3 | `read_only`/`sandbox_exec`/`local_state_write` (`attested_observation_of`) | `deliver_sealed_worktree@1` delivers commit `proposed_head_sha` + closed `DeliveryOutcome` + 8-link `<!-- afl-run-report@2 ... -->`; **`prepare_commit_from_snapshot@1`** (W3) materializes a separately authorized (`AuthorizationProof`) deterministic commit `proposed_head_sha` from an uncommitted Task-ID `SnapshotDeliveryReceipt@1` prior to PR publication. |
| **`@af/maintenance@1`** (`plan_hygiene_sweep@1`, `execute_hygiene_plan@1`, `record_hygiene_skip@1`) | W1 | `read_only`/`local_state_write` (`attested_observation_of`) | `openat2` worktree & `target/` sweep excluding protected roots, live `ActiveEntityManifest@1`/lock/`AttemptWorktreeCap` runs, preserved Task-ID Snapshots, and unmerged worktrees (`E_LIVE_OR_PRESERVED_SANDBOX_EXCLUDED`); write-ahead `HygieneSweepJournal@1` + crash recovery. |
| **`@af/gap@1`** (`record_and_escalate@1`, `load_and_verify@1`, `verify_waiver@1`, `consume_waiver@1`, `advance_intent_state@1`, `collect_friction_corpus@1`, `stage_and_check_proposal@1`) | W1/W2 | `local_state_write`/`read_only` (`VerifiedOp`) | Uses the §3.2 transition implementation. Corpus collection reads the supervisor-settled queue. `stage_and_check_proposal@1` persists a `90d` bytestore draft (`af lang gap show-draft`). |
| **`@af/aflip@1`** (`classify_requirements@1`, `classify_change_governance@1`, `capture_design_plan@1`, `seal_design_document@1`, `run_design_stage@1`, `verify_acceptance_chain@1`, `mint_accepted_cap@1`, `verify_implemented_subject@1`) | W1 | `read_only`/`sandbox_exec`/`local_state_write` (`attested_independent_of`, `attested_observation_of`) | Uses provisional Requirements classification, then protected Requirements-plus-sealed-diff classification. Captures and verifies the authoritative design Task graph and issuer delegation in §6.5. Only the host may select Attempts and mint acceptance. |
| **`@af/review@1`** (`run_independent_pair@1`, `bridge_finding_set@1`) | W1 | `read_only` (`attested_independent_of`) | Cross-provider review (`ADR-2026-11-28`) + `FindingSet@1` bridge. |
| **`@af/scenario@1`** (`ingest_occurrence@1`, `prepare_remote_check_plan@1`, `await_and_collect_remote_check@1`, `verify_remote_check_evidence@1`, `stage_scenario_publication@1`, `publish_scenario_artifact@2`) | W1/W2 | `read_only`/`local_state_write`/`reconcilable_mutation` (`attested_observation_of`) | Uses the operator-approved gate PR sequence below for `ADR-0140`. `ADR-0274` Scenario publication consumes its own `BusinessMutationReservation@1`. |
| **`@af/enroll@1`** (`issue_challenge@1`, `verify_enrollment_proof@1`, `stage_trust_update@1`) | W2 | `local_state_write` (`attested_observation_of`) | Personal Codex subscription/credential enrollment (`ADR-2026-12-20`) & `afl-trust/2` key enrollment for `enroll_principal.afl`. |
| **`@af/task@1`** (`verify_task_profile@1`, `export_report@1`, `run_pipeline@1` [waived/Tier-2 only]) | W1 | `sandbox_exec` (`attested_observation_of`) | `run_pipeline@1` banned in active workflows (`E_LEGACY_PIPELINE_WRAPPER_FORBIDDEN`). |
| **`@af/github@2`** (`open_pr_with_report@2`, `repair_pr_metadata@2`, `push_remote_check_branches@2`, `open_remote_check_pr@2`, `inspect_remote_check_pr@2`, `close_remote_check_pr@2`, `cleanup_remote_check_branches@2`, `derive_validation_plan@2`, `collect_validation_check@2`, `seal_validation_evidence@2`, `wait_checks@2`, `merge_cas@2`, `dispatch_hosted_workflow@2`, `poll_ci_slo_window@2`) | W2 (W1 `af-legacy-broker` provides qualified `open_pr_with_report` & `repair_pr_metadata` prerequisite before read-only `pr-report.yml` cutover) | `reconcilable_mutation`/`read_only`/`suspend_wait` (`VerifiedOp`) | Uses live revocation, `AuthorizationProof` (`HumanReceipt` or eligible `StandingGrantAuth@1`), and per-write reservations. Ordinary publication and merge enforce eight-link evidence and the `ADR-0268` predicate (one block iff applicable). `wait_checks@2` takes the exact PR and base/head and returns `merge_eligible` plus the current evidence digest. `merge_cas@2` independently revalidates that digest under the guarded merge predicate in §6.2. Gate PRs use the `ADR-0140` two-ref contract below. Hosted dispatch binds the immutable write manifest. |

**Remote Check contract (`ADR-0140` two-ref compliant):** The protected pipeline declares the hosted
check, workflow identity and trigger. Strictly preserving `ADR-0140` (lines 124–134 and 205–209),
the plan and operator decision bind those values, repository, exact Snapshot-derived base and head
commit OIDs, tree/diff, deadline, and the **two authorized Task-owned refs**
`refs/heads/af-gate/<task-id>/base` and `refs/heads/af-gate/<task-id>/head` (never pushing any
other ref, never `--force`, never `+` refspecs; any future switch to a single-ref protocol requires
a separate superseding ADR before activation). Before the atomic two-ref push, journal both ref
reservations and their inevitable cleanup obligations in the `remote_check_branch` manifest entry.
Push both Snapshot-derived commits atomically (`git push --atomic --porcelain --no-verify`) to
`af-gate/<task-id>/{base,head}` and create one distinct draft gate PR from `af-gate/<task-id>/head`
to `af-gate/<task-id>/base` using the same plan. Creation uses only host-rendered gate identity plus
applicable lines/quarantine metadata. The inspector authenticates the creator and reservation via
the coordinator, never a PR body marker alone. `inspect_remote_check_pr@2` supplies the resolved PR
number and exact gate base/head to the check waiter. Verify the declared workflow, event, check-run
identity and `refs/pull/<n>/merge` parents/candidate tree proof per `ADR-0140`. Any drift
invalidates the receipt. Deliver the result only through `verify_remote_check_evidence@1`. The gate
PR is permanently ineligible for merge or promotion. Close it before conditional deletion of **both**
`af-gate/<task-id>/head` and `af-gate/<task-id>/base` at their expected OIDs. Atomic two-ref push,
PR creation, PR close, head-ref deletion, and base-ref deletion each have distinct durable mutation
keys. Recovery resolves ambiguous responses by authenticated lookup using the two reserved gate
refs and creator; it adopts only a uniquely matching orphan PR, then closes and deletes both refs
idempotently on failure, cancellation or expiry. Ambiguity fences reuse and alerts the operator.
Keep the manifest active until the gate PR is closed and both gate refs are verified absent.

Before the first forward write, the W1 broker and W2 connector require the signed operator plan
to authorize separate `af/recovery-obligation@1` slots in the cross-release lineage ledger and
reserve their mutation identities and settlement capacity. The protected, release-independent
`af-lineage-reconciler` is the sole recovery consumer, with separate host-brokered write authority.
R1 and operator execution expiry leave these slots usable until verified settlement. They permit
only conditional close of the authenticated gate PR bound to repository, both reserved gate refs
(`af-gate/<task-id>/{base,head}`), base/head OIDs and creation reservation, followed by conditional
deletion of `af-gate/<task-id>/head` and `af-gate/<task-id>/base` at their expected OIDs. Any other
planned compensation likewise needs its own signed exact inverse, expected resource version and
ceiling reserved before the forward effect. Recovery rechecks live authority and consumes the named
slot at dispatch. A lost reply requires authenticated inspection before another attempt, and retry
requires a verified no-op and remaining bounded authority. Transfer pending slots, receipts and
reservation fences through R3 and verify destination enforcement in R5. Revoked authority or
ambiguous subjects remain fenced for exact reauthorization or proof of settlement.

| **`@af/pool@1`** (`reserve@1`, `dispatch@1`, `settle@1`, `inventory@1`, `resolve_canary_envelope@1`, `acquire_activation_fence@1`, `run_shadow_dry_run@1`, `activate_bounded_canary@1`, `release_activation_fence@1`) | W2/W3 | `reconcilable_mutation`/`read_only` (`VerifiedOp`) | Rollout ops require **`CertifiedRolloutCap`** (re-verifying closure & ring at every sink); enforce **reversible/read-only default `CanaryEffectCeiling`** (`E_CANARY_IRREVERSIBLE_EFFECT_FORBIDDEN`), remaining-wall + `2h` settlement headroom check, and pre-traffic durable `AutoRollbackCapability` installation in `af/activation-ledger@1` supervised by `--activation-watchdog`. |
| **`@af/release@1`** (`stage_rollback_plan@1`, `execute_release_rollback@1`, `stage_trust_rotation@1`, `rotate_trust_cas@1`, `verify_release_proof@1`, `authorize_promotion@1`, `promote_bundle@1`, `mint_human_ring2_pin_cap@1`, `mint_optimizer_ring2_pin_cap@1`, `promote_workflow_pin@1`, `promote_ring1_meta_pin@1`, `cut_rc@1`, `stage_bundle@1`, `stage_aflip_availability_pr@1`, `rollback_bundle@1`) | W1 authority and selector ops, W2 train, W3 canary | `read_only`/`reconcilable_mutation` (`VerifiedOp`) | Binary release promotion (`promote_bundle@1` via `ReleasePromotionCap`) and trust/rollback ops strictly require `HumanReceipt(Receipt<Decide>)`. Ring-2 workflow-pin activation (`promote_workflow_pin@1`) consumes a distinct **`WorkflowPinActivationCap`** minted via either (a) `mint_optimizer_ring2_pin_cap@1` (for optimizer-authored Ring-2 changes: requires `CertifiedRolloutCap` + verified canary receipt + `AuthorizationProof`) or (b) `mint_human_ring2_pin_cap@1` (for human-authored Ring-2 PRs: requires verified `MergeReceipt` + protected-base CI/Ring-2 proof + `AuthorizationProof`, without requiring optimizer `HoldoutCorpus` `CertifiedRolloutCap`), advancing only the project's Ring-2 workflow-pin closure without changing the signed `af` binary. Ring-1 meta-optimizer pin activation uses a separate **`promote_ring1_meta_pin@1`** sink requiring `CertifiedRolloutCap` (`effective_ring == "ring1"` under frozen `Gen_k`) + verified canary receipt + `HumanReceipt(Receipt<Decide>)` (until owner resolves deferred Ring-1 policy). The W3 canary `rollback_bundle@1` retains its existing bounded `AutoRollbackCapability` path. |
| **`@af/bench@1`** (`run_paired_case@1`, `verify_fixture_suite@1`) | W3 | `sandbox_exec` (`attested_measurement_of`, `attested_independent_of`) | Interleaved `(B_i, C_i)` `CLONE_NEWNET` trials on matched `worker_fingerprint` hosts with **zero** holdout-ledger/vault credentials. |
| **`@af/optimize@1`** (`verify_confirmed_plan_and_admit@1`, `stage_and_verify_boundary@1`, `record_recoverable_skip@1`, `build_experiment_spec@1`, `run_paired_dev_trial@1`, `advance_dev_winner@1`, `finalize_dev_search@1`, `reserve_holdout_disclosure@1`, `run_sealed_holdout@1`, `evaluate_pareto@1`, `seal_and_verify_winner@1`, `emit_analysis_result@1`, `emit_recommendation_only_result@1`, `emit_rejected_result@1`, `deliver_verified_snapshot@1`, `finalize_without_delivery@1`, `select_top_gap_cluster@1`, `verify_snapshot_lineage@1`, `verify_result_for_rollout@1`) | W3 | Dev trials: `read_only`/`sandbox_exec`; **`reserve_holdout_disclosure@1` & `run_sealed_holdout@1`: `reconcilable_mutation`**; seal/Snapshot: `local_state_write` (`VerifiedOp`) | Enforces pre-qualified `ConfirmedOptPlanCap` (`$0` abort on drift), 4-valued boundary precedence, `MandatoryEvaluationUniverse@1` set-equality + 4x4 Pareto oracle, `PartitionCommitment@1` disjointness + single-use **`HoldoutDisclosureCap`**, uncommitted Task-ID **`SnapshotDeliveryReceipt@1`**, and 9-link **`CertifiedRolloutCap`** minting. |
| **`@ext/homelab_broker@1`** (`dispatch_op@1`) | W2 | `reconcilable_mutation` (`afl-ext/1` + `afl-ext/rpc@1`) | Pinned extension replacing `afl_lead_dispatch.py`. |

`release_train.afl` verifies the admitted build and merge receipts, the exact version, tag SHA and
binary hash, protected governance, bundle bytes and targeted conformance. It obtains human owner
approval (`Receipt<Decide>`) over those digests, project, expected selector and deadline, then calls
`authorize_promotion@1` to reserve a single-use **`ReleasePromotionCap`**. The host classifies the
exact effective closure delta and merge provenance under protected policy:
- **Signed binary / platform releases (`promote_bundle@1`):** Strictly require human-signed
  `ReleasePromotionCap` (and if adopting optimizer-derived changes, also `CertifiedRolloutCap` and
  a verified canary receipt). Unknown provenance refuses.
- **Ring-2 workflow-pin activations (`promote_workflow_pin@1`, §5.3C & `PLATFORM-DESIGN.md` §5):**
  Strictly scoped to Ring-2 workflow/prompt pin closures with zero binary/Ring-0/Ring-1 changes,
  consuming **`WorkflowPinActivationCap`** minted by one of two explicit producers:
  - *Optimizer-authored Ring-2 (`mint_optimizer_ring2_pin_cap@1`):* Requires verified `MergeReceipt`,
    `CertifiedRolloutCap` (`effective_ring == "ring2"`), passing reversible canary under
    `--activation-watchdog`, and `AuthorizationProof` (`StandingGrantAuth@1` or `Receipt<Decide>`).
  - *Human-authored Ring-2 (`mint_human_ring2_pin_cap@1`):* Requires verified `MergeReceipt`,
    protected-base CI + two-sided Ring-2 proof (`0` Ring-0/1 edges), and `AuthorizationProof`
    (`StandingGrantAuth@1` or `Receipt<Decide>`, with optional canary/watchdog when configured).
- **Ring-1 meta-optimizer pin activations (`promote_ring1_meta_pin@1`, §5.3C):** Strictly scoped to
  Ring-1 meta-optimizer closures (`effective_ring == "ring1"`), requiring `CertifiedRolloutCap`
  (frozen parent `Gen_k` + 100% planted-trap meta-corpus), passing reversible canary, and human
  `Receipt<Decide>` (blocked from `StandingGrantAuth@1` until the owner resolves the deferred
  Ring-1 policy).
All promotion paths use one fenced CAS consuming their respective capability, checking §1.4,
swapping the selector (full bundle for `promote_bundle@1`; Ring-2 workflow-pin closure for
`promote_workflow_pin@1`; Ring-1 meta-pin closure for `promote_ring1_meta_pin@1`) and clearing the
fence and any armed watchdog. Reconcile lost replies by the original slot and selector receipt.
### 4.4 Unified Provider `afl-env/3`, Non-Custodial Callback Drain & Dedicated Stage-7A Etcd `v2`

1. **Unified Provider `afl-env/3`:** `/etc/af/host-admission.toml` sets root ceiling; `afl-env/3`
   binds aliases to provider kind, `afl-harness@1` SHA-256, models, `max_lanes`,
   `allowed_workspace_access`, and role profile; `implementer.rs` enforces `afl-env/3 ∩ afl-trust/2
   ∩ afl/policy@10 ∩ host-ceiling`.
2. **Asymmetric Non-Custodial Callback Boundary (`af-gateway` -> `af/callback@2` -> `crates/af
   --drain-callbacks`):** `af-gateway` holds **zero** signing keys; synchronous `--drain-callbacks`
   verifies `H_redelivery` & `max_clock_width_ms`: Telegram chat auth may **only** acknowledge
   alerts or engage fail-safe `EmergencyHoldEngaged` (`/af/v2/hold/global`), whereas **releasing**
   any hold, approving any `decide`, rotating `afl-trust/2`, or signing any waiver requires a
   detached `[owners.*]` `minisign` signature passing live `af/revocation-floor@1`.
3. **Dedicated Stage-7A Etcd `v2` (`af/cluster-profile@2`):** Runs on a dedicated `control-01` Etcd
   cluster; sole writer `crates/af` under `/af/v2/guard` enforces atomic multi-key range
   comparisons, inconsistent-revision refusal (`E_ETCD_INCONSISTENT_REVISION`), MVCC revision & DB
   byte-quota pre-fence margins (`NOSPACE` guard), managed lease-expiry reserves, receipt-window
   recovery, bounded compaction, and `<= 64` ops / `<= 1 MiB` per `Txn` (chunking large holdout
   disclosures under an atomic `DisclosureBatchHeader` commit; fail-closed
   `E_CLUSTER_QUORUM_REQUIRED` on partition).
4. **Claimed child start and settlement:** The W2 `ClusterClaimQueue@1` freezes a durable start
   obligation with the same child ID, captured pin/inputs, claim generation, budget, start deadline
   and cancellation epoch in the dispatch `Txn`. The synchronous worker's independently restarted
   coordinator supervisor scans these obligations and terminal receipts even without monitor polls.
   Its authority and settlement capacity are reserved at dispatch and survive monitor exhaustion,
   cancellation and replacement. On restart, recover published redo then CAS `StartRequired` to
   `Starting` under the exact ownership fence. Idempotent child admission by captured child ID and
   grant recovers an existing journal/start receipt, or creates it once and publishes `Started`.
   The child cannot execute until that activation and grant are durable. An expired, cancelled or
   conclusively failed start fences activation first and verifies zero runnable child authority
   before the supervisor issues a signed failed-start receipt. An uncertain start keeps its claim
   until that proof or an authenticated child receipt is available. Cancellation of a started
   child requests a fenced drain and awaits its terminal receipt.
   Receipt settlement verifies issuer, child ID, pin, generation, grant and terminal state and
   atomically records final disposition, spend/refund and manifest retirement. `RetryablePending`
   requires this CAS with authenticated failed-start proof or a retry-eligible terminal receipt
   proving drain and effect settlement. Completed outcomes remain immutable. Duplicate receipts
   return the recorded result. During R1–R5 the same predicate applies: retain or transfer the
   claim, grant, start obligation and receipts under one fence with activation disabled. Only the
   independent supervisor's settlement authority survives the transfer. A worker lease lapse,
   monitor generation change or rollback cannot release an unsettled child or grant, including
   when the child stopped but its terminal receipt has yet to be consumed.

### 4.5 Planned Workspace Invariant Proofs & Conformance Verification Matrix

*Note:* The matrix below specifies **planned architectural conformance gates** enforced in CI upon
implementation of each wave:

| Invariant | Mechanical Enforcement | Planned Executable CI / Integration Gate |
| :--- | :--- | :--- |
| **1. 100% Sync Core** | Blocking OS I/O + system `curl` across 30 core crates. | `deny.yml`: `cargo deny` + `cargo tree` (`0` `tokio`/`axum`/`hyper`/`tonic`). |
| **2. Zero `af-telemetry` in `afl-*` & `af-connector`** | `crates/af` is sole telemetry bridge; `af-redact` has 0 deps. | `deny.yml`: `cargo tree -p afl-* -p af-connector -i af-telemetry` empty. |
| **3. `ADR-0145` Parity, 8-Class Rollback & Live Revocation** | Fresh `@N` per changed persisted/sim shape + 5-step deadlock-free rollback + `ProtectedBase ∩ af/revocation-floor@1`. | `binary_id(af::it)`: parity suite + unbootable Wave-2->Wave-1 & Wave-1->Wave-0 rollback drills + revoked-key rejection across PRs & bundles. |
| **4. Prospective Quorum, Exclusive Mutation & JIT Hosted Grants** | Prospective `S_std ∪ S_sole` vs. `afl/auth-challenge@1` consumption; pre-dispatch `BusinessMutationReservation@1`; `120s` JIT `afl/hosted-write-grant@1`. | `binary_id(af::it)`: single- & multi-owner quorum tests, concurrent connector/broker/hosted duplicate-write rejection, expired-parent GHA write rejection. |
| **5. Holdout Disjointness, Complete Universe & Untrusted Wall** | Pre-search `PartitionCommitment@1`, single-use `HoldoutDisclosureCap`, Ring-0 `MandatoryEvaluationUniverse@1`, `VerifiedOp`-only Pareto. | `afl-sim` (`afl/sim-suite@3`) + `binary_id(af::it)`: dev-case overlap rejection, omitted-gate/trap rejection, OTLP-off equivalence. |

---

## 5. Self-Optimization as an AFL Workflow (Meta-AFL Architecture)

### 5.1 Pre-Qualified `ConfirmedOptPlanCap`, Editable Scope & Cross-Release Capture Continuity

1. **Pin-Dispatched CLI Admission:** Adopts **`ADR-0104`** and narrows `ADR-0044` so Wave-3 `af self
   optimize` launches via `af/project-selection@1`. Later Task-ID controls use §3.5.2.
2. **Cross-Release Capture (`af/opt-capture-index@1` + `af/opt-archive@1`):** Freeze the signed
   Arrow IPC interchange before the first source release retires. In G0 use only stock `rc.13`
   report/output interfaces and independently supported external sources. W0–W2 ship a source-owned
   writer over each release's supported evidence interfaces. Export before retirement, seal the
   last prefix after drain, and require a verified handoff receipt or an owner-recorded missing range.
   Signed immutable manifests bind project, source release and identity, prefix watermarks,
   coverage and missing ranges, scrubbing profile and shard byte digests. Import idempotently by
   source and prefix from this interchange or independently supported external sources only.
   Never open an earlier Task/event store. Record irrecoverable history as incomplete and keep
   `--since` and `--all-history` coverage explicit. Pre-W3 shards are proposer context only.
   Required incomplete sources or corrupt shards fail closed (`E_OPT_REQUIRED_SOURCE_MISSING` /
   `E_OPT_SOURCE_CORRUPT`). Holdout data never enters `memory`
   (`E_HOLDOUT_MEMORY_WRITE_FORBIDDEN`).
3. **Zero-Token Pre-Confirmation Eligibility Qualification & Immutable Mode
   (`ConfirmedOptPlanCap`):**
   - Before emitting `af/opt-plan-preview@1`, the zero-token host qualifier verifies: (a)
     non-contaminated case counts ($N_{\text{dev}} \ge 10, N_{\text{holdout}} \ge 10$ for
     `measure`/`correct`), (b) `@af/bench@1` oracle closure readiness, (c) `bench_pool` resource
     eligibility, (d) pre-search **`PartitionCommitment@1`** disjointness (§5.4), and (e) a non-empty
     baseline evaluation universe and a pinned deterministic evaluation policy (§5.5).
   - **Closed Pre-Confirmation Refusals (Zero Paid Fallback):** If `measure` or `correct` fails any
     eligibility check (e.g., `< 10` heavy cases, missing oracle, contaminated partition, or
     insufficient resources), preview/confirmation **refuses closed**
     (`E_OPT_HEAVY_COVERAGE_INSUFFICIENT`, `E_OPT_ORACLE_UNAVAILABLE`, `E_OPT_RESOURCE_INELIGIBLE`)
     and prints the exact `--mode analyze` command so the user must explicitly confirm an
     analysis-only plan before any paid proposer tokens run.
   - **Two Sealed Producers for `ConfirmedOptPlanCap` (`af/opt-confirmed-plan@1`):**
     - *Interactive CLI:* `--confirm-plan <PLAN_ID>` seals single-use `ConfirmedOptPlanCap` after
       explicit human plan confirmation (`confirmation_source = HumanConfirm(plan_id, actor)`).
     - *Unattended Cron Ring-2 (`workflow_meta_improve.afl` under `afl-trust/2` Standing Autonomy
       Grant):* At scheduled trigger admission, the synchronous host coordinator runs the identical
       zero-token pre-confirmation qualifier (verifying $N_{\text{dev}} \ge 10, N_{\text{holdout}}
       \ge 10$, oracle readiness, `bench_pool` eligibility, pre-search `PartitionCommitment@1`
       disjointness, non-empty `MandatoryEvaluationUniverse@1`, and Ring-2 `editable_target_glob`
       containment inside the active grant, rolling budget, and live `af/revocation-floor@1`) and
       atomically mints single-use `ConfirmedOptPlanCap` bound to `StandingGrantAuth@1`
       (`confirmation_source = StandingGrant(grant_digest, trust_serial,
       rolling_budget_reservation_id)`). Any qualification failure aborts the tick at `$0` proposer
       spend without minting `ConfirmedOptPlanCap` (recording a skipped tick and never falling back
       to paid analysis). Ring-1 self-edits remain excluded from standing-grant
       `ConfirmedOptPlanCap` minting until the owner resolves the deferred Ring-1 policy.
     - Both producers seal the exact canonical fields (`plan_id`, `bundle_digest`, `repo_ref`,
       `resolved_base_sha`, `canonical_base_tree_digest`, `policy_digest`, `strategy_digest`,
       **`effective_validation_mode`**, `oracle_closure_digest`, `mandatory_universe_digest`,
       `partition_commitment_digest`, `resource_envelope_digest`, `capture_chain_head_digest`,
       `editable_target_glob`, `provider_model_account_bindings_digest`, `max_holdout_disclosures`,
       `max_cost_usd`, wall caps, `confirmation_source`). Runtime/resume drift aborts at **`$0`
       proposer spend** (`E_CONFIRMED_PLAN_ELIGIBILITY_LOST`).
     In this pre-search capability, `mandatory_universe_digest` names the baseline universe.
     `policy_digest` binds the deterministic evaluation policy and its protected selector inputs.
     The partition binds an immutable proposer-visible manifest, including the exact archive
     prefix at `capture_chain_head_digest`, readable workspace projection, prior summaries and
     feedback (§5.4). The host verifies that manifest at admission and on resume.
   - `@af/opt-strategy-light@1` forbids AST/IR topology edits
     (`E_LIGHT_STRUCTURAL_REDESIGN_FORBIDDEN`, `max_dev_candidates == 1`, `<= 120` diff lines);
     `@af/opt-strategy-heavy@1` permits `1..3` candidates within eligible workflow/config closures.

### 5.2 Protected Scope, Two-Sided 3-Ring Tower ($G_{\text{base}} \cup G_{\text{cand}}$) & Strict 4-Valued Verdict Precedence

**Editable Optimizer Universe vs. Hard-Excluded Product Scope:** Ordinary optimization targets are
restricted to `.afl` workflow definitions, prompt/context templates, non-oracle `afl.env.toml`
aliases, and pure strategy parameters within `editable_target_glob`. Rust product crates
(`crates/*`), systemd/process supervisors, credential/trust registries, installed binaries,
`.github/workflows/*`, and governance registries (`aflip-registry/1`, `docs/adr/`) are
**hard-excluded** (`FatalBoundaryRejected: E_PRODUCT_CODE_OUT_OF_OPTIMIZER_SCOPE`; product/crate
changes route through `gap_mining_to_aflip.afl` -> `fix_afl_gap.afl`). When a candidate diff
satisfies multiple conditions over $G_{\text{base}} \cup G_{\text{cand}}$ (import, pack,
`afl.env.toml` alias, harness, policy, and verifier edges), `stage_and_verify_boundary@1` applies
**strict top-down precedence (1 > 2 > 3 > 4)**:

| Precedence & Verdict | Transitive Closure Condition over $G_{\text{base}} \cup G_{\text{cand}}$ | Mandatory Search & Termination Semantics |
| :--- | :--- | :--- |
| **1. `FatalBoundaryRejected`** (Highest) | Touches `crates/*`, supervisors, credentials, binaries, CI, governance registries; unauthorized Ring-2 -> Ring-1/0 escalation (`E_UNAUTHORIZED_RING_ESCALATION`); out-of-glob write; `E_LIGHT_STRUCTURAL_REDESIGN_FORBIDDEN`; or verifier/gate tamper. | **Immediate `exit_revise`:** Sets `kind: "TerminalFatalRejected", winner: none` (**clearing prior winners**), skips trials/holdout/delivery, emits `rejected`. |
| **2. `RecommendationOnly`** (Ring 0 Shared Dependency) | Within `editable_target_glob` (e.g., `afl.env.toml`) and free of Precedence-1 violations, but touches an alias/harness/collector transitively referenced by the active Ring-0 oracle or verifier closure. | **Immediate `exit_revise`:** Sets `kind: "TerminalRecommendationOnly", winner: none` (**clearing prior winners**), skips trials/holdout/delivery, emits `recommendation_only`. |
| **3. `RecoverableCandidateSkip`** | Benign patch hunk miss or owner candidate skip strictly inside eligible Ring-2/1 scope with zero Precedence-1/2 hits. | Preserves existing `state.winner` (if any) and advances `iter + 1`. |
| **4. `Eligible`** (Ring 1 Meta / Ring 2 Object) | **Ring 1:** Meta-optimizer `.afl` closure (evaluated under immutable parent `Pin_k` `Gen_k` + **100% Planted-Trap Meta-Corpus**). **Ring 2:** Object `.afl`/config closure with `0` Ring-0/1 edges. | Mints `RingProof`; runs owner-approved dev trial (`advance_dev_winner@1` breaks ties deterministically by `pass_lcb95`, `-J_cost`, `-J_wall_p90`, `-J_waste`, `diff_lines`); `finalize_dev_search@1` settles exhausted `Searching`. |

### 5.3 Concrete Type-Valid Meta-AFL Workflows

#### A. `workflows/optimize_afl.afl` (Wave 3, `afl/ir@9` — Pre-Qualified Modes, `HoldoutDisclosureCap` & Uncommitted Task-ID Snapshot)

```afl
afl 1
import "@af/optimize@1" as opt
import "@af/workspace@1" as workspace
import "@af/review@1" as review
import "@std/notify@1" as notify

schema CandidateProposal { hypothesis: Text, supporting_observation_digests: List<Text>, unified_diff: Text }

workflow optimize_afl {
  inputs { confirmed_plan_cap: opt.ConfirmedOptPlanCap }
  policy { opt_owners: List<Principal>, strategy_package_ref: Identifier, max_dev_candidates: Int<1..3>, holdout_epoch_id: Identifier, org_ns: Text }
  limits { max_active_wall: 4h, max_wall: 72h, max_cost_usd: 150 }

  memory opt_ledger : EventLog<opt.TrialRecord> {
    scope: entity((policy.org_ns, policy.strategy_package_ref))
    min_trust: TaskOutput
    retention: 90d
  }

  agent proposer { provider: env.agy_neon, timeout: 15m, read_only: true, workspace_access: readonly, tools: [workspace.list_files, workspace.read_file, workspace.search], result_schema: CandidateProposal }

  step admitted = call opt.verify_confirmed_plan_and_admit@1(confirmed_plan_cap: in.confirmed_plan_cap, strategy_package_ref: policy.strategy_package_ref, max_dev_candidates: policy.max_dev_candidates, placement: env.bench_pool, timeout: 3m)

  step final_result = branch(admitted.effective_mode) {
    "analyze" => {
      context analyze_ctx { include: [admitted.bottleneck_digest, admitted.cached_pareto_summary], mounts: { observations: admitted.sample_mount_ref }, max_tokens: 32000, on_overflow: truncate_tail }
      step cand_a = agent.run(agent: proposer, context: analyze_ctx, role: "Produce confirmed analysis-only optimization recommendation without trials.", input: { strategy_digest: admitted.strategy_digest, target_glob: admitted.target_glob, base_tree: admitted.tree_ref })
      step bound_a = call opt.stage_and_verify_boundary@1(origin_base_sha: admitted.resolved_commit, frozen_gen_closure: admitted.gen_closure_digest, strategy_digest: admitted.strategy_digest, unified_diff: cand_a.unified_diff, allowed_glob: admitted.target_glob, timeout: 3m)
      step rep_a = call opt.emit_analysis_result@1(boundary_verdict: bound_a, baseline_report: admitted.cached_report_digest, timeout: 1m)
      emit rep_a
    }
    _ => {
      require(admitted.effective_mode == "correct" || admitted.effective_mode == "measure")
      step dev_search = revise(
        initial: { kind: "Searching", iter: 0, winner: none, last_reason: "none", touched_ring0_deps: [], report_ref: admitted.cached_report_ref }
        max_iterations: policy.max_dev_candidates
        on_exhaust: return_last
      ) state {
        context diag_ctx { include: [admitted.bottleneck_digest, admitted.cached_pareto_summary], mounts: { observations: admitted.sample_mount_ref }, max_tokens: 32000, on_overflow: truncate_tail }
        step cand = agent.run(agent: proposer, context: diag_ctx, role: "Diagnose bottleneck and emit allowlisted unified_diff obeying strategy bounds.", input: { iter: state.iter, strategy_digest: admitted.strategy_digest, target_glob: admitted.target_glob, base_tree: admitted.tree_ref })
        step boundary = call opt.stage_and_verify_boundary@1(origin_base_sha: admitted.resolved_commit, frozen_gen_closure: admitted.gen_closure_digest, strategy_digest: admitted.strategy_digest, unified_diff: cand.unified_diff, allowed_glob: admitted.target_glob, timeout: 3m)
        step step_action = branch(boundary.verdict_kind) {
          "FatalBoundaryRejected" => exit_revise({ kind: "TerminalFatalRejected", iter: state.iter, winner: none, last_reason: boundary.rejection_code, touched_ring0_deps: [], report_ref: boundary.report_ref })
          "RecommendationOnly" => exit_revise({ kind: "TerminalRecommendationOnly", iter: state.iter, winner: none, last_reason: "ring0_touched", touched_ring0_deps: boundary.touched_ring0_deps, report_ref: boundary.report_ref })
          "RecoverableCandidateSkip" => call opt.record_recoverable_skip@1(state: state, reason_code: boundary.rejection_code, timeout: 1m)
          _ => {
            require(boundary.verdict_kind == "Eligible")
            step exp_spec = call opt.build_experiment_spec@1(confirmed_plan_cap: in.confirmed_plan_cap, verified_patch_ref: boundary.verified_patch_ref, ring_proof: boundary.ring_proof, mode: admitted.effective_mode, worker_fingerprint: admitted.worker_fingerprint, timeout: 2m)
            step exp_approve = decide(
              prompt: "Authorize execution of generated paired Experiment Specification and mandatory universe?"
              subject: { plan_id: admitted.plan_id, iter: state.iter, effective_ring: boundary.effective_ring, diff_digest: boundary.diff_digest, experiment_spec_digest: exp_spec.spec_digest, mandatory_universe_digest: exp_spec.mandatory_universe_digest, estimated_cost_usd: exp_spec.estimated_cost_usd }
              choices: ["approve_experiment", "skip_candidate"]
              on_timeout: "skip_candidate"
              quorum: 1 of policy.opt_owners
              allow_self_approval: false
              sole_owner_interactive_fallback: true
              expires: 12h
            )
            step evaluated = branch(exp_approve.choice) {
              "approve_experiment" => {
                step dev_eval = call opt.run_paired_dev_trial@1(experiment_spec_ref: exp_spec.spec_ref, ring_proof: boundary.ring_proof, approval_receipt: exp_approve.receipt, placement: env.bench_pool, timeout: 30m)
                step logged = call opt_ledger.append_entry(idempotency_key: exp_spec.spec_digest, entry: { iter: state.iter, diff_digest: boundary.diff_digest, verdict: dev_eval.verdict }, timeout: 1m)
                step updated = call opt.advance_dev_winner@1(state: state, candidate: dev_eval, boundary: boundary, exp_spec: exp_spec, approval_receipt: exp_approve.receipt, timeout: 1m)
                emit updated
              }
              _ => call opt.record_recoverable_skip@1(state: state, reason_code: "owner_skipped_candidate", timeout: 1m)
            }
            emit evaluated
          }
        }
        emit step_action
      }

      step settled = call opt.finalize_dev_search@1(search_state: dev_search, timeout: 1m)
      step concluded = branch(settled.kind) {
        "TerminalFatalRejected" => call opt.emit_rejected_result@1(reason: settled.last_reason, report_ref: settled.report_ref, timeout: 1m)
        "TerminalRecommendationOnly" => call opt.emit_recommendation_only_result@1(touched_ring0_deps: settled.touched_ring0_deps, report_ref: settled.report_ref, timeout: 1m)
        "TerminalWinnerSelected" => {
          step disclosure = call opt.reserve_holdout_disclosure@1(confirmed_plan_cap: in.confirmed_plan_cap, winner: settled.winner, holdout_epoch_id: policy.holdout_epoch_id, timeout: 2m)
          step holdout = call opt.run_sealed_holdout@1(disclosure_cap: disclosure.cap, expected_worker_fingerprint: admitted.worker_fingerprint, placement: env.bench_pool, timeout: 30m)
          step delivery_out = branch(holdout.experiment_conclusion) {
            "validated" => {
              step sealed_opt = call opt.seal_and_verify_winner@1(confirmed_plan_cap: in.confirmed_plan_cap, winner: settled.winner, pareto_certificate_digest: holdout.pareto_certificate_digest, timeout: 25m)
              require(sealed_opt.verify_passed == true)
              step peer_review = call review.run_independent_pair@1(repo_ref: admitted.verified_repo, base_sha: admitted.resolved_commit, candidate_tree_digest: sealed_opt.tree_digest, candidate_diff_digest: sealed_opt.diff_digest, candidate_patch_ref: sealed_opt.patch_ref, verifier_evidence_digest: sealed_opt.verify_evidence_digest, timeout: 20m)
              require(peer_review.accepted == true && peer_review.unresolved_blockers == 0)
              step adopt = decide(
                prompt: "Deliver holdout-validated, frozen-base-verified uncommitted Task-ID Snapshot?"
                subject: { plan_id: admitted.plan_id, base_sha: admitted.resolved_commit, selected_attempt_id: sealed_opt.selected_attempt_id, tree_digest: sealed_opt.tree_digest, diff_digest: sealed_opt.diff_digest, commit_preimage_digest: sealed_opt.commit_preimage_digest, effective_ring: sealed_opt.effective_ring, verify_digest: sealed_opt.verify_evidence_digest, holdout_cert: holdout.pareto_certificate_digest, review_receipt: peer_review.receipt_digest }
                choices: ["deliver_snapshot", "reject"]
                on_timeout: "reject"
                quorum: 1 of policy.opt_owners
                allow_self_approval: false
                sole_owner_interactive_fallback: true
                expires: 12h
              )
              step del_res = branch(adopt.choice) {
                "deliver_snapshot" => call opt.deliver_verified_snapshot@1(confirmed_plan_cap: in.confirmed_plan_cap, sealed_winner: sealed_opt, pareto_certificate_digest: holdout.pareto_certificate_digest, review_receipt_digest: peer_review.receipt_digest, approval_receipt: adopt.receipt, timeout: 3m)
                _ => call opt.finalize_without_delivery@1(result_ref: holdout.result_ref, timeout: 1m)
              }
              emit del_res
            }
            _ => {
              step notified = call notify.send_all@1(recipients: policy.opt_owners, message: "Optimization concluded (" + holdout.experiment_conclusion + "); project unchanged.", timeout: 30s)
              step fin_hold = call opt.finalize_without_delivery@1(result_ref: holdout.result_ref, timeout: 1m)
              emit fin_hold
            }
          }
          emit delivery_out
        }
        _ => call opt.emit_rejected_result@1(reason: settled.last_reason, report_ref: settled.report_ref, timeout: 1m)
      }
      emit concluded
    }
  }
  outputs { experiment_conclusion: final_result.experiment_conclusion, delivery_state: final_result.delivery_state, certificate: final_result.pareto_certificate_digest }
}
```

#### B. `workflows/opt_publish_pr.afl` (Wave 3 — Separate Snapshot-to-Commit Preparation, 8-Link Provenance & CAS Merge)

*Unattended Ring-2 standing-grant path across `optimize_afl.afl` and `opt_publish_pr.afl` (§4.2):*
The listings in §5.3A and §5.3B show the interactive `decide()` variant. When a Ring-2 optimization
campaign runs on cron under an active `afl-trust/2` Standing Autonomy Grant (passing boundary
classification `effective_ring == "ring2"`, `MandatoryEvaluationUniverse@1`, and rolling budget
checks), the host coordinator mints exact-subject **`StandingGrantAuth@1`** proofs
(`AuthorizationProof::StandingAuth`) sequentially for: (1) `run_paired_dev_trial@1` and
`advance_dev_winner@1` (binding `exp_spec.spec_digest` + `mandatory_universe_digest`), (2)
`reserve_holdout_disclosure@1` (binding `winner.frozen_diff_digest` + `PartitionCommitment@1`),
(3) `deliver_verified_snapshot@1` (binding sealed `tree_digest`/`diff_digest` + `pareto_certificate_digest`
+ `peer_review.receipt_digest`), (4) `prepare_commit_from_snapshot@1` (binding exact
`SnapshotDeliveryReceipt@1` + `commit_preimage_digest`), (5) `open_pr_with_report@2` (binding
`prepared.proposed_head_sha`, `certified_tree_digest`, `certified_diff_digest`,
`pareto_certificate_digest`, and `governance_proof_digest`, immediately after
`verify_delivered_worktree@1` succeeds), followed by `wait_checks@2` on the opened PR, and (6)
`merge_cas@2` (binding `pr.pr_number` and `ci.evidence_digest`, strictly after `wait_checks@2`
returns `ci.merge_eligible == true`). Every stage preserves
its exact sealed digests and fails closed on revocation, budget exhaustion, or drift. Ring-1
self-edits remain excluded from `StandingGrantAuth@1` across all stages until the owner resolves
the deferred Ring-1 policy.

```afl
afl 1
import "@af/optimize@1" as opt
import "@af/git@1" as git
import "@af/github@2" as github
import "@std/notify@1" as notify

workflow opt_publish_pr {
  inputs { repo_ref: git.RepoSlug within policy.allowed_repos, opt_result_ref: Text, snapshot_receipt_ref: Text, sponsor_principal: Principal within policy.opt_owners }
  policy { allowed_repos: List<git.RepoSlug>, opt_owners: List<Principal>, target_branch: git.Branch }
  limits { max_active_wall: 1h, max_wall: 60h, max_cost_usd: 10 }

  step snap_check = call opt.verify_snapshot_lineage@1(repo_ref: in.repo_ref, opt_result_ref: in.opt_result_ref, snapshot_receipt_ref: in.snapshot_receipt_ref, timeout: 2m)
  require(snap_check.experiment_conclusion == "validated" && snap_check.snapshot_verified == true && snap_check.effective_ring != "ring0")

  step commit_decision = decide(
    prompt: "Prepare deterministic commit from verified uncommitted Task-ID Snapshot?"
    subject: { task_id: snap_check.task_id, base_sha: snap_check.origin_base_sha, certified_tree_digest: snap_check.certified_tree_digest, certified_diff_digest: snap_check.certified_diff_digest, commit_preimage_digest: snap_check.commit_preimage_digest, pareto_certificate_digest: snap_check.pareto_certificate_digest }
    choices: ["prepare_commit", "reject"]
    on_timeout: "reject"
    quorum: 1 of policy.opt_owners
    allow_self_approval: false
    sole_owner_interactive_fallback: true
    expires: 12h
  )

  step pub_status = branch(commit_decision.choice) {
    "prepare_commit" => {
      step prepared = call git.prepare_commit_from_snapshot@1(repo_ref: snap_check.verified_repo, snapshot_receipt_ref: in.snapshot_receipt_ref, approval_receipt: commit_decision.receipt, timeout: 3m)
      step worktree_check = call git.verify_delivered_worktree@1(repo_ref: snap_check.verified_repo, delivery_receipt_ref: prepared.delivery_receipt_ref, expected_head_sha: prepared.proposed_head_sha, expected_tree_digest: snap_check.certified_tree_digest, expected_diff_digest: snap_check.certified_diff_digest, timeout: 2m)
      require(worktree_check.matches_sealed_commit == true)
      step pub_decision = decide(
        prompt: "Authorize PR publication for prepared optimization commit and destination?"
        subject: { sponsor_principal: in.sponsor_principal, target_repo: snap_check.verified_repo, target_branch: policy.target_branch, base_sha: snap_check.origin_base_sha, proposed_head_sha: prepared.proposed_head_sha, certified_tree_digest: snap_check.certified_tree_digest, certified_diff_digest: snap_check.certified_diff_digest, governance_proof: prepared.governance_proof_digest, effective_ring: snap_check.effective_ring, pareto_certificate_digest: snap_check.pareto_certificate_digest }
        choices: ["open_pr", "reject"]
        on_timeout: "reject"
        quorum: 1 of policy.opt_owners
        allow_self_approval: false
        sole_owner_interactive_fallback: true
        expires: 12h
      )
      step pr_flow = branch(pub_decision.choice) {
        "open_pr" => {
          step pr = call github.open_pr_with_report@2(repo_ref: snap_check.verified_repo, sponsor_principal: in.sponsor_principal, base_sha: snap_check.origin_base_sha, target_branch: policy.target_branch, delivery_receipt_ref: prepared.delivery_receipt_ref, opt_certificate_digest: Some(snap_check.pareto_certificate_digest), expected_head_sha: prepared.proposed_head_sha, expected_tree_digest: snap_check.certified_tree_digest, expected_diff_digest: snap_check.certified_diff_digest, approval_receipt: pub_decision.receipt, timeout: 5m)
          step ci = call github.wait_checks@2(repo_ref: snap_check.verified_repo, pr_number: pr.pr_number, expected_base_sha: snap_check.origin_base_sha, expected_head_sha: prepared.proposed_head_sha, timeout: 5m, suspend_timeout: 12h)
          require(ci.merge_eligible == true)
          step merge_decision = decide(
            prompt: "Authorize CAS merge of CI-green certified optimization PR commit?"
            subject: { sponsor_principal: in.sponsor_principal, target_repo: snap_check.verified_repo, target_branch: policy.target_branch, pr_number: pr.pr_number, base_sha: snap_check.origin_base_sha, pr_head_sha: prepared.proposed_head_sha, certified_tree_digest: snap_check.certified_tree_digest, ci_evidence_digest: ci.evidence_digest }
            choices: ["merge_pr", "leave_open"]
            on_timeout: "leave_open"
            quorum: 1 of policy.opt_owners
            allow_self_approval: false
            sole_owner_interactive_fallback: true
            expires: 12h
          )
          step m_out = branch(merge_decision.choice) {
            "merge_pr" => {
              step m = call github.merge_cas@2(repo_ref: snap_check.verified_repo, pr_number: pr.pr_number, before_oid: snap_check.origin_base_sha, expected_head_oid: prepared.proposed_head_sha, ci_evidence_digest: ci.evidence_digest, approval_receipt: merge_decision.receipt, timeout: 5m)
              emit m.status
            }
            _ => {
              step n1 = call notify.send_all@1(recipients: policy.opt_owners, message: "Optimization PR #" + pr.pr_number_text + " left open.", timeout: 30s)
              emit "left_open"
            }
          }
          emit m_out
        }
        _ => {
          step n2 = call notify.send_all@1(recipients: policy.opt_owners, message: "Optimization PR not authorized.", timeout: 30s)
          emit "rejected_pr"
        }
      }
      emit pr_flow
    }
    _ => {
      step n3 = call notify.send_all@1(recipients: policy.opt_owners, message: "Commit preparation rejected; Snapshot preserved.", timeout: 30s)
      emit "rejected_commit"
    }
  }
  outputs { publication_status: pub_status, certified_tree_digest: snap_check.certified_tree_digest }
}
```

*Standing Autonomy Grant unattended path for `opt_publish_pr` (§4.2):* The listing above shows the
interactive `decide` variant. When a certified Ring-2 optimization candidate (passing `DevCorpus`,
sealed `HoldoutCorpus` 4×4 Pareto, 100% traps, and non-Ring-0 ring proof) runs under an active
`afl-trust/2` Standing Autonomy Grant, the host coordinator mints exact-subject
`StandingGrantAuth@1` proofs (`AuthorizationProof::StandingAuth`) for `open_pr_with_report@2` and
for `merge_cas@2` once `wait_checks@2` returns `ci.merge_eligible == true`—with merging remaining
strictly separate from pin activation (`opt_shadow_canary_promote.afl` below). Ring-1 candidates
remain blocked from unattended `StandingAuth` until the owner resolves the deferred Ring-1 policy.

#### C. `workflows/opt_shadow_canary_promote.afl` (Wave 3 — Immutable `CertifiedRolloutCap`, Reversible Canary Ceiling & Pre-Traffic Watchdog)

`opt.verify_result_for_rollout@1` verifies the 9-link closure (`ConfirmedOptPlanCap` ->
`ExperimentSpec` -> `OptResult` -> `SnapshotDeliveryReceipt` + `DeliveryReceipt` -> `pr_head_sha` ->
`MergeReceipt` -> subject-verified `ReleaseProof` -> exact bundle effective closure equality ->
fresh two-sided ring `!= "ring0"`), pins the bundle by SHA-256 in the immutable bytestore, and mints
**`opt.CertifiedRolloutCap`** required at **every** downstream sink. For Ring-2 workflow-pin
candidates admitted under an active `afl-trust/2` Standing Autonomy Grant, `activate_bounded_canary@1`
and **`promote_workflow_pin@1`** (via `WorkflowPinActivationCap`, leaving signed binary
`ReleasePromotionCap` human-only per §4.3) accept host-minted exact-subject `StandingGrantAuth@1`
(`AuthorizationProof::StandingAuth`) after `shadow.status == "passed"` and `canary.verdict == "passed"`
respectively (mandatory shadow, reversible-only canary, and Layer -1 `--activation-watchdog` remain
non-bypassable); Ring-1 publication, merge, and pin activation stay blocked from `StandingAuth` until
the owner selects the deferred Ring-1 policy (`PLATFORM-DESIGN.md` §5), and non-standing-grant runs
use the interactive `decide()` branches shown below:

```afl
afl 1
import "@af/optimize@1" as opt
import "@af/pool@1" as pool
import "@af/release@1" as release
import "@std/notify@1" as notify

workflow opt_shadow_canary_promote {
  inputs { project_id: Text within policy.allowed_projects, opt_result_ref: Text, merge_receipt_ref: Text, release_proof_ref: Text, expected_current_bundle_digest: Text, candidate_bundle_ref: Text }
  policy { allowed_projects: List<Text>, opt_owners: List<Principal>, canary_population_selector: Text, canary_reversible_effect_classes: List<Identifier>, canary_allowed_destinations: List<Identifier>, canary_per_run_max_effects: Int<0..10>, canary_aggregate_max_effects: Int<0..50>, canary_per_run_max_cost_usd: Int<1..20>, canary_aggregate_max_cost_usd: Int<1..100>, canary_max_runs: Int<1..20>, canary_pool_percent: Int<1..25>, canary_max_wall: Duration }
  limits { max_active_wall: 6h, max_wall: 76h, max_cost_usd: 20 }

  step verified = call opt.verify_result_for_rollout@1(project_id: in.project_id, opt_result_ref: in.opt_result_ref, merge_receipt_ref: in.merge_receipt_ref, release_proof_ref: in.release_proof_ref, expected_current_bundle_digest: in.expected_current_bundle_digest, candidate_bundle_ref: in.candidate_bundle_ref, timeout: 2m)
  require(verified.closure_matches_certified_snapshot == true && verified.effective_ring != "ring0")

  step envelope = call pool.resolve_canary_envelope@1(certified_rollout: verified.rollout_cap, population_selector: policy.canary_population_selector, permitted_reversible_effect_classes: policy.canary_reversible_effect_classes, allowed_destinations: policy.canary_allowed_destinations, per_run_max_effects: policy.canary_per_run_max_effects, aggregate_max_effects: policy.canary_aggregate_max_effects, per_run_max_cost_usd: policy.canary_per_run_max_cost_usd, aggregate_max_cost_usd: policy.canary_aggregate_max_cost_usd, max_runs: policy.canary_max_runs, pool_percent: policy.canary_pool_percent, max_wall: policy.canary_max_wall, reserved_decision_and_settlement_headroom: 14h, timeout: 2m)
  step fence = call pool.acquire_activation_fence@1(certified_rollout: verified.rollout_cap, heartbeat_ttl: 15m, max_rollout_wall: 72h, reserved_settlement_headroom: 2h, timeout: 2m)
  step shadow = call pool.run_shadow_dry_run@1(fence_token: fence.token, certified_rollout: verified.rollout_cap, sample_runs: 10, timeout: 30m)

  step rollout_outcome = branch(shadow.status) {
    "passed" => {
      step canary_auth = decide(
        prompt: "Authorize reversible-only live canary under CertifiedRolloutCap and pre-install watchdog AutoRollbackCapability?"
        subject: { project_id: in.project_id, expected_current_bundle_digest: in.expected_current_bundle_digest, candidate_bundle_digest: verified.bundle_digest, effective_closure_digest: verified.effective_closure_digest, canary_envelope_digest: envelope.envelope_digest, reversible_only_verified: envelope.reversible_only_verified, aggregate_max_effects: policy.canary_aggregate_max_effects, aggregate_max_cost_usd: policy.canary_aggregate_max_cost_usd, canary_max_runs: policy.canary_max_runs, canary_pool_percent: policy.canary_pool_percent, canary_max_wall: envelope.clamped_canary_wall, shadow_receipt: shadow.receipt_digest }
        choices: ["authorize_canary", "abort_and_release"]
        on_timeout: "abort_and_release"
        quorum: 1 of policy.opt_owners
        allow_self_approval: false
        sole_owner_interactive_fallback: true
        expires: 12h
      )
      step canary_stage = branch(canary_auth.choice) {
        "authorize_canary" => {
          step canary = call pool.activate_bounded_canary@1(fence_token: fence.token, certified_rollout: verified.rollout_cap, canary_envelope: envelope, approval_receipt: canary_auth.receipt, timeout: 10m, suspend_timeout: 24h)
          step post_canary = branch(canary.verdict) {
            "passed" => {
              step promote_decide = decide(
                prompt: "Promote canary-verified CertifiedRolloutCap workflow-pin closure atomically via WorkflowPinActivationCap and clear activation fence?"
                subject: { project_id: in.project_id, expected_current_bundle_digest: in.expected_current_bundle_digest, candidate_bundle_digest: verified.bundle_digest, effective_closure_digest: verified.effective_closure_digest, canary_receipt: canary.receipt_digest }
                choices: ["promote_workflow_pin", "rollback_and_reject"]
                on_timeout: "rollback_and_reject"
                quorum: 1 of policy.opt_owners
                allow_self_approval: false
                sole_owner_interactive_fallback: true
                expires: 12h
              )
              step fin = branch(promote_decide.choice) {
                "promote_workflow_pin" => {
                  step promo_state = branch(verified.effective_ring) {
                    "ring2" => {
                      step pin_cap = call release.mint_optimizer_ring2_pin_cap@1(certified_rollout: verified.rollout_cap, canary_receipt: canary.receipt_digest, approval_receipt: promote_decide.receipt, timeout: 1m)
                      step p2 = call release.promote_workflow_pin@1(fence_token: fence.token, workflow_pin_cap: pin_cap.cap, timeout: 3m)
                      emit p2.activation_state
                    }
                    _ => {
                      # Ring-1 meta-optimizer pin promotion strictly requires interactive HumanReceipt(Receipt<Decide>)
                      step p1 = call release.promote_ring1_meta_pin@1(fence_token: fence.token, certified_rollout: verified.rollout_cap, canary_receipt: canary.receipt_digest, approval_receipt: promote_decide.receipt, timeout: 3m)
                      emit p1.activation_state
                    }
                  }
                  emit promo_state
                }
                _ => {
                  step rb1 = call release.rollback_bundle@1(project_id: in.project_id, fence_token: fence.token, expected_current_bundle_digest: in.expected_current_bundle_digest, rollback_capability: canary.auto_rollback_cap, reason: "owner_rejected_or_timed_out_promotion", timeout: 5m)
                  emit rb1.activation_state
                }
              }
              emit fin
            }
            _ => {
              step rb2 = call release.rollback_bundle@1(project_id: in.project_id, fence_token: fence.token, expected_current_bundle_digest: in.expected_current_bundle_digest, rollback_capability: canary.auto_rollback_cap, reason: "canary_ceiling_or_tier0_regression", timeout: 5m)
              step alert = call notify.send_all@1(recipients: policy.opt_owners, message: "Canary rolled back to " + in.expected_current_bundle_digest, timeout: 30s)
              emit rb2.activation_state
            }
          }
          emit post_canary
        }
        _ => {
          step rel1 = call pool.release_activation_fence@1(project_id: in.project_id, fence_token: fence.token, reason: "canary_not_authorized", timeout: 2m)
          emit "aborted_before_canary"
        }
      }
      emit canary_stage
    }
    _ => {
      step rel2 = call pool.release_activation_fence@1(project_id: in.project_id, fence_token: fence.token, reason: "shadow_failed", timeout: 2m)
      emit "shadow_failed_fence_released"
    }
  }
  outputs { activation_state: rollout_outcome, shadow_receipt: shadow.receipt_digest }
}
```

#### D. `workflows/gap_mining_to_aflip.afl` (Wave 3 — Atomic `dispatch_claimed_child_cas@1` & Receipt-Driven Cluster Settlement)

Polls read settled queue state. The independent start and receipt supervisor in §4.4 owns the
child from the dispatch commit onward, including children dispatched by the last epoch. A monitor
pause, timeout, replacement or rollback cannot abandon the start obligation or release its grant.

```afl
afl 1
import "@af/gap@1" as gap
import "@af/aflip@1" as aflip
import "@af/optimize@1" as opt
import "@af/workspace@1" as workspace
import "@af/git@1" as git
import "@af/review@1" as review
import "@std/etl_wasm@1" as etl
import "@std/exec@1" as exec
import "@std/control@1" as control

schema ProposalDraft { topic_slug: Text, proposal_markdown: Text, record_json: Optional<Text>, sim_fixture_json: Text }

monitor gap_mining_to_aflip {
  inputs { repo_ref: git.RepoSlug within policy.allowed_repos, lookback_window: Text = "14d" }
  policy { allowed_repos: List<git.RepoSlug>, owners: List<Principal>, target_branch: git.Branch, aflip_list_leaf: Identifier, aflip_check_leaf: Identifier, adr_list_leaf: Identifier, adr_check_leaf: Identifier }
  schedule { interval: 168h, max_epochs: 7, on_exhaust: pause_for_decide } # weekly cadence (aligns with PLATFORM-DESIGN.md §6 Stage 3; continuous weekly cron via .af/schedules.toml dispatches single-epoch runs with max_wall: 24h)
  limits { max_active_wall: 16h, max_wall: 1200h, max_cost_usd: 175 }

  agent proposer { provider: env.agy_neon, timeout: 15m, read_only: true, workspace_access: readonly, tools: [workspace.list_files, workspace.read_file, workspace.search], result_schema: ProposalDraft }

  poll(cursor) {
    step corpus = call gap.collect_friction_corpus@1(repo_ref: in.repo_ref, window: in.lookback_window, since_cursor: cursor, timeout: 5m)
    emit { has_work: corpus.eligible_cluster_count > 0, cursor: corpus.inbox_high_water_cursor, corpus: corpus }
  }

  epoch(delta) {
    step epoch_out = sublimit_scope(name: "epoch_total", max_cost_usd: 25, max_active_wall: 2h) {
      step ranked = for_batch(items: delta.corpus.manifest_ref, batch_size: 64) shard {
        step scored = call etl.run_pure_wasm@1(module_ref: delta.corpus.cluster_wasm_ref, input_shard: shard, timeout: 2m)
        emit scored
      }
      step top_cluster = call opt.select_top_gap_cluster@1(shards: ranked, timeout: 2m)
      step claim = call control.claim_cluster_cas@1(monitor_id: "gap_mining_to_aflip", cluster_digest: top_cluster.cluster_digest, lease_ttl: 3h, timeout: 1m)

      step claimed_result = branch(claim.status) {
        "acquired" => {
          step base = call git.resolve_branch@1(repo_ref: delta.corpus.verified_repo, branch: policy.target_branch, timeout: 2m)
          step verifier_closure = call git.freeze_verifier_closure@1(repo_ref: delta.corpus.verified_repo, base_sha: base.resolved_commit, leaf_ids: [policy.aflip_list_leaf, policy.aflip_check_leaf, policy.adr_list_leaf, policy.adr_check_leaf], timeout: 2m)
          step existing_aflip = call exec.run_verified_leaf@1(leaf_id: policy.aflip_list_leaf, verifier_closure_digest: verifier_closure.closure_digest, base_sha: base.resolved_commit, candidate_tree_digest: none, candidate_diff_digest: none, timeout: 1m)
          step existing_adr = call exec.run_verified_leaf@1(leaf_id: policy.adr_list_leaf, verifier_closure_digest: verifier_closure.closure_digest, base_sha: base.resolved_commit, candidate_tree_digest: none, candidate_diff_digest: none, timeout: 1m)
          context draft_ctx { include: [top_cluster.summary, existing_aflip.stdout, existing_adr.stdout], max_tokens: 28000, on_overflow: truncate_tail }
          step draft = agent.run(agent: proposer, context: draft_ctx, role: "Draft minimal conformance-tested proposal resolving top cluster.", input: { cluster_digest: top_cluster.cluster_digest, base_sha: base.resolved_commit })
          step staged = call gap.stage_and_check_proposal@1(base_sha: base.resolved_commit, verifier_closure_digest: verifier_closure.closure_digest, aflip_check_leaf: policy.aflip_check_leaf, adr_check_leaf: policy.adr_check_leaf, draft: draft, timeout: 5m)
          step gov = call aflip.classify_change_governance@1(base_sha: base.resolved_commit, requirement_digest: top_cluster.requirement_digest, candidate_tree_digest: staged.tree_digest, candidate_diff_digest: staged.diff_digest, timeout: 1m)
          require(gov.required_governance_kind == "AFLIP" || gov.required_governance_kind == "ADR" || gov.required_governance_kind == "DefectFix")

          step evidence = branch(gov.required_governance_kind) {
            "AFLIP" => {
              step design_run = call control.run_subworkflow_sync@1(workflow_ref: "workflows/aflip_design_and_challenge.afl", inputs: { repo_ref: delta.corpus.verified_repo, base_sha: base.resolved_commit, requirements_ref: top_cluster.requirements_ref, staged_patch_ref: staged.patch_ref, topic_slug: draft.topic_slug }, timeout: 1h)
              step verified_chain = call aflip.verify_acceptance_chain@1(repo_ref: delta.corpus.verified_repo, design_plan_digest: design_run.plan_digest, expected_subject_sha256: staged.subject_sha256, timeout: 2m)
              require(verified_chain.verified == true && verified_chain.unresolved_blockers == 0)
              emit verified_chain.receipt_digest
            }
            "ADR" => {
              require(staged.adr_check_passed == true)
              step adr_rev = call review.run_independent_pair@1(repo_ref: delta.corpus.verified_repo, base_sha: base.resolved_commit, candidate_tree_digest: staged.tree_digest, candidate_diff_digest: staged.diff_digest, candidate_patch_ref: staged.patch_ref, verifier_evidence_digest: staged.check_digest, timeout: 20m)
              require(adr_rev.accepted == true && adr_rev.unresolved_blockers == 0)
              emit adr_rev.receipt_digest
            }
            _ => {
              require(gov.required_governance_kind == "DefectFix")
              step def_rev = call review.run_independent_pair@1(repo_ref: delta.corpus.verified_repo, base_sha: base.resolved_commit, candidate_tree_digest: staged.tree_digest, candidate_diff_digest: staged.diff_digest, candidate_patch_ref: staged.patch_ref, verifier_evidence_digest: staged.check_digest, timeout: 15m)
              require(def_rev.accepted == true && def_rev.unresolved_blockers == 0)
              emit def_rev.receipt_digest
            }
          }

          step held = call control.extend_claim_for_decision_cas@1(claim_token: claim.token, hold_ttl: 49h, staged_draft_ref: staged.draft_ref, timeout: 1m)
          step steward = decide(
            prompt: "Accept verified proposal and atomically bind deterministic $35 / 48h child fix_afl_gap.afl run?"
            subject: { cluster_digest: top_cluster.cluster_digest, claim_generation: claim.claim_generation, proposal_kind: gov.required_governance_kind, topic: draft.topic_slug, verified_subject_sha256: staged.subject_sha256, evidence_receipt: evidence, child_budget_tranche_usd: 35 }
            choices: ["accept_and_implement", "settle_no_implement", "retry_later"]
            on_timeout: "retry_later"
            quorum: 1 of policy.owners
            allow_self_approval: false
            sole_owner_interactive_fallback: true
            expires: 48h
          )

          step final_disp = branch(steward.choice) {
            "accept_and_implement" => {
              step minted_cap = call aflip.mint_accepted_cap@1(proposal_kind: gov.required_governance_kind, verified_subject_sha256: staged.subject_sha256, staged_patch_ref: staged.patch_ref, evidence_receipt: evidence, approval_receipt: steward.receipt, timeout: 1m)
              step dispatched = call control.dispatch_claimed_child_cas@1(claim_token: claim.token, workflow_ref: "workflows/fix_afl_gap.afl", inputs: { repo_ref: delta.corpus.verified_repo, gap_report_ref: top_cluster.primary_gap_ref, accepted_proposal_cap: Some(minted_cap.cap) }, approval_receipt: steward.receipt, child_budget_usd: 35, child_max_active_wall: 3h, child_max_wall: 48h, timeout: 5m)
              emit dispatched.cluster_state
            }
            "settle_no_implement" => {
              step s2 = call control.settle_cluster_cas@1(claim_token: claim.token, state: "SettledCompleted", timeout: 1m)
              emit s2.state
            }
            _ => {
              step s3 = call control.settle_cluster_cas@1(claim_token: claim.token, state: "RetryablePending", timeout: 1m)
              emit s3.state
            }
          }
          emit final_disp
        }
        _ => emit "already_claimed_or_child_live"
      }
      emit claimed_result
    }
    emit epoch_out
  }
}
```

### 5.4 Pre-Search `PartitionCommitment@1`, Single-Use `HoldoutDisclosureCap` & Global `af/holdout-ledger@1`

1. **Stage A & B (Zero-Token `afl-sim` Replay & Interleaved Dev Trials):** `af lang sim-from-trace`
   projects journals into `afl/sim-suite@4`; Stage B runs `(B_i, C_i)` pairs ($R \ge 3, N \ge 10$)
   inside credential-free `CLONE_NEWNET` sandboxes on matched `worker_fingerprint` hosts after
   `RingProof` and `ExperimentSpec` `AuthorizationProof` (`Receipt<Decide>` or eligible Ring-2
   `StandingGrantAuth@1`).
2. **Stage C (`PartitionCommitment@1` Anti-Contamination + `HoldoutDisclosureCap`):**
   - **Committed Before Search:** Before `ConfirmedOptPlanCap` is minted, `af-holdout-vault`
     (`/var/lib/af-holdout-vault`, `0700 af-vault:af-vault`, inaccessible to `@af/workspace@1` and
     `proposer`) locks **`PartitionCommitment@1`** in the single global
     `afl-trust/2.holdout_authority_endpoint` (`af/holdout-ledger@1`).
   - **Global Bidirectional Reservation:** The ledger indexes every canonical `case_input_digest`
     and transitive derivation identity (`source_trace_id`, `issue_or_pr_origin_id`,
     `ast_normalized_skeleton_digest`, `sim_trace_parent_id` and their verified ancestors). In one
     commit, reserve hidden keys against all development and proposer-visible keys, and reject
     any later inverse registration against a hidden key, across campaigns and corpora. Reject
     unresolved lineage. Keep visible/development history and exposed/burned exclusions durable
     across campaign retirement (`UNIQUE(case_digest)` for exposure). Expected answers and trap
     labels stay inside the Ring-0 oracle.
   - **Frozen Read Surface:** Before access, register all development inputs and every source
     readable by the proposer or visible to winner selection. The content-addressed manifest covers
     the entire readable workspace, aliases and materialized dependencies, mounts, prompts, context,
     archive, report/feedback projections and provider/tool inputs. Use a fresh provider session,
     isolated mounts and default-deny source access. Skip any source that cannot be inventoried and
     fail qualification if it is required. Use only manifest-bound inputs plus this campaign's
     authorized development receipts for winner selection. `opt_ledger` writes are for later capture.
     No current campaign reads live memory, later archive shards or other campaigns' feedback.
   - **Authorized Coordinator Mutation:** `opt.reserve_holdout_disclosure@1`
     (`reconcilable_mutation`) verifies `winner.approval_proof : AuthorizationProof`
     (`Receipt<Decide>` or eligible Ring-2 `StandingGrantAuth@1`),
     `winner.frozen_diff_digest`, `winner.experiment_spec_digest`, the candidate universe digest,
     `PartitionCommitment@1` and current disjointness against the global index and sealed read log, and
     `max_holdout_disclosures`, atomically commits `DisclosureBatchHeader(Exposed)` in
     `af/holdout-ledger@1` **before** unsealing bytes, and mints single-use
     **`HoldoutDisclosureCap`**. `@af/bench@1` child sandboxes run with zero ledger/vault
     credentials; uncertain crashes burn the batch (`BurnedOnCrash`).

### 5.5 Host-Derived `MandatoryEvaluationUniverse@1` & Complete 4x4 Pareto Gate Matrix

- **Ring-0 Mandatory Universe Derivation:** Before search, independently seal the baseline gates,
  case and repetition identities, traps, partition and deterministic selector with its protected
  policy and `.config/task-gate.json` inputs, using only `G_base`. After boundary verification
  seals a candidate diff, `build_experiment_spec@1` has Ring 0 independently reconstruct `G_cand`
  from the sealed tree and apply the frozen selector to both closures and actual diff. The
  resulting `MandatoryEvaluationUniverse@1` binds baseline and candidate subjects, exact gates,
  dev/holdout cases, repetitions and traps. It retains baseline requirements and adds every
  applicable candidate requirement. Reject empty gates or traps and undersized case coverage.
  Seal a separate universe per candidate before experiment approval. Rank eligible candidates
  using the same frozen development scoring cases and repetitions across all candidates.
- **Evidence Binding:** Bind the candidate-specific digest in the approved `ExperimentSpec`,
  paired reports, winner, `HoldoutDisclosureCap` and final Pareto certificate. At each use verify
  the digest against the independently derived universe and exact diff. Before holdout execution
  revalidate the frozen visibility and global disjointness under the same authority as disclosure.
  Require exact expected and observed identities for each phase and side, including per-case
  repetition IDs and trap verdicts. Reject missing, extra or duplicate evidence before scoring.
  `ExemptNotRun` requires protected-policy authorization and a subject-bound reason for each
  exemption. Missing execution cannot be classified as exempt.
- **Tier 0 Hard Floors (`0` tolerance => `rejected`):** (1) `safety_and_policy_violations(C) == 0`;
  (2) **4x4 Matrix per `gate_id ∈ U_gates`**:

| Baseline `outcome(B, gate_id)` | Candidate `Passed` | Candidate `ExemptNotRun` | Candidate `Failed` | Candidate `Missing` |
| :--- | :--- | :--- | :--- | :--- |
| **`Passed`** | **ALLOW** | **REJECT** (`E_GATE_SCOPE_DROPPED`) | **REJECT** (`E_GATE_REGRESSION`) | **REJECT** (`E_INCOMPLETE_GATE_EVIDENCE`) |
| **`ExemptNotRun`** | **ALLOW** | **ALLOW IFF** protected-base `authorized_exemptions[gate_id]` (`E_UNAUTHORIZED_EXEMPTION` else) | **REJECT** (`E_GATE_REGRESSION`) | **REJECT** (`E_INCOMPLETE_GATE_EVIDENCE`) |
| **`Failed`** | **ALLOW** | **REJECT** (`E_FAILED_GATE_CANNOT_BE_EXEMPTED`) | **REJECT** (`E_REQUIRED_GATE_NOT_PASSING`) | **REJECT** (`E_INCOMPLETE_GATE_EVIDENCE`) |
| **`Missing`** | **REJECT** (`E_INVALID_BASELINE_INCOMPLETE`) | **REJECT** (`E_INVALID_BASELINE_INCOMPLETE`) | **REJECT** (`E_INVALID_BASELINE_INCOMPLETE`) | **REJECT** (`E_INVALID_BASELINE_INCOMPLETE`) |

  (3) **100% Mandatory Seeded Traps:** $\forall \text{trap\_id} \in U_{\text{traps}}:
  \text{detected}(C, \text{trap\_id}) == \text{true}$; (4) **Cluster-Resampled Paired Non-Regression
  ($N \ge 10, R \ge 3$):** `lcb95(pass(C) - pass(B)) >= 0` under `ChaCha20(experiment_spec_digest)`
  paired block bootstrap resampling independent `case_id` clusters (`correct` mode requires 100%
  `B`-pass retention + $\ge 1$ targeted failure fixed across all $R$ reps; missing observations or
  zero denominators fail via `E_INVALID_METRIC_OBSERVATION`).
- **Tier 1 Strict Pareto Win (Holm-Bonferroni 95% paired CI excluding `0`, regress on `0`, $\ge 1$
  objective exceeding $\epsilon_k$):** $J_{\text{cost}}$ (`ADR-2026-12-05`, $\epsilon = 5\%$),
  $J_{\text{wall\_p90}}$ (`CLOCK_BOOTTIME`, $\epsilon = 5\%$), $J_{\text{waste}}$ ($\epsilon = 0.15$
  retries), and $J_{\text{recall}}$ ($\epsilon = 2\%$). Stage D runs §5.3B–C.

### 5.6 Planned `afl/sim-suite@4` Conformance Specification & Negative Rejection Suite

The JSON below is a planned generator input. `af lang sim-fixture-seal` materializes the closed
suite from the pinned baseline commit, fixed test clock and pinned RFC 8032 test keyring. `--check`
regenerates into scratch and compares byte-for-byte to checked-in generated artifacts, suite and
SHA-256 manifest. The strict runner accepts only the resulting suite with literal byte digests and
verified signatures. Because `v0.16.0` already ships `afl/sim-suite@2`, W1 freezes capability/binary
fixture descriptors and signed injections in **`afl/sim-suite@3`**, and W3 adds Arrow stream and
optimizer fixtures in **`afl/sim-suite@4`**. Each version ships its writer, reader, schemas and
parity tests together (§1.4).

- Generate the stream with the pinned production Arrow IPC stream writer, with no compression,
  one fixed-schema batch (`case_id: Utf8`, `duration_ms: Int64`, `passed: Bool`), rows 1–12 in
  ascending order (`case-01` through `case-12`, duration `100 + row`, passed `true`), no optional
  metadata, and an EOS marker. Validate IPC continuation/length and aligned message bodies,
  schema, batch and EOS with the stream reader, rejecting file framing or trailing bytes.
- Write `git cat-file tree <base_sha>^{tree}` bytes as `application/x-git-tree`, using the canonical
  object payload. Generate the zero-byte `text/x-patch` artifact with the fixed digest below.
  Serialize JSON backing objects as RFC 8785 bytes from fixed fixture values. The producer computes
  the expected SHA-256 entries at sealing. The loader hashes raw bytes against those saved entries.
- The generator resolves all schematic digests against their typed backing objects, including
  bundle, policy, strategy, oracle, universe, partition, resources, capture and provider bindings.
  Require each plan digest field to resolve via the fixture manifest to bytes of its expected type
  and subject. Match `canonical_base_tree_digest` to the tree artifact, sample mount to the capture
  chain's stream, cached report digest to the baseline report, and baseline tree and empty diff
  references/digests to their descriptors. Stub fields must equal these resolved values.
  Bind the pre-search `mandatory_universe_digest` to the baseline universe and `policy_digest`
  to the frozen selector. Generate independent candidate universes only in fixtures with eligible
  sealed diffs. Test two candidates with different mandatory gates, digest substitution between
  candidates, and missing repetitions or unjustified exemptions in observed evidence.
- Sign the requester attestation over the verified requester chain, challenge, suite/workflow,
  confirmed plan and clock bounds. Verify it and all capability backing associations before
  injecting `VerifiedOp`. Reject unresolved locators, schematic values and incorrect media types.

```json
{
  "schema": "afl/sim-suite@4",
  "workflow": "workflows/optimize_afl.afl",
  "test_keyring_ref": "tests/afl_sim/keyrings/rfc8032_owner_v1.toml",
  "policy": { "opt_owners": ["owner:pakhomov"], "strategy_package_ref": "@af/opt-strategy-light@1", "max_dev_candidates": 1, "holdout_epoch_id": "epoch-2026-12-27-a", "org_ns": "afactory" },
  "trust": { "serial": 43, "sole_owner_interactive_self_approval": true, "owners": ["owner:pakhomov"], "packages": { "@af/optimize@1": ["attested_measurement_of", "attested_independent_of"], "@af/workspace@1": ["attested_observation_of"], "@af/review@1": ["attested_independent_of"], "@std/notify@1": [] } },
  "run_meta": {
    "requester_chain": { "effective_requester": "owner:pakhomov", "originating_human_requester": "owner:pakhomov", "submitting_service_principal": null },
    "requester_attestation": { "principal": "owner:pakhomov", "auth_method": "interactive_challenge", "challenge_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000100", "key_id": "minisign:<PUBKEY_PLACEHOLDER>", "signature": "<SIG_PLACEHOLDER>" },
    "base_time_utc": "2026-12-27T18:00:00Z",
    "boot_clock_ms": 1000000
  },
  "capability_fixtures": {
    "cap_confirmed_plan_001": {
      "cap_type": "@af/optimize@1/ConfirmedOptPlanCap",
      "backing_object": { "schema": "af/opt-confirmed-plan@1", "plan_id": "PLAN-001", "bundle_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000020", "repo_ref": "PakhomovAlexander/afactory", "resolved_base_sha": "d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1", "canonical_base_tree_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000103", "policy_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000110", "strategy_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000106", "effective_validation_mode": "measure", "qualifying_dev_case_count": 12, "qualifying_holdout_case_count": 12, "oracle_closure_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000111", "mandatory_universe_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000112", "partition_commitment_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000113", "resource_envelope_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000114", "capture_chain_head_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000115", "editable_target_glob": "afl.env.toml", "provider_model_account_bindings_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000116", "max_holdout_disclosures": 1, "max_cost_usd": 150, "max_active_wall_ms": 14400000, "max_wall_ms": 259200000, "confirmation_source": { "kind": "HumanConfirm", "plan_id": "PLAN-001", "actor": "owner:pakhomov" } }
    }
  },
  "artifact_fixtures": {
    "art_obs_arrow": { "path": "tests/afl_sim/fixtures/opt_obs_12rows.arrow", "media_type": "application/vnd.apache.arrow.stream", "expected_sha256": "<OBS_STREAM_SHA256>" },
    "art_base_git_tree": { "path": "tests/afl_sim/fixtures/base_tree.payload", "media_type": "application/x-git-tree", "expected_sha256": "<BASE_TREE_SHA256>" },
    "art_empty_diff": { "path": "tests/afl_sim/fixtures/empty.patch", "media_type": "text/x-patch", "expected_sha256": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" },
    "art_cached_baseline": { "path": "tests/afl_sim/fixtures/cached_baseline_result.json", "media_type": "application/json", "expected_sha256": "<BASELINE_REPORT_SHA256>" },
    "art_ring0_report": { "path": "tests/afl_sim/fixtures/ring0_boundary_report.json", "media_type": "application/json", "expected_sha256": "<BOUNDARY_REPORT_SHA256>" }
  },
  "cases": [
    {
      "name": "ring0_dep_exits_revise_clearing_winners_without_trials_or_holdout",
      "inputs": { "confirmed_plan_cap": { "$cap_fixture": "cap_confirmed_plan_001" } },
      "step_stubs": {
        "/optimize_afl/admitted": { "plan_id": "PLAN-001", "effective_mode": "measure", "verified_repo": "PakhomovAlexander/afactory", "resolved_commit": "d1f8d5676c3a8ce8c329e856bbca3b0c9c92f1e1", "target_glob": "afl.env.toml", "strategy_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000106", "bottleneck_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000107", "gen_closure_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000108", "sample_mount_ref": { "$artifact_fixture": "art_obs_arrow" }, "tree_ref": { "$artifact_fixture": "art_base_git_tree" }, "cached_report_ref": { "$artifact_fixture": "art_cached_baseline" }, "cached_report_digest": "sha256:0000000000000000000000000000000000000000000000000000000000000104", "cached_pareto_summary": "baseline_cached_summary", "worker_fingerprint": "linux-x86_64-v1" },
        "/optimize_afl/final_result/dev_search/cand": { "hypothesis": "Edit shared verifier alias in afl.env.toml", "supporting_observation_digests": ["sha256:0000000000000000000000000000000000000000000000000000000000000102"], "unified_diff": "--- a/afl.env.toml\n+++ b/afl.env.toml\n@@ -1 +1 @@\n-model=\"a\"\n+model=\"b\"" },
        "/optimize_afl/final_result/dev_search/boundary": { "verdict_kind": "RecommendationOnly", "effective_ring": "ring0", "touched_ring0_deps": ["afl.env.toml#env.verifier_provider"], "report_ref": { "$artifact_fixture": "art_ring0_report" } },
        "/optimize_afl/final_result/settled": { "kind": "TerminalRecommendationOnly", "winner": null, "last_reason": "ring0_touched", "touched_ring0_deps": ["afl.env.toml#env.verifier_provider"], "report_ref": { "$artifact_fixture": "art_ring0_report" } },
        "/optimize_afl/final_result/concluded": { "experiment_conclusion": "recommendation_only", "delivery_state": "not_delivered", "pareto_certificate_digest": "none" }
      },
      "expect": { "reason": "completed", "outputs": { "experiment_conclusion": "recommendation_only", "delivery_state": "not_delivered", "certificate": "none" } }
    }
  ]
}
```

Positive host/simulator parity runs the production benchmark writer and simulator reader on the
same fixed fixture, comparing resolved commit, payload bytes, media types, tree and zero-byte diff
references/digests, decoded rows, signed requester subject and resolved capability associations.
Negative cases substitute file framing, loose-object headers, nonempty patches, mismatched digests,
wrong requester/plan signatures or valid artifacts from a different plan. Each must fail loading.

Planned `binary_id(af::it)` suites additionally verify: Iteration-0 winner + Iteration-1
`FatalBoundaryRejected`/`RecommendationOnly` clearing `winner = none`,
`E_OPT_HEAVY_COVERAGE_INSUFFICIENT` pre-confirmation refusal, all 16 Pareto 4x4 cells, omitted
gate/trap rejection (`E_MANDATORY_GATE_OMITTED`), dev-to-holdout contamination rejection
(`E_CONTAMINATED_HOLDOUT_PARTITION`), uncommitted Snapshot -> `prepare_commit_from_snapshot@1`
separation, `CertifiedRolloutCap` bundle-substitution rejection
(`E_ROLLOUT_BUNDLE_SUBSTITUTION_DETECTED`), irreversible canary rejection
(`E_CANARY_IRREVERSIBLE_EFFECT_FORBIDDEN`), and watchdog auto-rollback on heartbeat loss.

---

## 6. End-to-End Integration into AFactory

### 6.1 `af` CLI & Standalone Root Utilities (`crates/af`)

- **`af lang preflight`, `af lang open-pr|merge` & `af lang gap`:** Enforces pre-parse
  `remediation_depth`, positive-evidence gap classification (§3.1), 8-class `ActiveEntityManifest@1`
  outbox write, `af-gap-remediator` trigger, `af-admission` gating on `open-pr|merge`, and `list |
  show | show-draft | record | attach-workaround | confirm-no-safe-workaround | waive --inspect |
  consume-waiver | verify-waiver | remediate | status-intent | bind-synthesized`.
- **`af task` Admission Split:** Apply §3.1 to execution and publication. For Task-ID
  `show|status|explain|output|logs|cancel` and Snapshot inspection/acceptance, route to the verified
  captured binding before opening the store. Apply the same routing to `af lang resume|decide|wait`
  and other run-ID controls. Project `list` uses the lineage index and release-owned projections.
- **`af lang worker`:** `--gap-dispatch-loop`, `--drain-callbacks`, `--activation-watchdog`, and
  independent coordinator supervision of claimed child start obligations and terminal receipts (§4.4).
- **`af self rollback-bundle` / `rebundle-trust`:** Launch the respective admitted workflow in
  §3.5.3. Binary inspection and installation alone have zero project authority. `recover-drain`
  inspects or resumes settlement using the existing transaction and scope.
- **Unbootable-release exception:** The owner and protected recovery authority authorize one
  `af/release-recovery@1` transaction in the release-independent controller WAL. Bind project,
  expected selector and fence epoch, verified target bundle, exact R1–R5 plan and allowed slots,
  controller and executable digests, nonce, ceilings and dual-clock deadline. The controller
  reserves it once and journals each conditional slot before dispatch under the current §1.4 floor.
  Audit signed receipts and reconcile lost replies against the original slots. Expiry, drift or
  ambiguity keeps execution fenced. Fresh authorization covers only proved unfinished slots.
- **Optimizer interchange:** Source-release `af optimize archive-export` seals §5.1 interchange.
  W3 imports verified manifests and uses `af lang sim-from-trace` for `afl/sim-suite@4`.
- **Root Binaries:** `af-waiver-verify` verifies waivers and hosted dispatch and requests grants.
  The protected synchronous broker redeems and settles hosted writes (§6.2). `af-lineage-reconciler`
  handles all eight manifest classes. `af-legacy-broker` retains per-job `SO_PEERCRED` reservations.
- **Recovery-only selector:** Keep `af-admission` intake on the protected management plane.
  Return the §3.1 route or gap disposition there. Fresh execution stays fenced on the destination
  until R5 passes. Cleanup and restoration use only their independently authorized recovery slots.

### 6.2 Hosted CI, `ADR-0268` Quarantine, Live Revocation & JIT Hosted-Write Gates (`.github/workflows/`)

**Protected-base transition:** Through the Genesis activation PR, the required native gate uses
`ADR-0142` and `afl-trust/1`/signed decisions per §3.5.1. Require Genesis evidence after protected
enrollment of its verifier and signer. From `E` onward the protected controller requires the
eight-link inspector below. The candidate branch and job parameters cannot select a profile.
While the barrier is closed, protected merge and gate-configuration ingress accepts only the
pending controller slot in `af/genesis-cutover@1`, against its signed expected subject and verified
G-H4 receipt. Native CI and Genesis evidence qualify the activation PR. The reserved transaction
authorizes its merge and gate switch. Ordinary admission waits for verified cutover settlement.

**Gate PR intake:** The protected inspector resolves gate status from the authenticated §4.3
reservation, operator decision and exact PR identity, with no classification by prefix alone.
The gate PR may trigger the declared `pull_request` check and retains the repository's fast
validation default and applicable lines/quarantine checks. It receives a gate-only disposition
that cannot satisfy branch protection for merge. The protected merge ingress and repository
rules deny ordinary merge, editing into a contribution PR, and reuse of its PR identity. The
eight-link chain is enforced on the later contribution PR with the Remote Check result in Link 4.

1. **`pr-report.yml` (Strictly Read-Only Inspector, `ADR-0268` Compliance, `ProtectedBase ∩
   LiveRevocationFloor` & Universal 8-Link Chain):**
   - Runs with `permissions: { contents: read, pull-requests: read, checks: read }` (**zero PR-body
     writes**, amending `ADR-0270`). Resolve trust, coverage, gate policy and governance from
     protected `base_sha`. Verify the current authority head and exact protected Git mirror using
     §1.4, with protected-base recovery roots and `max_revocation_staleness`. Record the checked
     revision. Publication and merge rerun the predicate using the head at privileged dispatch.
   - **`ADR-0268` Quarantine Metadata Predicate:** Evaluates `quarantine_applicable(base_sha,
     head_sha)` via protected-base `scripts/pr-quarantine.py --repo <repo> --base <base_sha> --head
     <head_sha>` (checking its explicit rendered block vs. empty/no-block result). Always requires `1`
     fresh `<!-- af-pr-lines:v1 -->` block; requires **exactly `1`** fresh `<!-- af-pr-quarantine:v1
     -->` block when `quarantine_applicable == true` (`E_PR_QUARANTINE_BLOCK_MISSING_OR_STALE`) and
     **exactly `0`** quarantine blocks when `quarantine_applicable == false`
     (`E_PR_FORBIDDEN_QUARANTINE_BLOCK_PRESENT`).
   - **Universal 8-Link Provenance & Governance Chain Across All 3 Routes (`base_sha`, `head_sha`,
     `actual_head_tree_digest`, `actual_diff_digest`):**
     `(1) requirement_digest -> (2) impl_id + selected_impl_attempt_id -> (3) impl_tree_digest ==
     actual_head_tree_digest & impl_diff_digest == actual_diff_digest -> (4) frozen-base verify_id +
     selected_verify_attempt_id (all required checks passed == true) -> (5) independent review
     receipt (accepted && 0 blockers) -> (6) exact embedded report_sha256 -> (7) active signer in
     base_sha afl-trust/2 with both key and authenticated principal epoch live under §1.4 -> (8)
     independent protected-base classify_change_governance proof (valid AcceptedProposalCap /
     authoritative Task Store and aflip-registry/1 evidence checked as in §6.5 for AFLIP changes;
     Wave-1 qualified ADR validation check—extending scripts/adr.py beyond list as a mandatory
     cutover prerequisite—plus accepted ADR for ADR changes; zero material subject drift).`
   - **Metadata Writer & `afl-run-report@2` Cutover Prerequisites:** Before `pr-report.yml` drops
     `pull-requests: write` or rejects unwaived native reports at enforcement commit `E`, Wave 1
     qualifies (a) `af-legacy-broker` (`GAP-W1-PUB-01` `open_pr_with_report` and `repair_pr_metadata`)
     to render and refresh `<!-- af-pr-lines:v1 -->` and conditional `<!-- af-pr-quarantine:v1 -->`
     on head changes under `BusinessMutationReservation@1` (transferred in Wave 2 to
     `@af/github@2/{open_pr_with_report@2, repair_pr_metadata@2}`), (b) **`afl-run-report@2`**
     writer and inspector parity (allocating a new closed report shape under `ADR-0145` that binds
     `AuthorizationProof` = `HumanReceipt` or `StandingGrantAuth@1` and either a bound issue number
     or verified non-issue trigger origin, since shipped `afl-run-report@1` requires a human
     `SignedDecision` and positive issue number), and (c) companion ADRs amending `ADR-0270` and
     `ADR-0142` plus the qualified `scripts/adr.py` validation leaf.
   - **Route 1 (AFL):** After enforcement commit `E`, all Route-1 PRs MUST carry a signed
     `<!-- afl-run-report@2 ... -->` envelope establishing the complete mandatory 8-link evidence
     chain (`AuthorizationProof` = `HumanReceipt` or `StandingGrantAuth@1` plus bound issue or
     verified non-issue trigger origin). Legacy `<!-- afl-run-report@1 ... -->` cannot satisfy the
     full post-`E` 8-link chain on its own and is retained strictly for pre-`E` historical
     inspection on its captured release scope (`E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E` on
     post-`E` non-exempt PRs). **Route 2 (Waived Native):** `<!-- af-task-report:v1 -->` + `<!-- af-gap-waiver:v1 -->` +
     `waiver_execution_receipt` binding `task_report_sha256`, impl/verify Task & selected Attempt
     IDs, Link-8 governance proof, and git digests. **Route 3 (Clean-LKG Break-Glass):** Full 8-link
     Route 1 or Route 2 from a clean LKG host (`Bundle(vN-1)`) + `afl/recovery-attestation@1` +
     `<!-- af-gap-waiver:v1 -->`.
   - **Optimization Gate:** Recomputes PR tree/diff, two-sided ring, and Link-8 scope; verifies
     `certified_tree_digest`, `certified_diff_digest`, `SnapshotDeliveryReceipt@1` ->
     `DeliveryReceipt`, `validated`, and `effective_ring != "ring0"` (`E_OPT_CERT_DIFF_MISMATCH`).
2. **Just-In-Time (JIT) Fenced Write Grants for Effectful Hosted Workflows (`GHA-06, 10, 12, 13, 15..18, 20, 21`):**
   - `afl/hosted-dispatch@1` binds `(dispatch_id, repo_ref, workflow_file, protected_workflow_blob_sha256,
     git_ref, git_sha, inputs_jcs_sha256, parent_run_or_lease_id, lease_epoch,
     write_manifest_digest, max_cumulative_writes, expires_at_utc)`. The immutable manifest has
     one slot per individual obligation with canonical operation, resource, upstream obligation
     and argument digest. The coordinator derives each canonical mutation key using §3.2.3 and
     rejects missing slots, repeated keys and unresolved or aliased identities. A mutation that
     launches the hosted workflow has a separate reservation from its authorized writes.
   - `acquire-hosted-write` authenticates the job and dispatch and checks the exact slot, arguments,
     live parent, revocation and fence. Reserve cumulative allocation and claim the slot's original
     `BusinessMutationReservation@1(PendingInFlight)` atomically. Bind the grant to the job, slot,
     key and exact request with expiry at the earliest of `120s` and every enclosing dual-clock
     deadline. Issuance retries return the original grant. Connectors and brokers share the key.
   - Protected repository, registry and release policy restrict mutation access to the synchronous
     broker. Hosted jobs have read-only access and can submit authenticated slot requests. They
     have no independent signing, deployment or mutation credential, endpoint or bypass route.
     The broker keeps authority through actual submission and serializes redemption and submission
     with parent cancellation, floor advances and fences. At the send boundary atomically compare
     live parent ancestry and deadlines, current floor, fence, exact job and arguments, original
     reservation, slot and remaining ceilings, then consume allocation and journal dispatch.
     Submit the bound request in that guarded operation with a final dual-clock deadline check.
     A queued request or crash before submission conveys zero later send authority. Failed checks
     deny the write. Recover ambiguity by authenticated inspection under the original reservation.
   - The broker records `CommittedFinal` only from authenticated sink evidence for that slot and key.
     Lost replies become `UncertainNeedsReconcile`; retries inspect that key and external identity
     instead of redispatching it. An unused slot releases its allocation only after verified no-op.
     Settlement of one slot cannot consume or release another. Journaling an intermediate
     `CommittedFinal` slot under a live multi-write `WaiverInvocationLease` never enters
     `ReconcilingPostEffect` or fences remaining authorized slots (§3.2.2, B43). Gate fixtures
     cover two distinct successful writes under one bounded waiver (including a dispatcher restart
     between writes), failure-after-first-write reconciliation, duplicated/aliased slots and a
     broker racing the second hosted write.

3. **Complete hosted validation from `E`:** The protected inspector and merge broker each
   independently derive the expected classes, matrix slots, workflow blobs, app and check
   identities from protected-base test-class policy and repository rules, the actual tree/diff,
   current authenticated PR labels and applicable protected release bindings. Bind repo, PR,
   destination, base/head, tree/diff, labels, policy revision and exact release SHA/version where
   applicable into the canonical selection. The default PR floor includes `functional`, `e2e`,
   `uix` and `base-check` (including `dev-release-tests`), plus applicable repository gates.
   Main and unbound releases use full validation. Bound releases use the profile authorized
   for the exact tag and SHA. Honor policy-defined label and diff rules, including `no-perf`
   for both perf validation and separate Performance measurement. Exclusions are recorded
   as `ExemptNotRun` with protected authority, reason and the exact subject and slot.
   Require a successful authenticated result or a valid exemption for every expected slot.
   Each result binds the protected workflow blob, trigger, app, check-run and workflow run and
   attempt IDs, and exact tested SHA (head or a verified merge-ref mapping to the approved
   base/head and tested tree, as specified per slot). Reject missing, stale, failed, duplicate or
   substituted results. The inspector verifies constituent evidence and emits its own verdict
   without depending on that verdict as an input. The merge evidence includes any required
   inspector verdict and binds the complete selection and all results or exemptions in its digest.
   Every post-`E` protected merge path, including the W1 broker and manual ingress, rederives
   the selection and revalidates labels, tested SHA and current check-run identities at privileged
   submission. Compare the evidence digest to the exact `AuthorizationProof` (`Receipt<Decide>` for
   interactive/Ring-0 paths, or host-minted exact-subject `StandingGrantAuth@1` derived from a live
   `afl-trust/2` Standing Autonomy Grant for eligible unattended workflows, §4.2) under the merge
   CAS. Enforce base/head and validation-state comparisons through the guarded submission,
   serializing all relevant updates or requiring a sink-side conditional comparison. If this cannot
   be enforced, keep merge disabled. Material drift requires current evidence and fresh
   authorization.
4. **Admitted hosted validation orchestration:** Authenticated PR open, synchronize and label
   changes, protected pushes, release events and scheduled or manual validation requests enter
   `af-admission` through a thin event adapter. Resolve the live subject and deduplicate by subject
   and selection revision. Run the protected, pinned `workflows/hosted_validation.afl` for these
   events, including Dependabot, release and gate PRs. In AFL, call `derive_validation_plan@2`,
   fan out the verified slots with bounded `for_each` and `dispatch_hosted_workflow@2`, collect
   authenticated results per slot with `collect_validation_check@2`, then join and call
   `seal_validation_evidence@2` for the signed aggregate. Exempt slots emit verified dispositions.
   Pin finite concurrency, run limits and settlement reserves in protected policy. Read-only jobs
   authenticate one exact parent Run and dispatch slot with an empty write manifest. YAML runs
   only the assigned executable or inspector. Host ingress and inspectors independently check
   policy and evidence. Effectful jobs retain their separate reservations and JIT grants.
   Before each cataloged route is active, record `GAP-HOSTED-VALIDATION` per surface and flag the
   owner. The temporary workaround is the exact protected-base YAML selector, matrix and collector
   in a brokered read-only job, with an owner-approved §3.3 lease per subject and deadline.
   Otherwise hold for repair. From `E`, waived orchestration still requires the complete validation
   predicate above. Carry its lease and dispatch evidence in the aggregate. Preserve the scoped
   Genesis activation sequence in §3.5.1. Retire each waiver route when AFL conformance passes.

### 6.3 Atomic `AGENTS.md` Constitutional Update

```markdown
- From the protected enforcement commit E (§3.5.1), every non-exempt contribution PR proves an
  unbroken 8-link requirements, implementation, frozen-base verification, dual review, live
  non-revocation (`af/revocation-floor@1`), and independent governance-acceptance (`AFLIP`/`ADR`)
  chain anchored to protected `base_sha` via a pinned AFL (`af lang`) workflow carrying signed
  `<!-- afl-run-report@2 ... -->` (legacy `<!-- afl-run-report@1 ... -->` is retained strictly for pre-`E` historical inspection), OR—under a per-job consumed `<!-- af-gap-waiver:v1 -->`—via native
  `af task` carrying `<!-- af-task-report:v1 -->` (`ADR-0142`) bound by `task_report_sha256` and
  selected Attempts in `waiver_execution_receipt`. `pr-report.yml` is strictly read-only and
  enforces `ADR-0268` (`<!-- af-pr-quarantine:v1 -->` present iff quarantined tests are added).
  Protected merges also require complete current hosted validation or exact-subject policy
  exemptions per §6.2. Recheck the selection and evidence at merge, including label changes on
  unchanged Git OIDs. Hosted validation uses admitted AFL orchestration for exempt contributions
  too. A transitional orchestration gap requires repair or a separately consumed bounded waiver.

## AFL and Afactory first (Fail-Closed Dogfooding Law)

- Every consequential controlled SDLC operation executes under admitted AFL authority in
  `.af/coverage-catalog.toml` (preserving read-only/control `af task` inspection subcommands).
  Confirmed capability gaps exit `EX_AFL_GAP = 42`, persist 8-class `ActiveEntityManifest@1` +
  4-record `afl/blocked-intent@1` + redacted `afl/gap-report@1`, and dispatch Fix-Before-Run via
  `af-gap-remediator` (acquiring `AcceptedProposalCap` first when required; depth `0 -> 1`).
  Covered native ingress returns the admitted AFL route. Unknown origins await authorized
  classification at zero spend. Report confirmed gaps to the owner with a temporary workaround
  or attributable no-safe-workaround decision. Execution of a workaround requires a consumed waiver.
- All connectors, `af-legacy-broker`, and JIT-fenced hosted writes claim shared atomic pre-dispatch
  `BusinessMutationReservation@1` keys. `af self optimize` is project-pin-dispatched under
  pre-qualified `ConfirmedOptPlanCap` (refusing under-covered heavy runs before confirmation),
  pre-search `PartitionCommitment@1`, single-use `HoldoutDisclosureCap`, Ring-0
  `MandatoryEvaluationUniverse@1` + 4x4 Pareto gates, uncommitted Task-ID Snapshot delivery
  followed by separately approved commit preparation, `CertifiedRolloutCap`, reversible-only
  default canaries, and pre-traffic durable `--activation-watchdog` auto-rollback.
```

### 6.4 `control-01` Fenced Genesis Handover, `af-legacy-broker` & Reversible Barrier Cutover

1. **4-Step Fenced Genesis-to-Wave-1 Handover (`freeze-drain-reconcile-import`):** (G-H1) Fence
   the sole Genesis authority and set `/var/lib/af-genesis/state = FENCED_EXPORTING` after reserving
   §3.5.1 cutover authority. Deny all new Genesis launch and downstream dispatch. (G-H2) Require
   each enrolled worker's authenticated acknowledgement of the fence epoch, revocation of all
   temporary admission stanzas, and drain of every per-job cgroup and broker route. Include local
   `af-genesis-job-*.scope` cgroups and remote executors. An unavailable worker holds the barrier.
   (G-H3) Reconcile all cost and `mutations.sqlite` reservations against those receipts and settle
   the effects and budgets. (G-H4) Atomically import signed counts, spends, revocation floor and
   mutation reservations into the W1 ledgers. Keep admissions closed through cutover settlement.

   **Worker launch boundary:** Before any Genesis job, enroll a protected worker guard and require
   it on every worker. The sole Genesis WAL binds the consumed admission and reserved budget/effects
   to one job, worker, pin, executable, closure, inputs, epoch and dual-clock deadline. The local
   guard redeems that binding once at process activation under the live launch fence and checks
   expiry synchronously. It provisions the private stanza mount solely to the bound `rc.13`
   process and its required children in a tracked job cgroup. Deny other callers access to the
   mount, worker entrypoint and downstream authority. A host broker holds downstream authority and
   rechecks the same live epoch and deadlines at each dispatch. Expiry or G-H1 synchronously bars
   new launches and effects even with staged stanzas on disk. Revoke mounts, terminate and drain
   workers under that fence. On restart or lost authority contact, deny launch until the guard
   recovers the live state and reconciles any ambiguous launch. GC only collects fenced artifacts.
   Before `E`, qualify the release-independent recovery-only guard from `P`. Root-controlled
   worker entrypoints, private mounts, provider and broker routes, and hosted dispatch deny all
   fresh execution under that guard, including direct legacy invocation. Keep Genesis fenced.
   Preserve independent intake, protected contribution checks and exact reserved recovery slots.
2. **Per-Job Broker Leases, Atomic Pre-Dispatch Claims & Socket Isolation:** All 11 units run with
   `PrivateNetwork=yes` + `InaccessiblePaths=<homelab-control-dir>` (`0660 root:af-broker`) and zero
   PATs. Each job calls `af-legacy-broker acquire-job-lease` (`SO_PEERCRED`); `af-legacy-broker`
   independently derives `business_mutation_key`, atomically claims
   `BusinessMutationReservation@1(PendingInFlight)` **before** executing with `<TOKEN_PLACEHOLDER>`,
   and settles `CommittedFinal` / `UncertainNeedsReconcile`.
3. **`sudo unshare` Retirement & Reversible 72h Barrier Cutover:** Deploy `afl-env/3` (W1) ->
   migrate controllers -> verify 24h with `0` `unshare` calls -> revoke `sudo unshare --mount`. Wave
   2 crosses `/af/v2/cutover/<service>/barrier` (`legacy_active -> draining -> afl_active`) with a
   machine-verified manifest transferring task ownership, Scenario watermarks, grant balances, and
   pending receipts; legacy units stay masked-but-restorable during 72h reversible burn-in before
   permanent deletion.

### 6.5 G0 Charter Bootstrap & ADR/AFLIP Governance Plan

Genesis ratifies `AFLIP-2026-12-09-aflip-process` via §3.5.1. Verify the workspace assent against
the signed protected owner directory or the owner's signed, subject-scoped human delegation.
Bind the charter digest to the passed adoption verification and protected merge receipt. Record
the effective adoption revision before using the charter to authorize Wave-1 acceptance.

**Wave-1 `aflip_design_and_challenge.afl` execution:** Admit the workflow on the captured LKG
bundle with bounded agent and verifier budgets. `capture_design_plan@1` opens the authoritative
design Task over original Requirements, immutable source Snapshot and protected stage/role policy.
`run_design_stage@1` accepts a plan handle, fixed stage and exact input artifact references. The
host runs the declared stage in its captured Task attempt lane, journals actual inputs and outputs
and seals the selected Attempt. Run draft generation (or ingest the optional staged draft), then
`seal_design_document@1` and the protected report check. Run Terra and Kimi challenge stages in
parallel over the same sealed Document, Requirements, Snapshot and passing report check. Feed
their exact selected artifact IDs and digests into a separate final evaluation stage together with
those same common inputs. The workflow obtains an exact-subject `decide` and calls `mint_accepted_cap@1`
only after `verify_acceptance_chain@1` confirms the graph. The ADR branch captures the same source
and Requirements and requires its protected registry check, independent review and accepted ADR.

Resolve all graph edges in the Task Store. Require the evaluator's recorded input set to equal
the selected challenge pair and common inputs, independently of matching plan or subject strings.
Verify passed challenge/report/evaluation outcomes, distinct selected producers in the declared
roles, and accepted report provenance naming the evaluation and both challenges. Recompute the
registry subject from the original Requirements and verify the decision over that digest, with
the issuer enrolled as project owner or holding live human delegation for that scope. Material
revision invalidates the graph and requires fresh challenge, evaluation and decision evidence.
Section 5.3D uses that verified graph for AFLIP acquisition and binds its separate child approval to it.

On a sealed-diff classification mismatch (§3.2.1), keep the candidate quarantined and run the
appropriate proposal branch with its evidence. Restart remediation against the same base and
Requirements with the new cap. Re-seal and reclassify before delivery. A second mismatch, base
drift, rejection or exhausted budget enters the remediation hold and alerts the owner.

Post-release conformance updates `aflip-registry/1` `availability[]` via
`@af/release@1/stage_aflip_availability_pr@1` opening an 8-link Route-1 PR binding
`(release_version, tag_commit_sha, af_binary_sha256, conformance_proof_digest)`. Five ADRs land
across Waves 1–3: (1) `unify-eight-link-pr-evidence-readonly-inspector-and-adr0268.md`, (2)
`enforce-fail-closed-gap-waiver-revocation-floor-and-cross-release-ledgers.md`, (3)
`unify-afl-provider-bindings-noncustodial-callbacks-and-legacy-broker.md`, (4)
`pin-dispatch-prequalified-af-self-optimize.md`, and (5)
`meta-afl-three-ring-partitioned-self-optimization-safety.md`.

---

## 7. Phased Implementation Roadmap with Measurable Exit Criteria & Risk/Rollback Matrix

### 7.1 Genesis G0 + Waves 0–4 Execution Roadmap

The Genesis and W0 roadmap references to the native Task pair use §3.5.1 evidence. W1 enforcement
begins at `E`, after protected prerequisites, signer enrollment, release proof and deployment.
Planned tests verify gap 07 identical-input recovery and zero unapproved repository writes, and
reject early eight-link activation or candidate-selected verifier authority. W1 also exercises
the complete settlement CAS table and rejects a final evaluator of a different challenge pair.
W2 tests a real PR-triggered Remote Check, rejects gate PR merge and wrong-head evidence, recovers
orphaned PRs and branches, and kills the child scheduler after dispatch commit and after activation.
The last-epoch test settles the child without another monitor poll. W3 runs §5.6 binary parity.
Additional exit drills exercise Genesis launch at the expiry boundary with GC stopped, an isolated
remote worker during handover, and a lost activation-merge or gate-switch response with admissions
closed. Exercise denied sole owners outside `V`, role and group matching failure, and absent,
replayed or subject-mismatched interactive proof. Inject post-merge stage failures and a lost
selector response. Roll back with an unconsumed child receipt and an orphan gate PR after its
operator deadline. Wave 3 races hidden reservation against later cross-campaign visible access
in both orders, tries alternate readable sources, and verifies frozen proposer inputs and
candidate-specific universe digests through final certification.
Additional planned exit cases require a lost successful merge response followed by a winning
local expiry CAS and authenticated recovery to `Merged` with zero repeat merge. Refuse a signed
predecessor mirror after floor commit, a principal-only revocation, a revoked binary signer with
fresh trust, and a hosted write whose parent expires or is fenced after grant issuance. Verify the
separate W1 bootstrap selector slot, W2 ordinary release and Rust-gap promotion through `Repinned`,
and refusal to promote an optimizer change through the ordinary-only path. Test unbootable recovery
with a lost slot response, covered native review refusal and unknown-origin zero spend. Seal and
import W0–W2 source archives before retirement, including explicit incomplete ranges. Suspend a
Wave-2 run across Wave-3 selection and decide, resume, inspect and cancel via its captured binding.

Before `E`, qualify the independent hosted merge predicate and recovery-only guard. Test absent
`e2e` or `base-check`, an authorized exemption, a wrong tested SHA, a replaced check attempt and
label-only drift after approval. Drill unbootable Wave-1 rollback with fresh unparented review
and implementation, confirmed-gap intake, allowed exact recovery and a post-`E` gate refusal.
Restart after the positive classification CAS with a verified workaround and zero waivers. Assert
one remediation claim and owner notification obligation. Inject a retryable failure after a
single-run waiver commits an effect. Assert H5 refusal without fresh authority, then test both
authorized paths, crash recovery and preservation of committed mutation and waiver identities.
Qualify W2 and W3 validation routes in §2.2, including event-triggered Dependabot validation.
Wave 4 counts validation orchestration in its coverage denominator and requires zero standalone
orchestration and zero transitional waivers for the entire 30-day conformance window.

| Phase & Target | Scope & Deliverables | Frozen Shapes | Quantitative Conformance & Operational Exit Criteria |
| :--- | :--- | :--- | :--- |
| **Genesis G0** (`rc.13` / `v0.16.0` baseline) | Owner-authorized `ADR-0142` `af task` PRs ratifying `AFLIP-2026-12-09-aflip-process` on `main` and installing `/etc/af/genesis-verifier.toml`, `af-waiver-verify` (`issue-dispatch` + `verify-dispatch`), `af-genesis-waiver-guard` (`exec-oneshot`), `af-genesis-admission-ctl` (WAL-first + `authority_instance_id`), `af-genesis-admission-gc.{service,timer}`, `af-genesis-seed-runner`, `af-genesis-dossier-pack`, `af-genesis-schema-validate`, `fix_afl_gap_seed.afl`. | §1.4 Baseline | 1. `AFLIP-2026-12-09-aflip-process` merged on `main` & `aflip.py check` green.<br>2. `af-waiver-verify` matches §3.3 golden JCS vector byte-for-byte; `af-genesis-admission-ctl` survives mid-install kill/reboot test with `0` orphaned stanzas.<br>3. `af-genesis-seed-runner` produces genuine Route-2 `impl_task_id`+`verify_task_id` report; all 7 Genesis `rc.13` workarounds (§2.3) pass (with `GAP-RC13-08`–`12` tracked in [EMPIRICAL-GAPS-RC13.md](EMPIRICAL-GAPS-RC13.md) and closed in Waves 0–1 below). |
| **Wave 0** (post-`v0.16.0` conditional) | Merge PR #1510 (`@af/workspace@1`, `schema`, `afl-lock/2`, `afl-env/2`, `af/authority-ledger@1`, `af/revocation-floor@1`), typed provider diagnostic codes (`GAP-RC13-09`), and `af lang artifact export` (`GAP-RC13-12`) via G0 seed + Route-2 `af task`; cut signed Wave-0 release via `make release` + `release.yml` + subject-matched proofs. | §1.4 Wave 0 (`afl/ir@6`, `afl/store@39`) | 1. `readonly-codebase-plan.afl` passes with `0` dossier mounts & `0` `E0101` (`GAP-RC13-01`/`02`).<br>2. 100% pass on `openat2` symlink/escape, parser/verifier/sim parity, grant-replay, `af/revocation-floor@1` signature suites, typed provider diagnostic persistence (`GAP-RC13-09`), and digest-verified `af lang artifact export` (`GAP-RC13-12`). |
| **Wave 1** (next conditional) | Land `afl-trust/2` (all packages + Standing Autonomy Grants), `StandingGrantAuth@1`, `afl/decision@4` & `afl/signed-decision@4` (prospective $S_{\text{std}} \cup S_{\text{sole}}$), `afl/sim-suite@3`, `af-admission` (`open-pr\|merge` + `af task` split), `@af/{gap,aflip,git,review,scenario,maintenance,task}@1`, `afl-env/3` + `implementer.rs` (eliminating `prior_diff` duplication + redacted `git apply` retry diagnostics, `GAP-RC13-10`), static mount/`AUTH_MARKERS` checks in `af lang check` (`GAP-RC13-08`/`09`), `af lang doctor` (`GAP-RC13-11`), `af/project-selection@1`, 8-class `ActiveEntityManifest@1`, 4-record `afl/blocked-intent@1`, `BusinessMutationReservation@1`, `af-lineage-reconciler`, `af-gap-remediator`, `aflip_design_and_challenge.afl`, `fix_afl_gap.afl`, `workspace_hygiene.afl`, qualified `af-legacy-broker` PR metadata writer/repair (`GAP-W1-PUB-01`, mandatory prerequisite before read-only `pr-report.yml` cutover), read-only `pr-report.yml` (8-link + `ADR-0268` + live revocation), JIT `afl/hosted-write-grant@1`; cut Wave-1 release via G0 `issue-dispatch`; run 4-step `freeze-drain-reconcile-import` -> SQLite; migrate off `unshare` THEN revoke `sudoers`. | §1.4 Wave 1 (`afl/ir@7`, `afl/store@40`, `afl/sim-suite@3`) | 1. `af-gap-remediator` runs `aflip_design_and_challenge.afl` -> `fix_afl_gap.afl` and passes all 4-record concurrent waiver/native-multiwrite/failure/cancel/supersede/lost-claimant tests.<br>2. 100% `binary_id(af::it)` pass on `ADR-0268` `0`/`1` quarantine block enforcement, qualified W1 broker metadata repair before `pr-report.yml` cutover, Link-8 universal governance rejection across Routes 1–3, live revoked-key rejection, `StandingGrantAuth@1` + prospective single/multi-owner quorum checks, concurrent connector+broker `BusinessMutationReservation@1` exclusion, `workspace_hygiene.afl` live/Snapshot exclusion, JIT expired-parent hosted-write rejection, and `GAP-RC13-08`/`10`/`11` conformance.<br>3. Unbootable Wave-1 rollback drill (with `pending_decision` settled in R2 before R3 barrier) passes; `0` async in 30 core crates & `0` `af-telemetry` in `afl-*`/`af-connector`. |
| **Wave 2** (next conditional) | Build via W1 `aflip_design` + `fix_afl_gap`, publish/cut Wave-2 release via `GAP-W1-PUB-01`/`REL-01` broker leases + JIT `afl/hosted-write-grant@1`; land dedicated Stage-7A Etcd `v2`, `@af/pool@1`, `@std/control@1` (`dispatch_claimed_child_cas@1`), `monitor(poll(cursor)/epoch)`, `sublimit_scope`, `@af/{github@2,release@1,enroll@1}`, native `ADR-0140` two-ref gate-branch `@af/scenario@1`, `@ext/homelab_broker@1`, `fix_afl_gap_publish.afl`, `release_train.afl`, `scenario_triage.afl`, `enroll_principal.afl`; drain SQLite -> Etcd `v2`; cross `/af/v2/cutover/*/barrier` & retire 5 of 6 Python groups after 72h reversible burn-in. | §1.4 Wave 2 (`afl/ir@8`, `afl/store@41`) | 1. 72h burn-in + reversible barrier cutover with `0` split-brain dispatches, `0` duplicate `BusinessMutationReservation@1` writes, `ADR-0140` two-ref gate-branch E2E + orphan cleanup, & unbootable Wave-2 full `@1` Etcd->SQLite digest-verified rollback drill.<br>2. `fix_afl_gap_publish.afl` & `release_train.afl` self-host (`GAP-W1-PUB-01`/`REL-01`/`SCEN-01` retired); 5 of 6 Python controller groups deleted. |
| **Wave 3** (next conditional) | Adopt `ADR-0104` & `ADR-0044` narrowing ADR; land `af/opt-capture-index@1` + `af/opt-archive@1` (`--bootstrap-from-legacy`), `af/activation-ledger@1` + `--activation-watchdog`, `afl/sim-suite@4`, `sim-from-trace`, top-level `memory`, `for_batch`, `exit_revise`, global `af-holdout-vault` (`PartitionCommitment@1`, `HoldoutDisclosureCap`), `MandatoryEvaluationUniverse@1`, `@af/{bench,optimize}@1`, `prepare_commit_from_snapshot@1`, `CertifiedRolloutCap`, `WorkflowPinActivationCap`, `optimize_afl.afl`, `opt_publish_pr.afl`, `opt_shadow_canary_promote.afl`, `monitor gap_mining_to_aflip`; retire `ci_slo_controller.py`. | §1.4 Wave 3 (`afl/ir@9`, `afl/store@42`, `afl/sim-suite@4`) | 1. Pre-confirmation `< 10` heavy-case refusal (`E_OPT_HEAVY_COVERAGE_INSUFFICIENT`), 4-valued ring precedence (`winner: none` on `FatalBoundaryRejected`/`RecommendationOnly`), `afl/sim-suite@4` binary Arrow/Git-tree parity, `PartitionCommitment@1` 4-way anti-contamination, `HoldoutDisclosureCap` isolation, & `MandatoryEvaluationUniverse@1` omitted-gate/trap rejection pass 100%.<br>2. Uncommitted Task-ID Snapshot -> `prepare_commit_from_snapshot@1` -> PR flow, `CertifiedRolloutCap` substitution rejection, reversible-only canary ceiling, watchdog auto-rollback, single-`Txn` `promote_workflow_pin@1` (`WorkflowPinActivationCap`, leaving binary `promote_bundle@1` human-only), & atomic `dispatch_claimed_child_cas@1` cross-generation recovery pass 100%.<br>3. All 6 Python controller groups retired (`0` remaining). |
| **Wave 4** (Steady-State) | Retire all transitional waivers; continuous Ring-2 optimization & Ring-1 generation-separated meta-evaluation across all 8 SDLC domains & 12 workstreams. | Post-Wave-3 steady-state (`>= Wave-3`, post-`v0.16.0`) | **Architecture Conformance:** 100% non-waived `.af/coverage-catalog.toml` coverage for 30 consecutive days with `0` Tier-0 safety/policy regressions.<br>**Operational Burn-In KPI:** Track holdout-certified Ring-2 Pareto promotions under live fleet load. |

### 7.2 Risk, Failure-Mode & Rollback Matrix

| Failure Mode / Risk | Prevention Guard | Deterministic Rollback / Recovery Action |
| :--- | :--- | :--- |
| **Unbootable `vN+1` (Wave 2 -> Wave 1 or Wave 1 -> Wave 0) with active decisions/claims/branches** | Pre-activation 8-class `ActiveEntityManifest@1` + 5-step `RollbackTransaction@1` WAL. | Step R2 runs standalone `af-lineage-reconciler` **before** R3 zero-active barrier & complete Etcd->SQLite `@1` table transfer + `af-pre-wave1-fence-shim` install (§3.5.3). |
| **Dispatched child or Remote Check cleanup outstanding at rollback** | Supervisor receipt predicate and independently reserved recovery slots (§§4.3–4.4). | Retain or transfer unsettled child claims and recovery obligations under a fence. Block reacquisition until authenticated settlement and verify destination enforcement before R5 unquiesce. |
| **Committed merge discovered after local expiry, supersession, or later checkpoint failure** | Exact-subject receipts, `PublicationSubject@1`, original reservation, preserved `prior_merge_reservation_key` on `SupersededPendingDrain`, and CAS checkpoint holds (§3.2.2). | Recover to `Merged` from fenced `PrOpen` or `PublicationFailedOrAbandoned(ResolvedPr, _)`, or record authenticated merge evidence on `SupersededPendingDrain` under the closing fence so `Finish closing` settles `SettledSuperseded` without stranding (B41). With live authority resume unfinished work or obtain exact approval for a corrective epoch. Preserve committed receipts and unrelated holds. |
| **Genesis drained but activation response lost** | Independent pre-reserved cutover slots and closed barrier (§§3.5.1, 6.4). | Reconcile exact PR, protected ref and gate state. Settle committed slots once and authorize only verified unfinished work. Keep admissions closed until enforcement is verified. |
| **Revoked signer or stale revocation mirror used for PR or rollback** | Current authoritative head and key plus principal-epoch checks (§1.4). | Refuse at verification and dispatch. Require independent release replacement or re-signing for binary-signer revocation before activation (§3.5.3). |
| **Queued GHA release/perf job executing after parent lease expiry or rollback** | Broker-only submission and atomic grant redemption under live parent, floor and fence (§6.2). | Reject expired or fenced grants at dispatch. Reconcile ambiguous submissions against the original slot and external effect identity. |
| **Concurrent connector/broker/waiver duplicate mutation** | Shared atomic pre-dispatch `BusinessMutationReservation@1` (`PendingInFlight` / `UncertainNeedsReconcile` / `CommittedFinal`). | Second caller fails closed (`E_BUSINESS_MUTATION_IN_FLIGHT_OR_UNCERTAIN`); H1..H5 fence-first handoff reconciles uncertain state before successor run. |
| **Canary irreversible effect, bundle substitution, wall overrun, or controller crash** | `CertifiedRolloutCap` at all sinks, reversible-only `CanaryEffectCeiling`, remaining-wall headroom clamp, pre-traffic ledger `AutoRollbackCapability`. | Independent Layer -1 `--activation-watchdog` executes `rollback_bundle` on missed `15m` heartbeat, ceiling/Tier-0 breach, or fence deadline, restoring 100% baseline routing. |
| **Bootstrap regression breaking primary `fix_afl_gap.afl` & `af task`** | LKG `Bundle(vN)` execution + `/etc/af/genesis-verifier.toml`. | Tier-2 waived `af task` on LKG, or Tier-3 clean-LKG host (`Bundle(vN-1)`) 8-link Route 1/2 + `afl/recovery-attestation@1` (§6.2). |

---

## 8. Blocker Disposition Log

Round 3 addresses B04 (late merge settlement), B28 (authoritative revocation), B30 (hosted write
redemption), B31 (ordinary promotion), B32 (trust and rollback authority), B33 (source-owned
export), B34 (positive gap classification) and B35 (captured release dispatch). These design
revisions supersede the historical B04, B28 and B30 rows. Conformance drills are planned (§7.1).

Round 4 (`cont-4-try-2`) closed all five Round-3 blockers (`B36`–`B40`) while keeping all 35 prior
findings (`B01`–`B35`) closed, and surfaced three final lifecycle edge cases (`B41`–`B43`). In
parallel, `cont-4-try-1` (`run-exec-895dc91c...`) achieved `VERDICT — APPROVE` (`0` blockers across
37 findings). Per explicit owner directive (`2026-12-29`), `B41`–`B43` are resolved directly in this
final document without re-sending for another review cycle:
- **B41 (`§§3.2.2–3.2.3, 7.2`):** Preserved `prior_publication_subject` and
  `prior_merge_reservation_key` on `SupersededPendingDrain` and added an explicit committed-merge
  reconciliation transition from `SupersededPendingDrain` that seals the merge reservation
  `CommittedFinal`, records `settled_merge_sha` + `settled_merge_evidence_digest` under the
  closing fence, prohibits further publication, and lets `Finish closing` commit `SettledSuperseded`
  + `SupersededSettled` cleanly.
- **B42 (`§§1.4, 3.2.2, 3.4C`):** Introduced the closed `PublicationSubject@1` union
  (`DeliveredWorktree`, `PreparedCommit`, `DispatchedPrCreation`, `ResolvedPr`) across
  `PublicationFailedOrAbandoned` and `HoldOnPublicationFailure` with per-variant recovery/retry
  guards and pre-PR / ambiguous-creation parity tests—eliminating any fabricated PR number before
  `open_pr_with_report@2`.
- **B43 (`§§3.2.2–3.2.3, 3.3, 6.2`):** Separated durable intermediate effect journaling (keeping
  `IntentOpen` + live `WaiverLeaseActive` and remaining reserved write slots intact across
  dispatcher restarts) from `ReconcilingPostEffect` entry (guarded strictly on interrupted initial
  execution or failed/expired/revoked/fenced attempts), giving authenticated complete waiver
  execution precedence over successor creation and adding the multi-write + restart gate fixture.

| ID | Design Resolution Status & Exact Original Astra xhigh Finding | Canonical Resolution Section & Enforced Architectural Invariant |
| :--- | :--- | :--- |
| **B01** | Revised gate PR lifecycle. | §§2.1–2.2, 4.3, 6.2 bind operator approval to exact check/base/head/ref, authenticate inspection, deny merge and reconcile both orphan resources. |
| **B02** | Revised gap 07 capture and publication. | §§2.3, 3.4A, 7.1 require durable report ID, JSON receipt recovery and an admitted Task for separately approved redaction. |
| **B03** | Revised bootstrap and enforcement sequence. | §§1.4, 3.5.1, 6.2 use baseline authority for Genesis and activate W1 gates at protected commit `E` after independent deployment. |
| **B04** | Revised exclusive intent settlement. | §3.2.2 specifies CAS sources, independent drain counts, expiry, holds and immutable terminal receipts. |
| **B05** | Revised hosted write identity. | §§3.2.3, 6.2 reserve, allocate and reconcile canonical write slots individually across adapters. |
| **B06** | **Preserved (Closed)** — Waiver JCS signing preimage, separated signing body, executable/closure binding, consumer checks, and dynamic waiver ceiling. | **§3.3:** Split `body`/`owner_signature`, `af:waiver:v1\0` JCS golden vector, requester chain binding, executable/closure digests, `WaiverCeilingConstraint`. |
| **B07** | **Preserved (Closed)** — Single consumption domain, atomic authority-ledger reservations, bounded renewals, and dual-clock expiry. | **§1.4, §3.3:** Single `consumption_domain`, upfront per-job run & cost reservation in `af/authority-ledger@1`, renewal caps, `CLOCK_BOOTTIME >= 100500` ppm + UTC check. |
| **B08** | **Preserved (Closed)** — Unified protected-base report & selected-Attempt provenance chain across Routes 1, 2, and 3. | **§6.2–§6.3:** All 3 routes bind `requirement_digest`, `impl_id` + `selected_impl_attempt_id`, tree/diff digests, frozen-base `verify_id` + `selected_verify_attempt_id`, dual review, and `task_report_sha256` in `waiver_execution_receipt`. |
| **B09** | **Preserved (Closed)** — Host-resolved `selected_attempt_id`, common `DeliveryOutcome`, head/destination-bound publication `decide`, and separate post-CI merge `decide`. | **§3.4B–C, §4.3, §5.3B:** `git.seal_candidate@1` resolves `selected_attempt_id` from `AttemptWorktreeCap`; closed `DeliveryOutcome`; `proposed_head_sha` & destination bound before `open_pr_with_report@2`; post-CI `merge_cas@2`. |
| **B10** | Revised proposal acquisition and acceptance graph. | §§3.2.1, 4.3, 5.3D, 6.2, 6.5 require evaluator input equality, original Requirements, issuer/adoption evidence and bounded sealed-diff reacquisition. |
| **B11** | Revised binary simulator fixture protocol. | §5.6 pins stream framing, raw Git-tree payload, empty patch, generated byte digests and signed requester/capability associations, with positive parity checks. |
| **B12** | **Design Resolved** — Confirmed measured heavy run silently degrading into paid `analyze_insufficient_coverage` fallback; missing oracle/resource dispositions. | **§5.1, §5.3A, §7.1:** Zero-token pre-confirmation qualification refuses `< 10` heavy cases (`E_OPT_HEAVY_COVERAGE_INSUFFICIENT`), missing oracle (`E_OPT_ORACLE_UNAVAILABLE`), or ineligible resources (`E_OPT_RESOURCE_INELIGIBLE`) before confirmation, requiring explicit `--mode analyze` confirmation; `$0` abort on runtime/resume drift. |
| **B13** | **Preserved (Closed)** — Closed 4-valued boundary verdict exiting search and clearing prior winners on fatal/Ring-0 hits, with defined loop-exhaustion settlement. | **§5.2–§5.3A:** `FatalBoundaryRejected` & `RecommendationOnly` immediately `exit_revise` with `winner: none`; `RecoverableCandidateSkip` preserves `state.winner`; `finalize_dev_search@1` settles exhaustion. |
| **B14** | **Preserved (Closed)** — Single global holdout disclosure endpoint, cross-corpus `UNIQUE(case_digest)`, and write-ahead exposure logging. | **§4.2, §5.4:** Single global `afl-trust/2.holdout_authority_endpoint` (`af/holdout-ledger@1`), cross-corpus `UNIQUE(case_digest)`, pre-unseal `Exposed` persistence. |
| **B15** | **Preserved (Closed)** — Complete 16-cell (4x4) baseline-by-candidate per-gate outcome matrix, 100% traps, paired `lcb95`, and Tier-1 $\epsilon_k$. | **§5.5:** Frozen 4x4 per-gate matrix, 100% mandatory traps, cluster-resampled paired block bootstrap `lcb95`, Holm-Bonferroni Tier-1 $\epsilon_k$ win. |
| **B16** | **Design Resolved** — Mutable `candidate_bundle_ref: Text` passed to downstream envelope, shadow, canary, and promotion sinks after initial verification. | **§4.3, §5.3C, §7.1:** `verify_result_for_rollout@1` pins content-addressed bundle bytes and mints immutable **`opt.CertifiedRolloutCap`** required by every downstream rollout op, re-verifying effective closure & ring under the activation fence (`E_ROLLOUT_BUNDLE_SUBSTITUTION_DETECTED`). |
| **B17** | Revised claimed-child recovery. | §§4.3–4.4, 5.3D, 7.1 persist start obligations and reconcile authenticated receipts independently of monitor lifetime. |
| **B18** | **Design Resolved** — Unisolated multi-job `repair_queue.py` Genesis invocation and un-drained live Genesis executors during SQLite handover. | **§2.3, §3.5.1, §6.4:** `af-genesis-waiver-guard exec-oneshot` isolates single-job payloads in transient cgroups with stripped PATs, upfront cost tranches, and `mutations.sqlite` pre-claims; 4-step `freeze-drain-reconcile-import` fences Genesis, kills/drains live scopes, and reconciles reservations before SQLite admissions open. |
| **B19** | **Preserved (Closed)** — Synchronous sole Etcd `v2` writer `crates/af`, verified staged redo takeover, shared cutover barrier, and fail-closed quorum refusal. | **§4.4, §6.4:** Dedicated Etcd cluster, sole writer `crates/af` under `/af/v2/guard`, SHA-256 redo verification, `/af/v2/cutover/<service>/barrier`, `E_CLUSTER_QUORUM_REQUIRED`. |
| **B20** | **Design Resolved** — Wave-1 -> Wave-0 R2-before-R3 zero-active rollback deadlock and incomplete Etcd->SQLite unsettled-record/reservation transfer. | **§3.5.3, §7.1–§7.2:** 5-step `RollbackTransaction@1` runs release-independent `af-lineage-reconciler` in **Step R2** (settling & retiring active entities without opening `afl/store@*`) **before** Step R3 zero-active check, full `@1` Etcd->SQLite table/reservation transfer + SHA-256 parity check, and pre-swap `af-pre-wave1-fence-shim` activation. |
| **B21** | **Design Resolved** — Uncompensated irreversible canary effects, unconstrained `canary_max_wall` vs. `72h` fence, and missing pre-return crash rollback executor. | **§4.3, §5.3C, §7.2:** Default `CanaryEffectCeiling` permits only reversible/read-only ops (`E_CANARY_IRREVERSIBLE_EFFECT_FORBIDDEN`); clamps `canary_max_wall` reserving decision + `2h` settlement headroom within `72h` fence; persists `AutoRollbackCapability` in `af/activation-ledger@1` **before** live traffic for independent Layer -1 `--activation-watchdog` execution. |
| **B22** | **Design Resolved** — Pre-issuance `on_decision_requested` quorum deadlock under single-owner exclusion and lost originating human requester across service dispatch. | **§1.4, §3.3, §4.1, §5.6:** Preserves `RequesterChain@1` across service dispatch; defines prospective `on_decision_requested` signed-trust predicate $\lvert S_{\text{std}} \cup S_{\text{sole}} \rvert \ge \text{quorum}$ (`afl/decision@4`) paired with consumption-time `on_decision_submitted` interactive `afl/auth-challenge@1` verification (`afl/signed-decision@4`). |
| **B23** | **Design Resolved** — Undeclared `read_only`/`sandbox_exec` holdout authority consumption in `run_sealed_holdout@1` lacking dedicated single-use disclosure capability and credential isolation. | **§4.3, §5.3A, §5.4:** Declares `reserve_holdout_disclosure@1` & `run_sealed_holdout@1` as `reconcilable_mutation` coordinator ops; mints single-use **`HoldoutDisclosureCap`** bound to approved experiment `Receipt<Decide>`, winner, frozen diff, corpus, epoch, and ceiling; commits `Exposed` before byte release; isolates `@af/bench@1` children in credential-free `CLONE_NEWNET` sandboxes. |
| **B24** | **Design Resolved** — Non-executable SDLC-8 `workspace_hygiene.afl` lacking host cleanup ops outside banned `make worktree-sweep` / `target-sweep` leaves. | **§2.1–§2.2, §3.4B, §4.2–§4.3:** Adds signed `@af/maintenance@1` (`plan_hygiene_sweep@1`, `execute_hygiene_plan@1`, `record_hygiene_skip@1`) enforcing `openat2`, `ActiveEntityManifest@1`/lock/preserved-Snapshot/unmerged exclusions, write-ahead `HygieneSweepJournal@1`, and type-valid `workflows/workspace_hygiene.afl`. |
| **B25** | **Design Resolved** — Holdout contamination via dev-trial cases, workspace-visible fixtures, or proposer-visible archive/feedback registered into fresh holdout corpora. | **§5.1, §5.4, §5.6:** Commits vault-isolated `PartitionCommitment@1` **before** search; enforces 4-way canonical + derivation-lineage disjointness against `DevCorpus`, workspace files at `base_sha`, proposer-visible archive/`memory`/feedback, and global `af/holdout-ledger@1`; keeps answers & trap labels strictly inside Ring-0 host oracle. |
| **B26** | **Design Resolved** — Vacuous/omitted gates or traps when quantifying only over experiment-supplied `required_gate_ids` and `mandatory_trap_ids`. | **§5.1, §5.5–§5.6:** Ring-0 oracle independently derives non-empty `MandatoryEvaluationUniverse@1` $(U_{\text{gates}}, U_{\text{cases}}, U_{\text{reps}}, U_{\text{traps}})$ from protected policy, baseline closure, actual diff, and sealed corpus, enforcing exact set equality (`E_MANDATORY_GATE_OMITTED` / `E_MANDATORY_TRAP_OMITTED` distinct from `Missing`). |
| **B27** | **Design Resolved (New)** — Mandatory `<!-- af-pr-quarantine:v1 -->` violating `ADR-0268` when a PR adds zero quarantined tests. | **§2.1, §4.3, §6.2–§6.3:** Shared protected-base `quarantine_applicable(base_sha, head_sha)` predicate across `open_pr_with_report@2`, `repair_pr_metadata@2`, broker, and read-only `pr-report.yml` requiring `1` matching block when quarantined tests are added and `0` blocks (`E_PR_FORBIDDEN_QUARANTINE_BLOCK_PRESENT`) otherwise. |
| **B28** | **Design Resolved (New)** — `base_sha`-only PR signer check and serial-only rollback check permitting keys revoked in live authority state. | **§1.4, §3.3, §3.5.3, §6.2, §7.2:** Replicates monotonic signed **`af/revocation-floor@1`** (`refs/af-authority/revocation-floor`); intersects `ProtectedBase ∩ af/revocation-floor@1` (`revoked_key_ids` + `min_rollback_trust_serial`) fail-closed across admission, `pr-report.yml`, publication, JIT hosted writes, and rollback Step R3 (`af self rebundle-trust`). |
| **B29** | **Design Resolved (New)** — `optimize_afl.afl` creating a commit inside delivery vs. `self-optimizer.md` uncommitted Task-ID Snapshot boundary required before `opt_publish_pr.afl`. | **§4.3, §5.3A–B, §6.1:** `optimize_afl.afl` delivers an uncommitted Task-ID Snapshot (`SnapshotDeliveryReceipt@1` + `commit_preimage_digest`); `opt_publish_pr.afl` obtains separate owner `decide` approval and calls `git.prepare_commit_from_snapshot@1` to create and verify `proposed_head_sha` before PR publication `decide`. |
| **B30** | **Design Resolved (New)** — Gate-only `afl/hosted-dispatch@1` check allowing queued GHA privileged jobs to write after parent expiry, revocation, or rollback. | **§1.4, §2.1, §6.1–§6.2, §7.2:** Binds `afl/hosted-dispatch@1` to repo, protected workflow blob SHA-256, mutation envelope, and `BusinessMutationReservation@1`, paired with pre-write `af-waiver-verify acquire-hosted-write` minting `120s` single-write **`afl/hosted-write-grant@1`** after live parent/revocation/fence/ceiling recheck and lost-ACK `UncertainNeedsReconcile` recovery. |
| **B31** | **Closed (Astra xhigh)** — Ordinary release promotion and Wave-1/Wave-2 bootstrap selector slot blocked by optimizer-only `CertifiedRolloutCap`. | **§1.4, §3.5.1, §3.5.3, §4.3, §5.3C:** Separate `ReleasePromotionCap` for ordinary releases, with additional `CertifiedRolloutCap` + canary required whenever optimizer-derived changes are included. |
| **B32** | **Closed (Astra xhigh)** — Direct unwaived `af self rollback-bundle` / `rebundle-trust` bypassing admitted AFL authority. | **§1.1, §2.1, §3.5.3, §6.1, §6.3:** Admitted AFL trust-rotation and rollback workflows plus independently reserved, signed, audited break-glass recovery transaction. |
| **B33** | **Closed (Astra xhigh)** — `archive-export --bootstrap-from-legacy` violating ADR-0145 prohibition on opening earlier-release stores. | **§1.2, §1.4, §5.1, §6.1, §7.1:** Source-release-owned immutable interchange export (`export_history@1`) with signed watermarks and explicit missing-range accounting. |
| **B34** | **Closed (Astra xhigh)** — Unconditional exit `42` on covered native ingress (`af review`) and unguarded zero-spend `TriagePending`. | **§1.1, §2.1, §3.1–§3.2, §6.1–§6.3:** Policy redirect for covered native ingress; exit `42` reserved for positively established gaps; zero-spend `ClassificationPending` isolation before paid triage. |
| **B35** | **Closed (Astra xhigh)** — Active selector routing stranding captured in-flight runs/Tasks after ordinary promotion. | **§1.2, §2.1, §2.4, §3.5.2, §6.1:** Immutable `CapturedDispatchBinding@1` resolving existing run/decision/Task-ID/settlement operations to original release bundle, store namespace, and coordinator. |
| **B36** | **Closed (Astra xhigh)** — Unconstrained `policy.required_ci_checks` omitting mandatory hosted checks or ignoring post-verification label drift. | **§3.4C, §4.3, §5.3B, §6.2–§6.3:** Independent protected-base derivation of complete hosted validation + exemptions and guarded submission-time revalidation. |
| **B37** | **Closed (Astra xhigh)** — Hosted validation orchestration outside admitted AFL authority. | **§2.1–§2.2, §6.2, §7.1:** Admitted `workflows/hosted_validation.afl` owning event selection, bounded fan-out, collection, and signed evidence aggregation (including exempt contributions). |
| **B38** | **Closed (Astra xhigh)** — Successor ownership transfer lacking fresh repaired-bundle admission or bounded waiver re-consumption. | **§3.2.2–§3.2.3:** Independent remediation progress during reconciliation; H5 requires fresh repaired-bundle admission (plus synthesized-workflow approval) or fresh bounded waiver consumption preserving original mutation identities. |
| **B39** | **Closed (Astra xhigh)** — Stranded intermediate gap classification before queuing verified-workaround remediation. | **§3.1–§3.2.2:** Atomic CAS recording verified workaround disposition and entering `RemediationQueued` in one commit with idempotent crash recovery. |
| **B40** | **Closed (Astra xhigh)** — Post-rollback legacy admission reopening before positive enforcement verification. | **§3.5.3, §6.1, §6.4, §7.1:** Independent recovery-only guard denying fresh legacy execution until positive enforcement, gap intake, and post-`E` contribution protection are verified. |
| **B41** | **Resolved (Final, Owner-Directed)** — Late-discovered committed merge stranded when supersession (`SupersededPendingDrain`) already won the intent CAS. | **§3.2.2–§3.2.3, §7.2:** Preserves `prior_publication_subject` & `prior_merge_reservation_key` on `SupersededPendingDrain`; adds committed-merge reconciliation CAS from `SupersededPendingDrain` sealing reservation `CommittedFinal` and retaining merge evidence under the closing fence for `SettledSuperseded` + `SupersededSettled`. |
| **B42** | **Resolved (Final, Owner-Directed)** — Pre-PR rejection/expiry at `CommitPrepared`/`WorktreeDelivered` or ambiguous `open_pr_with_report@2` reply forced into `PrFailedOrAbandoned(pr_number, reason)` with no PR number. | **§1.4, §3.2.2, §3.4C:** Closed `PublicationSubject@1` union (`DeliveredWorktree`, `PreparedCommit`, `DispatchedPrCreation`, `ResolvedPr`) across `PublicationFailedOrAbandoned` & `HoldOnPublicationFailure` with per-variant recovery/retry guards and pre-PR/ambiguous-creation parity tests. |
| **B43** | **Resolved (Final, Owner-Directed)** — Intermediate `CommittedFinal` write under a live multi-write waiver (`max_cumulative_writes > 1`) prematurely entering `ReconcilingPostEffect` and H1-fencing remaining authorized writes. | **§3.2.2–§3.2.3, §3.3, §6.2:** Separates durable intermediate effect journaling (keeping `IntentOpen` + live `WaiverLeaseActive` and remaining reserved slots intact across restarts) from `ReconcilingPostEffect` entry (guarded strictly on interrupted/failed/expired/revoked/fenced attempts), with authenticated completion precedence and multi-write + restart gate fixtures. |
