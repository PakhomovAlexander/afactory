# AFactory Self-Hosting Dogfooding Profile — Tenant #1 Specification (Document 1B)

> [!NOTE]
> **Split Specification — Part 1B (AFactory-Specific Tenant Profile).**  
> Companion documents:
> - **Part 1A (Generic Multi-Repo Platform):** [afactory-platform-design.md](PLATFORM-DESIGN.md)
> - **Formal Consolidated Reference Spec (`B01`–`B43`):** [self-improving-dogfooding-design.md](FORMAL-SPEC.md)
> - **Empirical `v0.16.0-rc.13` Gaps & Impact Register (`GAP-RC13-01`–`12`):** [empirical-gaps-and-impact.md](EMPIRICAL-GAPS-RC13.md)
>
> **Role of this document:** Defines everything specific to running **`PakhomovAlexander/afactory` itself** as **Tenant #1** on the generic AFactory platform—without leaking AFactory's internal governance, crates, or `control-01` fleet quirks into the generic platform core.

---

## 1. How AFactory Runs as Tenant #1 on the Generic Platform

`PakhomovAlexander/afactory` adopts the generic platform identically to any other repository (`.af/project.toml`, `.af/workflows/*.afl`, `.af/schedules.toml`, `.af/trust.toml`), adding **four tenant-specific layers**:

1. **Tenant Invariants (Protected Ring-0 Checks in AFactory CI):**
   - **100% synchronous core:** All 30 non-gateway crates (`crates/af`, `crates/afl-*`, `crates/af-connector`, `crates/af-redact`, `crates/af-contracts`) have `0` async runtime edges (`tokio`/`axum`/`hyper`/`tonic`); `crates/af-gateway` stays isolated and zero-key; `crates/af` is the sole callback consumer and Etcd `v2` writer.
   - **Zero `af-telemetry` in `afl-*` & `af-connector`** (`ADR-2026-12-04`); `crates/af` is the sole telemetry/archive bridge.
   - **`ADR-0145` Closed-Contract & Immutable Store Discipline:** Per-release reducer stores (historically `afl/store@20` on `v0.16.0-rc.13`; currently `afl/store@38` on pinned `v0.16.0`, with forward Waves 0–3 allocating fresh `@39..42` alongside `afl/ir@6..9` and `afl/sim-suite@3..4` since `afl/ir@5` and `afl/sim-suite@2` already shipped in `v0.16.0`) never cross releases; cross-release `@1` ledgers stay schema-frozen; `CapturedDispatchBinding@1` routes existing run/Task operations to their captured release binary across upgrades.
2. **Tenant Governance & PR Verification Policy (`.af/project.toml` + Read-Only `pr-report.yml`):**
   - **Auto-merge when CI passes (owner decision `2026-12-29`):** All AFactory PRs—including `green_ci`, `flaky_test_autofixer`, `bugfix`, `implement`, `fix_afl_gap`, and `workflow_meta_improve`—**auto-merge via `merge_cas@2`** using host-issued exact-subject `StandingGrantAuth@1` (`FORMAL-SPEC.md` §4.2) as soon as AFactory's protected CI checks pass (no manual merge `decide()`), while Ring-0 trust/CI mutations remain human-signed and Ring-1 meta-optimizer self-edits remain blocked pending owner policy selection.
   - **8-Link Protected-Base Provenance:** Read-only `pr-report.yml` (`ADR-0270` and `ADR-0142` amended; cutover strictly gated on live qualified metadata writers/repair and `afl-run-report@2` support) verifies: `(1)` requirement digest, `(2)` impl Task/Attempt, `(3)` exact tree/diff digests, `(4)` frozen-base verify Task/Attempt, `(5)` independent review (`0` blockers), `(6)` exact embedded report SHA-256 (`<!-- afl-run-report@2 ... -->` on Route 1 for standing-grant/interactive AFL runs or waived `<!-- af-task-report:v1 -->` + `<!-- af-gap-waiver:v1 -->` + `waiver_execution_receipt` on Route 2), `(7)` active unrevoked signer against live `af/revocation-floor@1`, and `(8)` independent `AFLIP`/ADR governance (`AcceptedProposalCap` + `aflip.py check` + Wave-1 qualified ADR validation check).
   - **`ADR-0268` Conditional Quarantine:** Shared protected-base predicate requires `1` `<!-- af-pr-quarantine:v1 -->` block iff a PR adds quarantined tests, and `0` otherwise.
   - **`ADR-0140` Remote Check & `ADR-0274` Scenarios:** Dedicated non-mergeable ephemeral gate-PR lifecycle (`@af/scenario@1` + `@af/github@2`) using the authorized two-ref `af-gate/<task-id>/{base,head}` transport with automatic orphan PR/branch cleanup.
