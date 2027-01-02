# AFactory Autonomous SDLC Platform — Generic Architecture & Post-Gap Evolution Plan (Document 1A)

> [!NOTE]
> **Split Specification — Part 1A (Generic Platform).**  
> Companion documents:
> - **Part 1B (AFactory Tenant #1 Profile):** [afactory-dogfooding-profile.md](AFACTORY-PROFILE.md)
> - **Formal Consolidated Reference Spec (`B01`–`B43`):** [self-improving-dogfooding-design.md](FORMAL-SPEC.md)
> - **Empirical `v0.16.0-rc.13` Gaps & Impact Register (`GAP-RC13-01`–`12`):** [empirical-gaps-and-impact.md](EMPIRICAL-GAPS-RC13.md)
>
> **Owner Decisions Incorporated (`2026-12-29`):**
> 1. Clean separation between the **generic multi-repo AFactory platform** (this document) and the **AFactory self-hosting dogfooding profile** (Document 1B).
> 2. **Unattended cron-driven autonomy:** All 5 SDLC workflow classes run on cron/events without human supervision under signed **Standing Autonomy Grants** (rolling budgets + circuit breakers).
> 3. **Auto-merge when CI passes:** **All PRs** produced by admitted workflows (Green CI, Flaky Test Autofixer, Bug Fix, Implementation, and Workflow Meta Improvement) may **auto-merge via CAS** once the repository's protected CI and required gates pass.
> 4. **Deferred activation parameters (`TBD`):** Initial Tenant #1 rolling budget caps (runs/tokens/USD per window) and the Ring-1 meta-optimizer self-edit rule (immediate auto-promotion vs. 24h veto window) remain `TBD` pending explicit owner sign-off prior to Phase 1 activation.

---

## 1. Platform Vision & Core Model

AFactory is a **general-purpose, self-improving autonomous SDLC platform** that any software repository can adopt. Instead of ad-hoc scripts or human-babysat coding agents, a repository expresses **each class of SDLC work as a versioned AFL workflow (`.af/workflows/*.afl`)**, schedules them on **cron and Git/CI events**, and runs a **Meta-AFL optimization workflow** that continuously improves those workflows based on real execution outcomes.

```text
+======================================================================================+
|                           ANY REPOSITORY ONBOARDED TO AFACTORY                       |
|  .af/project.toml      — repo metadata, test/build/bench profiles, editable globs    |
|  .af/schedules.toml    — cron & event triggers + rolling budgets + circuit breakers  |
|  .af/trust.toml        — Standing Autonomy Grant (signed once, renewable, revocable) |
|  .af/workflows/*.afl   — 5 core SDLC workflows (customizable per repo):              |
|     1. green_ci.afl               3. bugfix.afl               5. workflow_meta_      |
|     2. flaky_test_autofixer.afl   4. implement.afl               improve.afl         |
+==========================================+===========================================+
                                           | admitted via af-admission (zero ambient creds)
                                           v
+======================================================================================+
|                        GENERIC AFACTORY AUTONOMOUS PLATFORM                          |
|  [Cron & Event Scheduler] -> [Standing Autonomy Evaluator] -> [Pool Placement]       |
|  [AFL V1 Sync Engine]     -> [Sandboxed Connectors: @af/{workspace,git,github,bench}]|
|  [Auto-Merge Broker]      -> merge_cas@2 when protected CI passes (0 human decide()) |
|  [Meta-AFL Safety Tower]  -> Ring 0 (protected oracle/CI/trust) > Ring 1 > Ring 2    |
|  [Layer -1 Watchdog]      -> reversible canary + automatic rollback on SLO breach    |
|  [Cross-Release Ledgers]  -> authority | revocation | mutations | holdouts | archive |
+======================================================================================+
```

### Core Platform Guarantees (Repo-Agnostic)
1. **Unattended Autonomy with Hard Cryptographic Guardrails:** No human `decide()` is required on the routine path—safety comes from **Ring-0 isolation** (workflows cannot weaken CI, verifiers, trust roots, or holdouts), **rolling cost/rate caps**, **live revocation**, and **automatic post-merge/canary rollback**.
2. **All PRs Auto-Merge When CI Passes:** Any admitted workflow PR executes `github.merge_cas@2` automatically as soon as the repository's protected-base CI checks (and any configured independent review/holdout gates) succeed for the exact `base_sha`/`head_sha` and current labels.
3. **Zero Duplicate or Racing Mutations:** Every external write (PR open, PR edit, merge, branch push, release tag) claims a canonical `BusinessMutationReservation@1` key before dispatch, preventing concurrent cron ticks from double-opening PRs or double-merging.
4. **Fail-Closed Gap Detection:** If a task cannot be expressed or executed in AFL today, the platform flags the owner with a concrete gap report (`EX_AFL_GAP = 42`), a bounded temporary workaround if safe, and (for platform tenants) triggers Fix-Before-Run remediation rather than silently falling back to unguarded scripts.
5. **Synchronous Core & Strict Isolation:** The platform engine remains strictly synchronous with zero ambient credentials, strict separation between async ingress and state writers, immutable per-release reducer stores (`CapturedDispatchBinding@1` drains prior-release runs on their captured binary), and broker-only credential custody (see [AFACTORY-PROFILE.md](AFACTORY-PROFILE.md) for Tenant #1's Rust crate boundaries and ADR bindings).

---

## 2. Onboarding Any Repository in Minutes

To adopt AFactory, **any repository** adds four minimal files under `.af/` (scaffolded via `af init --autonomous`):

1. **`.af/project.toml`** — Declares repo slug, default branch, Ring-0 protected paths (e.g., `.github/workflows/**`, `.af/trust.toml`, `af-verifiers/**`), Ring-2 editable workflow/prompt globs (`.af/workflows/**`, `.af/prompts/**`), build/test check commands, and benchmark/oracle profile.
2. **`.af/workflows/*.afl`** — The repository's SDLC workflows (starting from the 5 built-in platform templates below; authors edit them via normal PRs verified by `af lang check` + auto-lock + smoke simulation).
3. **`.af/schedules.toml`** — Cron expressions (each with explicit IANA `timezone`), webhook/event bindings, concurrency caps, cooldowns, rolling budgets, and circuit breakers *(illustrative generic defaults below; initial Tenant #1 rolling caps remain `TBD` pending owner confirmation)*:

   ```toml
   schema = "af/schedules@1"

   [[triggers]]
   id = "green-ci"
   workflow = ".af/workflows/green_ci.afl"
   cron = "*/20 * * * *"
   timezone = "UTC"
   events = ["check_suite.completed:failure", "push:main"]
   max_concurrent = 1
   cooldown = "10m"
   rolling_budget = { window = "24h", max_runs = 24, max_cost_usd = 25 }
   circuit_breaker = { consecutive_failures = 3, pause_for = "2h", notify_owner = true }

   [[triggers]]
   id = "flaky-test-autofixer"
   workflow = ".af/workflows/flaky_test_autofixer.afl"
   cron = "0 */4 * * *"
   timezone = "UTC"
   max_concurrent = 2
   cooldown = "30m"
   rolling_budget = { window = "24h", max_runs = 6, max_cost_usd = 40 }
   circuit_breaker = { consecutive_failures = 3, pause_for = "12h", notify_owner = true }

   [[triggers]]
   id = "bugfix"
   workflow = ".af/workflows/bugfix.afl"
   cron = "*/30 * * * *"
   timezone = "UTC"
   events = ["issues.labeled:bug+af-auto"]
   max_concurrent = 3
   cooldown = "15m"
   rolling_budget = { window = "24h", max_runs = 15, max_cost_usd = 80 }
   circuit_breaker = { consecutive_failures = 4, pause_for = "6h", notify_owner = true }

   [[triggers]]
   id = "implement"
   workflow = ".af/workflows/implement.afl"
   cron = "0 */2 * * *"
   timezone = "UTC"
   events = ["issues.labeled:feature+af-auto"]
   max_concurrent = 2
   cooldown = "30m"
   rolling_budget = { window = "24h", max_runs = 8, max_cost_usd = 120 }
   circuit_breaker = { consecutive_failures = 3, pause_for = "12h", notify_owner = true }

   [[triggers]]
   id = "workflow-meta-improve"
   workflow = ".af/workflows/workflow_meta_improve.afl"
   cron = "0 3 * * *"
   timezone = "UTC"
   max_concurrent = 1
   cooldown = "12h"
   rolling_budget = { window = "7d", max_runs = 7, max_cost_usd = 100 }
   circuit_breaker = { consecutive_rollbacks = 2, pause_for = "7d", notify_owner = true }
   ```

4. **`.af/trust.toml` (Standing Autonomy Grant):** Signed **once** by the repo owner (renewable e.g. every 30–90 days, instantly revocable via `af/revocation-floor@1`). It replaces per-PR interactive `decide()` pauses with declarative **Autopilot Tiers**:

| Scope / Ring | Unattended Execution & Auto-Merge Policy | Mandatory Automated Gates Before `merge_cas@2` | When Owner Is Paged |
| :--- | :--- | :--- | :--- |
| **Product Code PRs** (`green_ci`, `flaky_test_autofixer`, `bugfix`, `implement`) | **Fully unattended auto-merge when CI passes** | Protected-base CI 100% green (`wait_checks@2` on exact `base_sha`/`head_sha` + labels) + independent read-only AFL review (`0` blockers) + path scope excludes Ring-0 trust/CI files | Circuit breaker opens, budget exhausted, or post-merge `main` regression fails auto-revert |
| **Ring-2 Workflow / Prompt Optimizations** (`workflow_meta_improve.afl`) | **Fully unattended auto-merge & auto-promote** | Zero Ring-0/1 edges + `DevCorpus` win + single-use sealed `HoldoutCorpus` 4×4 Pareto pass + 100% planted traps + CI green → auto-merge → reversible canary + watchdog → auto-promote | Two consecutive canary rollbacks or holdout/oracle unavailability |
| **Ring-1 Meta-Optimizer Self-Edits** (editing `workflow_meta_improve.afl` itself) | **Blocked from `StandingGrantAuth@1` across publication, merge, and pin activation until owner policy sign-off (`TBD`)** | Evaluated strictly under frozen parent generation `Pin_k` + 100% planted-trap meta-corpus + CI green + reversible shadow/canary; interactive human `Receipt<Decide>` required until owner selects immediate auto-promotion vs. 24h veto window | Always requires owner decision while Ring-1 policy is `TBD` |
| **Ring-0 Trust, CI Verifiers, Budget Caps** (`.af/trust.toml`, `.github/workflows/*`, verifiers) | **Never auto-modified by optimizer or bots** (`FatalBoundaryRejected`) | Explicit human-signed PR / `decide()` only | Always requires owner signature |

---

## 3. True Cron Scheduling & Rolling-Budget Engine

Replacing the earlier finite-epoch `max_epochs: 7, on_exhaust: pause_for_decide` limit, the generic platform separates **schedule longevity** from **individual run finiteness**:
- **Continuous Cron & Event Triggers (Project-Namespaced Admission vs. Cross-Trigger Mutation Dedup):** The synchronous platform scheduler evaluates cron expressions (`cron` + mandatory IANA `timezone`) and webhook events (`af-gateway` → `af/callback@2` → host coordinator):
  - **Cron occurrence admission key:** `(project_id, trigger_id, scheduled_occurrence_utc)` ensures scheduler redelivery of the same tick is idempotent while subsequent scheduled ticks still execute even when the repository `HEAD` is unchanged, and isolates repositories sharing template trigger IDs.
  - **Webhook event admission key:** `(project_id, trigger_id, delivery_id)` for redelivery dedup and `(project_id, trigger_id, event_type, subject_digest)` for in-flight coalescing within `cooldown`.
  - **Consequential write idempotency:** External writes remain deduplicated across all triggers (including cron racing a webhook on the same failing commit or issue) on the host-derived canonical `BusinessMutationReservation@1` business target key (excluding trigger occurrence/delivery digests).
- **Bounded Individual Runs:** Every triggered AFL workflow instance still enforces finite `limits { max_active_wall, max_wall, max_cost_usd }` and finite `revise` bounds.
- **Rolling-Window Budget Ledger (`af/authority-ledger@1`):** Each trigger draws from its signed `StandingAutonomyGrant` rolling cap (e.g., `$X / 24h`, `$Y / 30d`). If exhausted, new ticks pause cleanly until the window rolls or the owner tops up—never failing mid-mutation.
- **Circuit Breakers:** `N` consecutive failures or `M` consecutive canary rollbacks trip an automatic pause and emit a structured owner alert with trace links.

---

## 4. The 5 Core Reusable SDLC Workflow Templates

Every workflow uses the same composable AFL primitives (`@af/workspace@1`, `@af/git@1`, `@af/review@1`, `@af/github@2`, `@std/exec@1`, `@af/bench@1`, `@af/optimize@1`) and ends with **automated CI verification + `github.merge_cas@2` auto-merge**:

| # | Workflow | Trigger | Concrete AFL Flow | Auto-Merge & Rollback Contract |
|---|---|---|---|---|
| **1** | **Green CI** (`green_ci.afl`) | Cron (`*/20 * * * *`) + `main` CI failure events | Inspect failing CI logs & recent commits → bisect/diagnose root cause (bad commit vs. infra vs. dependency) → generate minimal surgical fix or clean revert via `@af/git@1` → local verify + independent review (`0` blockers) → open PR → `wait_checks@2` | **Auto-merges via `merge_cas@2` when CI passes.** If `main` stays red after 2 automated attempts, trips circuit breaker and alerts owner with diagnosis. |
| **2** | **Flaky Test Autofixer** (`flaky_test_autofixer.afl`) | Cron (`0 */4 * * *`) | Query CI flake history (`poll_ci_slo_window@2`) → rank top flaky test not already claimed (`BusinessMutationReservation@1`) → reproduce flake via repeated stress runs (`N` iterations) → fix root cause (race, shared temp dir, clock assumption, async ordering) → prove `K×` consecutive clean stress runs + independent review → open PR → `wait_checks@2` | **Auto-merges via `merge_cas@2` when CI passes.** Tracks post-merge flake rate over next 7 days; if flake recurs, opens follow-up with prior trace attached. |
| **3** | **Bug Fix Workflow** (`bugfix.afl`) | Issue label / crash alert + cron (`*/30 * * * *`) | Claim next unclaimed bug issue → read codebase (`@af/workspace@1`) → write failing regression test first → implement minimal fix (`@af/git@1`) → verify test passes & full suite green → independent review (`0` blockers) → open PR linking issue → `wait_checks@2` | **Auto-merges via `merge_cas@2` when CI passes** and closes the linked issue with signed execution report. |
| **4** | **Implementation Workflow** (`implement.afl`) | Approved feature issue + cron (`0 */2 * * *`) | Claim next ready feature issue → read repo & design docs → produce implementation plan & tests → implement incrementally across bounded `revise` loop → run local checks + adversarial review (`0` blockers) → open PR → `wait_checks@2` | **Auto-merges via `merge_cas@2` when CI passes.** If spec is ambiguous or hits an AFL capability gap (`exit 42`), posts clarifying questions / gap report instead of guessing. |
| **5** | **Workflow Meta Improvement** (`workflow_meta_improve.afl`) | Cron (`0 3 * * *`) | Read scrubbed execution archive (`af/opt-archive@1`) for Workflows 1–4 → check minimum fresh non-contaminated case quota (`N_dev >= 10, N_holdout >= 10`) → mine failure/retry/latency/cost clusters → propose candidate edits to `.af/workflows/*.afl`, prompts, or model/effort routing (Ring 2 only) → verify 3-ring boundary ($G_{\text{base}} \cup G_{\text{cand}}$) → run `DevCorpus` trials → run single-use sealed `HoldoutCorpus` + 4×4 Pareto gate + 100% traps → open PR → `wait_checks@2` → **auto-merge** → shadow/canary rollout under Layer -1 `--activation-watchdog` → **auto-promote** | **Auto-merges when CI + Holdout Pareto pass, then auto-promotes after clean canary.** Watchdog auto-rolls back to LKG bundle on any Tier-0 regression, error spike, or missed heartbeat. |

---

## 5. Lightweight Workflow Authoring, Merge & Pin Activation Separation

Writing and updating workflows for any repo must feel like editing normal code—not administering a PKI—while strictly separating **merging a workflow PR** from **activating a new workflow pin**:
1. Author edits `.af/workflows/my_workflow.afl` (or `workflow_meta_improve.afl` opens a candidate PR editing a Ring-2 workflow).
2. `af lang check` runs statically (including **mount-name validation**, **static `AUTH_MARKERS` screening**, **two-sided ring classification**, and **auto-lockfile verification**—closing `GAP-RC13-08`/`09`).
3. Repo CI runs `af lang test` (lightweight deterministic smoke simulation) + standard repo checks.
4. **Merge vs. Pin Activation Gates (Ring-Stratified):**
   - **Ring-0 edits (`.af/trust.toml`, verifiers, CI definitions):** Never auto-merged or auto-activated by bots (`FatalBoundaryRejected`); require explicit human-signed `Receipt<Decide>`.
   - **Human-authored Ring-2 workflow edits:** Once protected-base CI, `af lang check`, `af lang test`, and independent review pass and two-sided ring classification confirms Ring-2 inside the active `StandingAutonomyGrant` (zero Ring-0/1 edges), the PR auto-merges via `merge_cas@2` (`StandingGrantAuth@1` or `HumanReceipt`). Pin activation then executes through the host's explicit **`promote_workflow_pin@1`** sink using a **`WorkflowPinActivationCap`** minted by the human-authored Ring-2 producer (`release.mint_human_ring2_pin_cap@1`, `FORMAL-SPEC.md` §4.3) from the verified `MergeReceipt` + protected-base CI/Ring-2 proof + `AuthorizationProof` (`StandingGrantAuth@1` or `HumanReceipt`)—distinct from the optimizer's mandatory `HoldoutCorpus` `CertifiedRolloutCap` + canary producer (`release.mint_optimizer_ring2_pin_cap@1`), with zero manual trust re-signing and optional canary + watchdog when configured in `.af/project.toml`, while signed binary `ReleasePromotionCap` (`promote_bundle@1`) remains strictly human-only.
   - **Optimizer-authored Ring-2 edits (`workflow_meta_improve.afl`):** Merging on green CI **never** directly activates the workflow pin. Activation strictly requires a verified `DevCorpus` + single-use sealed `HoldoutCorpus` 4×4 Pareto evaluation certificate, a host-minted **`CertifiedRolloutCap`** verified at every downstream sink (`FORMAL-SPEC.md` §5.3C), and a **mandatory** reversible canary under Layer -1 `--activation-watchdog` before `promote_workflow_pin@1` (`WorkflowPinActivationCap`) advances the active workflow pin (keeping signed binary `ReleasePromotionCap` strictly human-only).
   - **Ring-1 meta-optimizer self-edits (editing `workflow_meta_improve.afl` itself):** Require frozen parent `Gen_k` + 100% planted-trap meta-corpus verification + `CertifiedRolloutCap` + reversible shadow/canary; Ring-1 publication, merge, and pin activation remain **blocked from `StandingGrantAuth@1`** until the owner explicitly resolves the deferred Ring-1 policy (immediate auto-promotion vs. 24-hour veto window, currently `TBD`).

---

## 6. Post-Gap Self-Improving SDLC Plan (What Happens After the Gaps Are Fixed)

Once the **12 empirical `v0.16.0-rc.13` gaps** ([empirical-gaps-and-impact.md](EMPIRICAL-GAPS-RC13.md)) and the core platform primitives (PR `#1510`, `artifact export`, diagnostics, generic `implementer`, cron + Standing Autonomy, pool scheduler, Meta-AFL) are shipped, the Self-Improving SDLC progresses through **four concrete operational phases** (see [AFACTORY-PROFILE.md](AFACTORY-PROFILE.md) for Tenant #1 deployment milestones):

### Stage 1 — Stand Up the 5 Autonomous Cron Workflows (Weeks 1–2 Post-Gaps)
- **Activation prerequisite (deferred owner decision #1 — independently gated from Ring-1 decision #2):** Owner confirms and signs initial Tenant #1 rolling budget ceilings (`window`, `max_runs`, `max_tokens`, `max_cost_usd` in `.af/trust.toml`, currently `TBD`) before activating unattended standing autonomy for Stage 1. Ring-1 meta-optimizer self-edits are independently gated by deferred owner decision #2 and remain strictly blocked from `StandingGrantAuth@1` (`§2`, `§5`) throughout Stages 1–2 until decision #2 is separately confirmed and signed at Stage 3.
- Deploy **Green CI**, **Flaky Test Autofixer**, **Bug Fix**, and **Implementation** workflows on the initial pilot tenant (see [AFACTORY-PROFILE.md](AFACTORY-PROFILE.md)) under that signed `StandingAutonomyGrant` with **auto-merge-on-CI-pass** enabled.
- Enable **always-on trace capture** (`af/opt-archive@1`) on every workflow run, recording exact metrics: first-pass CI rate, review-pass count, token/cost burn, wall-clock duration, retry rate, and post-merge revert rate.
- **Exit criterion:** 7 consecutive days of unattended cron execution with `0` manual interventions, `0` duplicate mutations, and `>= 10` clean dev + `>= 10` clean holdout traces per workflow class.

### Stage 2 — Activate Unattended Ring-2 Workflow Self-Optimization (Weeks 3–4 Post-Gaps)
- Turn on daily cron for **`workflow_meta_improve.afl`** targeting Ring-2 `.af/workflows/*.afl`, prompts, batching strategies, and model/effort routing (Ring-1 meta-optimizer self-edits remain strictly excluded from `StandingGrantAuth@1` until deferred owner decision #2 is confirmed and signed).
- Every night the meta-workflow automatically:
  1. Mines the highest-waste failure or cost cluster from Workflows 1–4 (e.g., high `git apply` retry rate in `bugfix.afl`, slow context selection in `implement.afl`, or over-spending high-effort models on trivial flaky tests).
  2. Proposes targeted workflow/prompt improvements, proves them strictly better on `DevCorpus` + sealed `HoldoutCorpus` (4×4 Pareto + 100% traps), opens a PR, **auto-merges on green CI**, runs a reversible canary under `--activation-watchdog`, and **auto-promotes** via `promote_workflow_pin@1` (`WorkflowPinActivationCap`).
- **Exit criterion:** First 3+ autonomous Ring-2 improvements promoted end-to-end with verified holdout gains (cost, speed, or pass-rate) and `0` Tier-0 regressions or unsafe promotions.

### Stage 3 — Activate Slow-Cadence Ring-1 Meta-Evolution & Gap-Mining (Month 2 Post-Gaps)
- Enable **`gap_mining_to_aflip.afl`** (weekly cron) to mine recurring friction across workflows—distinguishing prompt/workflow issues (Ring 2) from missing AFL language/runtime features (routed to the platform Fix-Before-Run loop).
- **Ring-1 activation prerequisite (deferred owner decision #2):** Owner explicitly selects and signs the Ring-1 meta-optimizer self-edit policy (immediate auto-promotion after `Gen_k` meta-corpus + CI + canary vs. 24-hour owner veto window, currently `TBD`). Until signed, Ring-1 self-edits require interactive human `Receipt<Decide>`. Once signed, enable monthly/quarterly **Ring-1 meta-optimization**: optimizing `workflow_meta_improve.afl` itself strictly under the frozen prior generation `Gen_k` + 100% planted-trap meta-corpus so the optimizer's search efficiency improves without ever weakening its own safety filters.

### Stage 4 — Multi-Repo Platform Expansion (Month 2+ Post-Gaps)
- Onboard external/secondary codebases onto the **exact same AFactory platform** using `af init --autonomous` + the 5 reusable workflow templates + per-repo `.af/schedules.toml` & `StandingAutonomyGrant`.
- Each onboarded repo gets its own autonomous Green CI, Flaky Fixer, Bug Fix, Implementation, and Meta-Improvement cron loops with strictly isolated secrets, budgets, and holdout vaults—while proven improvements to the generic workflow templates can be packaged and rolled out across all repos on the platform.