3. **Self-Modifying Fix-Before-Run Loop for `crates/afl-*`:**
   - Because AFactory *is* the platform, when any AFactory workflow hits a positive AFL capability gap (`EX_AFL_GAP = 42`), Tenant #1 routes it through the **4-record fenced intent lifecycle** (`af/lineage-ledger@1`, including `B41` committed-merge supersession settlement, `B42` closed `PublicationSubject@1` union, and `B43` live multi-write effect journaling separated from `ReconcilingPostEffect`):
     - Flags the owner with a concrete workaround (or 24h triage → `afl/no-safe-workaround@1`).
     - Runs `aflip_design_and_challenge.afl` (when public AFL behavior changes) → `fix_afl_gap.afl` → `fix_afl_gap_publish.afl` (auto-merging on green CI) → `release_train.afl` (`ReleasePromotionCap`) → conformance verification → atomic repin (`af/project-selection@1`) → resumes/settles original intent.
   - Product Rust crates (`crates/*`) remain **hard-excluded** from Ring-2 `workflow_meta_improve.afl` (`FatalBoundaryRejected`); they are modified exclusively via `bugfix.afl`, `implement.afl`, `green_ci.afl`, `flaky_test_autofixer.afl`, or `fix_afl_gap.afl` (fed by `gap_mining_to_aflip.afl`).
4. **Mapping the 5 Generic Workflows onto AFactory's 8 SDLC Domains & All 21 Current GHA Workflows (14 `rc.13` baseline + 7 added on `main`):**
   - **Green CI** (`green_ci.afl`) + `hosted_validation.afl` cover read-only verifier leaves `ci.yml`, `validate.yml`, `deny.yml`, `afl-native-reference.yml`, `pr-report.yml`, `pin-gate.yml`, and `release-*-proof.yml`, plus brokered check-verdict publication/reconciliation for `gate-verdict.yml` (`checks: write`) and `reconcile-checks.yml` (which publishes/reconciles `ci / gate-verdict` check runs via dedicated `AF_RECONCILER_TOKEN`).
   - **Flaky Test Autofixer** (`flaky_test_autofixer.afl`) + `ci_slo_monitor.afl` cover `performance.yml`, `performance-activation.yml`, `workspace-fixture-benchmark.yml`, and test flake remediation.
   - **Bug Fix** (`bugfix.afl`) & **Implementation** (`implement.afl`) cover `af-dev-issue.afl`, `review-pipeline.afl`, `aflip_design_and_challenge.afl`, `fix_afl_gap.afl`, and `workspace_hygiene.afl` (which also parents `cache-gc.yml` and `cargo-mirror-warm.yml` `actions: write` grants).
   - **Workflow Meta Improvement** (`workflow_meta_improve.afl`) covers `optimize_afl.afl`, `opt_publish_pr.afl`, `opt_shadow_canary_promote.afl`, and `gap_mining_to_aflip.afl`.
   - Effectful release/performance GHA workflows (`release.yml`, `attest-release.yml`, `reconcile-release.yml`, `performance-telemetry.yml`, `performance-images.yml`, `performance-release.yml`) run `afl_parented` with broker-redeemed JIT `afl/hosted-write-grant@1` (`make gap-audit` dynamically scans every `.github/workflows/*.{yml,yaml}` file so new workflows cannot slip past coverage).

---

## 2. `control-01` Fleet Migration & Python Controller Retirement Map

All **11 enabled systemd units**, **6 bespoke Python controller groups**, and **12 active workstreams** on `control-01` migrate off ambient Python loops onto the generic platform's cron/event scheduler + Etcd `v2` pool (`@af/pool@1`):

| Legacy `control-01` Group | Current Role | Replacement on AFactory Platform | Target Wave |
|---|---|---|---|
| `afl-agy-lead.service` (`afl_agy_lead.py`) | Release lead loop | `release_train.afl` + cron/event triggers | **Wave 2: Delete** |
| `afl-repair-queue.{timer,service}` (`repair_queue.py`) | Queue polling, `launch.lock`, task dispatch | `@af/pool@1` + Etcd `v2` + `bugfix.afl` / `green_ci.afl` | **Wave 2: Delete** |
| `afl-lead-dispatch.{timer,service}` (`afl_lead_dispatch.py`) | `<homelab-control-socket>` bridge | `@ext/homelab_broker@1` | **Wave 2: Delete** |
| `af-unified-provider-controller.service` (`afl_controller.py`, `worker_afl_driver.py`) | 16-PR DAG, `sudo unshare`, `gh api` | `dag_delivery.afl` + `afl-env/3` + `@af/github@2` | **Wave 2: Delete** |
| `controller-design-review/*/dispatch-wait.py` & `af-self-improving-research.service` | Worker polling, RAM/disk check, `unshare` | Native `af lang start` cluster admission (`@af/pool@1`) | **Wave 2: Delete** |
| `af-ci-slo-controller.service` (`ci_slo_controller.py`) | CI SLO monitoring | `green_ci.afl` + `flaky_test_autofixer.afl` + `workflow_meta_improve.afl` | **Wave 3: Delete** |
| `af-pool-dispatcher` / `af-travel-pool` | Custom pool scheduling | Narrowed to Layer -1 `af lang worker` supervisor | **Wave 2: Narrow** |
| `af-travel-telegram` / `afl-telegram-control` | Bot + local hold files | Narrowed to stateless transport → `af-gateway` → `af/callback@2` | **Wave 2: Narrow** |
| `afl-personal-enrollment.service` | Codex subscription enrollment | `enroll_principal.afl` (`@af/enroll@1`) | **Wave 2: Delete** |

---

## 3. Dependency-Ordered Delivery Roadmap (Post-`v0.16.0` Waves → Steady-State Autonomous SDLC)

Every wave depends strictly on already-shipped authority (zero circular bootstrap), rebases forward shapes onto pinned `v0.16.0` (`afl/ir@5`, `afl/sim-suite@2`, `afl/store@38` already shipped; forward Waves 0–3 allocate `afl/ir@6..9`, `afl/sim-suite@3..4`, `afl/store@39..42` per `FORMAL-SPEC.md` §1.4), and explicitly closes all **12 historical `v0.16.0-rc.13` empirical gaps** (`GAP-RC13-01`–`12`):

| Phase | Conditional Target | Core Deliverables | Empirical Gaps Retired |
|---|---|---|---|
| **Genesis G0** | `v0.16.0` baseline (historical audit on `rc.13`) | Ratify `AFLIP-2026-12-09-aflip-process` on `main`; deploy minimal G0 genesis helpers (`af-waiver-verify`, `af-genesis-waiver-guard`, `af-genesis-admission-ctl`, `fix_afl_gap_seed.afl`). | Seeds bootstrap safely on shipped baseline |
| **Wave 0** | Post-`v0.16.0` Wave-0 release (`afl/ir@6`, `afl/store@39`) | Merge **PR `#1510`** (`@af/workspace@1`, closed `schema`, `afl-lock/2`, `afl-env/2`); ship `af/authority-ledger@1`, `af/revocation-floor@1`, `af lang artifact export`, and typed provider diagnostics (`E_TOKEN_CEILING_EXCEEDED`, `E_REDACT_AUTH_MATERIAL`). | `GAP-RC13-01`, `02`, `09`, `12` |
| **Wave 1** | Post-`v0.16.0` Wave-1 release (`afl/ir@7`, `afl/store@40`, `afl/sim-suite@3`) | Ship `af-admission`, `afl-trust/2` (**with Standing Autonomy Grants + `StandingGrantAuth@1` + auto-merge-on-CI-pass**), `afl-run-report@2`, `afl/decision@4`, de-hardcoded `implementer.rs` (no duplicate `prior_diff` + `git apply` stderr retry), static mount/redaction checks in `af lang check`, `af lang doctor`, `af/lineage-ledger@1` (4-record + `PublicationSubject@1` + `BusinessMutationReservation@1`), `af-gap-remediator`, qualified `af-legacy-broker` metadata writers + read-only `pr-report.yml` (with companion `ADR-0270` & `ADR-0142` amendments), JIT `afl/hosted-write-grant@1`, `fix_afl_gap.afl`, `aflip_design_and_challenge.afl`, `workspace_hygiene.afl`, and 5-step deadlock-free rollback. | `GAP-RC13-05`, `06`, `07`, `08`, `10`, `11` |
| **Wave 2** | Post-`v0.16.0` Wave-2 release (`afl/ir@8`, `afl/store@41`) | Ship dedicated Stage-7A Etcd `v2`, `@af/pool@1`, **true cron/event scheduler with project-namespaced admission, rolling budgets & circuit breakers**, `hosted_validation.afl`, native `ADR-0140` two-ref gate-PR Remote Check, `green_ci.afl`, `flaky_test_autofixer.afl`, `bugfix.afl`, `implement.afl`, `release_train.afl` (`ReleasePromotionCap`); retire 5 of 6 Python controller groups after 72h reversible burn-in. | `GAP-RC13-03`, `04` (all 12 `rc.13` gaps retired!) |
| **Wave 3** | Post-`v0.16.0` Wave-3 release (`afl/ir@9`, `afl/store@42`, `afl/sim-suite@4`) | Ship Meta-AFL (`workflow_meta_improve.afl`, `opt_shadow_canary_promote.afl`, `gap_mining_to_aflip.afl`), `af/opt-archive@1` (source-owned export), global `af-holdout-vault`, `MandatoryEvaluationUniverse@1`, `CertifiedRolloutCap`, `WorkflowPinActivationCap` (`promote_workflow_pin@1`, keeping signed binary `ReleasePromotionCap` human-only), Layer -1 `--activation-watchdog`; retire final Python controller (`ci_slo_controller.py`). | Unlocks unattended Ring-2 self-optimization (Ring-1 awaits owner policy) |
| **Wave 4** | Steady-State (post-Wave-3) | Run all 5 cron workflows autonomously on `afactory` (Tenant #1) and onboard additional repositories onto the generic platform with `0` transitional waivers and continuous Ring-2 improvement (plus Ring-1 once owner confirms policy). | Full autonomous self-improving SDLC |

---

## 4. Formal Specification & Blocker Audit Lineage (`B01`–`B43`)

All formal persisted wire shapes, JCS signing preimages, CAS state-transition tables, rollback drills, and negative conformance tests backing this profile remain preserved verbatim in [self-improving-dogfooding-design.md](FORMAL-SPEC.md):
- **40 blockers (`B01`–`B40`)** closed across 10 adversarial `gpt-6.3-astra xhigh` passes (`cont-1`–`cont-4`, with `cont-4-try-1` independently achieving `VERDICT — APPROVE` / `0` blockers).
- **3 final lifecycle blockers (`B41`–`B43`)** resolved directly per owner directive (`2026-12-29`): committed-merge settlement from `SupersededPendingDrain` (`B41`), closed `PublicationSubject@1` union for pre-PR failures (`B42`), and separation of healthy multi-write effect journaling from `ReconcilingPostEffect` (`B43`).
- **Owner policy updates (`2026-12-29`):** Standing Autonomy Grants (`StandingGrantAuth@1`), true cron + rolling budgets, and **auto-merge-on-CI-pass for all PRs** are integrated directly into `FORMAL-SPEC.md` (`§§3.4, 4.2, 5.3, 6.2`) for routine autonomous operation while keeping Ring-0 trust/verifier/CI boundaries strictly human-signed (`Receipt<Decide>`) and Ring-1 self-edit activation blocked until owner policy confirmation.
